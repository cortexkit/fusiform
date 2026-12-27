use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Barrier,
    },
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_protocol::refusal::{RefusalKind, CODE_CATALOG_WITHDRAWN};
use fusiform_store::{ImportedTables, ReleaseArrival, StoreRelease};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_client_rs::HandlerOutcome;

use super::*;
use crate::signals::Signals;

const ROOT: &str = "fixture-root";

fn keys(seq: u64) -> KeyState {
    KeyState {
        root_id: ROOT.into(),
        list_seq: seq,
        list: Some(format!("list {seq}")),
        rival: None,
        refuted: Vec::new(),
    }
}

impl TrustManager {
    /// Start with pinned keys, also a second time.
    fn boot_pinned(&self, file: PathBuf, store: &CatalogStore, at_ms: i64) -> io::Result<()> {
        self.initialize(&mut self.lock(), file, store, at_ms)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    file: PathBuf,
    record: PathBuf,
    store: Arc<CatalogStore>,
    signals: Arc<Signals>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into(),
            },
        })
        .unwrap();
        Self {
            file: dir.path().join("catalog-trust.json"),
            record: dir.path().join(RECORD_NAME),
            _dir: dir,
            store: Arc::new(store),
            signals: Arc::new(Signals::for_store("https://example.test/".into())),
        }
    }

    fn install(&self, release: u64) {
        let seed = json!({
            "id": 1, "source": "models.dev", "provider_id": "fixture", "model_id": "example",
            "fact_key": "existence", "value_json": "\"present\"", "boundary_kind": "seed", "boundary_at_ms": 1_000,
        });
        let base = ImportedTables::from([("era".into(), vec![seed.as_object().unwrap().clone()])]);
        self.store
            .apply_store_releases(
                (release == 1).then_some(&base),
                &[ReleaseArrival {
                    release: StoreRelease {
                        release,
                        state_hash: "a".repeat(64),
                        curation_hash: "b".repeat(64),
                        applied_at_ms: 2_000 + release as i64,
                    },
                    published_at_ms: 1_000 + release as i64,
                    rows: ImportedTables::new(),
                    upstream: None,
                }],
            )
            .unwrap();
        self.signals.record_store_applied_release(release);
    }

    fn boot(&self) {
        self.signals
            .catalog_trust
            .boot_pinned(self.file.clone(), &self.store, 3_000)
            .unwrap();
    }

    /// A catalog that was verified under list 1.
    fn fleet() -> Self {
        let mut f = Self::new();
        f.record = f.file.with_file_name(STATE_NAME);
        f.install(1);
        f.start_fleet().unwrap();
        f.trust().save_keys(&f.store, keys(1)).unwrap();
        f.trust().verified(&f.store, 1, false).unwrap();
        f.trust().events.lock().unwrap().clear();
        f
    }

    fn start_fleet(&self) -> io::Result<()> {
        let root = Some(ROOT.to_owned());
        self.trust()
            .start(self.file.clone(), root, &self.store, 4_000)
    }

    /// Another process with the same files.
    fn restart(&mut self) {
        self.signals = Arc::new(Signals::for_store("https://example.test/".into()));
        self.start_fleet().unwrap();
    }

    fn trust(&self) -> &TrustManager {
        &self.signals.catalog_trust
    }

    fn deny_write(&self, path: Option<&PathBuf>) {
        *self.trust().denied_write.lock().unwrap() = path.cloned();
    }

    fn public(&self) -> CatalogTrust {
        read_public(&self.file).unwrap()
    }

    fn durable(&self) -> CatalogTrustStatus {
        read_json(&self.record).unwrap()
    }

    async fn call(&self, name: &str, arguments: Value) -> HandlerOutcome {
        crate::serve_request(
            Arc::clone(&self.store),
            Arc::clone(&self.signals),
            json!({"name": name, "arguments": arguments})
                .to_string()
                .into_bytes(),
        )
        .await
    }

    async fn status(&self) -> Vec<u8> {
        let bytes = success(self.call("catalog.status", json!({"polls":0})).await);
        let reply: fusiform_protocol::StatusResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply.trust.unwrap().trust, self.public());
        bytes
    }

    fn withdraw(&self) {
        self.signals
            .catalog_trust
            .withdraw(&self.store, keys(1), "fixture signer withdrawn", false)
            .unwrap();
    }
}

fn success(outcome: HandlerOutcome) -> Vec<u8> {
    let HandlerOutcome::Response(bytes) = outcome else {
        panic!("expected a reply, got {outcome:?}")
    };
    bytes
}

/// The public file goes first. A stop before the record is written must leave the
/// catalog withdrawn, whatever the saved list says.
#[test]
fn catalog_trust_withdrawal_crash_leaves_the_file_ahead_of_the_record() {
    let mut f = Fixture::fleet();
    let before = f.public();
    let version = f.store.catalog_version().unwrap();
    f.deny_write(Some(&f.record));
    let withdraw = f.trust().withdraw(&f.store, keys(2), "interrupted", true);
    withdraw.unwrap_err();
    let withdrawn = f.public();
    assert_eq!(withdrawn.state, Withdrawn);
    assert_ne!(withdrawn.id, before.id);
    assert_eq!(f.durable().trust, before);
    assert_eq!(f.store.catalog_version().unwrap(), version);
    assert!(f.trust().next_event().is_none());

    f.restart();
    assert_eq!(f.public(), withdrawn, "a start must not undo it");
    assert_eq!(f.trust().snapshot().unwrap().trust, withdrawn);
    // The list that withdrew it was never saved, so only a new one can judge.
    assert_eq!(f.trust().needed_list(), (2, true));
    assert_eq!(f.trust().next_event().unwrap().id, withdrawn.id);
}

#[test]
fn catalog_trust_file_of_another_time_never_undoes_a_withdrawal() {
    let mut f = Fixture::fleet();
    let stale = f.public();
    f.withdraw();
    let withdrawn = f.public();
    files::replace_json(&f.file, &stale).unwrap();
    f.restart();
    assert_eq!(f.public(), withdrawn);
    assert_eq!(f.durable().trust, withdrawn);
}

#[test]
fn catalog_trust_says_nothing_without_its_public_file_or_the_newest_list() {
    type Change = fn(&Fixture);
    let changes: [(Change, (u64, bool)); 2] = [
        (|f| fs::remove_file(&f.file).unwrap(), (0, true)),
        (
            |f| {
                let mut trust = f.public();
                trust.key_list_seq = 3;
                files::replace_json(&f.file, &trust).unwrap();
            },
            (3, true),
        ),
    ];
    for (change, needed) in changes {
        let mut f = Fixture::fleet();
        let id = f.public().id;
        change(&f);
        for _ in 0..2 {
            f.restart();
            assert!(f.trust().snapshot().is_none());
            assert!(f.trust().error().is_some());
            assert!(!f.file.exists(), "other programs have to ask");
            assert_eq!(f.trust().needed_list(), needed);
        }
        f.trust().save_keys(&f.store, keys(3)).unwrap();
        f.trust().verified(&f.store, 3, false).unwrap();
        assert_ne!(f.public().id, id, "copies from before cannot be checked");
        assert_eq!(f.public().key_list_seq, 3);
        assert_eq!(f.trust().needed_list(), (0, false));
    }
}

/// Only a proof writes `verified`. A start leaves an older pending file as it is. A
/// verified one of another period is removed, and the proof begins a new period.
#[test]
fn catalog_trust_start_never_improves_the_public_file() {
    for state in [FirstReleasePending, Verified] {
        let mut f = Fixture::fleet();
        let saved = f.public();
        let mut older = next_status(state, 3_000, 1, "").unwrap().trust;
        files::replace_json(&f.file, &older).unwrap();
        f.restart();
        f.trust().recheck(&f.store).unwrap();
        if state == Verified {
            // It may name copies that were thrown away since.
            assert!(!f.file.exists());
            assert!(f.trust().snapshot().is_none());
        } else {
            assert_eq!(f.public(), older);
            assert_eq!(f.trust().snapshot().unwrap().trust, older);
        }
        assert!(f.trust().next_event().is_none());
        f.trust().verified(&f.store, 1, false).unwrap();
        assert_eq!(f.public().state, Verified);
        assert_ne!(f.public().id, older.id);
        assert_eq!(f.public().id == saved.id, state == FirstReleasePending);

        // The same after a sequence that only the public file has not seen.
        older = f.public();
        f.trust().save_keys(&f.store, keys(2)).unwrap();
        f.restart();
        assert_eq!(f.public(), older);
        f.trust().verified(&f.store, 2, false).unwrap();
        assert_eq!((f.public().id, f.public().key_list_seq), (older.id, 2));
    }
}

/// The sequence in a restored public file can be from any earlier root. It must neither
/// become a limit under this one nor be ignored.
#[test]
fn catalog_trust_sequence_of_an_earlier_root_only_asks_for_a_fresh_list() {
    let mut f = Fixture::fleet();
    let restored = |f: &Fixture, seq: u64| {
        let mut trust = f.public();
        trust.key_list_seq = seq;
        files::replace_json(&f.file, &trust).unwrap();
    };
    f.trust().save_keys(&f.store, keys(5)).unwrap();
    f.trust().verified(&f.store, 5, false).unwrap();
    for root in ["second-root", "third-root"] {
        let signals = Signals::for_store("https://example.test/".into());
        f.signals = Arc::new(signals);
        let started = f
            .trust()
            .start(f.file.clone(), Some(root.into()), &f.store, 5_000);
        started.unwrap();
        let mut list = keys(if root == "second-root" { 2 } else { 1 });
        list.root_id = root.into();
        f.trust().save_keys(&f.store, list).unwrap();
        f.trust().verified(&f.store, 1, false).unwrap();
    }
    for (seq, needed) in [(5, 0), (3, 0), (2, 0), (6, 6)] {
        restored(&f, seq);
        let file = fs::read(&f.record).unwrap();
        f.signals = Arc::new(Signals::for_store("https://example.test/".into()));
        let root = Some("third-root".to_owned());
        f.trust()
            .start(f.file.clone(), root, &f.store, 6_000)
            .unwrap();
        assert_eq!(f.trust().needed_list(), (needed, true), "{seq}");
        // Only the public file was restored.
        fs::write(&f.record, file).unwrap();
        files::replace_json(&f.file, &f.durable().trust).unwrap();
    }
}

/// A period counts as announced once the bus has taken it. A stop before that
/// repeats the version and the event.
#[test]
fn catalog_trust_period_is_announced_again_after_a_stop() {
    let mut f = Fixture::fleet();
    f.trust()
        .withdraw(&f.store, keys(2), "withdrawn", true)
        .unwrap();
    let version = f.store.catalog_version().unwrap();
    f.restart();
    let id = f.public().id;
    assert_eq!(f.trust().next_event().unwrap().id, id);
    assert!(f.store.catalog_version().unwrap() > version);
    f.trust().event_published();
    f.trust().recheck(&f.store).unwrap();
    let version = f.store.catalog_version().unwrap();
    f.restart();
    assert!(f.trust().next_event().is_none());
    assert_eq!(f.store.catalog_version().unwrap(), version);
}

#[test]
fn catalog_trust_recheck_preserves_id_but_startup_repair_rotates_it() {
    let f = Fixture::new();
    f.install(1);
    f.boot();
    let original = f.public();
    fs::remove_file(&f.file).unwrap();
    f.signals.catalog_trust.recheck(&f.store).unwrap();
    assert_eq!(f.public(), original);
    fs::remove_file(&f.file).unwrap();
    let restarted = TrustManager::default();
    restarted
        .boot_pinned(f.file.clone(), &f.store, 4_000)
        .unwrap();
    assert_ne!(f.public().id, original.id);
    assert_eq!(f.public().state, Verified);
    assert_eq!(f.public().since_ms, 4_000);
}

#[tokio::test]
async fn catalog_trust_startup_write_failure_serves_and_retries_the_same_repair() {
    use subc_protocol::session::HealthStatus;

    let mut f = Fixture::new();
    f.install(1);
    f.boot();
    let original = f.public();
    let version = f.store.catalog_version().unwrap();
    fs::remove_file(&f.file).unwrap();
    f.signals = Arc::new(Signals::for_store("https://example.test/".into()));
    f.signals.store_opened();
    f.signals.record_store_applied_release(1);
    f.signals.store_head_checked(crate::route::now_ms());
    let manager = &f.signals.catalog_trust;
    *manager.denied_write.lock().unwrap() = Some(f.file.clone());
    let result = manager.boot_pinned(f.file.clone(), &f.store, 4_000);
    assert!(result.is_err());
    manager.record_result(result);

    let status: Value =
        serde_json::from_slice(&success(f.call("catalog.status", json!({"polls":0})).await))
            .unwrap();
    let trust: CatalogTrustStatus = serde_json::from_value(status["trust"].clone()).unwrap();
    assert_eq!(trust.trust.state, Verified);
    assert_ne!(trust.trust.id, original.id);
    let data: Value = serde_json::from_slice(&success(
        f.call(
            "catalog.get",
            json!({"provider_id":"fixture","model_id":"example"}),
        )
        .await,
    ))
    .unwrap();
    assert_eq!(data["trust_id"], trust.trust.id);
    assert_eq!(
        crate::health::report(&f.signals, crate::route::now_ms()).status,
        HealthStatus::Degraded
    );
    assert!(manager.next_event().is_none());
    assert_eq!(f.store.catalog_version().unwrap(), version);

    *manager.denied_write.lock().unwrap() = Some(f.record.clone());
    let result = manager.recheck(&f.store);
    assert!(result.is_err());
    manager.record_result(result);
    assert_eq!(f.public(), trust.trust);
    assert_eq!(f.durable().trust, original);
    assert!(manager.next_event().is_none());
    assert_eq!(f.store.catalog_version().unwrap(), version);

    *manager.denied_write.lock().unwrap() = None;
    let db = rusqlite::Connection::open(f.store.path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER trust_version_failure BEFORE UPDATE ON catalog_version
                      BEGIN SELECT RAISE(FAIL, 'injected version write failure'); END;",
    )
    .unwrap();
    let result = manager.recheck(&f.store);
    assert!(result.is_err());
    manager.record_result(result);
    assert_eq!(f.durable(), trust);
    assert!(manager.next_event().is_none());
    db.execute_batch("DROP TRIGGER trust_version_failure")
        .unwrap();
    // Both files are already durable, so retrying the catalog version update
    // must not rewrite them.
    *manager.denied_write.lock().unwrap() = Some(f.record.clone());
    manager.record_result(manager.recheck(&f.store));
    assert_eq!(f.durable(), trust);
    assert_eq!(manager.next_event().unwrap().id, trust.trust.id);
    assert!(f.store.catalog_version().unwrap() > version);
    assert_eq!(
        crate::health::report(&f.signals, crate::route::now_ms()).status,
        HealthStatus::Ok
    );
}

#[test]
fn catalog_trust_startup_does_not_write_matching_private_files() {
    let f = Fixture::new();
    f.install(1);
    f.boot();
    let before = f.public();
    let restarted = TrustManager::default();
    for path in [&f.file, &f.record] {
        *restarted.denied_write.lock().unwrap() = Some(path.clone());
        restarted
            .boot_pinned(f.file.clone(), &f.store, 4_000)
            .unwrap();
        assert_eq!(restarted.snapshot().unwrap().trust, before);
        assert!(restarted.next_event().is_none());
    }
}

#[test]
fn catalog_trust_startup_repairs_a_truncated_record_from_the_public_file() {
    for withdrawn in [false, true] {
        let f = Fixture::new();
        f.install(1);
        f.boot();
        if withdrawn {
            // By a build that used a key list.
            let trust = next_status(Withdrawn, 3_500, 1, "withdrawn").unwrap();
            files::replace_json(&f.file, &trust.trust).unwrap();
        }
        let before = f.public();
        fs::write(&f.record, b"{").unwrap();
        let restarted = TrustManager::default();
        restarted
            .boot_pinned(f.file.clone(), &f.store, 4_000)
            .unwrap();
        let repaired = restarted.snapshot().unwrap();
        assert_eq!(repaired.trust.state, before.state);
        if withdrawn {
            assert_eq!(
                repaired.trust, before,
                "a lost record must not undo the withdrawal"
            );
        } else {
            assert_ne!(repaired.trust.id, before.id);
            assert_eq!(repaired.trust.since_ms, 4_000);
        }
        assert_eq!(f.public(), repaired.trust);
        assert_eq!(f.durable(), repaired);
        verify_private(&f.record).unwrap();
    }
}

#[test]
fn catalog_trust_startup_recovers_a_signed_catalog_when_both_files_are_damaged() {
    let f = Fixture::new();
    f.install(1);
    f.boot();
    let old = f.public();
    for path in [&f.file, &f.record] {
        fs::write(path, b"{").unwrap();
    }
    let restarted = TrustManager::default();
    restarted
        .boot_pinned(f.file.clone(), &f.store, 4_000)
        .unwrap();
    let verified = restarted.snapshot().unwrap();
    assert_eq!(verified.trust.state, Verified);
    assert_ne!(verified.trust.id, old.id);
    assert_eq!(
        verified.trust.since_ms, 4_000,
        "repair is not the initial rollout"
    );
    assert_eq!(verified.trust, f.public());
    assert_eq!(verified, f.durable());
}

#[cfg(unix)]
#[test]
fn catalog_trust_startup_replaces_a_non_private_record() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    f.install(1);
    f.boot();
    let old = f.public();
    fs::set_permissions(&f.record, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(verify_private(&f.record).is_err());
    let restarted = TrustManager::default();
    restarted
        .boot_pinned(f.file.clone(), &f.store, 4_000)
        .unwrap();
    verify_private(&f.record).unwrap();
    assert_ne!(f.public().id, old.id);
    assert_eq!(f.durable().trust, f.public());
}

#[tokio::test]
async fn catalog_trust_startup_read_error_keeps_trust_unknown() {
    let f = Fixture::new();
    f.install(1);
    fs::create_dir(&f.record).unwrap();
    let manager = &f.signals.catalog_trust;
    let result = manager.boot_pinned(f.file.clone(), &f.store, 4_000);
    assert!(result.is_err());
    manager.record_result(result);
    assert!(manager.snapshot().is_none());
    for name in ["catalog.status", "catalog.get"] {
        let reply = f.call(name, json!({})).await;
        assert!(
            matches!(reply, HandlerOutcome::ErrorWithDetail { code, .. } if code == "unavailable")
        );
    }
}

#[tokio::test]
async fn catalog_trust_withdrawal_refuses_reads_even_if_the_file_write_fails() {
    let f = Fixture::fleet();
    f.deny_write(Some(&f.file));
    let withdraw = f.trust().withdraw(&f.store, keys(2), "withdrawn", false);
    withdraw.unwrap_err();
    // Programs that read only the file must not find the old state, and the next
    // start needs the list.
    assert!(!f.file.exists());
    assert_eq!(f.durable().trust.state, Withdrawn);
    assert_eq!(f.trust().keys(), keys(2));
    let reply = f.call("catalog.get", json!({})).await;
    assert!(
        matches!(reply, HandlerOutcome::ErrorWithDetail { code, .. } if code == CODE_CATALOG_WITHDRAWN)
    );
    let status: Value =
        serde_json::from_slice(&success(f.call("catalog.status", json!({})).await)).unwrap();
    assert_eq!(status["trust"]["state"], "withdrawn");
    // The minute check tries again until the file can be written.
    f.trust().recheck(&f.store).unwrap_err();
    f.deny_write(None);
    f.trust().recheck(&f.store).unwrap();
    assert_eq!(f.public(), f.durable().trust);
    assert_eq!(f.public().state, Withdrawn);
}

#[tokio::test]
async fn catalog_trust_reads_do_not_wait_for_a_writer() {
    let f = Fixture::fleet();
    f.withdraw();
    let signals = Arc::clone(&f.signals);
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel::<()>();
    let writer = tokio::task::spawn_blocking(move || {
        let _active = signals.catalog_trust.lock();
        locked.send(()).unwrap();
        let _ = wait.recv();
    });
    ready.await.unwrap();
    let answers = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            f.call("catalog.status", json!({})),
            f.call("catalog.get", json!({"provider_id":"fixture"}))
        )
    })
    .await;
    // Release the writer even on failure, so a regression reports the timeout
    // instead of hanging while the test runtime shuts down its blocking pool.
    drop(resume);
    writer.await.unwrap();
    let (status, data) = answers.expect("trust reads must not wait for a writer");
    let status: Value = serde_json::from_slice(&success(status)).unwrap();
    assert_eq!(status["trust"]["state"], "withdrawn");
    assert!(
        matches!(data, HandlerOutcome::ErrorWithDetail { code, .. } if code == CODE_CATALOG_WITHDRAWN)
    );
}

#[tokio::test]
async fn catalog_trust_status_says_whether_an_installation_can_end_a_withdrawal() {
    let f = Fixture::fleet();
    for (seq, pending) in [(2, true), (3, false), (4, true)] {
        let id = f.public().id;
        let first = f.public().state == Verified;
        let withdraw = f
            .trust()
            .withdraw(&f.store, keys(seq), "withdrawn", pending);
        withdraw.unwrap();
        let status: Value = serde_json::from_slice(&f.status().await).unwrap();
        assert_eq!(status["trust"]["state"], "withdrawn");
        assert_eq!(status["trust"]["proof_pending"], pending);
        assert_eq!(f.durable().proof_pending, pending);
        assert_eq!(f.public().key_list_seq, seq);
        assert_eq!(f.public().id != id, first, "one withdrawal has one id");
        assert_eq!(f.trust().next_event().is_some(), first);
        f.trust().event_published();
        let file: Value = serde_json::from_slice(&fs::read(&f.file).unwrap()).unwrap();
        assert!(file.get("proof_pending").is_none());
    }
    let withdrawn = f.public();
    f.trust().verified(&f.store, 4, false).unwrap();
    let status: Value = serde_json::from_slice(&f.status().await).unwrap();
    assert_eq!(status["trust"]["state"], "verified");
    assert_eq!(status["trust"]["proof_pending"], false);
    assert_ne!(f.public().id, withdrawn.id);
}

#[test]
fn catalog_trust_std_fs_readers_see_only_complete_atomic_replacements() {
    let f = Fixture::new();
    f.install(1);
    f.boot();
    let a = f.public();
    let b = next_status(Withdrawn, 4_000, 1, &"withdrawal ".repeat(512))
        .unwrap()
        .trust;
    let start = Barrier::new(4);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                start.wait();
                loop {
                    // This is std::fs::read, not a cooperating file lock. On
                    // Windows, retry sharing errors for about 100 ms as readers do.
                    let read = read_catalog_trust(&f.file).unwrap();
                    assert!(read == a || read == b, "a reader saw a partial replacement");
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    // Far more often than any program reads it, but without
                    // keeping the file open the whole time.
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        start.wait();
        let result = (0..32)
            .try_for_each(|i| files::replace_json(&f.file, if i % 2 == 0 { &b } else { &a }));
        done.store(true, Ordering::Release);
        result.unwrap();
    });
    verify_private(&f.file).unwrap();
    verify_private(&f.record).unwrap();
}

#[test]
fn catalog_trust_file_check_failure_degrades_health() {
    use subc_protocol::session::HealthStatus;
    let f = Fixture::new();
    f.install(1);
    f.boot();
    f.signals.store_opened();
    let now = crate::route::now_ms();
    f.signals.store_head_checked(now);
    assert_eq!(
        crate::health::report(&f.signals, now).status,
        HealthStatus::Ok
    );
    let trust = f.public();
    fs::remove_file(&f.file).unwrap();
    fs::create_dir(&f.file).unwrap();
    let result = f.signals.catalog_trust.recheck(&f.store);
    assert!(
        result.is_err(),
        "cannot replace a directory with the trust file"
    );
    f.signals.catalog_trust.record_result(result);
    let report = crate::health::report(&f.signals, now);
    assert_eq!(report.status, HealthStatus::Degraded);
    assert!(report.detail.unwrap().contains("catalog trust file"));
    fs::remove_dir(&f.file).unwrap();
    f.signals
        .catalog_trust
        .record_result(f.signals.catalog_trust.recheck(&f.store));
    assert_eq!(
        crate::health::report(&f.signals, now).status,
        HealthStatus::Ok
    );
    assert_eq!(f.public(), trust);
}

#[tokio::test]
async fn catalog_trust_bus_publishes_all_transitions_on_the_trust_topic() {
    use crate::catalog_bus::{run_publisher, EventPublisher};

    struct Sink(tokio::sync::mpsc::UnboundedSender<(String, String, Value)>);
    #[async_trait::async_trait]
    impl EventPublisher for Sink {
        async fn publish(
            &mut self,
            topic: &str,
            id: &str,
            bytes: Vec<u8>,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            self.0
                .send((topic.into(), id.into(), serde_json::from_slice(&bytes)?))?;
            Ok(())
        }
    }

    let f = Fixture::fleet();
    let old_version = f.store.catalog_version().unwrap();
    f.withdraw();
    let withdrawn = f.public();
    f.install(2);
    f.trust().verified(&f.store, 2, false).unwrap();
    let verified = f.public();

    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(run_publisher(
        Arc::clone(&f.store),
        Arc::clone(&f.signals),
        Sink(send),
    ));
    // Let the task send its initial catalog version and both pending trust wakes.
    let first = tokio::time::timeout(Duration::from_secs(2), receive.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.0, "catalog_changed");
    assert!(first.2["catalog_version"].as_i64().unwrap() > old_version);
    for trust in [withdrawn, verified] {
        let event = tokio::time::timeout(Duration::from_secs(2), receive.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.0, "catalog_trust");
        assert_eq!(event.1, trust.id);
        assert_eq!(event.2, json!({"state":trust.state,"id":trust.id}));
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn catalog_trust_samples_and_wire_reads() {
    let f = Fixture::new();
    let manager = &f.signals.catalog_trust;
    f.boot();
    let pending = f.public();
    assert_eq!(pending.state, FirstReleasePending);
    let mut samples = BTreeMap::from([
        (
            "first-release-pending-file.json",
            fs::read(&f.file).unwrap(),
        ),
        ("first-release-pending-status.json", f.status().await),
    ]);

    f.install(1);
    manager.first_release_committed(&f.store).unwrap();
    let verified = f.public();
    assert_eq!(verified.state, Verified);
    assert_ne!(verified.id, pending.id);
    assert!(verified.since_ms > 0);
    samples.insert("verified-file.json", fs::read(&f.file).unwrap());
    samples.insert("verified-status.json", f.status().await);

    let reads = [
        (
            "catalog.get",
            json!({"provider_id":"fixture", "model_id":"example"}),
        ),
        ("catalog.get", json!({"paged": true})),
        (
            "catalog.history",
            json!({"provider_id":"fixture","model_id":"example","fact_key":"existence"}),
        ),
        ("plan.prices", json!({})),
        ("quality.grades", json!({})),
        ("quality.marks", json!({})),
    ];
    for (index, (name, args)) in reads.iter().enumerate() {
        let bytes = success(f.call(name, args.clone()).await);
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response["trust_id"], verified.id, "{name}");
        if index == 0 {
            samples.insert("catalog-get.json", bytes);
        }
    }
    f.install(2);
    manager.first_release_committed(&f.store).unwrap();
    assert_eq!(
        f.public(),
        verified,
        "an ordinary release keeps the trust period"
    );

    let version = f.store.catalog_version().unwrap();
    let rates = f.store.rates_version();
    f.signals.store_opened();
    f.signals.store_head_checked(crate::route::now_ms());
    f.withdraw();
    let withdrawn = f.public();
    assert_ne!(withdrawn.id, verified.id);
    assert!(f.store.catalog_version().unwrap() > version);
    assert_eq!(f.store.rates_version(), rates);
    assert_eq!(f.durable().trust, withdrawn);
    samples.insert("withdrawn-file.json", fs::read(&f.file).unwrap());
    samples.insert("withdrawn-status.json", f.status().await);
    for (index, (name, args)) in reads.into_iter().enumerate() {
        let outcome = f.call(name, args).await;
        let HandlerOutcome::ErrorWithDetail {
            code,
            detail,
            message,
        } = outcome
        else {
            panic!("{name} must refuse while withdrawn, got {outcome:?}");
        };
        assert_eq!(code, CODE_CATALOG_WITHDRAWN);
        assert_eq!(detail["trust"], serde_json::to_value(&withdrawn).unwrap());
        assert!(detail.get("retry_at_ms").is_none());
        assert_eq!(RefusalKind::of(&code), RefusalKind::RetryWhenTrusted);
        assert!(RefusalKind::of(&code).is_retryable());
        if index == 0 {
            samples.insert(
                "withdrawn-catalog-get.json",
                json!({ "code": code, "message": message, "detail": detail })
                    .to_string()
                    .into_bytes(),
            );
        }
    }

    f.install(3);
    manager.verified(&f.store, 2, false).unwrap();
    let recovered = f.public();
    assert_eq!(recovered.state, Verified);
    assert_ne!(recovered.id, verified.id);
    assert_ne!(recovered.id, withdrawn.id);
    assert!(recovered.since_ms > 0);
    samples.insert("recovered-file.json", fs::read(&f.file).unwrap());
    samples.insert("recovered-status.json", f.status().await);

    files::replace_json(&f.file, &verified).unwrap();
    samples.insert("restored-file-before.json", fs::read(&f.file).unwrap());
    assert_eq!(f.durable().trust, recovered);
    f.boot();
    let repaired = f.public();
    assert_eq!(repaired.state, Verified);
    assert_ne!(repaired.id, verified.id);
    assert_ne!(repaired.id, recovered.id);
    samples.insert("restored-file-after.json", fs::read(&f.file).unwrap());
    samples.insert("restored-status.json", f.status().await);

    manager.verified(&f.store, 2, true).unwrap();
    assert_eq!(f.public(), repaired);
    let pending_proof = f.status().await;
    let value: Value = serde_json::from_slice(&pending_proof).unwrap();
    assert_eq!(value["trust"]["proof_pending"], true);
    assert_eq!(value["trust"]["state"], "verified");
    samples.insert("proof-pending-status.json", pending_proof);

    let upgraded = Fixture::new();
    upgraded.install(1);
    upgraded.boot();
    let upgrade = upgraded.public();
    assert_eq!(upgrade.state, Verified);
    assert_eq!(upgrade.since_ms, 0);
    samples.insert("upgraded-file.json", fs::read(&upgraded.file).unwrap());
    samples.insert("upgraded-status.json", upgraded.status().await);
    check_or_write_samples(samples);
}

fn check_or_write_samples(samples: BTreeMap<&str, Vec<u8>>) {
    let dest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/catalog-trust-v1");
    let update = std::env::var_os("UPDATE_CATALOG_TRUST_VECTORS").is_some();
    let mut sums = String::new();
    for (name, bytes) in samples {
        let path = dest.join(name);
        let bytes = if update {
            let mut bytes = bytes;
            if !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            fs::write(&path, &bytes).unwrap();
            bytes
        } else {
            let stored =
                fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            // The producer uses real random ids and timestamps. Compare the
            // stable fields and their shape; the live tests above check identity.
            let mut sample = sample_trust_fields(serde_json::from_slice(&stored).unwrap());
            let mut live = sample_trust_fields(serde_json::from_slice(&bytes).unwrap());
            for value in [&mut sample, &mut live] {
                for pointer in [
                    "/id",
                    "/trust_id",
                    "/trust/id",
                    "/detail/trust/id",
                    "/since_ms",
                    "/trust/since_ms",
                    "/detail/trust/since_ms",
                ] {
                    if let Some(field) = value.pointer_mut(pointer) {
                        if field.as_i64().is_some_and(|n| n > 0) || field.is_string() {
                            *field = json!("varies");
                        }
                    }
                }
            }
            assert_eq!(sample, live, "sample {name}");
            stored
        };
        use std::fmt::Write as _;
        writeln!(sums, "{:x}  {name}", Sha256::digest(&bytes)).unwrap();
    }
    if update {
        fs::write(dest.join("SHA256SUMS"), sums).unwrap();
    } else {
        assert_eq!(fs::read_to_string(dest.join("SHA256SUMS")).unwrap(), sums);
    }
}

fn sample_trust_fields(reply: Value) -> Value {
    // The full bytes are useful for consumers, but adding a catalog fact must
    // not require regenerating a sample of the trust envelope.
    if let Some(trust) = reply.get("trust") {
        json!({"trust": trust})
    } else if let Some(id) = reply.get("trust_id") {
        json!({"trust_id": id})
    } else {
        reply
    }
}
