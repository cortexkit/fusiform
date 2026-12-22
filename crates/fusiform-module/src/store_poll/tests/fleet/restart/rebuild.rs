//! A stored catalog that does not match its verified releases is rebuilt from
//! them, unless the signed files would bring back an older catalog.

use fusiform_store::REPLACED_STORE_FILE;

use super::*;

const FORGE_ERA: &str = "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, \
    boundary_at_ms, boundary_kind) VALUES ('models.dev','zeta','mini','rate.input','1',5,'asserted')";

fn execute(store: &CatalogStore, sql: &str) {
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.execute_batch(sql).unwrap();
}

fn number(store: &CatalogStore, sql: &str) -> i64 {
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn price(store: &CatalogStore) -> i64 {
    number(store, "SELECT minor_units FROM plan_price_era WHERE id = 1")
}

fn trust_file(store: &CatalogStore) -> Vec<u8> {
    std::fs::read(trust::file(store)).unwrap()
}

fn kept_copy(store: &CatalogStore) -> std::path::PathBuf {
    store.path().with_file_name(REPLACED_STORE_FILE)
}

#[tokio::test]
async fn fleet_rebuild_repairs_every_kind_of_change_offline_and_reports_it() {
    let changes = [
        ("UPDATE plan_price_era SET minor_units = 1 WHERE id = 1", "stored plan_price_era"),
        (FORGE_ERA, "stored era"),
        ("DELETE FROM era WHERE id = (SELECT MAX(id) FROM era)", "stored era"),
        ("UPDATE store_release SET state_hash = replace(hex(zeroblob(32)), '0', 'x') WHERE release = 2", "release 2"),
        ("UPDATE store_release SET curation_hash = replace(hex(zeroblob(32)), '0', 'x') WHERE release = 1", "release 1"),
        ("DELETE FROM store_release WHERE release = 1", "release 1"),
        (
            "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
             boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, \
             correction_reason) VALUES ('models.dev','zeta','mini','model.name','\"Forged\"',\
             1900000000000,'corrected','[]',1,2,'x')",
            "does not repeat the signed value",
        ),
        (
            "INSERT INTO observation (source, observed_at_ms, outcome) \
             VALUES ('models.dev', 5, 'changed')",
            "claims to have changed facts",
        ),
    ];
    for (change, reason) in changes {
        let module = Module::new().await;
        let (trust, version) = (
            trust_file(&module.store),
            module.store.catalog_version().unwrap(),
        );
        let proven = module.vault.record();
        module.go_offline();
        let mut module = module.restart(|store| execute(store, change));
        assert!(!module.tick().await, "the poll itself has no network");
        module.assert_serves().await;
        assert_eq!(price(&module.store), 2000, "{change}");
        assert_eq!(module.requested(), [LIST], "{change}");
        assert!(
            module.store.catalog_version().unwrap() > version,
            "{change}"
        );
        assert_eq!(trust_file(&module.store), trust, "{change}");
        // The same rows as before, so the same record.
        assert_eq!(module.vault.record(), proven, "{change}");

        let fault = module.fault().expect("a reported fault");
        assert!(fault.contains(reason), "{fault}");
        assert!(fault.contains("rebuilt 1 time, last 20"), "{fault}");
        let health = crate::health::report(&module.signals, crate::route::now_ms());
        assert_eq!(health.status, HealthStatus::Degraded);
        assert!(health.detail.unwrap().contains("rebuilt 1 time"));
        assert_eq!(module.signals.store_quick_check().unwrap().result, "ok");
        assert!(kept_copy(&module.store).exists(), "{change}");

        // The next start finds nothing wrong.
        let mut module = module.restart(forget_local_files);
        assert!(!module.tick().await);
        module.assert_serves().await;
        assert!(module.fault().is_none(), "{change}");
    }
}

#[tokio::test]
async fn fleet_rebuild_keeps_what_was_set_on_this_computer() {
    let mut module = Module::new().await;
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    assert!(module.tick().await);
    let changed_at = module.fixture.snapshot.envelope.upstream_observed_at_ms;
    correct_model_name(&module.store, changed_at);
    module
        .store
        .append_override_mark("zeta/mini", Some(true), "mine", 7)
        .unwrap();
    let marked = number(&module.store, "SELECT MAX(id) FROM observation");
    module
        .store
        .mark_observation_artifact(marked, "mine", fusiform_core::Timestamp(8))
        .unwrap();
    module.go_offline();
    let mut module = module.restart(change_price);
    assert!(!module.tick().await);
    module.assert_serves().await;
    assert_eq!(price(&module.store), 2000);
    for sql in [
        "SELECT count(*) FROM override_mark_era WHERE reason = 'mine'",
        "SELECT count(*) FROM observation_artifact_event WHERE reason = 'mine'",
        "SELECT count(*) FROM era WHERE correction_reason = 'fixture defect'",
    ] {
        assert_eq!(number(&module.store, sql), 1, "{sql}");
    }
    // The store still accepts writes through the handle that was open.
    module
        .store
        .append_override_mark("zeta/mini", None, "later", 9)
        .unwrap();

    // Updates continue on the rebuilt rows.
    let fixture = &mut module.fixture;
    fixture.next(KID, None);
    fixture.head(2, KID);
    let mut module = module.restart(|_| {});
    module.fixture.list(1, false, None);
    let _ = module.tick().await;
    module.assert_serves().await;
}

#[tokio::test]
async fn fleet_rebuild_for_another_storage_version_is_no_fault() {
    let module = Module::new().await;
    module
        .vault
        .change(|record| record["storage_version"] = json!(STORAGE_VERSION + 1));
    module.go_offline();
    let mut module = module.restart(change_price);
    assert!(!module.tick().await);
    module.assert_serves().await;
    assert_eq!(price(&module.store), 2000);
    assert!(module.fault().is_none());
    assert!(!kept_copy(&module.store).exists());
    assert_eq!(module.vault.record()["storage_version"], STORAGE_VERSION);

    // It did not count either.
    let mut module = module.restart(change_price);
    assert!(!module.tick().await);
    let fault = module.fault().expect("a fault");
    assert!(fault.contains("rebuilt 1 time"), "{fault}");
}

#[tokio::test]
async fn fleet_rebuild_counts_faults_and_keeps_one_old_database() {
    let mut module = Module::new().await;
    module.go_offline();
    for (times, amount) in [("1 time,", 1), ("2 times,", 2), ("3 times,", 3)] {
        module = module.restart(|store| {
            let sql = format!("UPDATE plan_price_era SET minor_units = {amount} WHERE id = 1");
            execute(store, &sql);
        });
        assert!(!module.tick().await);
        let fault = module.fault().expect("a fault");
        assert!(fault.contains(&format!("rebuilt {times}")), "{fault}");
        let kept = rusqlite::Connection::open(kept_copy(&module.store)).unwrap();
        let old: i64 = kept
            .query_row(
                "SELECT minor_units FROM plan_price_era WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old, amount, "the newest replaced database");
    }
}

#[tokio::test]
async fn fleet_rebuild_never_brings_back_an_older_release() {
    let mut module = Module::new().await;
    let older = tempfile::tempdir().unwrap();
    let copy = older.path().join("store.db");
    execute(
        &module.store,
        &format!("VACUUM INTO '{}'", copy.to_str().unwrap()),
    );
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    assert!(module.tick().await);
    assert_eq!(module.vault.record()["floor"]["release"], 3);

    // The store and its files go back to release 2, and a row is changed.
    let online = module.fixture.replies.lock().unwrap().clone();
    module.go_offline();
    let module = module.restart(|store| {
        let _ = std::fs::remove_file(
            store
                .path()
                .with_file_name("signed-archive")
                .join("v1/releases/3.gz"),
        );
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", store.path().display()));
        }
    });
    let path = module.store.path().to_owned();
    let mut module = {
        let Module {
            fixture,
            dir,
            vault,
            store,
            poller,
            signals,
        } = module;
        drop((poller, signals, store));
        std::fs::copy(&copy, &path).unwrap();
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        let module = Module::start(fixture, dir, vault);
        change_price(&module.store);
        module
    };
    assert_eq!(
        module
            .store
            .latest_store_release()
            .unwrap()
            .unwrap()
            .release,
        2
    );
    assert!(!module.tick().await);
    module.assert_unavailable("waiting for proof").await;
    assert_eq!(price(&module.store), 1, "nothing was replaced");
    assert!(!kept_copy(&module.store).exists());

    *module.fixture.replies.lock().unwrap() = online;
    assert!(module.tick().await);
    module.assert_serves().await;
    assert_eq!(module.signals.store_applied_release(), Some(3));
    assert_eq!(price(&module.store), 2000);
    assert!(module.fault().unwrap().contains("rebuilt 1 time"));
}

#[tokio::test]
async fn fleet_rebuild_needs_the_newest_accepted_key_list() {
    let module = Module::new().await;
    module.vault.change(|record| record["list_seq"] = json!(2));
    let mut module = module.restart(change_price);
    assert!(!module.tick().await);
    module.assert_unavailable("this computer accepted 2").await;
    assert_eq!(price(&module.store), 1, "nothing was replaced");

    module.fixture.list(2, false, None);
    assert!(module.tick().await);
    module.assert_serves().await;
    assert_eq!(price(&module.store), 2000);
}

#[tokio::test]
async fn fleet_rebuild_needs_verified_files() {
    let module = Module::new().await;
    let copy = day_copy(&module.fixture, "/v1/history/base.json").replace(".json", ".gz");
    module.go_offline();
    let mut module = module.restart(|store| {
        change_price(store);
        let base = store.path().with_file_name("signed-archive").join(copy);
        std::fs::write(base, b"damaged").unwrap();
    });
    assert!(!module.tick().await);
    module.assert_unavailable("waiting for proof").await;
    assert_eq!(price(&module.store), 1, "nothing was replaced");
    assert!(module.fault().is_some());
}

#[tokio::test]
async fn fleet_rebuild_is_no_fault_only_when_the_vault_never_had_a_record() {
    let count = |store: &CatalogStore| store.path().with_file_name("catalog-rebuilds.json");
    let module = Module::new().await;
    module.vault.0.lock().unwrap().item = None;
    module.go_offline();
    let mut module = module.restart(change_price);
    assert!(!module.tick().await);
    module.assert_serves().await;
    assert_eq!(price(&module.store), 2000);
    assert!(module.fault().is_none(), "{:?}", module.fault());
    assert!(kept_copy(&module.store).exists());
    assert!(!count(&module.store).exists());
    assert_eq!(module.vault.record()["floor"]["release"], 2);

    // No answer, a damaged item or an unreadable record is no such proof.
    for outage in [
        Some(Outage::Unreachable),
        Some(Outage::Refused),
        Some(Outage::Code("corrupt", "permanent")),
        None,
    ] {
        let module = Module::new().await;
        module.vault.outage(outage);
        module.vault.0.lock().unwrap().item = Some((1, b"not a record".to_vec()));
        module.go_offline();
        let mut module = module.restart(change_price);
        assert!(!module.tick().await);
        module.assert_serves().await;
        let fault = module.fault().expect("a reported fault");
        assert!(fault.contains("rebuilt 1 time"), "{fault}");
        assert!(count(&module.store).exists());
    }
}

impl Module {
    /// Like `restart`, for changes that need the database to be closed.
    fn restart_closed(self, while_stopped: impl FnOnce(&std::path::Path)) -> Self {
        let Self {
            fixture,
            dir,
            vault,
            store,
            poller,
            signals,
        } = self;
        let path = store.path().to_owned();
        drop((poller, signals, store));
        while_stopped(&path);
        Self::start(fixture, dir, vault)
    }
}

/// A clock and a disk size that the test sets.
#[derive(Clone)]
struct TestMachine {
    now: Arc<Mutex<std::time::Instant>>,
    free: Arc<std::sync::atomic::AtomicU64>,
}

impl TestMachine {
    fn install(module: &mut Module, free: u64) -> Self {
        let machine = Self {
            now: Arc::new(Mutex::new(std::time::Instant::now())),
            free: Arc::new(free.into()),
        };
        let (clock, disk) = (machine.now.clone(), machine.free.clone());
        module.poller.machine = super::super::super::super::rebuild::Machine {
            now: Arc::new(move || *clock.lock().unwrap()),
            free_space: Arc::new(move |_| Some(disk.load(std::sync::atomic::Ordering::Relaxed))),
        };
        machine
    }

    fn pass(&self, minutes: u64) {
        *self.now.lock().unwrap() += Duration::from_secs(minutes * 60);
    }
}

#[tokio::test]
async fn fleet_rebuild_that_fails_is_tried_after_ten_minutes_then_hourly() {
    let module = Module::new().await;
    module.go_offline();
    // The swap refuses a database with another page size every time.
    let mut module = module.restart_closed(|path| {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(
            "UPDATE plan_price_era SET minor_units = 1 WHERE id = 1; \
             PRAGMA journal_mode = DELETE; PRAGMA page_size = 8192; VACUUM;",
        )
        .unwrap();
    });
    let machine = TestMachine::install(&mut module, u64::MAX);
    for (minutes, tries) in [(0, 1), (9, 1), (1, 2), (59, 2), (1, 3), (59, 3), (1, 4)] {
        machine.pass(minutes);
        assert!(!module.tick().await);
        assert_eq!(module.poller.retry.failures, tries);
        module.assert_unavailable("page size is 8192").await;
        let fault = module.fault().expect("the reason");
        assert!(fault.contains("page size is 8192"), "{fault}");
        assert!(fault.contains("the next try is at 20"), "{fault}");
        let health = crate::health::report(&module.signals, crate::route::now_ms());
        assert_eq!(health.status, HealthStatus::Degraded);
        assert!(health.detail.unwrap().contains("page size is 8192"));
    }
    assert_eq!(price(&module.store), 1, "nothing was replaced");
}

#[tokio::test]
async fn fleet_rebuild_waits_for_disk_space_without_repeating_the_check() {
    let module = Module::new().await;
    module.go_offline();
    let mut module = module.restart(change_price);
    let machine = TestMachine::install(&mut module, 4096);
    assert!(!module.tick().await);
    module.assert_unavailable("bytes of free disk space").await;
    let fault = module.fault().expect("the reason");
    assert!(fault.contains(" bytes are free"), "{fault}");

    // Due, but there is still no room.
    for _ in 0..3 {
        machine.pass(10);
        assert!(!module.tick().await);
        assert_eq!(module.poller.retry.failures, 1);
        module.assert_unavailable("bytes of free disk space").await;
    }
    machine
        .free
        .store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
    assert!(!module.tick().await, "the poll itself has no network");
    module.assert_serves().await;
    assert_eq!(price(&module.store), 2000);
    let fault = module.fault().expect("a reported fault");
    assert!(fault.contains("rebuilt 1 time,"), "{fault}");
}

/// Copy the database as it is now, for a later restore.
fn backup(store: &CatalogStore) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("store.db");
    execute(store, &format!("VACUUM INTO '{}'", copy.to_str().unwrap()));
    (dir, copy)
}

fn restore(copy: &std::path::Path, path: &std::path::Path) {
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    std::fs::copy(copy, path).unwrap();
}

/// The first key signs releases 3 and 4, and the vault records release 4. Then
/// the store goes back to release 2 with a changed row, the first key is closed
/// at release 2, and another key publishes its own release 3.
async fn closed_after_a_restore(compromised: bool, signers_known: bool) -> Module {
    use super::super::two_versions::version;

    let mut module = Module::new().await;
    let (_dir, copy) = backup(&module.store);
    let before = module.fixture.snapshot.clone();
    let cutoff = module.fixture.cutoff_two();
    for _ in 0..2 {
        module.fixture.next(KID, None);
    }
    module.fixture.head(2, KID);
    assert!(module.tick().await);
    assert_eq!(module.vault.record()["floor"]["release"], 4);

    if compromised {
        module.fixture.compromised_list(cutoff);
    } else {
        module.fixture.list(2, true, Some(cutoff));
    }
    version(&before, "Approved", NEW).publish(&mut module.fixture);
    let module = module.restart(|store| {
        forget_local_files(store);
        if !signers_known {
            std::fs::remove_file(super::super::trust::signer_record(store)).unwrap();
        }
    });
    module.restart_closed(|path| {
        restore(&copy, path);
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute("UPDATE plan_price_era SET minor_units = 1 WHERE id = 1", [])
            .unwrap();
    })
}

#[tokio::test]
async fn fleet_rebuild_ignores_recorded_releases_that_the_list_refuses() {
    for (compromised, signers_known) in [(true, true), (false, true), (true, false)] {
        let mut module = closed_after_a_restore(compromised, signers_known).await;
        assert!(
            module.tick().await,
            "{compromised} {signers_known}: {:?}",
            module.signals.store_poll_issue()
        );
        module.assert_serves().await;
        assert_eq!(module.signals.store_applied_release(), Some(3));
        assert_eq!(price(&module.store), 2000);
        assert_eq!(module.vault.record()["floor"]["release"], 3);
    }

    // Nobody suspects a retired key, so an unknown signer still counts.
    let mut module = closed_after_a_restore(false, false).await;
    assert!(!module.tick().await);
    module.assert_unavailable("had applied release 4").await;
    assert_eq!(price(&module.store), 1, "nothing was replaced");
}

#[tokio::test]
async fn fleet_rebuild_ignores_an_applied_release_of_an_unknown_signer_after_a_compromise() {
    use super::super::two_versions::{names, version};

    let mut module = Module::new().await;
    let before = module.fixture.snapshot.clone();
    let cutoff = module.fixture.cutoff_two();
    for _ in 0..2 {
        module.fixture.next(KID, None);
    }
    module.fixture.head(2, KID);
    assert!(module.tick().await);

    module.fixture.compromised_list(cutoff);
    version(&before, "Approved", NEW).publish(&mut module.fixture);
    let mut module = module.restart(|store| {
        forget_local_files(store);
        std::fs::remove_file(super::super::trust::signer_record(store)).unwrap();
    });
    assert!(
        module.tick().await,
        "{:?}",
        module.signals.store_poll_issue()
    );
    module.assert_serves().await;
    assert_eq!(module.signals.store_applied_release(), Some(3));
    assert_eq!(names(&module.store).last().unwrap(), "\"Approved\"");
}
