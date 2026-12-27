//! Two validly signed versions of one release. Only a signed list of history files
//! that covers the release says which one was approved.

use super::{
    super::super::state::{ReaderRules, Verified},
    super::first_start::release_with,
    *,
};

const DAY_THREE: &str = "2026-11-21";
const CONFLICT: &str = "release 3 has two signed versions";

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
    pub(super) fn release(&self) -> &Release {
        &self.release
    }

    /// Serve this version, without a history that covers it.
    pub(super) fn publish(&self, fixture: &mut Fixture) {
        fixture.object("/v1/releases/3", serde_json::to_vec(&self.release).unwrap());
        fixture.snapshot = self.snapshot.clone();
        fixture.head(2, self.signer);
    }

    /// Publish the snapshot whose signed history names this version.
    pub(super) fn attest(&self, fixture: &mut Fixture) {
        self.publish(fixture);
        let day = json!({"day": DAY_THREE, "releases": [self.release]});
        fixture.put_snapshot(
            &format!("/v1/history/days/{DAY_THREE}.json"),
            serde_json::to_vec(&day).unwrap(),
            self.signer,
            false,
        );
    }

    /// The same together with a later release.
    pub(super) fn approve(&self, fixture: &mut Fixture) {
        self.attest(fixture);
        fixture.next(NEW, None);
        fixture.head(3, NEW);
    }

    /// A cutoff at the snapshot that approves this version.
    pub(super) fn cutoff(&self, fixture: &Fixture) -> Value {
        #[derive(serde::Deserialize)]
        struct Raw {
            history_attestation: Box<serde_json::value::RawValue>,
        }
        let replies = fixture.replies.lock().unwrap();
        let bytes = &replies["/v1/snapshots/3"].body;
        let raw: Raw = serde_json::from_slice(bytes).unwrap();
        json!({"release": 3, "state_hash": self.release.envelope.state_hash,
            "snapshot_sha256": sha256(bytes),
            "history_sha256": sha256(raw.history_attestation.get().as_bytes())})
    }
}

/// Reads wait, and the reason names the release and not the disk.
async fn assert_waiting(module: &Module, conflict: &str) {
    module.assert(Verified, false, Reads::Unavailable).await;
    module.assert_unavailable(conflict).await;
    let fault = module.fault().expect("a reported fault");
    assert!(fault.contains(conflict), "{fault}");
    let health = crate::health::report(&module.signals, crate::route::now_ms());
    assert_eq!(health.status, HealthStatus::Degraded);
}

/// A module that applied one version, while the store serves the other one.
async fn conflicting() -> (Module, Version, Version) {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    let applied = version(&before, "Applied", KID);
    let other = version(&before, "Other", KID);
    applied.publish(&mut fixture);
    let mut module = Module::new(fixture).await;
    other.publish(&mut module.fixture);
    assert!(!module.tick().await);
    assert_waiting(&module, CONFLICT).await;
    (module, applied, other)
}

#[tokio::test]
async fn fleet_two_versions_wait_for_a_history_that_covers_the_release() {
    let (mut module, _, other) = conflicting().await;
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        60_000
    );
    let both = module.state()["conflict"].clone();
    assert_ne!(both["applied"]["envelope"], both["published"]["envelope"]);
    assert_eq!(module.names().last().unwrap(), "\"Applied\"");
    let trust = module.public();

    // A later release decides nothing, and neither does a restart.
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    module.requested();
    for _ in 0..2 {
        assert!(!module.tick().await);
        assert_waiting(&module, CONFLICT).await;
        assert_eq!(module.requested(), [LIST, "/v1/head"]);
    }
    let online = module.go_offline();
    let mut module = module.restart(|_| {});
    assert!(!module.tick().await);
    assert_waiting(&module, CONFLICT).await;
    module.go_online(online);

    // The history approves the version that was not applied here, so the data
    // used until now was never approved.
    other.approve(&mut module.fixture);
    assert!(module.tick().await, "{}", module.issue());
    assert_eq!(module.events(), [Withdrawn, Verified]);
    module.assert_served(4).await;
    assert_eq!(module.names()[1..], ["\"Other\"", "\"Mini 4\""]);
    assert_ne!(module.public().id, trust.id);
    assert!(module.fault().is_none());
    assert_eq!(module.state()["conflict"], Value::Null);
}

#[tokio::test]
async fn fleet_two_versions_keep_the_applied_one_if_the_history_approves_it() {
    let (mut module, applied, _) = conflicting().await;
    let trust = module.public();
    applied.approve(&mut module.fixture);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(4).await;
    assert_eq!(module.names()[1..], ["\"Applied\"", "\"Mini 4\""]);
    assert_eq!(module.public(), trust);
    assert!(module.events().is_empty());
    assert!(module.fault().is_none());
}

/// Both versions have the same number and the same times.
#[tokio::test]
async fn fleet_two_versions_share_no_mark_time_or_count() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    let applied = version(&before, "Applied", KID);
    let mut snapshot = before;
    snapshot.envelope.published_at_ms += 2 * 86_400_000;
    snapshot.envelope.upstream_observed_at_ms += 2 * 86_400_000;
    let release = release_with(&mut snapshot, &signer(KID), |upstream| {
        let zeta = upstream.get_mut("zeta").unwrap();
        let mini = zeta.models["mini"].clone();
        zeta.models.insert("other".into(), mini);
    });
    snapshot.signatures = release.signatures.clone();
    let other = Version {
        release,
        snapshot,
        signer: KID,
    };
    let time = |version: &Version| version.release.envelope.upstream_observed_at_ms;
    assert_eq!(time(&applied), time(&other));
    applied.publish(&mut fixture);
    let mut module = Module::new(fixture).await;
    other.publish(&mut module.fixture);
    assert!(!module.tick().await);
    assert_waiting(&module, CONFLICT).await;

    let path = module.store.path().to_owned();
    let models = |module: &Module| {
        let health = crate::health::report(&module.signals, crate::route::now_ms());
        health.metrics.unwrap()["model_count"].as_u64().unwrap()
    };
    let count = models(&module);
    module::execute(&path, "UPDATE store_release SET applied_at_ms = release");
    for (reason, sql) in [
        ("applied", "SELECT MAX(id) FROM observation"),
        ("both", "SELECT MIN(id) FROM observation"),
    ] {
        let observation = module::number(&path, sql);
        let now = fusiform_core::Timestamp(crate::route::now_ms());
        let marked = module
            .store
            .mark_observation_artifact(observation, reason, now);
        marked.unwrap();
    }

    other.attest(&mut module.fixture);
    module.fixture.head(3, KID);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    let number = |sql: &str| module::number(&path, sql);
    let applied_at = "SELECT applied_at_ms FROM store_release WHERE release = ";
    assert_eq!(number(&format!("{applied_at} 2")), 2);
    assert!(number(&format!("{applied_at} 3")) > 3);
    assert_eq!(models(&module), count + 1);
    let marks = "SELECT COUNT(*) FROM observation_artifact_event WHERE reason = ";
    assert_eq!(number(&format!("{marks} 'both'")), 1);
    assert_eq!(number(&format!("{marks} 'applied'")), 0);
}

/// The store moved on to releases that build on the other version.
#[tokio::test]
async fn fleet_two_versions_are_found_in_the_snapshot_after_a_restart() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    version(&before, "Applied", KID).publish(&mut fixture);
    let mut module = Module::new(fixture).await;
    version(&before, "Other", KID).approve(&mut module.fixture);
    let mut module = module.restart(|_| {});
    assert!(!module.tick().await);
    assert_waiting(&module, CONFLICT).await;
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(4).await;
    assert_eq!(module.events(), [Withdrawn, Verified]);
    assert_eq!(module.names()[1..], ["\"Other\"", "\"Mini 4\""]);
}

/// Only another document, signed by a permitted key, is a second version. Nothing
/// else may stop a computer.
#[tokio::test]
async fn fleet_two_versions_need_two_documents_with_permitted_signatures() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    version(&before, "Applied", KID).publish(&mut fixture);
    let mut module = Module::new(fixture).await;
    let again = version(&before, "Applied", NEW);
    again.publish(&mut module.fixture);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;

    // The head is signed, but the other release is not.
    let mut unsigned = version(&before, "Unsigned", KID);
    unsigned.release.signatures.sig = again.release.signatures.sig.clone();
    unsigned.publish(&mut module.fixture);
    assert!(!module.tick().await);
    assert!(module.issue().contains("signature"), "{}", module.issue());
    module.assert_served(3).await;
    assert_eq!(module.state()["conflict"], Value::Null);

    // The first signer is retired, and the history has the second signature.
    again.approve(&mut module.fixture);
    let cutoff = again.cutoff(&module.fixture);
    module.fixture.list(2, true, Some(cutoff));
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(4).await;
    assert!(module.events().is_empty());
}

/// The signed history names day files, and those start with release 2.
#[tokio::test]
async fn fleet_two_versions_of_the_first_release_wait_for_a_key_list() {
    let module = Module::new(Fixture::new(KID, KID).with_base_plan_price()).await;
    let mut first: Release = serde_json::from_slice(FIRST).unwrap();
    first.envelope.published_at_ms -= 1;
    first.signatures = sign_envelope(&first.envelope, KID, &signer(KID)).unwrap();
    let first = serde_json::to_vec(&first).unwrap();
    module.fixture.object("/v1/releases/1", first);
    let mut module = module.restart(module::change_price);
    assert!(!module.tick().await);
    module.assert(Verified, false, Reads::Unavailable).await;
    let fault = module.fault().expect("a reported fault");
    assert!(fault.contains("two signed versions"), "{fault}");
    assert_eq!(module.cursor(), 2);
    assert_eq!(module::price(&module), 1, "nothing was replaced");

    module.fixture.object("/v1/releases/1", FIRST.to_vec());
    module.machine.pass(1);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
}

/// A key that has signed only release 1 is retired, with a cutoff after it. The history
/// that agrees with the cutoff then decides over release 1 too.
#[tokio::test]
async fn fleet_two_versions_of_the_first_release_end_at_a_later_cutoff() {
    let mut fixture = Fixture::new(KID, KID);
    let published = fixture.replies.lock().unwrap().clone();
    let mut first: Release = serde_json::from_slice(FIRST).unwrap();
    first.envelope.published_at_ms -= 1;
    first.signatures = sign_envelope(&first.envelope, KID, &signer(KID)).unwrap();
    let keys = ReleaseKeys::from([(KID.into(), signer(KID).verifying_key())]);
    let received = serde_json::from_value(serde_json::to_value(&first).unwrap()).unwrap();
    let state = Verified::first(received, &keys, &ReaderRules::default()).unwrap();
    let snapshot = fixture.snapshot.clone();
    let mut history = snapshot.history_attestation.clone();
    history.as_mut().unwrap().body.history.truncate(1);
    fixture.snapshot = Snapshot {
        envelope: first.envelope.clone(),
        signatures: first.signatures.clone(),
        history_attestation: history,
        state: fusiform_release::State {
            upstream: state.upstream,
            curation_set: state.curation.set,
        },
    };
    fixture.object("/v1/releases/1", serde_json::to_vec(&first).unwrap());
    fixture.attest_first();
    fixture.head(1, KID);
    let mut module = Module::new(fixture).await;
    assert_eq!(module.cursor(), 1);
    let id = module.public().id;

    // The store names the other version as its head, and later continues it.
    let honest: Release = serde_json::from_slice(FIRST).unwrap();
    module.fixture.object("/v1/releases/1", FIRST.to_vec());
    module.fixture.snapshot.envelope = honest.envelope;
    module.fixture.head(1, KID);
    assert!(!module.tick().await);
    assert_waiting(&module, "only a key list can settle it").await;
    *module.fixture.replies.lock().unwrap() = published;
    module.fixture.snapshot = snapshot;
    module.fixture.head(2, NEW);
    module
        .fixture
        .list(2, true, Some(module.fixture.cutoff_two()));
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
    assert_ne!(module.public().id, id);
    assert!(module.fault().is_none());
}

#[tokio::test]
async fn fleet_two_versions_that_two_histories_approve_wait_for_a_third() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    let applied = version(&before, "Applied", KID);
    let other = version(&before, "Other", KID);
    applied.approve(&mut fixture);
    let mut module = Module::new(fixture).await;
    let trust = module.public();
    other.publish(&mut module.fixture);
    let day = json!({"day": DAY_THREE, "releases": [other.release]});
    let path = format!("/v1/history/days/{DAY_THREE}.json");
    let day = serde_json::to_vec(&day).unwrap();
    module.fixture.put_snapshot(&path, day, KID, false);
    module.fixture.next(NEW, Some("2026-11-23"));
    module.fixture.head(4, NEW);
    // Neither another poll nor a restart lets the published one win.
    for _ in 0..2 {
        for _ in 0..2 {
            assert!(!module.tick().await);
            let kept = module.assert(Verified, false, Reads::Unavailable).await;
            assert_eq!(kept, trust);
            let fault = module.fault().expect("a reported fault");
            assert!(fault.contains("two signed histories disagree"), "{fault}");
            module.machine.pass(60);
        }
        module = module.restart(|_| {});
    }
    assert_eq!(module.names()[1..], ["\"Applied\"", "\"Mini 4\""]);

    // A newer history covers what is applied here.
    module.fixture.snapshot = before;
    applied.approve(&mut module.fixture);
    let fourth = module.fixture.replies.lock().unwrap()["/v1/releases/4"].clone();
    let fourth: Release = serde_json::from_slice(&fourth.body).unwrap();
    let day = json!({"day": DAY_THREE, "releases": [applied.release, fourth]});
    let day = serde_json::to_vec(&day).unwrap();
    module.fixture.put_snapshot(&path, day, KID, true);
    module.fixture.head(4, NEW);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(4).await;
    assert_eq!(module.public(), trust);
}

/// A cutoff before the conflict drops both versions, although each has a permitted
/// signer.
#[tokio::test]
async fn fleet_two_versions_end_when_the_list_drops_both() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    fixture.next(KID, None);
    let third = fixture.snapshot.clone();
    fixture.next(NEW, None);
    fixture.head(2, NEW);
    let mut module = Module::new(fixture).await;
    assert_eq!(module.cursor(), 4);
    module.fixture.snapshot = third;
    module.fixture.snapshot.envelope.published_at_ms += 1;
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    assert!(!module.tick().await);
    assert_waiting(&module, "release 4 has two signed versions").await;
    module.fixture.close(true);
    module.fixture.snapshot = before;
    module.fixture.head(2, NEW);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
    assert!(module.fault().is_none());
}

/// A list that refuses one of the two versions settles the conflict.
#[tokio::test]
async fn fleet_two_versions_end_when_the_list_refuses_one() {
    for refused in [KID, NEW] {
        let mut fixture = Fixture::new(KID, KID);
        let before = fixture.snapshot.clone();
        version(&before, "Applied", KID).publish(&mut fixture);
        let mut module = Module::new(fixture).await;
        version(&before, "Other", NEW).publish(&mut module.fixture);
        assert!(!module.tick().await);
        assert_waiting(&module, CONFLICT).await;
        let cutoff = module.fixture.cutoff_two();
        let keys = [KID, NEW, LATER_CUTOFF_KEY].map(|kid| {
            model_key(
                kid,
                kid == refused,
                (kid == refused).then(|| cutoff.clone()),
            )
        });
        module.fixture.serve_keys(2, &keys);
        if refused == NEW {
            version(&before, "Applied", KID).publish(&mut module.fixture);
        }
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(3).await;
        let expected = if refused == KID { "Other" } else { "Applied" };
        assert_eq!(module.names()[1..], [format!("{expected:?}")]);
        assert!(module.fault().is_none());
    }
}
