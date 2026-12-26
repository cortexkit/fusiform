use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fusiform_protocol::{CODE_CATALOG_CHANGED, MODULE_ID, TOOL_GET};
use serde_json::{json, Value};
use subc_protocol::{Flags, Frame, FrameType, Priority, PROTOCOL_VERSION};
use subc_transport::{
    authenticate_server, read_frame, write_atomic, write_frame, ConnectionInfo, Endpoint,
    SCHEMA_VERSION,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio::time::timeout;

const BUDGET: Duration = Duration::from_secs(10);
type Step = (Option<&'static str>, FrameType, Value);

async fn serve(mut wire: TcpStream, info: Arc<ConnectionInfo>, steps: Arc<Mutex<VecDeque<Step>>>) {
    authenticate_server(
        &mut wire,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        BUDGET,
    )
    .await
    .unwrap();
    while let Some(request) = read_frame(&mut wire).await.unwrap() {
        let header = request.header;
        let (kind, body) = match header.ty {
            FrameType::Goodbye => break,
            FrameType::Ping => (FrameType::Pong, Vec::new()),
            FrameType::Request => {
                let request: Value = serde_json::from_slice(&request.body).unwrap();
                let (kind, body) = if header.channel == 0 {
                    let reply = match request["op"].as_str().unwrap() {
                        "server.describe" => json!({
                            "op":"server.describe", "protocol_ver":PROTOCOL_VERSION,
                            "subc_ops":["route.open"], "capabilities":[], "connected_clients":1
                        }),
                        "route.open" => {
                            assert_eq!(request["target"]["module_id"], MODULE_ID);
                            json!({"op":"route.open", "route_channel":7, "route_epoch":1})
                        }
                        op => panic!("unexpected control request: {op}"),
                    };
                    (FrameType::Response, reply)
                } else {
                    assert_eq!((header.channel, header.epoch), (7, 1));
                    assert_eq!(request["name"], TOOL_GET);
                    assert_eq!(request["arguments"]["paged"], true);
                    let (token, kind, body) = steps.lock().unwrap().pop_front().unwrap();
                    assert_eq!(
                        request["arguments"].get("page_token"),
                        token.map(Value::from).as_ref()
                    );
                    (kind, body)
                };
                (kind, serde_json::to_vec(&body).unwrap())
            }
            other => panic!("unexpected frame: {other:?}"),
        };
        let response = Frame::build(
            kind,
            Flags::new(false, Priority::Interactive, false),
            header.channel,
            header.epoch,
            header.corr,
            body,
        )
        .unwrap();
        write_frame(&mut wire, &response).await.unwrap();
    }
}

fn page(version: i64, model: &str, facts: Value, next: Option<&str>) -> Value {
    let mut reply = json!({
        "source":"models.dev", "catalog_version":version, "resolved_at_ms":1000,
        "models":{(model):facts}
    });
    if let Some(next) = next {
        reply["next_page_token"] = next.into();
    }
    reply
}

#[tokio::test]
async fn paged_cli_reuses_one_connection_and_prints_only_the_restarted_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connection.json");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let info = Arc::new(ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: None,
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        }],
        key: vec![13; 32],
        daemon_id: [29; 16],
        pid: std::process::id(),
        daemon_ver: "0.39.0".into(),
    });
    write_atomic(&path, &info).unwrap();

    let number: Value = serde_json::from_str("0.123456789012345678901").unwrap();
    let curated = json!([{
        "model":"a/fresh", "auth_methods":["oauth"], "source_ref":"synthetic", "review_by_ms":2000
    }]);
    let mut middle = page(2, "a/fresh", json!({"limit.output":20}), Some("new-3"));
    middle["curated"] = curated.clone();
    let wire_corrections = json!([{
        "provider":"b", "model":"fresh", "field":"wire.api", "withheld":true,
        "source_ref":{"repo":"r", "commit":"c", "file":"f"},
        "established_by":"e", "established_at_ms":1000, "review_by_ms":2000
    }]);
    let withheld = json!([{"model":"b/fresh", "fact_key":"limit.output", "corrections":[]}]);
    let mut last = page(2, "b/fresh", json!({"limit.context":100}), None);
    last["wire_corrections"] = wire_corrections.clone();
    last["withheld"] = withheld.clone();
    let step = |token, reply| (token, FrameType::Response, reply);
    let steps = Arc::new(Mutex::new(VecDeque::from([
        step(None, page(1, "old/first", json!({}), Some("old-2"))),
        step(
            Some("old-2"),
            page(1, "old/second", json!({}), Some("old-3")),
        ),
        (
            Some("old-3"),
            FrameType::Error,
            json!({"code":CODE_CATALOG_CHANGED,"message":"changed"}),
        ),
        step(
            None,
            page(2, "z/fresh", json!({"quality.elo":number}), Some("new-2")),
        ),
        step(Some("new-2"), middle),
        step(Some("new-3"), last),
    ])));

    let mut accepts = 0;
    let mut connections = JoinSet::new();
    let output = timeout(BUDGET, async {
        let output = Command::new(env!("CARGO_BIN_EXE_ck-models"))
            .args(["get", "--json", "--subc"])
            .arg(path)
            .env_remove(subc_protocol::SUBC_MODULE_ID_ENV)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
            .wait_with_output();
        tokio::pin!(output);
        loop {
            tokio::select! {
                result = &mut output => break result.unwrap(),
                accepted = listener.accept() => {
                    accepts += 1;
                    connections.spawn(serve(accepted.unwrap().0, info.clone(), steps.clone()));
                }
                Some(result) = connections.join_next() => result.unwrap(),
            }
        }
    })
    .await
    .expect("the CLI finishes the paged read");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(accepts, 1, "pages and restarts should reuse the connection");
    assert!(steps.lock().unwrap().is_empty());

    let expected = json!({
        "source":"models.dev", "catalog_version":2, "resolved_at_ms":1000,
        "curated":curated,
        "wire_corrections":wire_corrections, "withheld":withheld,
        "models":{
            "a/fresh":{"limit.output":20}, "b/fresh":{"limit.context":100},
            "z/fresh":{"quality.elo":number}
        }
    });
    let mut expected = serde_json::to_vec_pretty(&expected).unwrap();
    expected.push(b'\n');
    assert_eq!(output.stdout, expected);
}
