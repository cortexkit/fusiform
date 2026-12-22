use super::{health, now_ms, store_boot_tests::store_descriptor, Fusiform, Signals, Source};
use fusiform_module::source::PinnedKey;
use fusiform_release::{sign_head, Head, HeadBody, SigningKey, Snapshot};
use serde::Serialize;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use subc_client_rs::config::{
    ConfigAppliedReply, ConfigAppliedRequest, ConfigChanged, ConfigDeclareReply,
    ConfigDeclareRequest, ConfigGetReply, ConfigLayer, ConfigLayerSnapshot, ConfigReviewReply,
    ConfigReviewRequest, ConfigStatus, ConfigView, CONFIG_GATE_CAPABILITY,
};
use subc_client_rs::{serve_with, ModuleHandler, SubcModuleError};
use subc_config::{parse_layer, Layer, Schema, ValidationContext};
use subc_protocol::{
    session::{HealthStatus, ModuleControlRequest, ModuleControlResponse},
    ErrorBody, Flags, Frame, FrameType, ModuleHelloAckBody, Priority, PROTOCOL_VERSION,
};
use subc_transport::{
    authenticate_server, read_frame, write_atomic, write_frame, ConnectionInfo, Endpoint,
    SCHEMA_VERSION,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{sleep, timeout, Instant},
};

const BUDGET: Duration = Duration::from_secs(5);
const TEST_SOURCE: &str = "http://127.0.0.1:1/";
const LEGACY_FILE: &[u8] = br#"{
    // Written by an early setup.
    "source": {"mode": "store", "url": "https://example.test/catalog/", "keys": []}
}"#;

fn offline_source() -> Source {
    Source::new(TEST_SOURCE.into(), Source::default().keys)
}

#[test]
fn config_schema_accepts_only_the_unused_legacy_key() {
    let module = Fusiform::new(Source::default(), Instant::now());
    let declaration = module
        .config_declaration()
        .expect("declare the settings schema");
    assert!(std::path::Path::new(&declaration.user_file).ends_with("cortexkit/fusiform.jsonc"));
    assert!(declaration.project_dirs.is_empty());
    assert_eq!(declaration.schema["unevaluatedProperties"], false);
    let properties = declaration.schema["properties"].as_object().unwrap();
    assert_eq!(properties.len(), 1);
    assert_eq!(
        properties["source"]["description"],
        "Written by an early setup. No longer used."
    );
    assert_eq!(properties["source"]["x-ck-hidden"], true);
    assert_eq!(properties["source"]["x-ck-kind"], "json");
    assert_eq!(properties["source"]["x-ck-apply"], "live");
    assert_eq!(properties["source"]["x-ck-layers"], json!(["user"]));
    let schema = Schema::new(declaration.schema).expect("daemon accepts the declaration");
    assert_eq!(schema.defaults(), json!({}));
    let context = ValidationContext::new(fusiform_module::MODULE_ID, None);
    let legacy = parse_layer(LEGACY_FILE).expect("parse the legacy JSONC document");
    for document in [
        legacy,
        json!({}),
        json!({"source": ["legacy", 1, false]}),
        json!({"source": "legacy"}),
        json!({"source": 42}),
        json!({"source": false}),
    ] {
        schema
            .validate_layer(Layer::User, &document, &context)
            .unwrap();
    }
    assert!(schema
        .validate_layer(Layer::User, &json!({"other": true}), &context)
        .is_err());
}

struct ConfigDaemon {
    wire: TcpStream,
    signals: Arc<Signals>,
    serve: JoinHandle<Result<(), SubcModuleError>>,
    dir: tempfile::TempDir,
}

impl ConfigDaemon {
    async fn start(capabilities: Vec<String>, source: Source) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let info = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: vec![17; 32],
            daemon_id: [29; 16],
            pid: std::process::id(),
            daemon_ver: "1".into(),
        };
        let file = dir.path().join("connection.json");
        write_atomic(&file, &info).unwrap();
        let module = Fusiform::new(source, Instant::now());
        let signals = Arc::clone(&module.signals);
        let serve =
            tokio::spawn(
                async move { serve_with(&file, fusiform_module::manifest(), module).await },
            );
        let (mut wire, _) = timeout(BUDGET, listener.accept()).await.unwrap().unwrap();
        authenticate_server(
            &mut wire,
            &info.key,
            &info.daemon_id,
            &info.daemon_ver,
            BUDGET,
        )
        .await
        .unwrap();
        let mut daemon = Self {
            wire,
            signals,
            serve,
            dir,
        };
        let hello = daemon.recv(FrameType::Hello).await;
        let ack = ModuleHelloAckBody {
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: vec![],
            subc_capabilities: capabilities,
            storage: Some(json!(store_descriptor(daemon.dir.path()))),
            machine_id: None,
            resume_token: None,
        };
        daemon
            .send(FrameType::HelloAck, hello.header.corr, &ack)
            .await;
        daemon
    }

    async fn send(&mut self, ty: FrameType, corr: u64, body: &impl Serialize) {
        let bytes = if matches!(ty, FrameType::Ping | FrameType::Goodbye) {
            vec![]
        } else {
            serde_json::to_vec(body).unwrap()
        };
        let frame = Frame::build(
            ty,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            corr,
            bytes,
        )
        .unwrap();
        write_frame(&mut self.wire, &frame).await.unwrap();
    }

    async fn recv(&mut self, ty: FrameType) -> Frame {
        let frame = timeout(BUDGET, read_frame(&mut self.wire))
            .await
            .expect("module sent a frame")
            .unwrap()
            .unwrap();
        assert_eq!(frame.header.ty, ty);
        frame
    }

    async fn config_request(&mut self, op: &str) -> Frame {
        let request = self.recv(FrameType::Request).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).unwrap()["op"],
            op
        );
        request
    }

    async fn expect_open(&self) {
        timeout(BUDGET, async {
            while !self.signals.store_is_open() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("store opens before the daemon sends any config view");
    }

    async fn finish(mut self) {
        self.send(FrameType::Goodbye, 0, &()).await;
        timeout(BUDGET, self.serve).await.unwrap().unwrap().unwrap();
    }
}

#[tokio::test]
async fn late_config_view_is_acknowledged_without_changing_the_store() {
    let mut daemon =
        ConfigDaemon::start(vec![CONFIG_GATE_CAPABILITY.into()], offline_source()).await;
    let request = daemon.config_request("config.declare").await;
    let declaration: ConfigDeclareRequest = serde_json::from_slice(&request.body).unwrap();
    daemon.expect_open().await;
    daemon
        .send(
            FrameType::Response,
            request.header.corr,
            &ConfigDeclareReply::new(),
        )
        .await;
    let get = daemon.config_request("config.get").await;

    let layer = ConfigLayerSnapshot::file(
        fusiform_module::MODULE_ID,
        ConfigLayer::User,
        declaration.user_file,
        Some(LEGACY_FILE.to_vec()),
    );
    let review = ConfigReviewRequest::new(0, vec![layer.clone()], None);
    daemon.send(FrameType::Request, 100, &review).await;
    let reply = daemon.recv(FrameType::Response).await;
    assert_eq!(reply.header.corr, 100);
    let reply: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
    assert!(reply.fields.is_empty());
    assert!(reply.refusals.is_empty());

    let mut view = ConfigView::new(
        1,
        parse_layer(LEGACY_FILE).unwrap(),
        Default::default(),
        vec![layer],
        ConfigStatus::Pending,
    );
    view.attempt = Some(2);
    daemon
        .send(
            FrameType::Response,
            get.header.corr,
            &ConfigGetReply::new(None, Some(view)),
        )
        .await;
    let applied = daemon.config_request("config.applied").await;
    let outcome: ConfigAppliedRequest = serde_json::from_slice(&applied.body).unwrap();
    assert_eq!((outcome.generation, outcome.attempt), (1, 2));
    assert!(outcome.result.is_ack());
    assert!(outcome.reasons.is_empty());
    assert!(daemon.signals.store_is_open());
    assert_eq!(daemon.signals.store_url(), Some(TEST_SOURCE));
    daemon
        .send(
            FrameType::Response,
            applied.header.corr,
            &ConfigAppliedReply::new(),
        )
        .await;
    daemon.finish().await;
}

#[tokio::test]
async fn store_starts_with_a_daemon_without_config_gate() {
    let mut daemon = ConfigDaemon::start(vec![], offline_source()).await;
    daemon.expect_open().await;
    daemon.send(FrameType::Ping, 100, &()).await;
    assert_eq!(daemon.recv(FrameType::Pong).await.header.corr, 100);
    daemon.finish().await;
}

async fn signed_catalog() -> (Source, JoinHandle<()>) {
    const SNAPSHOT: &[u8] =
        include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/snapshot.json");
    const KEY_ID: &str = "release-format-v1-test-key";
    let snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let head = HeadBody {
        release: snapshot.envelope.release.try_into().unwrap(),
        latest_snapshot: snapshot.envelope.release,
        state_hash: snapshot.envelope.state_hash,
        published_at_ms: snapshot.envelope.published_at_ms,
    };
    let signatures = sign_head(&head, KEY_ID, &SigningKey::from_bytes(&[42; 32])).unwrap();
    let head = serde_json::to_vec(&Head { head, signatures }).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = Source::new(
        format!("http://{}/", listener.local_addr().unwrap()),
        vec![PinnedKey::new(
            KEY_ID.into(),
            "GX9rI-FshTLGq8g4-s1ep4m-DHaykgM0A5v6iz02jWE".into(),
        )],
    );
    let task = tokio::spawn(async move {
        loop {
            let (mut wire, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut wire);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let body: &[u8] = match line.split_ascii_whitespace().nth(1).unwrap() {
                "/v1/head" => &head,
                "/v1/snapshots/2" => SNAPSHOT,
                "/v1/releases/1" => include_bytes!(
                    "../../fusiform-release/fixtures/release-format-v1/chain/release-1.json"
                ),
                "/v1/history/base.json" => include_bytes!(
                    "../../fusiform-release/fixtures/release-format-v1/chain/base.json"
                ),
                "/v1/history/days/2026-11-19.json" => include_bytes!(
                    "../../fusiform-release/fixtures/release-format-v1/chain/days/2026-11-19.json"
                ),
                path => panic!("unexpected catalog request: {path}"),
            };
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            wire.write_all(headers.as_bytes()).await.unwrap();
            wire.write_all(body).await.unwrap();
        }
    });
    (source, task)
}

#[tokio::test]
async fn refused_config_declaration_does_not_impair_health() {
    let (source, catalog) = signed_catalog().await;
    let mut daemon = ConfigDaemon::start(vec![CONFIG_GATE_CAPABILITY.into()], source).await;
    let request = daemon.config_request("config.declare").await;
    let declaration: ConfigDeclareRequest = serde_json::from_slice(&request.body).unwrap();
    // The pinned SDK reexports the validator used before hidden settings were supported.
    assert!(subc_client_rs::config::Schema::new(declaration.schema).is_err());
    let refusal = ErrorBody::new("schema_invalid", "unsupported schema annotation");
    daemon
        .send(FrameType::Error, request.header.corr, &refusal)
        .await;

    // A refresh runs only once the SDK has handled the declaration reply.
    daemon
        .send(FrameType::Push, 0, &ConfigChanged::new(1, vec![]))
        .await;
    daemon.config_request("config.get").await;
    daemon.expect_open().await;
    timeout(BUDGET, async {
        while health::report(&daemon.signals, now_ms()).status != HealthStatus::Ok {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected a healthy catalog: {:?}",
            health::report(&daemon.signals, now_ms()).detail
        )
    });
    daemon
        .send(
            FrameType::Request,
            100,
            &ModuleControlRequest::HealthCheck {},
        )
        .await;
    let reply = daemon.recv(FrameType::Response).await;
    assert_eq!(reply.header.corr, 100);
    let reply: ModuleControlResponse = serde_json::from_slice(&reply.body).unwrap();
    assert!(matches!(
        reply,
        ModuleControlResponse::HealthCheck {
            status: HealthStatus::Ok,
            ..
        }
    ));
    daemon.finish().await;
    catalog.abort();
    assert!(catalog.await.unwrap_err().is_cancelled());
}
