//! A daemon at the other end of a real connection, and a signed catalog store.

use super::{health, now_ms, serve, store_boot_tests::store_descriptor, Fusiform, Signals, Source};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::Signer as _;
use fusiform_module::{source::PinnedKey, store_poll::VaultRoute};
use fusiform_release::{sha256, sign_head, Head, HeadBody, SigningKey, Snapshot};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use subc_client_rs::SubcModuleError;
use subc_protocol::{
    session::{HealthStatus, ModuleControlRequest},
    BindIdentity, Flags, Frame, FrameType, ModuleHelloAckBody, Priority, RouteTarget,
    PROTOCOL_VERSION,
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
pub(super) const TEST_SOURCE: &str = "http://127.0.0.1:1/";
/// Signs every release in the fixture catalog.
pub(super) const KEY_ID: &str = "release-format-v1-test-key";

/// The production source, at an address where nothing answers.
pub(super) fn offline_source() -> Source {
    let mut source = Source::default();
    source.url = TEST_SOURCE.into();
    source
}

/// A vault that keeps the module's one record.
#[derive(Default)]
pub(super) struct Vault(Mutex<Option<(u64, Value)>>);

#[async_trait::async_trait]
impl VaultRoute for Vault {
    async fn call(&self, body: Vec<u8>) -> Result<Vec<u8>, String> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let mut stored = self.0.lock().unwrap();
        if request["method"] == "module_secret.put" {
            let version = stored.as_ref().map_or(1, |(version, _)| version + 1);
            *stored = Some((version, request["params"]["value"].clone()));
        }
        let result = match &*stored {
            Some((version, value)) => json!({"version": version, "value": value}),
            None => json!({"error": {"code": "not_found", "class": "permanent"}}),
        };
        Ok(json!({ "result": result }).to_string().into_bytes())
    }
}

pub(super) struct FakeDaemon {
    wire: TcpStream,
    pub(super) signals: Arc<Signals>,
    serve: JoinHandle<Result<(), SubcModuleError>>,
    pub(super) dir: PathBuf,
    _owned_dir: Option<tempfile::TempDir>,
    /// Holds the daemon connection file away from the module's data folder.
    _connection_dir: tempfile::TempDir,
}

impl Vault {
    /// Release of the catalog entry in the record stored in this vault, if any.
    /// The entry is the next one once written, else the applied one, matching
    /// what a start compares the stored rows against.
    pub(super) fn bound_release(&self) -> Option<u64> {
        let stored = self.0.lock().unwrap();
        let (_, encoded) = stored.as_ref()?;
        let bytes = STANDARD.decode(encoded.as_str()?).ok()?;
        let record: Value = serde_json::from_slice(&bytes).ok()?;
        let entry = if record["next"].is_null() {
            &record["applied"]
        } else {
            &record["next"]
        };
        entry["chain"]["last"]["envelope"]["release"].as_u64()
    }
}

impl FakeDaemon {
    /// Start the module as its binary does, and accept it.
    pub(super) async fn start(ops: &[&str], capabilities: &[&str], source: Source) -> Self {
        let owned = tempfile::tempdir().unwrap();
        let path = owned.path().to_path_buf();
        Self::start_on(
            &path,
            Some(owned),
            ops,
            capabilities,
            source,
            Arc::new(Vault::default()),
        )
        .await
    }

    /// Start the module on a data folder that may already hold files, sharing a
    /// vault that survives across starts. The folder stays when the module stops.
    pub(super) async fn start_in(
        dir: &Path,
        ops: &[&str],
        capabilities: &[&str],
        source: Source,
        vault: Arc<Vault>,
    ) -> Self {
        Self::start_on(dir, None, ops, capabilities, source, vault).await
    }

    async fn start_on(
        dir: &Path,
        owned_dir: Option<tempfile::TempDir>,
        ops: &[&str],
        capabilities: &[&str],
        source: Source,
        vault: Arc<Vault>,
    ) -> Self {
        let connection_dir = tempfile::tempdir().unwrap();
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
        let file = connection_dir.path().join("connection.json");
        write_atomic(&file, &info).unwrap();
        let mut module = Fusiform::new(source, Instant::now());
        module.vault = Some(vault);
        let signals = Arc::clone(&module.signals);
        let serve = tokio::spawn(async move { serve(module, Some(&file)).await });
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
            dir: dir.to_path_buf(),
            _owned_dir: owned_dir,
            _connection_dir: connection_dir,
        };
        let hello = daemon.recv(FrameType::Hello).await;
        let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        let ack = ModuleHelloAckBody {
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: owned(ops),
            subc_capabilities: owned(capabilities),
            storage: Some(json!(store_descriptor(&daemon.dir))),
            machine_id: None,
            resume_token: None,
        };
        daemon
            .send(FrameType::HelloAck, hello.header.corr, &ack)
            .await;
        daemon
    }

    pub(super) async fn send(&mut self, ty: FrameType, corr: u64, body: &impl Serialize) {
        let bytes = if matches!(ty, FrameType::Ping | FrameType::Goodbye) {
            vec![]
        } else {
            serde_json::to_vec(body).unwrap()
        };
        self.write(ty, (0, 0), corr, bytes).await;
    }

    async fn write(&mut self, ty: FrameType, route: (u16, u32), corr: u64, body: Vec<u8>) {
        let flags = Flags::new(false, Priority::Passive, false);
        let frame = Frame::build(ty, flags, route.0, route.1, corr, body).unwrap();
        write_frame(&mut self.wire, &frame).await.unwrap();
    }

    /// The module's next frame, which must have this type.
    pub(super) async fn recv(&mut self, ty: FrameType) -> Frame {
        let frame = timeout(BUDGET, read_frame(&mut self.wire))
            .await
            .expect("module sent a frame")
            .unwrap()
            .unwrap();
        assert_eq!(frame.header.ty, ty, "{frame:?}");
        frame
    }

    /// The module's next frame, which must be this request.
    pub(super) async fn request(&mut self, op: &str) -> Frame {
        let request = self.recv(FrameType::Request).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).unwrap()["op"],
            op
        );
        request
    }

    /// Everything the module sent before this has been received.
    pub(super) async fn expect_nothing_sent(&mut self) {
        self.send(FrameType::Ping, 100, &()).await;
        assert_eq!(self.recv(FrameType::Pong).await.header.corr, 100);
    }

    pub(super) async fn bind_tool_route(&mut self) {
        let bind = ModuleControlRequest::RouteBind {
            route_channel: 1,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: fusiform_module::MODULE_ID.into(),
            },
            identity: BindIdentity::new("test", "fusiform"),
            principal: None,
            consumer_capabilities: None,
            role_versions: None,
            admission_facts: None,
            scope: None,
            call_mode: None,
        };
        self.send(FrameType::Request, 200, &bind).await;
        assert_eq!(self.recv(FrameType::Response).await.header.corr, 200);
    }

    /// The module's reply on the bound tool route.
    pub(super) async fn call_tool(&mut self, body: &Value) -> Frame {
        let body = serde_json::to_vec(body).unwrap();
        self.write(FrameType::Request, (1, 1), 300, body).await;
        let reply = timeout(BUDGET, read_frame(&mut self.wire)).await;
        let reply = reply.expect("module replied").unwrap().unwrap();
        assert_eq!((reply.header.channel, reply.header.corr), (1, 300));
        reply
    }

    pub(super) async fn expect_open(&self) {
        timeout(BUDGET, async {
            while !self.signals.store_is_open() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the store opens");
    }

    pub(super) async fn expect_healthy(&self) {
        let report = || health::report(&self.signals, now_ms());
        timeout(4 * BUDGET, async {
            while report().status != HealthStatus::Ok {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected a healthy catalog: {:?}", report().detail));
    }

    pub(super) async fn finish(mut self) {
        self.send(FrameType::Goodbye, 0, &()).await;
        timeout(BUDGET, self.serve).await.unwrap().unwrap().unwrap();
    }
}

pub(super) fn fixture_key() -> SigningKey {
    SigningKey::from_bytes(&[42; 32])
}

pub(super) fn pinned_source(url: String) -> Source {
    let key = "GX9rI-FshTLGq8g4-s1ep4m-DHaykgM0A5v6iz02jWE";
    Source::new(url, vec![PinnedKey::new(KEY_ID.into(), key.into())])
}

fn root_key() -> SigningKey {
    SigningKey::from_bytes(&[25; 32])
}

pub(super) fn trust_root() -> cortexkit_trust::TrustRoot {
    cortexkit_trust::TrustRoot {
        key_id: "fixture-root".into(),
        public_key: root_key().verifying_key(),
    }
}

/// A list of model release keys and their states, signed by [`trust_root`].
/// [`KEY_ID`] is the key that signed the fixture catalog.
pub(super) fn sign_key_list(seq: u64, keys: &[(&str, &str)]) -> Vec<u8> {
    let keys: Vec<_> = keys
        .iter()
        .map(|(key_id, state)| {
            let key = if *key_id == KEY_ID {
                fixture_key()
            } else {
                SigningKey::from_bytes(&[43; 32])
            };
            json!({
                "purpose": "models-release",
                "key_id": key_id,
                "public_key": hex::encode(key.verifying_key().as_bytes()),
                "state": state,
            })
        })
        .collect();
    let document = json!({
        "format": "cortexkit-keys/v1", "seq": seq, "issued_at": "2026-12-01T00:00:00Z",
        "keys": keys,
    })
    .to_string();
    let signature = root_key().sign(&cortexkit_trust::issuer::signing_input(document.as_bytes()));
    serde_json::to_vec(&json!({
        "document": document,
        "key_id": trust_root().key_id,
        "signature": hex::encode(signature.to_bytes()),
    }))
    .unwrap()
}

/// A model store with the fixture catalog and, if given, a signing key list.
pub(super) async fn serve_catalog(key_list: Option<Vec<u8>>) -> (String, JoinHandle<()>) {
    const SNAPSHOT: &[u8] =
        include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/snapshot.json");
    let snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let head = HeadBody {
        release: snapshot.envelope.release.try_into().unwrap(),
        latest_snapshot: snapshot.envelope.release,
        state_hash: snapshot.envelope.state_hash,
        published_at_ms: snapshot.envelope.published_at_ms,
    };
    let signatures = sign_head(&head, KEY_ID, &fixture_key()).unwrap();
    let head = serde_json::to_vec(&Head { head, signatures }).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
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
                "/.well-known/cortexkit-keys.json" => {
                    key_list.as_deref().expect("a pinned source reads no list")
                }
                path => panic!("unexpected catalog request: {path}"),
            };
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"{}\"\r\nConnection: close\r\n\r\n",
                body.len(),
                sha256(body)
            );
            wire.write_all(headers.as_bytes()).await.unwrap();
            wire.write_all(body).await.unwrap();
        }
    });
    (url, task)
}

/// From here on nothing answers at the store's address.
pub(super) async fn stop(catalog: JoinHandle<()>) {
    catalog.abort();
    assert!(catalog.await.unwrap_err().is_cancelled());
}
