//! What a restarted module may serve at once, and when it installs the published
//! catalog again instead.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use fusiform_protocol::refusal::CODE_UNAVAILABLE;
use fusiform_store::{REPLACED_STORE_FILE, STORAGE_VERSION};

use crate::{
    catalog_bus::{run_publisher, EventPublisher},
    files::faults::{Fault, Watch},
    health::{self, FAILURE_STREAK_DEGRADED},
};

use super::{
    super::super::{
        install::{written_reader_revision, READER_REVISION_FILE},
        KeyListError, KeyListReply, KeyListRoute,
    },
    damaged::Backup,
    module::{change_price, number, price, Outage, READ, STATE, STORE, TRUST},
    *,
};

async fn module() -> Module {
    Module::new(Fixture::new(KID, KID).with_base_plan_price()).await
}

/// Publish one more release.
fn publish_next(module: &mut Module) {
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
}

#[tokio::test]
async fn fleet_restart_serves_from_the_vault_record_without_a_network() {
    let module = module().await;
    let file = std::fs::read(module.trust_file()).unwrap();
    module.go_offline();
    let mut module = module.restart(|_| {});
    module.assert_unavailable("waiting for proof").await;
    // The poll itself fails without a network. The stored catalog is served.
    assert!(!module.tick().await);
    module.assert_served(2).await;
    assert_eq!(module.requested(), [LIST]);
    assert_eq!(module.vault.take_calls(), ["module_secret.get"]);
    assert!(module.fault().is_none());
    assert_eq!(std::fs::read(module.trust_file()).unwrap(), file);
}

#[tokio::test]
async fn fleet_restart_waits_for_the_vault_and_changes_nothing_meanwhile() {
    for outage in [
        Outage::Unreachable,
        Outage::Code("vault_locked", "transient"),
    ] {
        let module = module().await;
        let file = std::fs::read(module.trust_file()).unwrap();
        let locked = matches!(outage, Outage::Code(..));
        let (summary, code, group) = if locked {
            (
                "The Credential Vault is locked",
                "vault_locked",
                cortexkit_causes::Group::VAULT_LOCKED,
            )
        } else {
            (
                "Model Catalog is waiting for the Credential Vault.",
                "vault_not_answering",
                cortexkit_causes::Group::WAIT,
            )
        };
        module.vault.outage(Some(outage));
        let mut module = module.restart(|_| {});
        for _ in 0..2 {
            assert!(!module.tick().await);
            module.assert(Verified, false, Reads::Unavailable).await;
            module.assert_unavailable("waiting for the vault").await;
            assert_eq!(std::fs::read(module.trust_file()).unwrap(), file);
            assert!(module.requested().is_empty());
            assert_eq!(module.signals.vault_is_locked(), locked);
            let now = crate::route::now_ms();
            let report = health::report(&module.signals, now);
            assert_eq!(report.status, HealthStatus::Degraded);
            assert!(report.summary.as_deref().unwrap().starts_with(summary));
            let causes = health::causes(&module.signals, now).unwrap();
            assert_eq!(causes.first().code, code);
            assert_eq!(causes.first().group, cortexkit_causes::Group::from(group));
            let kind = module.signals.store_poll_failure_kind().unwrap();
            assert_eq!(kind.code(), "vault");
            if locked {
                assert!(causes
                    .as_slice()
                    .iter()
                    .all(|cause| cause.code != "vault_not_answering"));
            }
        }
        module.vault.outage(None);
        module.go_offline();
        assert!(!module.tick().await);
        module.assert_served(2).await;
        assert!(!module.signals.vault_is_locked());
    }
}

struct PausedKeyList(tokio::sync::Notify);

#[async_trait::async_trait]
impl KeyListRoute for PausedKeyList {
    async fn get(&self, _: bool) -> Result<KeyListReply, KeyListError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn fleet_restart_clears_the_vault_failure_before_the_poll_finishes() {
    for outage in [
        Outage::Unreachable,
        Outage::Code("vault_locked", "transient"),
    ] {
        assert_vault_failure_clears_during_poll(outage).await;
    }
}

async fn assert_vault_failure_clears_during_poll(outage: Outage) {
    let module = module().await;
    module.vault.outage(Some(outage));
    let mut module = module.restart(|_| {});
    for _ in 0..FAILURE_STREAK_DEGRADED {
        assert!(!module.tick().await);
    }
    let signals = &module.signals;
    assert_eq!(signals.store_poll_failures(), FAILURE_STREAK_DEGRADED);
    assert_eq!(
        health::report(signals, crate::route::now_ms()).status,
        HealthStatus::Degraded
    );

    module.vault.outage(None);
    let route = Arc::new(PausedKeyList(tokio::sync::Notify::new()));
    module.poller.use_daemon_lists(route.clone());
    let observe = async {
        // The stored catalog is checked before the daemon is asked for its list.
        route.0.notified().await;
        assert_catalog_serves(&module.store, signals).await;
        let now = crate::route::now_ms();
        assert_eq!(signals.store_head_check_age_ms(now), None);
        // Isolate the failure streak from the independent wait for a head check.
        signals.store_head_checked(now);
        let report = health::report(signals, now);
        assert_eq!(
            report.status,
            HealthStatus::Ok,
            "{outage:?}: {:?}",
            report.detail
        );
        let metrics = report.metrics.unwrap();
        assert!(metrics["process_store_poll_error"].is_null());
        assert_eq!(metrics["process_store_poll_failures"], 0);
    };
    tokio::select! {
        _ = module.poller.poll_tick(&module.store, signals) => panic!("the poll finished"),
        () = observe => {},
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("the poll did not reach the daemon"),
    }
}

/// A reader that asks for the catalog the moment it is woken.
struct FastReader {
    store: Arc<CatalogStore>,
    signals: Arc<Signals>,
    wakes: tokio::sync::mpsc::UnboundedSender<Wake>,
}

/// The event, and what the reader got.
type Wake = (String, HandlerOutcome);

#[async_trait::async_trait]
impl EventPublisher for FastReader {
    async fn publish(
        &mut self,
        event: &str,
        _msg_id: &str,
        _body: Vec<u8>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let read = request(&self.store, &self.signals, READ).await;
        let _ = self.wakes.send((event.into(), read));
        Ok(())
    }
}

struct Wakes(
    tokio::sync::mpsc::UnboundedReceiver<Wake>,
    tokio::task::JoinHandle<()>,
);

impl Wakes {
    fn of(module: &Module) -> Self {
        let (store, signals) = (Arc::clone(&module.store), Arc::clone(&module.signals));
        let (wakes, received) = tokio::sync::mpsc::unbounded_channel();
        let reader = FastReader {
            store: Arc::clone(&store),
            signals: Arc::clone(&signals),
            wakes,
        };
        let publisher = tokio::spawn(run_publisher(store, signals, reader));
        Self(received, publisher)
    }

    async fn next(&mut self) -> Wake {
        // Well before the next scheduled check.
        let wake = tokio::time::timeout(Duration::from_secs(20), self.0.recv()).await;
        wake.expect("a wake").expect("the publisher runs")
    }
}

impl Drop for Wakes {
    fn drop(&mut self) {
        self.1.abort();
    }
}

#[tokio::test]
async fn fleet_restart_wakes_readers_when_reads_open_and_not_before() {
    let module = module().await;
    module.vault.outage(Some(Outage::Unreachable));
    let mut module = module.restart(|_| {});
    let version = module.store.catalog_version().unwrap();
    let mut wakes = Wakes::of(&module);
    assert!(!module.tick().await);
    tokio::time::sleep(Duration::from_millis(50)).await;
    if let Ok(early) = wakes.0.try_recv() {
        panic!("woken while reads wait: {early:?}");
    }

    module.vault.outage(None);
    module.go_offline();
    assert!(!module.tick().await);
    // No write can have woken the publisher.
    assert_eq!(module.store.catalog_version().unwrap(), version);
    let (event, read) = wakes.next().await;
    assert_eq!(event, "catalog_changed");
    assert!(matches!(read, HandlerOutcome::Response(_)), "{read:?}");
}

/// The stored rows are not the proven ones, so reads never open here.
#[tokio::test]
async fn fleet_restart_announces_a_withdrawal_while_reads_wait() {
    let module = module().await;
    module.fixture.list(2, true, None);
    let mut module = module.restart(change_price);
    let mut wakes = Wakes::of(&module);
    assert!(!module.tick().await);
    module.assert(Withdrawn, false, Reads::Withdrawn).await;
    let mut events = BTreeSet::new();
    while events.len() < 2 {
        let (event, read) = wakes.next().await;
        assert!(
            matches!(&read, HandlerOutcome::ErrorWithDetail { code, .. } if code == CODE_CATALOG_WITHDRAWN),
            "{event}: {read:?}"
        );
        events.insert(event);
    }
    let both = ["catalog_changed", "catalog_trust"].map(str::to_owned);
    assert_eq!(events, BTreeSet::from(both));
}

/// The catalog is trusted again a moment before its reads open.
#[tokio::test]
async fn fleet_recovery_wakes_readers_when_reads_open_again() {
    let mut module = module().await;
    let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
    module.fixture.compromised_list(cutoff);
    assert!(!module.tick().await);
    module.assert(Withdrawn, true, Reads::Withdrawn).await;
    let mut wakes = Wakes::of(&module);

    module.fixture.head(3, NEW);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    loop {
        let (event, read) = wakes.next().await;
        if event != "catalog_changed" {
            continue;
        }
        match read {
            HandlerOutcome::Response(_) => break,
            // A wake sent while the catalog is withdrawn can be read a moment later,
            // when it is trusted again but reads aren't open yet. A wake that reads
            // must still follow, or `next` times out.
            HandlerOutcome::ErrorWithDetail { code, .. }
                if code == CODE_CATALOG_WITHDRAWN || code == CODE_UNAVAILABLE => {}
            other => panic!("woken with an unexpected reply: {other:?}"),
        }
    }
}

/// The vault is another program, which restarts now and then.
#[tokio::test]
async fn fleet_update_waits_for_the_vault_while_the_catalog_is_served() {
    let mut module = module().await;
    module.vault.outage(Some(Outage::Unreachable));
    assert!(module.tick().await);
    publish_next(&mut module);
    for _ in 0..2 {
        assert!(!module.tick().await);
        assert!(module.issue().contains("the vault did not take the record"));
        module.assert_served(2).await;
    }
    module.vault.outage(None);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    assert_eq!(module.vault.release(), 3);
    assert_eq!(module.installations(), 1);

    // Another version of the item is read once before it is replaced.
    module.vault.set(module.vault.bytes());
    publish_next(&mut module);
    assert!(!module.tick().await);
    module.assert_served(3).await;
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(4).await;
}

/// The first try learns that the vault does not answer. After it, the same releases
/// are not replayed again, and the stored rows are not digested again.
#[tokio::test]
async fn fleet_update_is_replayed_once_for_each_head_while_the_vault_is_away() {
    let mut module = module().await;
    module.vault.outage(Some(Outage::Unreachable));
    let fetched = |module: &Module, release: u64| {
        let path = format!("/v1/releases/{release}");
        module.requested().contains(&path)
    };
    for release in [3, 4] {
        publish_next(&mut module);
        for poll in 0..3 {
            let watch = Watch::new(module.dir.path(), None);
            assert!(!module.tick().await);
            let issue = module.issue();
            assert!(issue.contains("did not take the record"), "{issue}");
            module.assert_served(2).await;
            assert_eq!(fetched(&module, release), poll == 0, "{release}: {poll}");
            let digests = watch
                .seen()
                .iter()
                .filter(|at| *at == "read store.db")
                .count();
            // Only a commit that failed leaves a doubt about the rows.
            assert_eq!(digests, usize::from((release, poll) == (3, 0)));
        }
    }
    module.vault.outage(None);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(4).await;
    assert_eq!(module.vault.release(), 4);
    assert_eq!(module.installations(), 1);

    // A key list that retires the signer of the stored catalog still counts at once.
    module.vault.outage(Some(Outage::Unreachable));
    publish_next(&mut module);
    for _ in 0..2 {
        assert!(!module.tick().await);
    }
    module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    module.assert_reads(Reads::Withdrawn).await;
}

/// The stored rows were never recorded, or by a build that this one cannot read.
/// That is an ordinary first start.
#[tokio::test]
async fn fleet_restart_without_a_readable_record_installs_once_without_a_fault() {
    type Change = fn(&mut Value);
    let changes: [Option<Change>; 4] = [
        None,
        Some(|record| record["format"] = json!("later/v9")),
        Some(|record| record["extra"] = json!(1)),
        Some(|record| {
            record["applied"]["storage_version"] = json!(STORAGE_VERSION + 1);
            record["applied"]["fingerprint"] = json!("0".repeat(64));
        }),
    ];
    for change in changes {
        let module = module().await;
        let (file, proven) = (module.public(), module.vault.entry());
        let mut readable = false;
        match change {
            Some(change) => {
                module.vault.change(change);
                readable = module.vault.record()["format"] == proven_format();
                readable &= module.vault.record()["extra"] == Value::Null;
            }
            None => module.vault.set(None),
        }
        let online = module.go_offline();
        let mut module = module.restart(|_| {});
        assert!(!module.tick().await);
        module.assert(Verified, false, Reads::Unavailable).await;
        assert!(module.fault().is_none(), "{:?}", module.fault());

        module.go_online(online);
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(2).await;
        // Without the record, nobody knows whether the copies of other programs are
        // good.
        assert_eq!(module.public().id == file.id, readable);
        assert_eq!(module.events().is_empty(), readable);
        assert!(module.fault().is_none());
        assert_eq!(module.installations(), 1);
        assert_eq!(module.vault.entry(), proven);
        assert!(!module.dir.path().join(REPLACED_STORE_FILE).exists());
    }
}

fn proven_format() -> &'static str {
    "cortexkit-applied-catalog/v2"
}

/// The vault lost its record. What the key list says about its keys decides whether
/// other programs may go on meanwhile.
#[tokio::test]
async fn fleet_restart_without_a_record_withdraws_only_for_a_suspect_key() {
    for (state, with_cutoff) in [("retired", true), ("retired", false), ("compromised", true)] {
        let mut module = module().await;
        let cutoff = with_cutoff.then(|| module.fixture.cutoff_two());
        let mut key = model_key(LATER_CUTOFF_KEY, true, cutoff);
        key["state"] = json!(state);
        let keys = [
            model_key(KID, false, None),
            model_key(NEW, false, None),
            key,
        ];
        module.fixture.serve_keys(2, &keys);
        assert!(module.tick().await, "{}", module.issue());
        let before = module.public();
        module.vault.set(None);
        let online = module.go_offline();
        let mut module = module.restart(|_| {});
        for _ in 0..2 {
            assert!(!module.tick().await);
            if state == "retired" && with_cutoff {
                module.assert(Verified, false, Reads::Unavailable).await;
                assert_eq!(module.public(), before);
            } else {
                module.assert(Withdrawn, true, Reads::Withdrawn).await;
            }
        }
        module.go_online(online);
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(2).await;
        assert_ne!(module.public().id, before.id);
    }
}

/// A build with pinned keys installed the catalog before.
#[tokio::test]
async fn fleet_first_start_after_pinned_keys_serves_after_one_installation() {
    let fixture = Fixture::new(KID, KID).with_base_plan_price();
    let dir = super::super::folder();
    let store = fixture.store(&dir);
    let keys = ReleaseKeys::from([(KID.into(), signer(KID).verifying_key())]);
    let mut pinned = StorePoller::new(fixture.url.clone(), keys).unwrap();
    assert_eq!(pinned.poll(&store).await.unwrap(), 2);
    let signals = Signals::for_store(fixture.url.to_string());
    let file = dir.path().join(TRUST);
    let started = signals.catalog_trust.start(file, None, &store, 5);
    started.unwrap();
    drop((pinned, signals, store));

    let mut module = Module::start(fixture, dir);
    let before = module.public();
    for _ in 0..2 {
        module.assert(Verified, false, Reads::Unavailable).await;
        assert!(!module.tick().await, "there is no list yet");
    }
    module.fixture.list(1, false, None);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
    // The rows were never recorded, so the copies of other programs are not known.
    assert_ne!(module.public().id, before.id);
    assert_eq!(module.events(), [Verified]);
}

const FORGE_ERA: &str = "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, \
    boundary_at_ms, boundary_kind) VALUES ('models.dev','zeta','mini','rate.input','1',5,'asserted')";

#[tokio::test]
async fn fleet_restart_replaces_rows_that_were_changed_and_reports_it() {
    let changes = [
        "UPDATE plan_price_era SET minor_units = 1 WHERE id = 1",
        FORGE_ERA,
        "DELETE FROM era WHERE id = (SELECT MAX(id) FROM era)",
        "UPDATE store_release SET state_hash = replace(hex(zeroblob(32)), '0', 'x') WHERE release = 1",
        "DELETE FROM store_release WHERE release = 1",
        "INSERT INTO observation (source, observed_at_ms, outcome) VALUES ('models.dev', 5, 'changed')",
        "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
         boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, \
         correction_reason) VALUES ('models.dev','zeta','mini','model.name','\"Forged\"',\
         1900000000000,'corrected','[]',1,2,'x')",
        "CREATE TRIGGER hide AFTER INSERT ON era BEGIN SELECT 1; END",
    ];
    for change in changes {
        let module = module().await;
        let (file, proven) = (module.public(), module.vault.entry());
        let version = module.store.catalog_version().unwrap();
        let online = module.go_offline();
        let mut module = module.restart(|dir| execute(&dir.join(STORE), change));
        assert!(!module.tick().await);
        module.assert(Verified, false, Reads::Unavailable).await;
        let fault = module.fault().expect("a reported fault");
        assert!(
            fault.contains("not the one recorded in the vault"),
            "{fault}"
        );

        module.go_online(online);
        assert!(module.tick().await, "{change}: {}", module.issue());
        module.assert_served(2).await;
        assert_eq!(price(&module), 2000);
        assert_eq!(module.vault.entry(), proven, "{change}");
        assert!(module.store.catalog_version().unwrap() > version);
        assert_eq!(module.public(), file, "{change}");
        let fault = module.fault().expect("a reported fault");
        assert!(fault.contains("was installed again at 20"), "{fault}");
        let health = crate::health::report(&module.signals, crate::route::now_ms());
        assert_eq!(health.status, HealthStatus::Degraded);
        assert_eq!(module.signals.store_quick_check().unwrap().result, "ok");
        assert!(module.dir.path().join(REPLACED_STORE_FILE).exists());

        // The next start finds nothing wrong.
        let mut module = module.restart(|_| {});
        assert!(module.tick().await);
        module.assert_served(2).await;
        assert!(module.fault().is_none(), "{change}");
        assert_eq!(module.installations(), 0);
    }
}

#[tokio::test]
async fn fleet_restart_after_undoing_a_reader_upgrade_reinstalls_without_a_fault() {
    let skipped_key = "capability.preserved_reasoning";
    let newer = ReaderRules::default().revision();
    for hint in [Some(newer), None, Some(0)] {
        let mut fixture = Fixture::new(KID, KID);
        let mut files = BTreeMap::new();
        add_unknown_override(&mut files, &mut fixture.snapshot, &signer(KID));
        for (path, body) in files {
            fixture.object(&path, body);
        }
        fixture.list(1, false, None);
        let release = fixture.snapshot.envelope.release;
        let mut module = Module::start(fixture, super::module::folder());
        module.poller.rules.unknown_override = Some(skipped_key);
        let older = module.poller.rules.revision();
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(release).await;
        assert!(module.store.curation_skip_state().unwrap().is_some());
        let (old_vault, old_entry) = (module.vault.bytes(), module.vault.entry());
        assert_eq!(written_reader_revision(module.store.path()), Some(older));

        let grade = fusiform_store::QualityGrade::Chat {
            elo: 1200.into(),
            eq: 91.into(),
        };
        module
            .store
            .append_override_grade("zeta/mini", None, Some(&grade), "my grade", 7, None)
            .unwrap();

        let mut module = module.restart(|_| {});
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(release).await;
        assert_eq!(module.installations(), 1);
        assert!(module.store.curation_skip_state().unwrap().is_none());
        assert_ne!(module.vault.entry(), old_entry);
        assert_eq!(written_reader_revision(module.store.path()), Some(newer));

        let vault = Arc::clone(&module.vault);
        let mut module = module.restart(|dir| {
            vault.set(old_vault);
            let path = dir.join(READER_REVISION_FILE);
            match hint {
                Some(revision) if revision == newer => {}
                Some(revision) => std::fs::write(path, revision.to_string()).unwrap(),
                None => std::fs::remove_file(path).unwrap(),
            }
        });
        module.poller.rules.unknown_override = Some(skipped_key);
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(release).await;
        assert_eq!(module.installations(), 1);
        assert!(module.store.curation_skip_state().unwrap().is_some());
        assert_eq!(module.vault.entry(), old_entry);
        assert_eq!(written_reader_revision(module.store.path()), Some(older));
        assert_eq!(
            number(
                module.store.path(),
                "SELECT count(*) FROM override_grade_era WHERE reason = 'my grade'",
            ),
            1
        );
        let health = health::report(&module.signals, crate::route::now_ms());
        if hint == Some(newer) {
            assert!(module.fault().is_none(), "{:?}", module.fault());
            assert_eq!(health.status, HealthStatus::Ok, "{health:?}");
        } else {
            let fault = module.fault().expect("a reported fault");
            assert!(
                fault.contains("not the one recorded in the vault"),
                "{fault}"
            );
            assert_eq!(health.status, HealthStatus::Degraded, "{health:?}");
        }
    }
}

#[tokio::test]
async fn fleet_installation_keeps_what_was_set_on_this_computer() {
    let mut module = module().await;
    publish_next(&mut module);
    assert!(module.tick().await);
    let changed_at = module.fixture.snapshot.envelope.upstream_observed_at_ms;
    correct_model_name(&module.store, changed_at);
    let marked = module
        .store
        .append_override_mark("zeta/mini", Some(true), "mine", 7);
    marked.unwrap();
    let path = module.store.path().to_owned();
    let observation = number(&path, "SELECT MAX(id) FROM observation");
    let at = fusiform_core::Timestamp(8);
    let marked = module
        .store
        .mark_observation_artifact(observation, "mine", at);
    marked.unwrap();
    // None of that is a change of the signed rows.
    let mut module = module.restart(|_| {});
    assert!(module.tick().await);
    assert_eq!(module.installations(), 0);

    let mut module = module.restart(change_price);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    for sql in [
        "SELECT count(*) FROM override_mark_era WHERE reason = 'mine'",
        "SELECT count(*) FROM observation_artifact_event WHERE reason = 'mine'",
        "SELECT count(*) FROM era WHERE correction_reason = 'fixture defect'",
    ] {
        assert_eq!(number(&path, sql), 1, "{sql}");
    }
    // The store still accepts writes through the handle that was open, and
    // updates continue on the new rows.
    let marked = module
        .store
        .append_override_mark("zeta/mini", None, "later", 9);
    marked.unwrap();
    publish_next(&mut module);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(4).await;
}

/// Rows that an installation could not carry over are only in the old database then, so
/// both reports about them have to name that file.
#[tokio::test]
async fn fleet_installation_names_the_file_that_keeps_what_it_lost() {
    let mut module = module().await.restart(|dir| {
        change_price(dir);
        // A correction that repeats a value that never held, and a tag that isn't text.
        execute(
            &dir.join(STORE),
            "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
             boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, \
             correction_reason) VALUES ('models.dev','zeta','mini','model.name','\"Forged\"',\
             1900000000000,'corrected','[]',1,2,'x'); \
             INSERT INTO observation (source, observed_at_ms, outcome, etag) \
             VALUES ('models.dev', 5, 'unchanged', CAST(X'FF' AS TEXT))",
        );
    });
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
    let fault = module.fault().expect("a report");
    for part in [
        format!("local rows dropped: 1 (still in {REPLACED_STORE_FILE})"),
        format!("made on this computer, and {REPLACED_STORE_FILE} is the only copy: observation ("),
    ] {
        assert!(fault.contains(&part), "{fault}");
    }
    assert!(module.dir.path().join(REPLACED_STORE_FILE).exists());
}

#[tokio::test]
async fn fleet_update_finds_a_row_added_while_the_module_ran() {
    let mut module = module().await;
    execute(module.store.path(), FORGE_ERA);
    publish_next(&mut module);
    assert!(!module.tick().await, "the added row was adopted");
    module.assert_reads(Reads::Unavailable).await;
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    module.assert_like_a_fresh_one("after a forged row").await;
    assert!(module.fault().is_some());
}

#[tokio::test]
async fn fleet_restart_continues_from_the_record_without_the_history() {
    let mut module = module().await;
    for release in 3..=5 {
        publish_next(&mut module);
        // A local correction shifts the row ids of the releases after it.
        if release == 5 {
            let changed_at = module.fixture.snapshot.envelope.upstream_observed_at_ms - 120_000;
            correct_model_name(&module.store, changed_at);
        }
        module = module.restart(|_| {});
        module.vault.take_calls();
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(release).await;
        assert_eq!(module.installations(), 0);
        let requested = module.requested();
        assert!(!requested.iter().any(|path| path.contains("history")));
        let calls = module.vault.take_calls();
        // One write before the commit, and one when the new rows are there.
        let expected = [
            "module_secret.get",
            "module_secret.put",
            "module_secret.put",
        ];
        assert_eq!(calls, expected);
        assert_eq!(module.vault.release(), release);
    }
    // Nothing changed, so nothing is written.
    module.vault.take_calls();
    assert!(module.tick().await);
    assert!(module.vault.take_calls().is_empty());
}

/// After a night switched off, the store has a newer snapshot. This is the most
/// frequent reason for an installation.
#[tokio::test]
async fn fleet_restart_behind_a_newer_snapshot_installs_once_beside_the_catalog() {
    for restarted in [false, true] {
        let mut module = module().await;
        for day in ["2026-11-21", "2026-11-23"] {
            module.fixture.next(KID, Some(day));
        }
        module.fixture.next(KID, None);
        module.fixture.head(4, KID);
        let before = module.public();
        if restarted {
            module = module.restart(|_| {});
        } else {
            // A running module that is too far behind does the same.
            module.set_update_limit(2);
        }
        let installed = module.installations();
        let signals = Arc::clone(&module.signals);
        let during = move |_| assert_eq!(signals.catalog_read_refusal(), None);
        let polled = module.poller.poll_with_progress(&module.store, during);
        assert_eq!(polled.await.unwrap(), 5);
        module.assert_served(5).await;
        assert_eq!(module.public(), before);
        assert!(module.events().is_empty());
        assert!(module.tick().await);
        assert_eq!(module.installations(), installed + 1);
    }
}

#[tokio::test]
async fn fleet_installation_that_fails_is_tried_less_and_less_often() {
    let mut module = module().await.restart(change_price);
    let day = module.take(DAY_TWO);
    let mut tries = 0;
    for minutes in [0, 1, 2, 5, 10, 30, 30] {
        if minutes > 0 {
            module.machine.pass(minutes - 1);
            assert!(!module.tick().await);
            assert_eq!(module.installations(), tries, "{minutes}: too early");
            module.machine.pass(1);
        }
        assert!(!module.tick().await);
        tries += 1;
        assert_eq!(module.installations(), tries, "after {minutes} minutes");
        let fault = module.fault().expect("the reason");
        assert!(fault.contains(DAY_TWO.trim_start_matches('/')), "{fault}");
        assert!(fault.contains("the next try is at 20"), "{fault}");
    }
    // A newer head is something new to try.
    publish_next(&mut module);
    assert!(!module.tick().await);
    assert_eq!(module.installations(), tries + 1);
    assert!(!module.tick().await);
    assert_eq!(module.installations(), tries + 1);
    // So is a store that answers again after an outage.
    module.fixture.object(DAY_TWO, day);
    let online = module.go_offline();
    module.machine.pass(5);
    assert!(!module.tick().await);
    module.go_online(online);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
}

/// A disk that was full although the estimate said otherwise needs clearly more room
/// than it had. Trying again with the same room would only download everything again.
#[tokio::test]
async fn fleet_installation_waits_for_more_room_than_was_not_enough() {
    let mut writes = Vec::new();
    for number in 0.. {
        let mut module = module().await.restart(change_price);
        let free = 1_200_000_000;
        module.machine.set_free(free);
        module.vault.watch(module.dir.path());
        let watch = Watch::new(module.dir.path(), Some((number, Fault::Full)));
        let served = module.tick().await;
        let seen = watch.seen();
        drop(watch);
        let Some(write) = seen.get(number) else { break };
        writes.push(write.clone());
        if !["scratch store.db", "commit store.db"].contains(&write.as_str()) {
            continue;
        }
        assert!(!served);
        for _ in 0..2 {
            module.machine.pass(60);
            assert!(!module.tick().await);
            assert_eq!(module.installations(), 1, "{write}");
            let fault = module.fault().unwrap();
            assert!(fault.contains("it needs 1500000000 bytes"), "{fault}");
        }
        // A store that answers again has not made the disk any emptier.
        let online = module.go_offline();
        assert!(!module.tick().await);
        module.go_online(online);
        assert!(!module.tick().await);
        assert_eq!(module.installations(), 1, "{write}");
        module.machine.set_free(free * 5 / 4);
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(2).await;
    }
    for expected in ["scratch store.db", "commit store.db"] {
        assert!(writes.iter().any(|write| write == expected), "{writes:?}");
    }
}

/// Another program can fill a large disk for a moment. What was free before says nothing
/// about the room that an installation needs then.
#[tokio::test]
async fn fleet_installation_is_tried_again_after_a_large_disk_was_full_for_a_moment() {
    let mut commit = None;
    for is_full in [false, true] {
        let mut module = module().await.restart(change_price);
        module.machine.set_free(40_000_000_000);
        let plan = commit.filter(|_| is_full).map(|at| (at, Fault::Full));
        let watch = Watch::new(module.dir.path(), plan);
        let served = module.tick().await;
        let seen = watch.seen();
        drop(watch);
        assert_eq!(served, !is_full, "{}", module.issue());
        if !is_full {
            // The run without a fault says which write is the one of the database.
            commit = seen.iter().position(|write| write == "commit store.db");
            assert!(commit.is_some(), "{seen:?}");
            continue;
        }
        assert!(!module.tick().await, "the next try is not due yet");
        assert_eq!(module.installations(), 1);
        module.machine.pass(1);
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(2).await;
    }
}

/// An installation that was killed left its files, and they take the room of the next.
#[tokio::test]
async fn fleet_installation_removes_leftovers_before_it_looks_for_room() {
    let left = "catalog-install-killed";
    let mut module = module().await.restart(|dir| {
        change_price(dir);
        std::fs::create_dir(dir.join(left)).unwrap();
        std::fs::write(dir.join(left).join("new.db"), b"unfinished").unwrap();
    });
    module.poller.machine.free_space = Arc::new(move |store| {
        let taken = store.with_file_name(left).exists();
        Some(if taken { 0 } else { u64::MAX })
    });
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
}

/// Whether the history is complete decides how much room an installation needs. That
/// question can wait for other readers of the store, and the runtime must go on
/// meanwhile. Here it is what lets the readers end.
#[tokio::test]
async fn fleet_installation_looks_for_room_without_stopping_the_runtime() {
    let mut module = module().await.restart(|dir| {
        change_price(dir);
        // Smaller databases are not asked that question.
        let padding = "CREATE TABLE padding AS SELECT zeroblob(11000000) AS bytes";
        execute(&dir.join(STORE), padding);
    });
    let [reading, may_end, gave_up] = [(); 3].map(|()| Arc::new(AtomicBool::new(false)));
    let (store, started) = (Arc::clone(&module.store), Arc::clone(&reading));
    let (end, late) = (Arc::clone(&may_end), Arc::clone(&gave_up));
    // The disk is asked right before the store.
    module.poller.machine.free_space = Arc::new(move |_| {
        if started.load(Ordering::Relaxed) {
            return Some(u64::MAX);
        }
        let (ready, waiting) = std::sync::mpsc::channel();
        for _ in 0..4 {
            let (store, ready) = (Arc::clone(&store), ready.clone());
            let (end, late) = (Arc::clone(&end), Arc::clone(&late));
            std::thread::spawn(move || {
                let read = store.with_read_snapshot(|| {
                    ready.send(()).unwrap();
                    let since = Instant::now();
                    while !end.load(Ordering::Relaxed) {
                        if since.elapsed() > Duration::from_secs(5) {
                            late.store(true, Ordering::Relaxed);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
                read.unwrap();
            });
        }
        for _ in 0..4 {
            waiting.recv().unwrap();
        }
        started.store(true, Ordering::Relaxed);
        Some(u64::MAX)
    });
    let on_runtime = tokio::spawn(async move {
        while !reading.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        may_end.store(true, Ordering::Relaxed);
    });
    assert!(module.tick().await, "{}", module.issue());
    on_runtime.await.unwrap();
    assert!(!gave_up.load(Ordering::Relaxed), "the runtime waited too");
    module.assert_served(2).await;
}

/// An installation that ends at its last file has already replayed almost everything.
#[tokio::test]
async fn fleet_installation_that_fails_gives_its_memory_back() {
    let mut module = module().await.restart(change_price);
    let _ = module.take(DAY_TWO);
    let before = crate::allocator::trims_asked_here();
    assert!(!module.tick().await);
    assert_eq!(module.installations(), 1);
    assert!(crate::allocator::trims_asked_here() > before);
}

/// Single releases can lead to the head after an installation failed. Its fault must
/// end then.
#[tokio::test]
async fn fleet_installation_that_is_no_longer_needed_leaves_no_fault() {
    let mut module = module().await;
    publish_next(&mut module);
    let _ = module.take(DAY_TWO);
    module.set_update_limit(0);
    assert!(!module.tick().await);
    module.assert_served(2).await;
    assert!(module.fault().is_some());
    module.set_update_limit(500);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    assert!(module.fault().is_none(), "{:?}", module.fault());
}

/// The daemon answers each question with the next list, and then with the last one.
struct Changing(AtomicUsize, Vec<Option<Vec<u8>>>);

#[async_trait::async_trait]
impl KeyListRoute for Changing {
    async fn get(&self, _: bool) -> Result<KeyListReply, KeyListError> {
        let asked = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let list = self.1[asked.min(self.1.len() - 1)].clone();
        Ok(KeyListReply {
            envelope: list.map(|list| String::from_utf8(list).unwrap()),
            refresh: None,
        })
    }
}

#[tokio::test]
async fn fleet_installation_is_discarded_when_the_list_changes_during_it() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    fixture.next(KID, None);
    fixture.head(2, KID);
    fixture.list(1, false, None);
    let mut compromised = model_key(KID, true, Some(fixture.cutoff_two()));
    compromised["state"] = json!("compromised");
    let list = fixture.sign_keys(2, &[compromised, model_key(NEW, false, None)]);
    let mut module = Module::start(fixture, super::super::folder());
    let daemon = Changing(AtomicUsize::new(0), vec![None, Some(list.clone())]);
    module.poller.use_daemon_lists(Arc::new(daemon));
    assert!(!module.tick().await);
    assert_eq!(module.installations(), 1);
    assert!(module.store.latest_store_release().unwrap().is_none());
    assert_eq!(module.saved_seq(), 2);

    module.fixture.snapshot = before;
    module.fixture.head(2, NEW);
    serve_list(&module.fixture.replies, &list);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
}

/// The list changes twice while the poll installs beside the catalog in use. The last
/// one refuses that catalog, and must not wait for the next poll.
#[tokio::test]
async fn fleet_last_list_of_a_poll_is_always_in_force() {
    let mut module = module().await;
    module.fixture.next(NEW, Some("2026-11-21"));
    module.fixture.head(3, NEW);
    module.set_update_limit(0);
    let list = |seq: u64, closed: bool| {
        let keys = [model_key(KID, closed, None), model_key(NEW, false, None)];
        Some(module.fixture.sign_keys(seq, &keys))
    };
    let lists = vec![None, list(2, false), list(2, false), list(3, true)];
    let daemon = Changing(AtomicUsize::new(0), lists);
    module.poller.use_daemon_lists(Arc::new(daemon));
    assert!(!module.tick().await);
    let trust = module.assert(Withdrawn, false, Reads::Withdrawn).await;
    assert_eq!((trust.key_list_seq, module.saved_seq()), (3, 3));
    assert_eq!(module.cursor(), 2);
}

/// Hands out a refusing list with the second answer. From then on, the model store
/// answers nothing until `release` is dropped.
struct Stalling {
    asked: AtomicUsize,
    list: Vec<u8>,
    replies: Replies,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

#[async_trait::async_trait]
impl KeyListRoute for Stalling {
    async fn get(&self, _: bool) -> Result<KeyListReply, KeyListError> {
        let asked = self
            .asked
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if asked == 1 {
            let release = self.release.lock().unwrap().take().unwrap();
            let (replies, (stalled, ready)) = (self.replies.clone(), std::sync::mpsc::channel());
            std::thread::spawn(move || {
                let _replies = replies.lock().unwrap();
                stalled.send(()).unwrap();
                let _ = release.recv();
            });
            ready.recv().unwrap();
        }
        let list = (asked > 0).then(|| String::from_utf8(self.list.clone()).unwrap());
        Ok(KeyListReply {
            envelope: list,
            refresh: None,
        })
    }
}

#[tokio::test]
async fn fleet_list_from_the_daemon_never_waits_for_a_stalled_store() {
    let mut module = module().await;
    module.fixture.next(NEW, Some("2026-11-21"));
    module.fixture.head(3, NEW);
    module.set_update_limit(0);
    let keys = [model_key(KID, true, None), model_key(NEW, false, None)];
    let (release, wait) = std::sync::mpsc::channel::<()>();
    module.poller.use_daemon_lists(Arc::new(Stalling {
        asked: AtomicUsize::new(0),
        list: module.fixture.sign_keys(2, &keys),
        replies: module.fixture.replies.clone(),
        release: Mutex::new(Some(wait)),
    }));
    let file = module.trust_file();
    let pause = std::time::Duration::from_millis(5);
    let withdrawn = async {
        while !fusiform_protocol::read_catalog_trust(&file)
            .is_ok_and(|trust| trust.state == Withdrawn)
        {
            tokio::time::sleep(pause).await;
        }
    };
    tokio::select! {
        _ = module.poller.poll_tick(&module.store, &module.signals) => {
            panic!("the store did not answer")
        }
        () = withdrawn => {}
        () = tokio::time::sleep(std::time::Duration::from_secs(20)) => {
            panic!("the list waited for the model store")
        }
    }
    module.assert_reads(Reads::Withdrawn).await;
    drop(release);
}

/// The database can be locked for a moment, at a start and later.
#[tokio::test]
async fn fleet_store_that_cannot_be_read_is_read_once_more() {
    let rename = |module: &Module, from: &str, to: &str| {
        let sql = format!("ALTER TABLE {from} RENAME TO {to}");
        execute(module.store.path(), &sql);
    };
    for (restarted, failures) in [(true, 1), (true, 2), (false, 1), (false, 2)] {
        let mut module = module().await;
        if restarted {
            module = module.restart(|_| {});
        } else {
            rename(&module, "store_release", "hidden");
        }
        let before = module.installations();
        for polls in 1..=failures {
            let plan = restarted.then_some((0, Fault::Once));
            let _watch = Watch::new(module.dir.path(), plan);
            let served = module.tick().await;
            let installed = module.installations() - before;
            assert_eq!((served, installed), (polls == 2, polls - 1));
        }
        if !restarted && failures == 1 {
            rename(&module, "hidden", "store_release");
        }
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(2).await;
        assert_eq!(module.installations() - before, failures - 1);
    }
}

/// The store notes which curated entries this build could not read. A damaged note must
/// not stand in the way of the installation that replaces it.
#[tokio::test]
async fn fleet_store_with_a_damaged_skip_note_is_replaced() {
    for decodes in [false, true] {
        let mut module = module().await;
        let revision = module.poller.rules.revision();
        let note = json!({
            "skip": {"reader_revision": revision, "report": {"count": 1}},
            "high_water": {},
        });
        let unreadable = json!({"skip": {"report": {"count": 1}}});
        let note = if decodes { note } else { unreadable };
        let sql = format!("UPDATE store_release SET curation_skips_json = '{note}'");
        for restarted in [true, false] {
            if restarted {
                module = module.restart(|dir| execute(&dir.join(STORE), &sql));
            } else {
                execute(module.store.path(), &sql);
                assert!(!module.tick().await, "it is read once more");
            }
            let before = module.installations();
            assert!(module.tick().await, "{}", module.issue());
            assert_eq!(module.installations(), before + 1);
            module.assert_served(2).await;
        }
        module.assert_like_a_fresh_one("after a damaged note").await;
    }
}

/// The files of the store and of this computer are from before release 3. The
/// vault knows better, also after a change of the root.
#[tokio::test]
async fn fleet_installation_never_ends_below_the_release_used_before() {
    for (new_root, rows_lost) in [(false, false), (false, true), (true, true)] {
        let mut module = module().await;
        let old_head = module.take("/v1/head");
        publish_next(&mut module);
        assert!(module.tick().await);
        let head = module.take("/v1/head");
        module.fixture.object("/v1/head", old_head);
        if new_root {
            module.fixture.root = ("replacement-fixture-root", 26);
            module.fixture.list(1, false, None);
        }
        let mut module = module.restart(|dir| {
            if rows_lost {
                for name in [STORE, STATE, TRUST] {
                    remove(dir, name);
                }
            }
        });
        assert!(!module.tick().await);
        let issue = module.issue();
        assert!(issue.contains("already used release 3"), "{issue}");
        if rows_lost {
            assert!(module.store.latest_store_release().unwrap().is_none());
        } else {
            module.assert_served(3).await;
        }
        module.fixture.object("/v1/head", head);
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(3).await;
    }
}

pub(super) fn remove(dir: &Path, name: &str) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(dir.join(format!("{name}{suffix}")));
    }
}

/// The vault remembers the newest list, also if every file is gone.
#[tokio::test]
async fn fleet_list_below_the_recorded_one_is_never_used() {
    let mut module = module().await;
    let old = module.fixture.sign_keys(1, &[model_key(KID, false, None)]);
    let list = module.fixture.list(2, false, None);
    assert!(module.tick().await);
    assert_eq!(module.vault.record()["list_seq"], 2);
    serve_list(&module.fixture.replies, &old);
    let mut module = module.restart(|dir| remove(dir, STATE));
    assert!(!module.tick().await);
    module
        .assert_unavailable("waiting for signing key list 2")
        .await;
    assert!(!module.trust_file().exists(), "other programs have to ask");
    assert!(module.status().await.is_none());

    // Another list with that sequence is not the recorded one either.
    let keys = [model_key(KID, false, None), model_key(NEW, true, None)];
    module.fixture.serve_keys(2, &keys);
    assert!(!module.tick().await);
    module
        .assert_unavailable("two signed key lists have sequence 2")
        .await;
    serve_list(&module.fixture.replies, &list);
    // The other one was seen here, so only a list after both is taken.
    assert!(!module.tick().await);
    module.fixture.serve_keys(3, &keys);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
}

/// A withdrawal that cannot write the trust file deletes it. After a stop right then,
/// everything else on this computer still says that the catalog is good.
#[tokio::test]
async fn fleet_restart_without_the_trust_file_serves_only_after_a_fetched_list() {
    for withdrawn in [false, true] {
        let mut module = module().await;
        // The daemon's own copy is no newer than the one here.
        let list = module.fixture.replies.lock().unwrap()[LIST].body.clone();
        let old = || Arc::new(Changing(AtomicUsize::new(0), vec![Some(list.clone())]));
        let id = module.public().id;
        let online = module.go_offline();
        module = module.restart(|dir| remove(dir, TRUST));
        for _ in 0..2 {
            module.poller.use_daemon_lists(old());
            assert!(!module.tick().await);
            module.assert_reads(Reads::Unavailable).await;
            assert!(module.status().await.is_none());
            assert!(!module.trust_file().exists());
            module = module.restart(|_| {});
        }
        module.go_online(online);
        if withdrawn {
            module.fixture.list(2, true, None);
            assert!(!module.tick().await);
            module.assert(Withdrawn, false, Reads::Withdrawn).await;
        } else {
            assert!(module.tick().await, "{}", module.issue());
            module.assert_served(2).await;
            assert_ne!(module.public().id, id);
        }
        assert_eq!(module.installations(), 0);
    }
}

/// The vault knows list 2, everything else is from before it. A replica that lags behind
/// sends list 1, and then the daemon hands out its own copy of list 2. A withdrawal by
/// a third list may have been interrupted, so only a fresh list 2 is an answer.
#[tokio::test]
async fn fleet_fetched_list_counts_only_if_it_is_new_enough() {
    let mut module = module().await;
    let mut old = None;
    let vault = Arc::clone(&module.vault);
    module = module.restart(|dir| old = Some(Backup::read(dir, &vault)));
    let first = module.fixture.replies.lock().unwrap()[LIST].body.clone();
    let second = module.fixture.list(2, false, None);
    assert!(module.tick().await);
    serve_list(&module.fixture.replies, &first);
    module = module.restart(|dir| {
        old.unwrap().restore(dir, &vault, STATE);
        remove(dir, TRUST);
    });
    assert!(!module.tick().await);
    module.assert_reads(Reads::Unavailable).await;
    let daemon = Changing(AtomicUsize::new(0), vec![Some(second.clone())]);
    module.poller.use_daemon_lists(Arc::new(daemon));
    for _ in 0..2 {
        assert!(!module.tick().await);
        module.assert_reads(Reads::Unavailable).await;
    }
    serve_list(&module.fixture.replies, &second);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
}

#[tokio::test]
async fn pinned_key_poller_never_calls_the_vault_or_writes_a_state_file() {
    let fixture = Fixture::new(KID, KID);
    let dir = super::super::folder();
    let store = fixture.store(&dir);
    for _ in 0..2 {
        let keys = ReleaseKeys::from([(KID.into(), signer(KID).verifying_key())]);
        let mut poller = StorePoller::new(fixture.url.clone(), keys).unwrap();
        poller.use_vault(fixture.vault(&store));
        let signals = start_signals(&fixture.url, &store, &mut poller);
        assert!(poller.poll_tick(&store, &signals).await);
        assert_eq!(signals.catalog_read_refusal(), None);
    }
    assert!(fixture.vault(&store).take_calls().is_empty());
    assert!(!dir.path().join(STATE).exists());
}

/// The digest of the rows that each storage version makes of the same signed
/// releases. If the last digest changes, releases become other rows: raise
/// `STORAGE_VERSION` and add a line. Never edit an existing line, because
/// installed modules compare their rows with a record written by that version.
const ROWS_BY_STORAGE_VERSION: &[(u32, &str)] = &[
    (
        1,
        "8fa745b060237a612409afdbe13b05f406eafc6f77310f9347157c0338f2cabd",
    ),
    (
        2,
        "3c8df244acfa04ca2102f84b28a7c59d2c6da48efc76f4ff8b1057fe54fc3306",
    ),
];

#[tokio::test]
async fn fixed_releases_become_the_same_rows_until_the_storage_version_changes() {
    let mut fixture = Fixture::new(KID, KID).with_base_plan_price();
    fixture.next(KID, None);
    fixture.head(2, KID);
    let module = Module::new(fixture).await;
    let entry = module.vault.entry();
    let versions: BTreeMap<_, _> = ROWS_BY_STORAGE_VERSION.iter().copied().collect();
    assert_eq!(versions.len(), ROWS_BY_STORAGE_VERSION.len());
    assert_eq!(
        (STORAGE_VERSION, entry["fingerprint"].as_str().unwrap()),
        *ROWS_BY_STORAGE_VERSION.last().unwrap(),
        "releases are stored differently: raise STORAGE_VERSION and add a line"
    );
}
