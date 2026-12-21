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
            .initialize(self.file.clone(), &self.store, 3_000)
            .unwrap();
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
            .withdraw(&self.store, 1, "fixture signer withdrawn", || Ok(()))
            .unwrap();
    }
}

fn success(outcome: HandlerOutcome) -> Vec<u8> {
    let HandlerOutcome::Response(bytes) = outcome else {
        panic!("expected a reply, got {outcome:?}")
    };
    bytes
}

#[test]
fn catalog_trust_withdrawal_crash_leaves_the_file_ahead_of_the_record() {
    let f = Fixture::new();
    f.install(1);
    f.boot();
    let manager = &f.signals.catalog_trust;
    let before = f.public();
    let version = f.store.catalog_version().unwrap();
    manager
        .withdraw(&f.store, 1, "interrupted withdrawal", || {
            let file = f.public();
            assert_eq!(file.state, Withdrawn);
            assert_ne!(file.id, before.id);
            assert_eq!(f.durable().trust, before);
            assert_eq!(f.store.catalog_version().unwrap(), version);
            assert!(manager.next_event().is_none());
            Err(io::Error::other("crash before committing withdrawal"))
        })
        .unwrap_err();

    let withdrawn = f.public();
    let restarted = TrustManager::default();
    restarted
        .initialize(f.file.clone(), &f.store, 4_000)
        .unwrap();
    assert_eq!(
        f.public(),
        withdrawn,
        "startup must not undo the withdrawal"
    );
    assert_eq!(
        f.durable().trust,
        withdrawn,
        "startup completes the durable withdrawal"
    );
}

#[test]
fn catalog_trust_recovery_crash_leaves_public_and_durable_state_withdrawn() {
    let f = Fixture::new();
    f.install(1);
    f.boot();
    f.withdraw();
    let manager = &f.signals.catalog_trust;
    manager.event_published();
    let withdrawn = f.public();
    manager
        .recover(&f.store, 2, || {
            f.install(2);
            assert_eq!(f.public(), withdrawn);
            assert_eq!(f.durable().trust, withdrawn);
            assert!(manager.next_event().is_none());
            Err(io::Error::other("crash after committing verified catalog"))
        })
        .unwrap_err();
    assert_eq!(f.store.latest_store_release().unwrap().unwrap().release, 2);
    assert_eq!(f.public(), withdrawn);
    let restarted = TrustManager::default();
    restarted
        .initialize(f.file.clone(), &f.store, 4_000)
        .unwrap();
    assert_eq!(restarted.snapshot().unwrap().trust, withdrawn);
}

#[test]
fn catalog_trust_startup_rejects_a_verified_file_with_a_withdrawn_record() {
    let f = Fixture::new();
    f.install(1);
    f.boot();
    let stale_verified = f.public();
    f.withdraw();
    let durable_withdrawn = f.durable().trust;
    write_json(&f.file, &stale_verified).unwrap();

    let restarted = TrustManager::default();
    restarted
        .initialize(f.file.clone(), &f.store, 4_000)
        .unwrap();
    let repaired = f.public();
    assert_eq!(repaired.state, Withdrawn);
    assert_eq!(repaired.reason, durable_withdrawn.reason);
    assert_ne!(repaired.id, durable_withdrawn.id);
    assert_ne!(repaired.id, stale_verified.id);
    assert_eq!(f.durable().trust, repaired);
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
        .initialize(f.file.clone(), &f.store, 4_000)
        .unwrap();
    assert_ne!(f.public().id, original.id);
    assert_eq!(f.public().state, Verified);
    assert_eq!(f.public().since_ms, 4_000);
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
                    let read: CatalogTrust = read_json(&f.file).unwrap();
                    assert!(read == a || read == b, "a reader saw a partial replacement");
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                }
            });
        }
        start.wait();
        let result =
            (0..32).try_for_each(|i| write_json(&f.file, if i % 2 == 0 { &b } else { &a }));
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

    let f = Fixture::new();
    f.install(1);
    f.boot();
    let old_version = f.store.catalog_version().unwrap();
    f.withdraw();
    let withdrawn = f.public();
    f.signals
        .catalog_trust
        .recover(&f.store, 2, || {
            f.install(2);
            Ok(())
        })
        .unwrap();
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

    manager
        .recover(&f.store, 2, || {
            f.install(3);
            Ok(())
        })
        .unwrap();
    let recovered = f.public();
    assert_eq!(recovered.state, Verified);
    assert_ne!(recovered.id, verified.id);
    assert_ne!(recovered.id, withdrawn.id);
    assert!(recovered.since_ms > 0);
    samples.insert("recovered-file.json", fs::read(&f.file).unwrap());
    samples.insert("recovered-status.json", f.status().await);

    write_json(&f.file, &verified).unwrap();
    samples.insert("restored-file-before.json", fs::read(&f.file).unwrap());
    assert_eq!(f.durable().trust, recovered);
    f.boot();
    let repaired = f.public();
    assert_eq!(repaired.state, Verified);
    assert_ne!(repaired.id, verified.id);
    assert_ne!(repaired.id, recovered.id);
    samples.insert("restored-file-after.json", fs::read(&f.file).unwrap());
    samples.insert("restored-status.json", f.status().await);

    manager.set_proof_pending(true).unwrap();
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
