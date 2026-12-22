//! Two validly signed versions of one release. Only a signed list of history files
//! that covers the release says which one was approved.

use super::{
    trust::{Module, Reads},
    *,
};

const DAY_THREE: &str = "2026-11-21";
pub(super) const CONFLICT: &str = "release 3 has two signed versions";

/// One version of release 3, and the catalog it leads to.
pub(super) struct Version {
    release: Release,
    snapshot: Snapshot,
    signer: &'static str,
}

pub(super) fn version(before: &Snapshot, name: &str, signer_id: &'static str) -> Version {
    let mut snapshot = before.clone();
    snapshot.envelope.published_at_ms += 2 * 86_400_000;
    snapshot.envelope.upstream_observed_at_ms += 2 * 86_400_000;
    let mut release = next_release_with_name(&mut snapshot, &signer(signer_id), name);
    release.signatures = sign_envelope(&release.envelope, signer_id, &signer(signer_id)).unwrap();
    snapshot.signatures = release.signatures.clone();
    Version {
        release,
        snapshot,
        signer: signer_id,
    }
}

impl Version {
    /// Serve this version, without a history that covers it.
    pub(super) fn publish(&self, fixture: &mut Fixture) {
        fixture.object("/v1/releases/3", serde_json::to_vec(&self.release).unwrap());
        fixture.snapshot = self.snapshot.clone();
        fixture.head(2, self.signer);
    }

    /// Publish the snapshot whose signed history names this version, together
    /// with a later release.
    fn approve(&self, fixture: &mut Fixture) {
        self.publish(fixture);
        let day = json!({"day": DAY_THREE, "releases": [self.release]});
        fixture.put_snapshot(
            &format!("/v1/history/days/{DAY_THREE}.json"),
            serde_json::to_vec(&day).unwrap(),
            self.signer,
            false,
        );
        fixture.next(NEW, None);
        fixture.head(3, NEW);
    }
}

fn names(store: &CatalogStore) -> Vec<String> {
    let db = rusqlite::Connection::open(store.path()).unwrap();
    let mut query = db
        .prepare("SELECT value_json FROM era WHERE fact_key = 'model.name' ORDER BY id")
        .unwrap();
    let rows = query.query_map([], |row| row.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn marker(store: &CatalogStore) -> std::path::PathBuf {
    store.path().with_file_name("two-signed-versions.json")
}

fn requested(module: &Module) -> Vec<String> {
    let mut requests = module.fixture.requests.lock().unwrap();
    std::mem::take(&mut *requests)
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

/// Reads wait, and the reason names the release and not the disk.
async fn assert_waiting(module: &Module) {
    module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    assert_refused(&module.store, &module.signals, b"", CONFLICT).await;
    let fault = module.signals.catalog_fault().expect("a reported fault");
    assert!(fault.contains(CONFLICT), "{fault}");
    let health = crate::health::report(&module.signals, crate::route::now_ms());
    assert_eq!(health.status, HealthStatus::Degraded);
    let detail = health.detail.unwrap();
    for word in ["disk", "damage", "differs"] {
        assert!(!detail.contains(word), "{detail}");
    }
}

/// A module that applied one version, and restarted while the store serves the
/// other one.
async fn conflicting() -> (Module, Version, Version) {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    let applied = version(&before, "Applied", KID);
    let other = version(&before, "Other", KID);
    applied.publish(&mut fixture);
    let module = Module::new(fixture).await;
    assert_eq!(module.signals.store_applied_release(), Some(3));
    let mut module = module.restart(|_| {});
    other.publish(&mut module.fixture);
    assert!(!module.tick().await);
    assert_waiting(&module).await;
    (module, applied, other)
}

#[tokio::test]
async fn fleet_two_versions_wait_for_a_history_that_covers_the_release() {
    let (mut module, _, other) = conflicting().await;
    let both: Value =
        serde_json::from_slice(&std::fs::read(marker(&module.store)).unwrap()).unwrap();
    assert_ne!(both["applied"]["envelope"], both["published"]["envelope"]);
    assert_eq!(names(&module.store).last().unwrap(), "\"Applied\"");
    let trust = trust::on_disk(&module.store);

    // A later release decides nothing, and neither does a restart. The long
    // check is not repeated meanwhile.
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    requested(&module);
    for _ in 0..2 {
        assert!(!module.tick().await);
        assert_waiting(&module).await;
        assert_eq!(requested(&module), [LIST, "/v1/head"]);
    }
    let mut module = module.restart(|_| {});
    assert!(!module.tick().await);
    assert_waiting(&module).await;

    // The history approves the version that was not applied here.
    other.approve(&mut module.fixture);
    assert!(module.tick().await);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(names(&module.store)[1..], ["\"Other\"", "\"Mini 4\""]);
    assert_eq!(trust::on_disk(&module.store), trust);
    let fault = module.signals.catalog_fault().expect("a reported fault");
    assert!(fault.contains(CONFLICT), "{fault}");
    assert!(fault.contains("rebuilt 1 time"), "{fault}");
    assert!(!marker(&module.store).exists());

    let mut module = module.restart(|_| {});
    assert!(module.tick().await);
    assert!(module.signals.catalog_fault().is_none());
}

#[tokio::test]
async fn fleet_two_versions_keep_the_applied_one_if_the_history_approves_it() {
    let (mut module, applied, _) = conflicting().await;
    let version = module.store.catalog_version().unwrap();
    applied.approve(&mut module.fixture);
    assert!(module.tick().await);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(names(&module.store)[1..], ["\"Applied\"", "\"Mini 4\""]);
    assert!(module.store.catalog_version().unwrap() > version);
    assert!(module.signals.catalog_fault().is_none());
    assert!(!marker(&module.store).exists());
}

#[tokio::test]
async fn fleet_two_versions_are_settled_while_the_module_runs() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    version(&before, "Applied", KID).publish(&mut fixture);
    let mut module = Module::new(fixture).await;
    // The history approves another version than the one applied here.
    version(&before, "Other", KID).approve(&mut module.fixture);
    // A renewed key list makes the module read the whole history again.
    module.fixture.list(2, false, None);
    let mut ticks = 0;
    while !module.tick().await {
        ticks += 1;
        assert!(ticks < 4, "{:?}", module.signals.store_poll_issue());
    }
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(names(&module.store)[1..], ["\"Other\"", "\"Mini 4\""]);
    let fault = module.signals.catalog_fault().expect("a reported fault");
    assert!(fault.contains(CONFLICT), "{fault}");
}

#[tokio::test]
async fn fleet_two_versions_with_one_document_are_no_conflict() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    version(&before, "Applied", KID).publish(&mut fixture);
    let module = Module::new(fixture).await;
    let mut module = module.restart(|_| {});
    let again = version(&before, "Applied", NEW);
    again.publish(&mut module.fixture);
    assert!(
        module.tick().await,
        "{:?}",
        module.signals.store_poll_issue()
    );
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert!(module.signals.catalog_fault().is_none());
    assert!(!marker(&module.store).exists());

    // The first signer is retired, and the history has the second signature.
    again.approve(&mut module.fixture);
    let cutoff = {
        #[derive(serde::Deserialize)]
        struct Raw {
            history_attestation: Box<serde_json::value::RawValue>,
        }
        let replies = module.fixture.replies.lock().unwrap();
        let bytes = &replies["/v1/snapshots/3"].body;
        let raw: Raw = serde_json::from_slice(bytes).unwrap();
        json!({"release": 3, "state_hash": again.release.envelope.state_hash,
            "snapshot_sha256": sha256(bytes),
            "history_sha256": sha256(raw.history_attestation.get().as_bytes())})
    };
    module.fixture.list(2, true, Some(cutoff));
    assert!(
        module.tick().await,
        "{:?}",
        module.signals.store_poll_issue()
    );
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(module.signals.store_applied_release(), Some(4));
}

#[tokio::test]
async fn fleet_two_versions_of_the_first_release_stay_refused() {
    let module = Module::new(Fixture::new(KID, KID)).await;
    let mut module = module.restart(|_| {});
    // The signed history names day files, and those start with release 2.
    let mut first: Release = serde_json::from_slice(FIRST).unwrap();
    first.envelope.published_at_ms -= 1;
    first.signatures = sign_envelope(&first.envelope, KID, &signer(KID)).unwrap();
    module
        .fixture
        .object("/v1/releases/1", serde_json::to_vec(&first).unwrap());
    assert!(!module.tick().await);
    requested(&module);
    assert!(!module.tick().await);
    assert_eq!(requested(&module), [LIST, "/v1/head"]);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    let fault = module.signals.catalog_fault().expect("a reported fault");
    assert!(
        fault.contains("release 1 has two signed versions"),
        "{fault}"
    );
}
