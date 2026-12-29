use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fusiform_protocol::{
    CODE_CATALOG_CHANGED, CODE_NO_COVERAGE, CODE_UNAVAILABLE, MODULE_ID, TOOL_CORRECT, TOOL_GET,
    TOOL_HISTORY, TOOL_QUALITY_GRADE, TOOL_QUALITY_GRADES, TOOL_QUALITY_RESTORE, TOOL_STATUS,
};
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
/// What the module answers to one tool call.
type Reply = dyn Fn(Value) -> (FrameType, Value) + Send + Sync;

async fn serve(mut wire: TcpStream, info: Arc<ConnectionInfo>, reply: Arc<Reply>) {
    authenticate_server(
        &mut wire,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        BUDGET,
    )
    .await
    .unwrap();
    // Windows reports a client that exited as a reset connection, not as its end. A
    // failed read in the middle of a command still shows, because the CLI gets no reply.
    while let Ok(Some(request)) = read_frame(&mut wire).await {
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
                    reply(request)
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

/// Run the CLI against a daemon whose module answers with `reply`. Returns what
/// it printed and how many connections it opened.
async fn run_cli(args: &[&str], reply: Arc<Reply>) -> (std::process::Output, usize) {
    run_cli_with_stdout(args, reply, Stdio::piped()).await
}

async fn run_cli_with_stdout(
    args: &[&str],
    reply: Arc<Reply>,
    stdout: Stdio,
) -> (std::process::Output, usize) {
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

    let mut accepts = 0;
    let mut connections = JoinSet::new();
    let output = timeout(BUDGET, async {
        let output = Command::new(env!("CARGO_BIN_EXE_ck-models"))
            .args(args)
            .arg("--subc")
            .arg(path)
            .env_remove(subc_protocol::SUBC_MODULE_ID_ENV)
            .stdout(stdout)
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
                    connections.spawn(serve(accepted.unwrap().0, info.clone(), reply.clone()));
                }
                Some(result) = connections.join_next() => result.unwrap(),
            }
        }
    })
    .await
    .expect("the CLI finishes its command");
    (output, accepts)
}

fn closed_stdout() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

#[tokio::test]
async fn closed_stdout_distinguishes_status_text_from_json() {
    let reply: Arc<Reply> = Arc::new(|request| {
        assert_eq!(request["name"], TOOL_STATUS);
        (FrameType::Response, json!({"catalog_version": 42}))
    });
    let (text, _) = run_cli_with_stdout(&["status"], reply.clone(), closed_stdout()).await;
    assert!(text.status.success(), "{text:?}");
    assert!(text.stderr.is_empty(), "{text:?}");
    let (json, _) = run_cli_with_stdout(&["status", "--json"], reply, closed_stdout()).await;
    let stderr = String::from_utf8_lossy(&json.stderr);
    assert_eq!(json.status.code(), Some(1), "{json:?}");
    assert!(stderr.contains("could not write stdout"), "{stderr}");
}

#[tokio::test]
async fn closed_stdout_reports_output_failure_after_a_saved_grade() {
    let reply: Arc<Reply> = Arc::new(|request| match request["name"].as_str().unwrap() {
        TOOL_QUALITY_GRADE => {
            assert_eq!(request["arguments"]["dry_run"], false);
            (
                FrameType::Response,
                json!({"dry_run":false, "current":null, "new":{}, "affected_count":1}),
            )
        }
        TOOL_QUALITY_GRADES => (FrameType::Response, json!({"grades":[]})),
        tool => panic!("unexpected tool {tool}"),
    });
    let args = [
        "grade", "p/m", "--elo", "2", "--eq", "1", "--reason", "mine", "--commit",
    ];
    let (output, _) = run_cli_with_stdout(&args, reply, closed_stdout()).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr.contains("could not write stdout"), "{stderr}");
    assert!(stderr.contains("change was recorded"), "{stderr}");
}

#[tokio::test]
async fn closed_stdout_rejects_a_text_restore_preview() {
    let reply: Arc<Reply> = Arc::new(|request| {
        assert_eq!(request["name"], TOOL_QUALITY_RESTORE);
        assert_eq!(request["arguments"]["dry_run"], true);
        (FrameType::Response, json!({"dry_run":true, "current":null}))
    });
    let (output, _) = run_cli_with_stdout(
        &["restore", "p/m", "--reason", "source"],
        reply,
        closed_stdout(),
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr.contains("could not write stdout"), "{stderr}");
    assert!(!stderr.contains("recorded"), "{stderr}");
}

/// `--model` can start with the provider's name because the id does, or because
/// the provider was written twice. The id as given is tried first.
#[tokio::test]
async fn a_model_id_that_starts_with_its_providers_name_is_tried_as_given_first() {
    let correct = [
        "--field",
        "existence",
        "--from",
        "1",
        "--until",
        "2",
        "--reason",
        "source",
    ];
    for (verb, extra, provider, model, expected, known) in [
        (
            "get",
            &[][..],
            "openrouter",
            "openrouter/pareto-code",
            "openrouter/pareto-code",
            true,
        ),
        ("get", &[][..], "openai", "openai/gpt-5.5", "gpt-5.5", true),
        (
            "correct",
            &correct[..],
            "openai",
            "openai/gpt-5.5",
            "gpt-5.5",
            true,
        ),
        // Neither form exists, so the refusal names what was typed.
        (
            "get",
            &[][..],
            "openai",
            "openai/gpt-0",
            "openai/gpt-0",
            false,
        ),
    ] {
        let last = Arc::new(Mutex::new(Value::Null));
        let seen = last.clone();
        let reply = move |request: Value| {
            let arguments = &request["arguments"];
            let model = arguments["model_id"].as_str().unwrap();
            let id = format!("{}/{model}", arguments["provider_id"].as_str().unwrap());
            let answer = if !["openrouter/openrouter/pareto-code", "openai/gpt-5.5"]
                .contains(&id.as_str())
            {
                let refusal = json!({"code":CODE_NO_COVERAGE, "message":format!("unknown {id}")});
                (FrameType::Error, refusal)
            } else if request["name"] == TOOL_CORRECT {
                (FrameType::Response, json!({"written":false}))
            } else {
                assert_eq!(request["name"], TOOL_GET);
                (FrameType::Response, page(1, &id, json!({}), None))
            };
            *seen.lock().unwrap() = request;
            answer
        };
        let mut args = vec![verb, "--json", "--provider", provider, "--model", model];
        args.extend(extra);
        let (output, _) = run_cli(&args, Arc::new(reply)).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), known, "{args:?}: {stderr}");
        assert_eq!(
            last.lock().unwrap()["arguments"]["model_id"],
            expected,
            "{args:?}"
        );
    }
}

/// A question that failed for a moment says nothing about the id, and a correction must
/// not land on another model because of it.
#[tokio::test]
async fn a_correction_keeps_the_typed_model_id_if_the_question_about_it_fails() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let reply = move |request: Value| {
        let model = request["arguments"]["model_id"].as_str().unwrap();
        let is_first = seen.lock().unwrap().is_empty();
        seen.lock()
            .unwrap()
            .push((request["name"].clone(), model.to_owned()));
        if is_first {
            let refusal = json!({"code":CODE_UNAVAILABLE, "message":"starting"});
            return (FrameType::Error, refusal);
        }
        (FrameType::Response, json!({"written":false}))
    };
    let args = [
        "correct",
        "--json",
        "--provider",
        "p",
        "--model",
        "p/m",
        "--field",
        "existence",
        "--from",
        "1",
        "--until",
        "2",
        "--reason",
        "source",
    ];
    let (output, _) = run_cli(&args, Arc::new(reply)).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let (get, correct) = (Value::from(TOOL_GET), Value::from(TOOL_CORRECT));
    let expected = [(get, "p/m".to_owned()), (correct, "p/m".to_owned())];
    assert_eq!(*asked.lock().unwrap(), expected);
}

/// The reply to a grade doesn't have the published grades by effort, so the text asks for
/// them. `--json` prints the reply alone, and a saved grade stays saved if that read fails.
#[tokio::test]
async fn a_grade_says_which_efforts_keep_a_published_grade() {
    let saved = json!({"dry_run":false, "current":null, "new":{}, "affected_count":1,
                       "affected_ids":["p/m"]});
    let efforts = json!({"grades":[], "effort_grades":[
        {"effort_grade":"low", "graded_by":"operator", "withdrawn":false}]});
    let refusal = json!({"code":CODE_UNAVAILABLE, "message":"starting"});
    for (json, history, tools, expected) in [
        (
            false,
            (FrameType::Response, efforts.clone()),
            &[TOOL_QUALITY_GRADE, TOOL_QUALITY_GRADES][..],
            "their own: low\n",
        ),
        (
            false,
            (FrameType::Error, refusal),
            &[TOOL_QUALITY_GRADE, TOOL_QUALITY_GRADES][..],
            "Couldn't check",
        ),
        (
            true,
            (FrameType::Response, efforts),
            &[TOOL_QUALITY_GRADE][..],
            "",
        ),
    ] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (seen, reply) = (asked.clone(), saved.clone());
        let reply = move |request: Value| {
            assert_eq!(request["arguments"]["model"], "p/m");
            seen.lock().unwrap().push(request["name"].clone());
            if request["name"] == TOOL_QUALITY_GRADES {
                history.clone()
            } else {
                (FrameType::Response, reply.clone())
            }
        };
        let mut args = vec![
            "grade", "p/m", "--elo", "2", "--eq", "1", "--reason", "mine", "--commit",
        ];
        args.extend(json.then_some("--json"));
        let (output, _) = run_cli(&args, Arc::new(reply)).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(*asked.lock().unwrap(), tools);
        let stdout = String::from_utf8(output.stdout).unwrap();
        if json {
            let alone = serde_json::to_string_pretty(&saved).unwrap();
            assert_eq!(stdout, format!("{alone}\n"));
        } else {
            assert!(stdout.starts_with("Committed\n"), "{stdout}");
            assert!(stdout.contains(expected), "{stdout}");
        }
    }
}

/// A curated model that was removed has a history but no current card.
#[tokio::test]
async fn a_model_that_only_the_past_knows_is_found_with_its_provider_written_twice() {
    let history = ["--fact", "rate.input", "--served"];
    for (verb, extra, model, exists) in [
        ("history", &history[..], "p/gone", true),
        ("get", &["--at", "5"][..], "p/gone", true),
        // The shorter id is another model, which is served today.
        ("history", &history[..], "p/replaced", true),
        ("history", &history[..], "p/never", false),
        // Without a date, a model that is gone stays unknown.
        ("get", &[][..], "p/gone", false),
    ] {
        let reply = |request: Value| {
            let arguments = &request["arguments"];
            let id = arguments["model_id"].as_str().unwrap();
            let is_dated = request["name"] == TOOL_HISTORY || arguments.get("at_ms").is_some();
            if id == "p/replaced" && is_dated {
                return (FrameType::Response, page(1, "p/replaced", json!({}), None));
            }
            assert!(
                id != "replaced" || !is_dated,
                "another model than the typed one"
            );
            if id == "replaced" || id == "gone" && is_dated {
                return (FrameType::Response, page(1, "p/gone", json!({}), None));
            }
            let refusal = json!({"code":CODE_NO_COVERAGE, "message":format!("unknown <{id}>")});
            (FrameType::Error, refusal)
        };
        let mut args = vec![verb, "--json", "--provider", "p", "--model", model];
        args.extend(extra);
        let (output, _) = run_cli(&args, Arc::new(reply)).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), exists, "{args:?}: {stderr}");
        let names_typed = stderr.contains(&format!("unknown <{model}>"));
        assert_eq!(names_typed, !exists, "{args:?}: {stderr}");
    }
}

#[tokio::test]
async fn paged_cli_reuses_one_connection_and_prints_only_the_restarted_read() {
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
    let steps: Arc<Mutex<VecDeque<Step>>> = Arc::new(Mutex::new(VecDeque::from([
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

    let remaining = steps.clone();
    let reply = move |request: Value| {
        assert_eq!(request["name"], TOOL_GET);
        assert_eq!(request["arguments"]["paged"], true);
        let (token, kind, body) = steps.lock().unwrap().pop_front().unwrap();
        assert_eq!(
            request["arguments"].get("page_token"),
            token.map(Value::from).as_ref()
        );
        (kind, body)
    };
    let (output, accepts) = run_cli(&["get", "--json"], Arc::new(reply)).await;

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(accepts, 1, "pages and restarts should reuse the connection");
    assert!(remaining.lock().unwrap().is_empty());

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
