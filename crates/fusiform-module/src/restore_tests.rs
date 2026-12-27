//! Putting a backup of the store back and starting the module again, end to end.
//!
//! Each module run happens on its own Tokio runtime inside one `phase` call.
//! Dropping that runtime at the end of the phase cancels the detached poller,
//! trust recheck and publisher tasks the module spawns, just as stopping the
//! service's process does, so no open handle or writer lease survives into the
//! next start.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Once,
    },
    thread,
    time::Duration,
};

use fusiform_module::{enrollment::CATALOG_BYTES, health, source::Source};
use fusiform_protocol::{read_catalog_trust, CatalogTrustState};
use fusiform_release::{sha256, sign_head, Head, HeadBody, Snapshot};
use fusiform_store::{CatalogStore, ImportedTables, QualityGrade, ReleaseArrival, StoreRelease};
use serde_json::{json, Value};
use subc_protocol::{session::HealthStatus, FrameType};
use tokio::time::{sleep, timeout};
use tracing_subscriber::layer::SubscriberExt;

use super::{
    fake_daemon::{self, FakeDaemon},
    now_ms,
};

const BASE: &[u8] =
    include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/base.json");
const SNAPSHOT: &[u8] =
    include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/snapshot.json");
const RELEASE_1: &[u8] =
    include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/release-1.json");
const DAY: &[u8] =
    include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/days/2026-11-19.json");

const GRADE_REASON: &str = "own-grade-marker";
const MARK_REASON: &str = "own-mark-marker";
const ARTIFACT_REASON: &str = "own-artifact-marker";
const CORRECTION_REASON: &str = "own-correction-marker";
const LATER_WRITE_REASON: &str = "post-restore-write-marker";

/// Names and ids that belong to the computer a backup came from or to the
/// restore run. None may end up stored, served, or published in log fields.
const OLD_COMPUTER_NAME: &str = "Old-Study-Computer-Name-4411";
const OLD_MACHINE_ID: &str = "old-machine-id-9f8e7d6c5522";
const RESTORE_RUN: &str = "restore-run-id-secret-7733";
const BACKUP_RUN: &str = "0123456789abcdef0123456789abcdef";

/// Longer than two polls, so that one missed answer doesn't fail a test.
const PATIENCE: Duration = Duration::from_secs(150);

/// Serializes these whole-start tests because restore log lines are collected
/// in one process-global sink without a path field. Poison-tolerant so one
/// failing test does not turn the others into lock-poison errors.
fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|error| error.into_inner())
}

fn logs_lock() -> std::sync::MutexGuard<'static, Vec<RestoreLogEntry>> {
    RESTORE_LOGS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

type RestoreLogEntry = (tracing::Level, String, BTreeMap<String, String>);

/// Collects restore log events from every thread and task, which a thread-local
/// subscriber cannot see for startup work that runs on blocking threads.
static RESTORE_LOGS: Mutex<Vec<RestoreLogEntry>> = Mutex::new(Vec::new());
static INSTALL_COLLECTOR: Once = Once::new();

struct RestoreLogLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RestoreLogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != "fusiform_module::restore" {
            return;
        }
        struct Visitor {
            message: String,
            fields: BTreeMap<String, String>,
        }
        impl tracing::field::Visit for Visitor {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.message.push_str(value);
                } else {
                    self.fields
                        .insert(field.name().to_owned(), value.to_owned());
                }
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                self.fields
                    .insert(field.name().to_owned(), value.to_string());
            }
            fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
                self.fields
                    .insert(field.name().to_owned(), value.to_string());
            }
            fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
                self.fields
                    .insert(field.name().to_owned(), value.to_string());
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let text = format!("{value:?}");
                if field.name() == "message" {
                    self.message.push_str(&text);
                } else {
                    self.fields.insert(field.name().to_owned(), text);
                }
            }
        }
        let mut visitor = Visitor {
            message: String::new(),
            fields: BTreeMap::new(),
        };
        event.record(&mut visitor);
        logs_lock().push((*event.metadata().level(), visitor.message, visitor.fields));
    }
}

fn install_log_collector() {
    INSTALL_COLLECTOR.call_once(|| {
        let subscriber = tracing_subscriber::Registry::default().with(RestoreLogLayer);
        tracing::subscriber::set_global_default(subscriber).expect("install test log collector");
    });
}

fn restore_log_count() -> usize {
    logs_lock().len()
}

fn assert_restore_log(before: usize, this_computer: bool, made_at_ms: u64) {
    let logs = logs_lock();
    let new_logs = &logs[before.min(logs.len())..];
    assert_eq!(
        new_logs.len(),
        1,
        "one restore line per restore: {new_logs:?}"
    );
    let (level, message, fields) = &new_logs[0];
    assert_eq!(*level, tracing::Level::INFO);
    assert_eq!(message, "the store database was put back from a backup");
    assert_eq!(fields.len(), 2, "only time and boolean fields: {fields:?}");
    assert_eq!(
        fields.get("is_this_computer").map(String::as_str),
        Some(if this_computer { "true" } else { "false" }),
        "{fields:?}"
    );
    assert_eq!(
        fields.get("made_at_ms").map(String::as_str),
        Some(made_at_ms.to_string().as_str()),
        "{fields:?}"
    );
    for value in fields.values() {
        for private in [OLD_COMPUTER_NAME, OLD_MACHINE_ID, RESTORE_RUN] {
            assert!(!value.contains(private), "{private} in log fields");
        }
    }
}

/// Runs one module lifetime and stops every task and handle it spawned.
fn phase<F, Fut>(folder: &Path, body: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    fusiform_store::test_support::skip_fsync_in(folder);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let out = runtime.block_on(body());
    runtime.shutdown_timeout(Duration::from_secs(20));
    out
}

fn descriptor(dir: &Path) -> cortexkit_store_types::StorageDescriptor {
    cortexkit_store_types::StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: cortexkit_store_types::Isolation::Module,
        backend: cortexkit_store_types::StorageBackend::Sqlite {
            path: dir.join("store.db").to_string_lossy().into_owned(),
        },
    }
}

fn pinned_source(url: &str) -> Source {
    fake_daemon::pinned_source(url.to_owned())
}

fn key_list_source(url: &str) -> Source {
    Source::with_trust_root(url.to_owned(), fake_daemon::trust_root(), None)
}

fn marker_json(this_computer: bool, made_at_ms: u64) -> Vec<u8> {
    marker_with_undo(this_computer, made_at_ms, None)
}

fn marker_with_undo(this_computer: bool, made_at_ms: u64, undo: Option<&Path>) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "format": "engram-restore/v1",
        "module": "fusiform",
        "run": BACKUP_RUN,
        "restore_run": RESTORE_RUN,
        "undo": undo,
        "computer": {"name": OLD_COMPUTER_NAME, "machine_id": OLD_MACHINE_ID},
        "made_at_ms": made_at_ms,
        "this_computer": this_computer,
        "restored_at_ms": now_ms() as u64,
        "entries": [{
            "id": "fusiform/store",
            "path": "fusiform_store",
            "to": "store.db",
            "format": "whole-db",
            "read_at_ms": made_at_ms - 1000,
        }],
        "extra_future_member": {"list": [1, "two", null]},
    }))
    .unwrap()
}

/// Tiny signed model store on a plain OS thread so it serves every runtime
/// phase independently of any module runtime's lifetime.
struct CatalogServer {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CatalogServer {
    fn start() -> Self {
        let routes: HashMap<String, Vec<u8>> = {
            let mut routes = HashMap::new();
            let snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
            let head = HeadBody {
                release: snapshot.envelope.release.try_into().unwrap(),
                latest_snapshot: snapshot.envelope.release,
                state_hash: snapshot.envelope.state_hash,
                published_at_ms: snapshot.envelope.published_at_ms,
            };
            let signatures =
                sign_head(&head, fake_daemon::KEY_ID, &fake_daemon::fixture_key()).unwrap();
            routes.insert(
                "/v1/head".into(),
                serde_json::to_vec(&Head { head, signatures }).unwrap(),
            );
            routes.insert("/v1/snapshots/2".into(), SNAPSHOT.to_vec());
            routes.insert("/v1/releases/1".into(), RELEASE_1.to_vec());
            let day: Value = serde_json::from_slice(DAY).unwrap();
            routes.insert(
                "/v1/releases/2".into(),
                serde_json::to_vec(&day["releases"][0]).unwrap(),
            );
            routes.insert("/v1/history/base.json".into(), BASE.to_vec());
            routes.insert("/v1/history/days/2026-11-19.json".into(), DAY.to_vec());
            routes.insert(
                "/.well-known/cortexkit-keys.json".into(),
                fake_daemon::sign_key_list(1, &[(fake_daemon::KEY_ID, "active")]),
            );
            routes
        };
        let routes = Arc::new(routes);
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (server_stop, server_routes, server_requests) = (
            Arc::clone(&stop),
            Arc::clone(&routes),
            Arc::clone(&requests),
        );
        let handle = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let routes = Arc::clone(&server_routes);
                        let requests = Arc::clone(&server_requests);
                        thread::spawn(move || serve_one(stream, &routes, &requests));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://{address}/"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn requested(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for CatalogServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_one(
    mut stream: TcpStream,
    routes: &HashMap<String, Vec<u8>>,
    requests: &Mutex<Vec<String>>,
) {
    // On macOS and Windows a connection inherits this from its listener.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let path = first
        .split_ascii_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_owned();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {}
            Err(_) => return,
        }
    }
    let label = if routes.contains_key(&path) {
        path.clone()
    } else {
        format!("{path} (404)")
    };
    requests.lock().unwrap().push(label);
    let response = match routes.get(&path) {
        Some(body) => {
            let mut bytes = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nETag: \"{}\"\r\nConnection: close\r\n\r\n",
                body.len(),
                sha256(body)
            )
            .into_bytes();
            bytes.extend_from_slice(body);
            bytes
        }
        None => {
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        }
    };
    let _ = stream.write_all(&response);
    let _ = stream.flush();
}

struct Backup {
    store_bytes: Vec<u8>,
    version: i64,
    fence_epoch: i64,
    made_at_ms: u64,
    /// Folder path of the computer that made the backup.
    old_dir: PathBuf,
    /// Keeps the old folder on disk for the duration of the test.
    _source_parent: tempfile::TempDir,
}

fn sql_i64(db: &Path, sql: &str) -> i64 {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap_or_else(|error| panic!("open {} read-only: {error}", db.display()));
    conn.query_row(sql, [], |row| row.get(0))
        .unwrap_or_else(|error| panic!("query {sql}: {error}"))
}

/// Open the store of a module that has just stopped. Its release worker is a
/// thread of its own, so it can hold the store a moment longer than the runtime.
fn open_released(dir: &Path) -> CatalogStore {
    let give_up = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match CatalogStore::open_for_store(&descriptor(dir)) {
            Ok(store) => return store,
            Err(error) => assert!(std::time::Instant::now() < give_up, "{error}"),
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn checkpoint(db: &Path) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.busy_timeout(Duration::from_secs(10)).unwrap();
    let check: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
}

/// Build a store at signed release 1 in its own folder and give it one of each
/// local row kind: an operator grade, a decommission mark, an artifact mark and
/// a correction that repeats the value in force.
fn make_backup() -> Backup {
    install_log_collector();
    let source_parent = tempfile::tempdir().unwrap();
    let old_dir = source_parent
        .path()
        .join("old-computer-home-8821")
        .join("cortexkit")
        .join("fusiform");
    fs::create_dir_all(&old_dir).unwrap();

    let (version, fence_epoch) = phase(&old_dir, || {
        let dir = old_dir.clone();
        async move {
            let store = open_released(&dir);
            let base: Value = serde_json::from_slice(BASE).unwrap();
            let tables: ImportedTables = serde_json::from_value(base["tables"].clone()).unwrap();
            let r1: Value = serde_json::from_slice(RELEASE_1).unwrap();
            let env = &r1["envelope"];
            let published = env["published_at_ms"].as_i64().unwrap();
            store
                .apply_store_releases(
                    Some(&tables),
                    &[ReleaseArrival {
                        published_at_ms: published,
                        release: StoreRelease {
                            release: 1,
                            state_hash: env["state_hash"].as_str().unwrap().to_owned(),
                            curation_hash: env["curation_hash"].as_str().unwrap().to_owned(),
                            applied_at_ms: published,
                        },
                        rows: ImportedTables::new(),
                        upstream: None,
                    }],
                )
                .unwrap();
            assert_eq!(
                store.latest_store_release().unwrap().unwrap().release,
                1,
                "the backup starts at release 1"
            );

            let at = now_ms();
            let grade = QualityGrade::Chat {
                elo: serde_json::Number::from(1523),
                eq: serde_json::Number::from(1488),
            };
            store
                .append_override_grade("zeta/mini", None, Some(&grade), GRADE_REASON, at, None)
                .unwrap();
            store
                .append_override_mark("zeta/mini", Some(true), MARK_REASON, at + 1)
                .unwrap();
            let observation_id = store.latest_observation_id().unwrap();
            store
                .mark_observation_artifact(
                    observation_id,
                    ARTIFACT_REASON,
                    fusiform_core::Timestamp(at + 2),
                )
                .unwrap();

            // A local correction row repeats the signed value in force, so both a
            // plain catch-up and a rebuild carry it as an honest local row.
            let conn = rusqlite::Connection::open(store.path()).unwrap();
            conn.busy_timeout(Duration::from_secs(10)).unwrap();
            let max_boundary: Option<i64> = conn
                .query_row(
                    "SELECT MAX(boundary_at_ms) FROM era \
                     WHERE source = 'models.dev' AND provider_id = 'zeta' \
                       AND model_id = 'mini' AND fact_key = 'limit.context'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let c_at = max_boundary.unwrap_or(0).max(at + 50) + 37;
            let value: String = conn
                .query_row(
                    "SELECT value_json FROM era \
                     WHERE source = 'models.dev' AND provider_id = 'zeta' \
                       AND model_id = 'mini' AND fact_key = 'limit.context' \
                       AND boundary_kind <> 'corrected' AND boundary_at_ms < ?1 \
                     ORDER BY boundary_at_ms DESC LIMIT 1",
                    [c_at],
                    |row| row.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, \
                    boundary_at_ms, boundary_kind, corrected_fields_json, affected_from_ms, \
                    affected_until_ms, correction_reason) \
                 VALUES ('models.dev', 'zeta', 'mini', 'limit.context', ?1, ?2, 'corrected', \
                    '[{\"field\":\"limit\",\"limit\":\"context\"}]', ?3, ?4, ?5)",
                rusqlite::params![value, c_at, c_at - 100, c_at - 1, CORRECTION_REASON],
            )
            .unwrap();
            drop(conn);

            assert_local_rows(&dir, 0);
            (
                store.catalog_version().unwrap(),
                sql_i64(
                    store.path(),
                    "SELECT epoch FROM cortexkit_fence WHERE id = 0",
                ),
            )
        }
    });
    checkpoint(&old_dir.join("store.db"));
    assert_local_rows(&old_dir, 0);
    assert!(
        !old_dir.join("store.db-wal").exists()
            || fs::metadata(old_dir.join("store.db-wal")).unwrap().len() == 0
    );
    // Prove the single copied file opens by itself in another folder.
    let alone = tempfile::tempdir().unwrap();
    fs::write(
        alone.path().join("store.db"),
        fs::read(old_dir.join("store.db")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        sql_i64(
            &alone.path().join("store.db"),
            "SELECT count(*) FROM era WHERE boundary_kind = 'corrected'"
        ),
        1
    );

    let store_bytes = fs::read(old_dir.join("store.db")).unwrap();
    Backup {
        store_bytes,
        version,
        fence_epoch,
        made_at_ms: now_ms() as u64 - 60_000,
        old_dir,
        _source_parent: source_parent,
    }
}

fn assert_local_rows(dir: &Path, extra_write: i64) {
    let db = dir.join("store.db");
    for (sql, expected) in [
        (
            format!("SELECT count(*) FROM override_grade_era WHERE reason = '{GRADE_REASON}'"),
            1,
        ),
        (
            format!("SELECT count(*) FROM override_mark_era WHERE reason = '{MARK_REASON}'"),
            1,
        ),
        (
            format!(
                "SELECT count(*) FROM observation_artifact_event WHERE reason = '{ARTIFACT_REASON}'"
            ),
            1,
        ),
        (
            format!(
                "SELECT count(*) FROM era WHERE boundary_kind = 'corrected' AND correction_reason = '{CORRECTION_REASON}'"
            ),
            1,
        ),
        (
            format!("SELECT count(*) FROM override_grade_era WHERE reason = '{LATER_WRITE_REASON}'"),
            extra_write,
        ),
    ] {
        assert_eq!(sql_i64(&db, &sql), expected, "{sql}");
    }
}

/// Put only `store.db` from the backup and `restored.json` into `dir`, removing
/// everything else in `dir`: the whole data folder is exchanged.
fn exchange_whole_folder(dir: &Path, backup: &Backup, this_computer: bool) -> PathBuf {
    let undo = tempfile::Builder::new()
        .prefix("undo-secret-5520-")
        .tempdir_in(dir.parent().unwrap())
        .unwrap()
        .keep();
    if dir.exists() {
        fs::remove_dir(&undo).unwrap();
        fs::rename(dir, &undo).unwrap();
    }
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("store.db"), &backup.store_bytes).unwrap();
    fs::write(
        dir.join("restored.json"),
        marker_with_undo(
            this_computer,
            backup.made_at_ms,
            Some(undo.as_path()).filter(|path| path.join("store.db").is_file()),
        ),
    )
    .unwrap();
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["restored.json".to_owned(), "store.db".to_owned()]
    );
    undo
}

fn assert_no_private_names(text: &str, old_dir: &Path, context: &str) {
    let old_path = old_dir.to_string_lossy();
    for needle in [
        old_path.as_ref(),
        "old-computer-home-8821",
        OLD_COMPUTER_NAME,
        OLD_MACHINE_ID,
        RESTORE_RUN,
        BACKUP_RUN,
        "undo-secret-5520",
    ] {
        assert!(
            !text.contains(needle),
            "{context} contains {needle}: {text}"
        );
    }
}

fn assert_descriptor_and_enrollment(dir: &Path) {
    assert!(
        !dir.join("restored.json").exists(),
        "restored.json must be deleted"
    );
    assert_eq!(
        fs::read(dir.join("engram-catalog.json"))
            .unwrap()
            .as_slice(),
        CATALOG_BYTES,
        "backup description file is written from this build's bytes"
    );
}

async fn wait_status(
    daemon: &mut FakeDaemon,
    server: &CatalogServer,
    what: &str,
    mut done: impl FnMut(&Value) -> bool,
) -> Value {
    let last_seen = Arc::new(Mutex::new(String::from("none")));
    let outcome = timeout(PATIENCE, async {
        loop {
            let frame = daemon
                .call_tool(&json!({"name": "catalog.status", "arguments": {"polls": 5}}))
                .await;
            let value = serde_json::from_slice(&frame.body).unwrap_or(Value::Null);
            *last_seen.lock().unwrap_or_else(|e| e.into_inner()) = value.to_string();
            if frame.header.ty == FrameType::Response && done(&value) {
                break value;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    match outcome {
        Ok(value) => value,
        Err(_) => {
            let health_report = health::report(&daemon.signals, now_ms());
            panic!(
                "timed out waiting for {what}\nlast status: {}\nhealth: {health_report:?}\nHTTP paths: {:?}",
                last_seen.lock().unwrap_or_else(|e| e.into_inner()),
                server.requested(),
            )
        }
    }
}

async fn try_tool(daemon: &mut FakeDaemon, call: Value) -> Option<Value> {
    let frame = daemon.call_tool(&call).await;
    if frame.header.ty == FrameType::Response {
        serde_json::from_slice(&frame.body).ok()
    } else {
        None
    }
}

async fn read_all_replies(daemon: &mut FakeDaemon) -> Vec<Value> {
    let calls = [
        json!({"name": "catalog.get", "arguments": {"provider_id": "zeta", "model_id": "mini"}}),
        json!({"name": "quality.grades", "arguments": {}}),
        json!({"name": "quality.marks", "arguments": {}}),
    ];
    let mut values = Vec::new();
    for call in calls {
        values.push(
            try_tool(daemon, call.clone())
                .await
                .unwrap_or_else(|| panic!("tool {call} must answer")),
        );
    }
    values
}

fn assert_served_after_catch_up(dir: &Path, backup: &Backup, status: &Value, replies: &[Value]) {
    assert_eq!(status["store"]["release"].as_u64(), Some(2), "{status}");
    assert_eq!(
        status["trust"]["state"].as_str(),
        Some("verified"),
        "{status}"
    );
    assert!(
        status["catalog_version"].as_i64().unwrap() > backup.version,
        "catalog version must not fall below the backup's"
    );
    assert!(status["legacy_store_moved_to"].is_null(), "{status}");

    assert!(
        replies[0]
            .get("models")
            .and_then(Value::as_object)
            .is_some_and(|models| !models.is_empty()),
        "catalog.get answers: {replies:?}"
    );
    assert_eq!(
        replies[1]["grades"]
            .as_array()
            .map(|rows| rows.iter().any(|row| row["reason"] == GRADE_REASON)),
        Some(true),
        "own grade served: {}",
        replies[1]
    );
    assert_eq!(
        replies[2]["marks"]
            .as_array()
            .map(|rows| rows.iter().any(|row| row["reason"] == MARK_REASON)),
        Some(true),
        "own mark served: {}",
        replies[2]
    );

    let public = read_catalog_trust(&dir.join("catalog-trust.json")).unwrap();
    assert_eq!(public.state, CatalogTrustState::Verified);
}

fn assert_no_old_identity(backup: &Backup, extra_texts: &[String]) {
    for text in extra_texts {
        assert_no_private_names(text, &backup.old_dir, "module reply or health");
    }
}

fn assert_store_file_clean(dir: &Path, backup: &Backup) {
    checkpoint(&dir.join("store.db"));
    for name in ["store.db", "store.before-rebuild.db"] {
        let path = dir.join(name);
        if path.exists() {
            let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
            assert_no_private_names(&text, &backup.old_dir, name);
        }
    }
}

/// On Windows a virus scanner can still read a file that the module has closed.
fn remove_released(path: &Path) {
    let give_up = std::time::Instant::now() + Duration::from_secs(20);
    while let Err(error) = fs::remove_file(path) {
        let waits = cfg!(windows) && std::time::Instant::now() < give_up;
        assert!(waits, "{}: {error}", path.display());
        thread::sleep(Duration::from_millis(50));
    }
}

fn replace_store_files_only(dir: &Path, backup: &Backup) -> Vec<&'static str> {
    let mut present = Vec::new();
    for name in [
        "store.db",
        "store.db-wal",
        "store.db-shm",
        "store.db-journal",
    ] {
        let path = dir.join(name);
        if path.exists() {
            present.push(name);
            remove_released(&path);
        }
    }
    fs::write(dir.join("store.db"), &backup.store_bytes).unwrap();
    for name in ["store.db-wal", "store.db-shm", "store.db-journal"] {
        assert!(!dir.join(name).exists());
    }
    present
}

fn leave_all_three_sidecars(dir: &Path) {
    let db = dir.join("store.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TABLE leftover_sidecar_probe (id INTEGER); INSERT INTO leftover_sidecar_probe VALUES (1);",
        )
        .unwrap();
        drop(conn);
    }
    assert!(fs::metadata(dir.join("store.db-wal")).unwrap().len() > 32);
    assert!(dir.join("store.db-shm").is_file());
    fs::write(dir.join("store.db-journal"), b"stale rollback journal").unwrap();
    for name in ["store.db-wal", "store.db-shm", "store.db-journal"] {
        assert!(dir.join(name).is_file(), "{name} must be left behind");
    }
}

fn has_lease_file(dir: &Path) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|extension| extension == "lease")
    })
}

async fn assert_fenced_writes_work(daemon: &mut FakeDaemon, dir: &Path, backup: &Backup) {
    let write = try_tool(
        daemon,
        json!({
            "name": "quality.grade",
            "arguments": {
                "model": "local:engine/post-restore",
                "kind": "search",
                "grade": 4.5,
                "reason": LATER_WRITE_REASON,
                "dry_run": false
            }
        }),
    )
    .await;
    assert!(write.is_some(), "a write after restore is accepted");
    assert_local_rows(dir, 1);
    let fence_epoch = sql_i64(
        &dir.join("store.db"),
        "SELECT epoch FROM cortexkit_fence WHERE id = 0",
    );
    assert!(
        fence_epoch > backup.fence_epoch,
        "fence epoch {fence_epoch} must exceed the backup's {}",
        backup.fence_epoch
    );
}

fn add_own_rows_here(dir: &Path) {
    let store = open_released(dir);
    let grade = QualityGrade::NonChat { grade: 4.into() };
    store
        .append_quality_grade(
            "local:engine/only-here",
            Some("search"),
            Some(&grade),
            "only here",
            now_ms(),
        )
        .unwrap();
    store
        .append_override_mark(
            "local:engine/only-here",
            Some(true),
            "marked only here",
            now_ms(),
        )
        .unwrap();
    let conn = rusqlite::Connection::open(store.path()).unwrap();
    conn.execute(
        "UPDATE era SET correction_reason = 'correction here' WHERE correction_reason = ?1",
        [CORRECTION_REASON],
    )
    .unwrap();
}

fn assert_own_rows_here(dir: &Path) {
    let db = dir.join("store.db");
    for sql in [
        "SELECT count(*) FROM override_grade_era WHERE reason = 'only here'",
        "SELECT count(*) FROM override_mark_era WHERE reason = 'marked only here'",
        "SELECT count(*) FROM era WHERE correction_reason = 'correction here'",
    ] {
        assert_eq!(sql_i64(&db, sql), 1, "{sql}");
    }
}

async fn run_module_until(
    dir: &Path,
    source: Source,
    vault: Arc<fake_daemon::Vault>,
    server: &CatalogServer,
    what: &str,
    mut done: impl FnMut(&Value) -> bool,
) -> (FakeDaemon, Value) {
    let mut daemon = FakeDaemon::start_in(dir, &["catalog.update"], &[], source, vault).await;
    daemon.bind_tool_route().await;
    let status = wait_status(&mut daemon, server, what, &mut done).await;
    (daemon, status)
}

#[test]
fn restore_installs_the_first_release_around_personal_rows() {
    let _serial = serial_guard();
    let server = CatalogServer::start();
    let target = tempfile::tempdir().unwrap();
    let undo = tempfile::tempdir().unwrap();
    let target_descriptor = descriptor(target.path());
    drop(CatalogStore::open_for_store(&target_descriptor).unwrap());
    let old = CatalogStore::open_for_store(&descriptor(undo.path())).unwrap();
    old.append_quality_grade(
        "local:engine/only-here",
        Some("search"),
        Some(&QualityGrade::NonChat { grade: 4.into() }),
        "first release keeps this",
        now_ms(),
    )
    .unwrap();
    drop(old);
    let dir = target.path();
    let mut startup_notice = marker_with_undo(true, now_ms() as u64, Some(undo.path()));
    startup_notice.push(b'\n');
    fs::write(dir.join("restored.json"), startup_notice).unwrap();
    phase(dir, || async {
        let (mut daemon, _) = run_module_until(
            dir,
            pinned_source(&server.url),
            Arc::default(),
            &server,
            "first release after restore",
            |status| status["store"]["release"] == 2,
        )
        .await;
        // The release appears in status before the poller admits data reads.
        let grades = timeout(PATIENCE, async {
            loop {
                if let Some(reply) = try_tool(
                    &mut daemon,
                    json!({"name": "quality.grades", "arguments": {}}),
                )
                .await
                {
                    break reply;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("grades answer after the first release");
        assert!(grades["grades"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["reason"] == "first release keeps this"));
        assert_descriptor_and_enrollment(dir);
        daemon.finish().await;
    });
}

#[test]
fn restore_refusal_leaves_the_marker_and_does_not_open_reads_or_create_a_store() {
    use cortexkit_causes::Causes;
    // Its warnings would count as another test's log lines.
    let _serial = serial_guard();
    for (field, value, code, cause, sentence) in [
        (
            "module",
            "fusiform",
            "folder_unreadable",
            "restore_unreadable",
            "Model Catalog can't read the data from the backup. CortexKit puts your previous data back.",
        ),
        (
            "format",
            "engram-restore/v2",
            "update_required",
            "restore_needs_update",
            "The data from the backup comes from a newer Model Catalog, so this one can't use it. CortexKit puts your previous data back. To install the newest version, run `ck upgrade`",
        ),
        (
            "module",
            "other",
            "other_module",
            "restore_unreadable",
            "The data from the backup doesn't belong to Model Catalog. CortexKit puts your previous data back.",
        ),
    ] {
        let target = tempfile::tempdir().unwrap();
        let dir = target.path();
        let mut notice: Value =
            serde_json::from_slice(&marker_json(false, now_ms() as u64)).unwrap();
        notice[field] = json!(value);
        fs::write(dir.join("restored.json"), notice.to_string()).unwrap();
        phase(dir, || async {
            let mut daemon =
                FakeDaemon::start_in(dir, &[], &[], fake_daemon::offline_source(), Arc::default())
                    .await;
            daemon.bind_tool_route().await;
            timeout(PATIENCE, async {
                loop {
                    let report = health::report(&daemon.signals, now_ms());
                    if report.summary.as_deref() == Some(sentence) {
                        assert_eq!(report.status, HealthStatus::Failing);
                        break;
                    }
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();
            let reply = daemon
                .call_tool(&json!({"name": "quality.grades", "arguments": {}}))
                .await;
            assert_eq!(reply.header.ty, FrameType::Error);
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(body["code"], "unavailable");
            assert_eq!(
                Causes::from_detail(&body["detail"]).unwrap().first().code,
                cause
            );
            assert!(dir.join("restored.json").exists());
            let refused: Value =
                serde_json::from_slice(&fs::read(dir.join("restored-refused.json")).unwrap())
                    .unwrap();
            assert_eq!(refused, json!({"code": code}));
            assert!(!dir.join("store.db").exists());
            daemon.finish().await;
        });
    }
}

#[test]
fn service_exchange_restore_works_twice_with_the_same_backup() {
    let _serial = serial_guard();
    install_log_collector();
    let server = CatalogServer::start();
    let backup = make_backup();
    let server_ref = &server;
    let backup_ref = &backup;
    let target_parent = tempfile::tempdir().unwrap();
    let target_dir = target_parent
        .path()
        .join("new-computer-home-3301")
        .join("cortexkit")
        .join("fusiform");
    fs::create_dir_all(&target_dir).unwrap();
    let vault = Arc::new(fake_daemon::Vault::default());
    let source = pinned_source(&server.url);

    fs::write(target_dir.join("store.db"), &backup_ref.store_bytes).unwrap();
    let stale = target_dir.join(".restore-undo-interrupted");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join("store.db"), &backup_ref.store_bytes).unwrap();
    phase(&target_dir, || async {
        let (daemon, _) = run_module_until(
            &target_dir,
            source.clone(),
            Arc::clone(&vault),
            server_ref,
            "start the store that will be put aside",
            |status| status["store"]["release"] == 2,
        )
        .await;
        assert!(
            !stale.exists(),
            "even an ordinary start removes an interrupted restore copy"
        );
        daemon.expect_healthy().await;
        daemon.finish().await;
    });
    add_own_rows_here(&target_dir);

    for (round, this_computer) in [(1, false), (2, true)] {
        let undo = exchange_whole_folder(&target_dir, backup_ref, this_computer);
        let before_undo = fs::read(undo.join("store.db")).unwrap();
        assert!(!has_lease_file(&target_dir));
        let before_logs = restore_log_count();

        phase(&target_dir, || {
            let dir = target_dir.clone();
            let source = source.clone();
            let vault = Arc::clone(&vault);
            async move {
                let (mut daemon, first_status) = run_module_until(
                    &dir,
                    source,
                    vault,
                    server_ref,
                    "catch up to release 2 with verified trust",
                    |status| {
                        status["store"]["release"].as_u64() == Some(2)
                            && status["trust"]["state"].as_str() == Some("verified")
                    },
                )
                .await;
                daemon.expect_healthy().await;
                assert_descriptor_and_enrollment(&dir);
                assert_restore_log(before_logs, this_computer, backup_ref.made_at_ms);

                let final_status = try_tool(
                    &mut daemon,
                    json!({"name": "catalog.status", "arguments": {"polls": 5}}),
                )
                .await
                .expect("status answers");
                assert!(
                    final_status["catalog_version"].as_i64().unwrap()
                        >= first_status["catalog_version"].as_i64().unwrap()
                );
                let replies = read_all_replies(&mut daemon).await;
                assert_served_after_catch_up(&dir, backup_ref, &final_status, &replies);
                assert_own_rows_here(&dir);
                assert!(replies[1]["grades"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["reason"] == "only here"));
                if round == 1 {
                    assert_fenced_writes_work(&mut daemon, &dir, backup_ref).await;
                }

                let health_report = health::report(&daemon.signals, now_ms());
                assert_eq!(health_report.status, HealthStatus::Ok, "{health_report:?}");
                let mut texts: Vec<String> = replies.iter().map(Value::to_string).collect();
                texts.push(final_status.to_string());
                texts.push(format!("{health_report:?}"));
                assert_no_old_identity(backup_ref, &texts);
                daemon.finish().await;
            }
        });

        // The same backup does not undo the judgment added on the first run.
        assert_local_rows(&target_dir, 1);
        assert_eq!(fs::read(undo.join("store.db")).unwrap(), before_undo);
        assert_store_file_clean(&target_dir, backup_ref);
        if round == 1 {
            assert!(has_lease_file(&target_dir));
        }
    }
    assert_eq!(
        sql_i64(
            &backup_ref.old_dir.join("store.db"),
            "SELECT MAX(release) FROM store_release"
        ),
        1
    );
    assert_local_rows(&backup_ref.old_dir, 0);
}

#[test]
fn by_hand_restore_with_files_left_behind_and_stale_intents() {
    let _serial = serial_guard();
    install_log_collector();
    let server = CatalogServer::start();
    let backup = make_backup();
    let server_ref = &server;
    let backup_ref = &backup;
    let source = pinned_source(&server.url);
    let vault = Arc::new(fake_daemon::Vault::default());

    // A first start of the target computer's own new store in a different path.
    let first_parent = tempfile::tempdir().unwrap();
    let target_dir = first_parent
        .path()
        .join("by-hand-home-6610")
        .join("cortexkit")
        .join("fusiform");
    fs::create_dir_all(&target_dir).unwrap();

    let prior_version = phase(&target_dir, || {
        let dir = target_dir.clone();
        let source = source.clone();
        let vault = Arc::clone(&vault);
        async move {
            let (daemon, status) = run_module_until(
                &dir,
                source,
                vault,
                server_ref,
                "target first start at release 2",
                |status| {
                    status["store"]["release"].as_u64() == Some(2)
                        && status["trust"]["state"].as_str() == Some("verified")
                },
            )
            .await;
            daemon.expect_healthy().await;
            daemon.finish().await;
            status["catalog_version"].as_i64().unwrap()
        }
    });

    for name in [
        "engram-catalog.json",
        "catalog-trust.json",
        "catalog-trust-record.json",
    ] {
        assert!(target_dir.join(name).is_file(), "{name} from first start");
    }
    assert!(has_lease_file(&target_dir));
    // The last connection to close takes the side files with it, so the stopped
    // module's own has to be closed before they are made.
    drop(open_released(&target_dir));
    checkpoint(&target_dir.join("store.db"));
    leave_all_three_sidecars(&target_dir);

    // By-hand swap of the database files only: all four SQLite names removed,
    // backup copied in, `restored.json` left by CortexKit, and a stale
    // `store.db.archive-pending` file left behind by an interrupted rename of an
    // older database still sitting beside it.
    let present = replace_store_files_only(&target_dir, backup_ref);
    assert_eq!(
        present.len(),
        4,
        "all four SQLite files were there: {present:?}"
    );
    fs::write(
        target_dir.join("restored.json"),
        marker_json(false, backup_ref.made_at_ms),
    )
    .unwrap();
    for name in ["store.db.archive-pending", ".store.db.archive-pending.tmp"] {
        fs::write(
            target_dir.join(name),
            json!({
                "archive_name": "store.models-dev-20231114T221320Z.db",
                "catalog_version": prior_version,
            })
            .to_string(),
        )
        .unwrap();
    }
    assert!(target_dir.join("engram-catalog.json").is_file());
    assert!(target_dir.join("catalog-trust.json").is_file());
    assert!(has_lease_file(&target_dir));

    let before_logs = restore_log_count();
    phase(&target_dir, || {
        let dir = target_dir.clone();
        let source = source.clone();
        let vault = Arc::clone(&vault);
        async move {
            let (mut daemon, status) = run_module_until(
                &dir,
                source,
                vault,
                server_ref,
                "restored store catches up with files left in place",
                |status| {
                    status["store"]["release"].as_u64() == Some(2)
                        && status["trust"]["state"].as_str() == Some("verified")
                },
            )
            .await;
            daemon.expect_healthy().await;
            assert!(status["catalog_version"].as_i64().unwrap() > backup_ref.version);
            assert!(status["catalog_version"].as_i64().unwrap() >= prior_version);
            assert_descriptor_and_enrollment(&dir);
            assert_restore_log(before_logs, false, backup_ref.made_at_ms);

            for name in ["store.db.archive-pending", ".store.db.archive-pending.tmp"] {
                assert!(
                    !dir.join(name).exists(),
                    "{name} must not survive a noticed restore"
                );
            }
            let archives: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("store.models-dev-"))
                .collect();
            assert!(
                archives.is_empty(),
                "restored store was not moved aside: {archives:?}"
            );
            assert!(dir.join("catalog-trust-record.json").is_file());
            assert!(has_lease_file(&dir));

            let replies = read_all_replies(&mut daemon).await;
            assert_served_after_catch_up(&dir, backup_ref, &status, &replies);
            assert_fenced_writes_work(&mut daemon, &dir, backup_ref).await;
            let health_report = health::report(&daemon.signals, now_ms());
            assert_eq!(health_report.status, HealthStatus::Ok, "{health_report:?}");
            let mut texts: Vec<String> = replies.iter().map(Value::to_string).collect();
            texts.push(status.to_string());
            texts.push(format!("{health_report:?}"));
            assert_no_old_identity(backup_ref, &texts);
            daemon.finish().await;
        }
    });
    assert_store_file_clean(&target_dir, backup_ref);

    // Pure by-hand restore without `restored.json`: leftover files beside the
    // store and no notice file, module starts and catches up the same way.
    let manual_dir = first_parent
        .path()
        .join("manual-by-hand-home-7712")
        .join("cortexkit")
        .join("fusiform");
    fs::create_dir_all(&manual_dir).unwrap();
    for entry in fs::read_dir(&target_dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_owned();
        if !name.to_string_lossy().starts_with("store.db")
            && !name.to_string_lossy().ends_with(".db")
            && path.is_file()
        {
            fs::copy(&path, manual_dir.join(&name)).unwrap();
        }
    }
    assert!(manual_dir.join("catalog-trust.json").is_file());
    assert!(has_lease_file(&manual_dir));
    fs::write(manual_dir.join("store.db"), &backup_ref.store_bytes).unwrap();

    let before_logs = restore_log_count();
    phase(&manual_dir, || {
        let dir = manual_dir.clone();
        let source = source.clone();
        let vault = Arc::clone(&vault);
        async move {
            let (mut daemon, status) = run_module_until(
                &dir,
                source,
                vault,
                server_ref,
                "pure by-hand restore catches up",
                |status| {
                    status["store"]["release"].as_u64() == Some(2)
                        && status["trust"]["state"].as_str() == Some("verified")
                },
            )
            .await;
            daemon.expect_healthy().await;
            assert!(!dir.join("restored.json").exists());
            assert_eq!(
                fs::read(dir.join("engram-catalog.json"))
                    .unwrap()
                    .as_slice(),
                CATALOG_BYTES
            );
            assert_local_rows(&dir, 0);
            assert_eq!(
                restore_log_count(),
                before_logs,
                "no restore notice, no restore line: {:?}",
                logs_lock()
            );
            let replies = read_all_replies(&mut daemon).await;
            assert_served_after_catch_up(&dir, backup_ref, &status, &replies);
            daemon.finish().await;
        }
    });
}

#[test]
fn signing_key_list_restore_older_than_vault_record_ends_verified() {
    let _serial = serial_guard();
    install_log_collector();
    let server = CatalogServer::start();
    let backup = make_backup();
    let server_ref = &server;
    let backup_ref = &backup;
    let source = key_list_source(&server.url);
    let vault = Arc::new(fake_daemon::Vault::default());

    // This computer already proved release 2 under a signing-key list, so the
    // vault's record names release 2, newer than the backup's release 1.
    let proven_parent = tempfile::tempdir().unwrap();
    let proven_dir = proven_parent.path().join("fleet-first-start/fusiform");
    fs::create_dir_all(&proven_dir).unwrap();
    phase(&proven_dir, || {
        let dir = proven_dir.clone();
        let source = source.clone();
        let vault = Arc::clone(&vault);
        async move {
            let (mut daemon, _) = run_module_until(
                &dir,
                source,
                Arc::clone(&vault),
                server_ref,
                "first start under key list proves release 2",
                |status| {
                    status["store"]["release"].as_u64() == Some(2)
                        && status["trust"]["state"].as_str() == Some("verified")
                },
            )
            .await;
            timeout(PATIENCE, async {
                loop {
                    let ready = if vault.bound_release() != Some(2) {
                        false
                    } else {
                        try_tool(
                            &mut daemon,
                            json!({"name": "catalog.get", "arguments": {"provider_id": "zeta", "model_id": "mini"}}),
                        )
                        .await
                        .is_some_and(|catalog| catalog.get("models").is_some())
                    };
                    if ready {
                        break;
                    }
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("vault record for release 2 and served catalog");
            daemon.expect_healthy().await;
            daemon.finish().await;
        }
    });
    assert_eq!(
        vault.bound_release(),
        Some(2),
        "vault names release 2 before restore"
    );
    checkpoint(&proven_dir.join("store.db"));
    assert_eq!(
        sql_i64(
            &proven_dir.join("store.db"),
            "SELECT MAX(release) FROM store_release"
        ),
        2
    );
    let store = open_released(&proven_dir);
    let grade = QualityGrade::NonChat { grade: 4.into() };
    store
        .append_quality_grade(
            "local:engine/only-here",
            Some("search"),
            Some(&grade),
            "only here",
            now_ms(),
        )
        .unwrap();
    drop(store);

    for leave_files in [false, true] {
        let restore_parent = tempfile::tempdir().unwrap();
        let dir = restore_parent
            .path()
            .join(format!("fleet-restore-{leave_files}/fusiform"));
        fs::create_dir_all(&dir).unwrap();
        if leave_files {
            for name in [
                "catalog-trust.json",
                "catalog-state.json",
                "catalog-trust-record.json",
                "engram-catalog.json",
                fusiform_module::rates_checkpoint::FILE_NAME,
            ] {
                let from = proven_dir.join(name);
                if from.is_file() {
                    fs::copy(&from, dir.join(name)).unwrap();
                }
            }
            for entry in fs::read_dir(&proven_dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|ext| ext == "lease") {
                    fs::copy(&path, dir.join(path.file_name().unwrap())).unwrap();
                }
            }
            fs::write(dir.join("store.db"), &backup_ref.store_bytes).unwrap();
            fs::write(
                dir.join("restored.json"),
                marker_with_undo(true, backup_ref.made_at_ms, Some(&proven_dir)),
            )
            .unwrap();
        } else {
            fs::copy(proven_dir.join("store.db"), dir.join("store.db")).unwrap();
            exchange_whole_folder(&dir, backup_ref, true);
        }

        let before_logs = restore_log_count();
        phase(&dir, || {
            let dir = dir.clone();
            let source = source.clone();
            let vault = Arc::clone(&vault);
            async move {
                // The backup is older than what the vault's record names. The module
                // has to end `verified` by itself and keep the backup's own rows.
                let (mut daemon, status) = run_module_until(
                    &dir,
                    source,
                    vault,
                    server_ref,
                    "restored older store becomes verified by itself",
                    |status| {
                        status["store"]["release"].as_u64() == Some(2)
                            && status["trust"]["state"].as_str() == Some("verified")
                    },
                )
                .await;
                timeout(PATIENCE, async {
                    while try_tool(
                        &mut daemon,
                        json!({"name": "catalog.get", "arguments": {"provider_id": "zeta", "model_id": "mini"}}),
                    )
                    .await
                    .is_none()
                    {
                        sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("data reads open once verified");

                assert_descriptor_and_enrollment(&dir);
                assert_restore_log(before_logs, true, backup_ref.made_at_ms);
                let replies = read_all_replies(&mut daemon).await;
                assert_served_after_catch_up(&dir, backup_ref, &status, &replies);
                assert!(replies[1]["grades"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["reason"] == "only here"));
                let health_report = health::report(&daemon.signals, now_ms());
                assert_ne!(
                    health_report.status,
                    HealthStatus::Failing,
                    "module keeps running: {health_report:?}"
                );
                assert_fenced_writes_work(&mut daemon, &dir, backup_ref).await;

                let mut texts: Vec<String> = replies.iter().map(Value::to_string).collect();
                texts.push(status.to_string());
                texts.push(format!("{health_report:?}"));
                assert_no_old_identity(backup_ref, &texts);
                daemon.finish().await;
            }
        });

        assert_store_file_clean(&dir, backup_ref);
        assert_eq!(vault.bound_release(), Some(2));

        // One more ordinary start with no `restored.json`: the catalog is proven
        // against the vault record and health is clean without another rebuild.
        let after_first_logs = restore_log_count();
        phase(&dir, || {
            let dir = dir.clone();
            let source = source.clone();
            let vault = Arc::clone(&vault);
            async move {
                let (daemon, status) = run_module_until(
                    &dir,
                    source,
                    vault,
                    server_ref,
                    "restart after fleet restore is proven from vault",
                    |status| {
                        status["store"]["release"].as_u64() == Some(2)
                            && status["trust"]["state"].as_str() == Some("verified")
                    },
                )
                .await;
                daemon.expect_healthy().await;
                assert!(!dir.join("restored.json").exists());
                assert_eq!(restore_log_count(), after_first_logs);
                assert_local_rows(&dir, 1);
                assert_eq!(
                    status["trust"]["proof_pending"].as_bool(),
                    Some(false),
                    "{status}"
                );
                daemon.finish().await;
            }
        });
        assert_store_file_clean(&dir, backup_ref);
    }
}
