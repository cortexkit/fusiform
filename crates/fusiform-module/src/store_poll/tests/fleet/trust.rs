//! The key list drives the trust file that other programs read. Each test checks
//! that file, `catalog.status` and a data read together.

use std::path::PathBuf;

use super::*;
use crate::store_poll::local_record::{LocalRecord, RecordFile};

pub(super) const RECORD: &str = "catalog-trust-record.json";

/// What a data read must return.
#[derive(Clone, Copy)]
pub(super) enum Reads {
    Served,
    Withdrawn,
    Unavailable,
}

pub(super) fn file(store: &CatalogStore) -> PathBuf {
    store.path().with_file_name("catalog-trust.json")
}

pub(super) fn signer_record(store: &CatalogStore) -> PathBuf {
    store.path().with_file_name("applied-catalog.jsonl")
}

pub(super) fn recorded_releases(store: &CatalogStore) -> LocalRecord {
    RecordFile::beside(store.path()).known().clone()
}

pub(super) fn saved_list(store: &CatalogStore) -> PathBuf {
    store.path().with_file_name("signing-key-list.json")
}

fn save_list(store: &CatalogStore, list: &[u8]) {
    let saved = json!({"root_id": ROOT, "list": std::str::from_utf8(list).unwrap()});
    std::fs::write(saved_list(store), saved.to_string()).unwrap();
}

pub(super) fn saved_seq(store: &CatalogStore) -> u64 {
    let saved: Value = serde_json::from_slice(&std::fs::read(saved_list(store)).unwrap()).unwrap();
    let envelope: Value = serde_json::from_str(saved["list"].as_str().unwrap()).unwrap();
    let document: Value = serde_json::from_str(envelope["document"].as_str().unwrap()).unwrap();
    document["seq"].as_u64().unwrap()
}

pub(super) fn on_disk(store: &CatalogStore) -> CatalogTrust {
    fusiform_protocol::read_catalog_trust(&file(store)).unwrap()
}

fn bytes_on_disk(store: &CatalogStore) -> Vec<u8> {
    std::fs::read(file(store)).unwrap()
}

fn recorded(store: &CatalogStore) -> CatalogTrustStatus {
    let record = store.path().with_file_name(RECORD);
    serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap()
}

pub(super) fn drain_events(signals: &Signals) -> Vec<CatalogTrustState> {
    let mut states = Vec::new();
    while let Some(event) = signals.catalog_trust.next_event() {
        states.push(event.state);
        signals.catalog_trust.event_published();
    }
    states
}

async fn assert_trust(
    store: &Arc<CatalogStore>,
    signals: &Arc<Signals>,
    state: CatalogTrustState,
    proof_pending: bool,
    reads: Reads,
) -> CatalogTrust {
    let trust = on_disk(store);
    assert_eq!(trust.state, state, "{trust:?}");
    let status = request(store, signals, br#"{"name":"catalog.status"}"#).await;
    let HandlerOutcome::Response(bytes) = status else {
        panic!("status must always answer: {status:?}");
    };
    let status: fusiform_protocol::StatusResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        status.trust.unwrap(),
        CatalogTrustStatus {
            trust: trust.clone(),
            proof_pending,
        }
    );
    let read = request(
        store,
        signals,
        br#"{"name":"catalog.get","arguments":{"provider_id":"zeta","model_id":"mini"}}"#,
    )
    .await;
    match (reads, read) {
        (Reads::Served, HandlerOutcome::Response(bytes)) => {
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["trust_id"], trust.id);
        }
        (Reads::Withdrawn, HandlerOutcome::ErrorWithDetail { code, detail, .. }) => {
            assert_eq!(code, CODE_CATALOG_WITHDRAWN);
            assert_eq!(detail["trust"], serde_json::to_value(&trust).unwrap());
        }
        (Reads::Unavailable, HandlerOutcome::Error { code, .. }) => assert_eq!(code, "unavailable"),
        (_, read) => panic!("unexpected data read: {read:?}"),
    }
    trust
}

/// A started module that has applied the fixture's releases under list 1.
pub(super) struct Module {
    pub(super) fixture: Fixture,
    pub(super) dir: tempfile::TempDir,
    pub(super) store: Arc<CatalogStore>,
    pub(super) poller: StorePoller,
    pub(super) signals: Arc<Signals>,
}

impl Module {
    pub(super) async fn new(fixture: Fixture) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = fixture.store(&dir);
        let (poller, signals) = fixture.start(&store);
        fixture.list(1, false, None);
        let mut module = Self {
            fixture,
            dir,
            store,
            poller,
            signals,
        };
        assert!(module.tick().await);
        let trust = module
            .assert(CatalogTrustState::Verified, false, Reads::Served)
            .await;
        assert_eq!(trust.key_list_seq, 1);
        drain_events(&module.signals);
        module
    }

    pub(super) async fn tick(&mut self) -> bool {
        self.poller.poll_tick(&self.store, &self.signals).await
    }

    pub(super) async fn assert(
        &self,
        state: CatalogTrustState,
        proof_pending: bool,
        reads: Reads,
    ) -> CatalogTrust {
        assert_trust(&self.store, &self.signals, state, proof_pending, reads).await
    }

    /// Stop the module, change the files it left, and start it again. Local
    /// copies of the signed files would prove the stored rows at once, and these
    /// tests look at the time before that.
    pub(super) fn restart(self, while_stopped: impl FnOnce(&CatalogStore)) -> Self {
        let Self {
            fixture,
            dir,
            store,
            poller,
            signals,
        } = self;
        drop((poller, signals));
        forget_local_files(&store);
        while_stopped(&store);
        drop(store);
        let store = fixture.store(&dir);
        let (poller, signals) = fixture.start(&store);
        Self {
            fixture,
            dir,
            store,
            poller,
            signals,
        }
    }

    pub(super) fn take(&self, path: &str) -> Vec<u8> {
        let mut replies = self.fixture.replies.lock().unwrap();
        replies.remove(path).unwrap().body
    }

    /// Withdraw because the signer is compromised, with its proof missing.
    async fn withdraw_as_compromised(&mut self) -> (CatalogTrust, Vec<u8>) {
        let cutoff = self.fixture.next(NEW, Some("2026-11-21")).unwrap();
        self.fixture.compromised_list(cutoff);
        let proof = self.take("/v1/snapshots/3");
        assert!(!self.tick().await);
        let trust = self
            .assert(CatalogTrustState::Withdrawn, true, Reads::Withdrawn)
            .await;
        (trust, proof)
    }
}

fn fixture() -> Fixture {
    Fixture::new(KID, KID)
}

/// Release 3 is signed by the first key, past the only cutoff it can get.
fn fixture_past_the_cutoff() -> Fixture {
    let mut fixture = fixture();
    fixture.next(KID, None);
    fixture.head(2, KID);
    fixture
}

/// Put something in the way of the saved list, so that it cannot be replaced.
fn block_saved_list(store: &CatalogStore) -> Vec<u8> {
    let saved = std::fs::read(saved_list(store)).unwrap();
    std::fs::remove_file(saved_list(store)).unwrap();
    std::fs::create_dir(saved_list(store)).unwrap();
    saved
}

fn unblock_saved_list(store: &CatalogStore, saved: &[u8]) {
    std::fs::remove_dir(saved_list(store)).unwrap();
    std::fs::write(saved_list(store), saved).unwrap();
}

#[tokio::test]
async fn fleet_trust_unauthorized_signer_withdraws_without_a_pending_proof() {
    let mut module = Module::new(fixture()).await;
    let before = on_disk(&module.store);
    module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    let trust = module
        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
        .await;
    assert_ne!(trust.id, before.id);
    assert_eq!(trust.key_list_seq, 2);
    assert!(trust.reason.contains("no longer authorized"), "{trust:?}");
    assert_eq!(saved_seq(&module.store), 2);
    assert_eq!(
        drain_events(&module.signals),
        [CatalogTrustState::Withdrawn]
    );
}

#[tokio::test]
async fn fleet_trust_compromised_signer_withdraws_while_its_proof_is_missing() {
    let mut module = Module::new(fixture()).await;
    let before = on_disk(&module.store);
    let (trust, _) = module.withdraw_as_compromised().await;
    assert_ne!(trust.id, before.id);
    assert_eq!(trust.key_list_seq, 2);
    assert_eq!(saved_seq(&module.store), 2);
    // Another poll without the proof is the same withdrawal.
    drain_events(&module.signals);
    assert!(!module.tick().await);
    assert_eq!(on_disk(&module.store), trust);
    assert!(drain_events(&module.signals).is_empty());
}

#[tokio::test]
async fn fleet_trust_retired_signer_stays_verified_while_its_proof_is_missing() {
    let mut module = Module::new(fixture()).await;
    let before = on_disk(&module.store);
    let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
    module.fixture.list(2, true, Some(cutoff));
    let proof = module.take("/v1/snapshots/3");
    assert!(!module.tick().await);
    let trust = module
        .assert(CatalogTrustState::Verified, true, Reads::Served)
        .await;
    assert_eq!(trust.id, before.id);
    assert_eq!(trust.key_list_seq, 2);
    assert!(drain_events(&module.signals).is_empty());

    // A restart keeps the same answer in the file. Only reads wait for the rows.
    let module = module.restart(|_| {});
    let restarted = module
        .assert(CatalogTrustState::Verified, true, Reads::Unavailable)
        .await;
    assert_eq!(restarted, trust);
    drop(proof);
}

#[tokio::test]
async fn fleet_trust_invalid_proof_withdraws_until_a_retry_proves_it() {
    let mut module = Module::new(fixture()).await;
    let before = on_disk(&module.store);
    let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
    module.fixture.list(2, true, Some(cutoff));
    forget_local_files(&module.store);
    let day = module.take(DAY_TWO);
    let mut altered = day.clone();
    altered.push(b' ');
    module.fixture.object(DAY_TWO, altered);
    assert!(!module.tick().await);
    let withdrawn = module
        .assert(CatalogTrustState::Withdrawn, true, Reads::Withdrawn)
        .await;
    assert_ne!(withdrawn.id, before.id);
    assert!(withdrawn.reason.contains(PROOF_FAILED), "{withdrawn:?}");
    assert!(!module.tick().await);
    assert_eq!(
        module
            .assert(CatalogTrustState::Withdrawn, true, Reads::Withdrawn)
            .await,
        withdrawn
    );

    module.fixture.object(DAY_TWO, day);
    module.fixture.head(3, NEW);
    assert!(module.tick().await);
    let recovered = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_ne!(recovered.id, withdrawn.id);
    assert_ne!(recovered.id, before.id);
}

#[tokio::test]
async fn fleet_trust_proof_after_a_withdrawal_recovers_with_a_new_id() {
    let mut module = Module::new(fixture()).await;
    let before = on_disk(&module.store);
    let (withdrawn, proof) = module.withdraw_as_compromised().await;
    drain_events(&module.signals);
    module.fixture.object("/v1/snapshots/3", proof);
    // The advertised release is still the compromised one, so the poll fails.
    // The proven catalog is served all the same.
    assert!(!module.tick().await);
    let recovered = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_ne!(recovered.id, withdrawn.id);
    assert_ne!(recovered.id, before.id);
    assert!(recovered.since_ms > 0);
    assert_eq!(recovered.key_list_seq, 2);
    assert_eq!(recovered.reason, "");
    assert_eq!(drain_events(&module.signals), [CatalogTrustState::Verified]);
}

#[tokio::test]
async fn fleet_trust_stays_withdrawn_after_a_restart_until_the_rows_are_proven() {
    let mut module = Module::new(fixture()).await;
    let (withdrawn, proof) = module.withdraw_as_compromised().await;
    let mut module = module.restart(|_| {});
    assert_eq!(
        module
            .assert(CatalogTrustState::Withdrawn, true, Reads::Withdrawn)
            .await,
        withdrawn
    );
    module.fixture.object("/v1/snapshots/3", proof);
    // Known signers alone do not end the withdrawal. The rows were changed, and
    // there is no room to put them right.
    let db = rusqlite::Connection::open(module.store.path()).unwrap();
    db.execute("DELETE FROM era WHERE id = (SELECT MAX(id) FROM era)", [])
        .unwrap();
    drop(db);
    module.poller.machine.free_space = Arc::new(|_| Some(0));
    assert!(!module.tick().await);
    assert_eq!(on_disk(&module.store), withdrawn);
    assert!(is_withdrawn(&module.signals));

    // The head is still the refused one. The proven cutoff is enough.
    module = module.restart(|_| {});
    assert!(!module.tick().await);
    let recovered = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_ne!(recovered.id, withdrawn.id);
}

#[tokio::test]
async fn fleet_trust_proof_without_a_withdrawal_keeps_the_id() {
    let mut module = Module::new(fixture()).await;
    let before = on_disk(&module.store);
    let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
    module.fixture.list(2, true, Some(cutoff));
    let proof = module.take("/v1/snapshots/3");
    assert!(!module.tick().await);
    module
        .assert(CatalogTrustState::Verified, true, Reads::Served)
        .await;
    module.fixture.object("/v1/snapshots/3", proof);
    module.fixture.head(3, NEW);
    assert!(module.tick().await);
    let proven = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(proven.id, before.id);
    assert_eq!(proven.since_ms, before.since_ms);
    assert!(drain_events(&module.signals).is_empty());
}

#[tokio::test]
async fn fleet_trust_running_restart_proof_leaves_the_file_untouched() {
    let module = Module::new(fixture()).await;
    let before = bytes_on_disk(&module.store);
    let mut module = module.restart(|_| {});
    module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    let head = module.take("/v1/head");
    assert!(!module.tick().await);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    assert_eq!(bytes_on_disk(&module.store), before);
    module.fixture.object("/v1/head", head);
    assert!(module.tick().await);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(bytes_on_disk(&module.store), before);
}

#[tokio::test]
async fn fleet_trust_damaged_rows_leave_the_file_untouched_until_the_list_withdraws() {
    let module = Module::new(fixture()).await;
    let before = bytes_on_disk(&module.store);
    let mut module = module.restart(|store| {
        let db = rusqlite::Connection::open(store.path()).unwrap();
        let changed = db
            .execute(
                "UPDATE store_release SET state_hash = ?1 WHERE release = 1",
                ["0".repeat(64)],
            )
            .unwrap();
        assert_eq!(changed, 1);
    });
    module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    // Rebuilding the rows is no change of trust.
    for _ in 0..2 {
        assert!(module.tick().await);
        module
            .assert(CatalogTrustState::Verified, false, Reads::Served)
            .await;
        assert_eq!(bytes_on_disk(&module.store), before);
    }
    module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    module
        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
        .await;
}

/// Forge one entry, so that the record no longer names the signers.
fn damage_signer_record(store: &CatalogStore) {
    let record = std::fs::read_to_string(signer_record(store)).unwrap();
    let kid = format!("\"kid\":\"{KID}\"");
    let damaged = record.replacen(&kid, "\"kid\":\"unknown-key\"", 1);
    assert_ne!(damaged, record);
    std::fs::write(signer_record(store), damaged).unwrap();
}

fn forget_signers(store: &CatalogStore) {
    std::fs::remove_file(signer_record(store)).unwrap();
}

#[tokio::test]
async fn fleet_trust_damaged_signer_record_is_not_a_withdrawal() {
    let module = Module::new(fixture()).await;
    let before = bytes_on_disk(&module.store);
    let mut module = module.restart(damage_signer_record);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    // The list has no suspect key. Comparing the stored rows with the signed
    // archive names the signers again and repairs the record.
    assert!(module.tick().await);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(bytes_on_disk(&module.store), before);
    let record = recorded_releases(&module.store);
    assert_eq!(record.releases[0].signature.kid, KID);
}

/// Restart without a usable signer record, then learn list 2: either it is
/// already on disk at the start, or the first poll downloads it. The snapshots
/// that prove a cutoff come back only after that.
async fn learn_list_two(
    module: Module,
    at_start: bool,
    list: &[u8],
    lose_signers: fn(&CatalogStore),
) -> Module {
    let paths = ["/v1/head", "/v1/snapshots/2", "/v1/snapshots/3"];
    let mut away = Vec::new();
    for path in paths {
        let reply = module.fixture.replies.lock().unwrap().remove(path);
        away.extend(reply.map(|reply| (path, reply)));
    }
    let mut module = module.restart(|store| {
        lose_signers(store);
        if at_start {
            save_list(store, list);
        }
    });
    if !at_start {
        assert_eq!(on_disk(&module.store).state, CatalogTrustState::Verified);
        assert!(!module.tick().await);
        assert_eq!(saved_seq(&module.store), 2);
    }
    for (path, reply) in away {
        module.fixture.object(path, reply.body);
    }
    module
}

#[tokio::test]
async fn fleet_trust_unknown_signer_withdraws_for_a_compromised_key_until_the_restart_proof() {
    for lose_signers in [forget_signers, damage_signer_record] {
        for at_start in [false, true] {
            let mut module = Module::new(fixture()).await;
            let before = on_disk(&module.store);
            let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
            module.fixture.compromised_list(cutoff);
            let list = module.fixture.replies.lock().unwrap()[LIST].body.clone();
            let mut module = learn_list_two(module, at_start, &list, lose_signers).await;
            let withdrawn = module
                .assert(CatalogTrustState::Withdrawn, true, Reads::Withdrawn)
                .await;
            assert_ne!(withdrawn.id, before.id);
            assert!(withdrawn.reason.contains("unknown signer"), "{withdrawn:?}");

            // The head is still the refused one. The proven cutoff is enough to
            // compare the stored rows with the approved history.
            assert!(!module.tick().await);
            let recovered = module
                .assert(CatalogTrustState::Verified, false, Reads::Served)
                .await;
            assert_ne!(recovered.id, withdrawn.id);
            assert_ne!(recovered.id, before.id);
        }
    }
}

#[tokio::test]
async fn fleet_trust_unknown_signer_withdraws_for_a_key_closed_without_a_cutoff() {
    // Whether the closed key is the one that signed the applied releases.
    for signed_by_closed in [false, true] {
        for at_start in [false, true] {
            let mut module = Module::new(fixture()).await;
            let before = on_disk(&module.store);
            let list = module.fixture.serve_keys(
                2,
                &[
                    model_key(KID, signed_by_closed, None),
                    model_key(NEW, false, None),
                    model_key(LATER_CUTOFF_KEY, true, None),
                ],
            );
            module.fixture.next(NEW, Some("2026-11-21")).unwrap();
            module.fixture.head(3, NEW);
            let mut module = learn_list_two(module, at_start, &list, forget_signers).await;
            // The trust record still names the keys that signed the releases.
            let withdrawn = module
                .assert(
                    CatalogTrustState::Withdrawn,
                    !signed_by_closed,
                    Reads::Withdrawn,
                )
                .await;
            assert_ne!(withdrawn.id, before.id);

            assert_eq!(module.tick().await, !signed_by_closed);
            if signed_by_closed {
                let refused = module
                    .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
                    .await;
                assert_eq!(refused.id, withdrawn.id);
                assert!(
                    refused.reason.contains("no longer authorized"),
                    "{refused:?}"
                );
                // The signers are unknown again after a restart. What the
                // archive showed under this list still stands.
                module.fixture.replies.lock().unwrap().clear();
                let mut module = module.restart(|_| {});
                assert!(!module.tick().await);
                assert_eq!(
                    module
                        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
                        .await,
                    refused
                );
            } else {
                let recovered = module
                    .assert(CatalogTrustState::Verified, false, Reads::Served)
                    .await;
                assert_ne!(recovered.id, withdrawn.id);
                assert_ne!(recovered.id, before.id);
            }
        }
    }
}

#[tokio::test]
async fn fleet_trust_unknown_signer_stays_verified_for_a_key_retired_with_a_cutoff() {
    for past_cutoff in [false, true] {
        for at_start in [false, true] {
            let fixture = if past_cutoff {
                fixture_past_the_cutoff()
            } else {
                fixture()
            };
            let mut module = Module::new(fixture).await;
            let before = on_disk(&module.store);
            let cutoff = if past_cutoff {
                module.fixture.next(NEW, None);
                module.fixture.head(2, NEW);
                module.fixture.cutoff_two()
            } else {
                let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
                module.fixture.head(3, NEW);
                cutoff
            };
            let list = module.fixture.list(2, true, Some(cutoff));
            let mut module = learn_list_two(module, at_start, &list, forget_signers).await;
            // The trust record still names the signer of the last release.
            let (state, reads) = if past_cutoff {
                (CatalogTrustState::Withdrawn, Reads::Withdrawn)
            } else {
                (CatalogTrustState::Verified, Reads::Unavailable)
            };
            let trust = module.assert(state, true, reads).await;
            assert_eq!(trust.id == before.id, !past_cutoff);

            assert_eq!(module.tick().await, !past_cutoff);
            if past_cutoff {
                let restored = module
                    .assert(CatalogTrustState::Verified, false, Reads::Served)
                    .await;
                assert_ne!(restored.id, before.id);
                assert_eq!(module.signals.store_applied_release(), Some(2));
            } else {
                let proven = module
                    .assert(CatalogTrustState::Verified, false, Reads::Served)
                    .await;
                assert_eq!(proven.id, before.id);
            }
        }
    }
}

#[tokio::test]
async fn fleet_trust_closed_keys_of_other_purposes_never_touch_the_catalog() {
    let other = |purpose: &str, seed: u8, state: &str| {
        json!({
            "purpose": purpose,
            "key_id": KID,
            "public_key": hex::encode(key(seed).verifying_key().as_bytes()),
            "state": state,
        })
    };
    for at_start in [false, true] {
        let module = Module::new(fixture()).await;
        let before = on_disk(&module.store);
        // The other keys even share the model signer's name.
        let list = module.fixture.serve_keys(
            2,
            &[
                model_key(KID, false, None),
                model_key(NEW, false, None),
                other("release-index", 61, "compromised"),
                other("harness-versions", 62, "retired"),
                other("future-purpose", 63, "compromised"),
            ],
        );
        let mut module = learn_list_two(module, at_start, &list, forget_signers).await;
        let trust = module
            .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
            .await;
        assert_eq!(trust.id, before.id);
        assert!(module.tick().await);
        let served = module
            .assert(CatalogTrustState::Verified, false, Reads::Served)
            .await;
        assert_eq!(served, trust);
    }
}

#[tokio::test]
async fn fleet_trust_failed_fetch_and_refused_release_leave_the_file_untouched() {
    let mut fixture = fixture();
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    fixture.serve_keys(1, &[model_key(KID, false, None)]);
    assert!(poller.poll_tick(&store, &signals).await);
    let before = bytes_on_disk(&store);

    fixture.next(NEW, None);
    fixture.head(2, NEW);
    assert!(!poller.poll_tick(&store, &signals).await);
    assert_trust(
        &store,
        &signals,
        CatalogTrustState::Verified,
        false,
        Reads::Served,
    )
    .await;
    assert_eq!(bytes_on_disk(&store), before);

    fixture.replies.lock().unwrap().clear();
    assert!(!poller.poll_tick(&store, &signals).await);
    assert_trust(
        &store,
        &signals,
        CatalogTrustState::Verified,
        false,
        Reads::Served,
    )
    .await;
    assert_eq!(bytes_on_disk(&store), before);
}

#[tokio::test]
async fn fleet_trust_withdrawal_retries_an_unsaved_key_list_under_the_same_id() {
    let mut module = Module::new(fixture()).await;
    let saved = block_saved_list(&module.store);
    module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    let withdrawn = module
        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
        .await;
    // The file is ahead. Nothing else may claim the withdrawal is complete.
    assert_eq!(
        recorded(&module.store).trust.state,
        CatalogTrustState::Verified
    );
    assert!(drain_events(&module.signals).is_empty());

    unblock_saved_list(&module.store, &saved);
    assert_eq!(saved_seq(&module.store), 1);
    assert!(!module.tick().await);
    assert_eq!(
        module
            .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
            .await,
        withdrawn
    );
    assert_eq!(saved_seq(&module.store), 2);
    assert_eq!(recorded(&module.store).trust, withdrawn);
    assert_eq!(
        drain_events(&module.signals),
        [CatalogTrustState::Withdrawn]
    );
}

#[tokio::test]
async fn fleet_trust_withdrawal_survives_a_crash_before_the_key_list_is_saved() {
    let mut module = Module::new(fixture()).await;
    let saved = block_saved_list(&module.store);
    let list = module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    let withdrawn = on_disk(&module.store);
    assert_eq!(withdrawn.state, CatalogTrustState::Withdrawn);

    // Restart offline, with the list that still authorizes the catalog.
    let mut module = module.restart(|store| {
        unblock_saved_list(store, &saved);
    });
    module.take(LIST);
    assert!(!module.tick().await);
    assert_eq!(saved_seq(&module.store), 1);
    assert_eq!(
        module
            .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
            .await,
        withdrawn
    );
    // The older list, served again, cannot undo it either.
    module.fixture.list(1, false, None);
    module.tick().await;
    assert_eq!(on_disk(&module.store), withdrawn);

    serve_list(&module.fixture.replies, &list);
    assert!(!module.tick().await);
    assert_eq!(saved_seq(&module.store), 2);
    assert_eq!(
        module
            .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
            .await,
        withdrawn
    );
}

#[tokio::test]
async fn fleet_trust_recovery_crash_before_the_commit_stays_withdrawn() {
    let mut module = Module::new(fixture()).await;
    let (withdrawn, proof) = module.withdraw_as_compromised().await;
    module.fixture.object("/v1/snapshots/3", proof);
    // The signer record of the verified catalog cannot be saved.
    let signers = std::fs::read(signer_record(&module.store)).unwrap();
    std::fs::remove_file(signer_record(&module.store)).unwrap();
    std::fs::create_dir(signer_record(&module.store)).unwrap();
    assert!(!module.tick().await);
    let failed = on_disk(&module.store);
    assert_eq!(failed, withdrawn);

    let mut module = module.restart(|store| {
        std::fs::remove_dir(signer_record(store)).unwrap();
        std::fs::write(signer_record(store), signers).unwrap();
    });
    assert_eq!(on_disk(&module.store), withdrawn);
    module.fixture.head(3, NEW);
    assert!(module.tick().await);
    let recovered = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_ne!(recovered.id, withdrawn.id);
}

#[tokio::test]
async fn fleet_trust_deleted_files_follow_the_stored_key_list() {
    let delete = |store: &CatalogStore| {
        std::fs::remove_file(file(store)).unwrap();
        std::fs::remove_file(store.path().with_file_name(RECORD)).unwrap();
    };
    for (compromised, proof_pending) in [(false, false), (true, true)] {
        let mut module = Module::new(fixture()).await;
        if compromised {
            module.withdraw_as_compromised().await;
        } else {
            module.fixture.list(2, true, None);
            assert!(!module.tick().await);
        }
        let before = on_disk(&module.store);
        module.fixture.replies.lock().unwrap().clear();
        let mut module = module.restart(delete);
        for _ in 0..2 {
            let trust = module
                .assert(
                    CatalogTrustState::Withdrawn,
                    proof_pending,
                    Reads::Withdrawn,
                )
                .await;
            assert_ne!(trust.id, before.id);
            assert!(trust.since_ms > 0);
            assert_eq!(trust.key_list_seq, 2);
            assert!(!module.tick().await);
        }
    }

    // Under a list that authorizes the catalog, this is still not an upgrade:
    // copies without an id must not count as current.
    let module = Module::new(fixture()).await.restart(delete);
    let trust = module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    assert!(trust.since_ms > 0);
}

#[tokio::test]
async fn fleet_trust_withdrawal_survives_an_offline_restart() {
    let mut module = Module::new(fixture()).await;
    module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    let withdrawn = bytes_on_disk(&module.store);
    module.fixture.replies.lock().unwrap().clear();
    let mut module = module.restart(|_| {});
    for _ in 0..2 {
        module
            .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
            .await;
        assert_eq!(bytes_on_disk(&module.store), withdrawn);
        assert!(!module.tick().await);
    }
}

#[tokio::test]
async fn fleet_trust_restart_after_a_recovery_does_not_withdraw_again() {
    let mut module = Module::new(fixture()).await;
    let (_, proof) = module.withdraw_as_compromised().await;
    module.fixture.object("/v1/snapshots/3", proof);
    module.fixture.head(3, NEW);
    assert!(module.tick().await);
    let recovered = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;

    let list = module.take(LIST);
    let mut module = module.restart(|_| {});
    // The proof is not in memory any more, but it was checked under this list.
    module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    assert!(!module.tick().await);
    let restarted = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(restarted, recovered);
    serve_list(&module.fixture.replies, &list);
    assert!(module.tick().await);
    let served = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(served, recovered);
}

#[tokio::test]
async fn fleet_trust_key_list_renewal_advances_the_sequence_and_keeps_the_id() {
    let mut module = Module::new(fixture()).await;
    let before = on_disk(&module.store);
    module.fixture.list(2, false, None);
    assert!(module.tick().await);
    let renewed = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(
        renewed,
        CatalogTrust {
            key_list_seq: 2,
            ..before
        }
    );
    assert_eq!(recorded(&module.store).trust, renewed);
    assert!(drain_events(&module.signals).is_empty());
}

const NEW_ROOT: (&str, u8) = ("replacement-fixture-root", 26);

impl Module {
    /// Install a build with another root, which carries the list `keys`.
    fn change_root(mut self, seq: u64, keys: &[Value]) -> Self {
        self.fixture.replies.lock().unwrap().remove(LIST);
        self.fixture.root = NEW_ROOT;
        self.fixture.bundled = Some(self.fixture.sign_keys(seq, keys));
        self.restart(|_| {})
    }

    fn serve_under_old_root(&mut self, seq: u64, keys: &[Value]) {
        self.fixture.root = (ROOT, 25);
        self.fixture.serve_keys(seq, keys);
        self.fixture.root = NEW_ROOT;
    }

    async fn at_sequence_five() -> Self {
        let mut module = Self::new(fixture()).await;
        module.fixture.list(5, false, None);
        assert!(module.tick().await);
        assert_eq!(on_disk(&module.store).key_list_seq, 5);
        module
    }
}

#[tokio::test]
async fn fleet_trust_new_root_keeps_the_id_of_a_catalog_that_still_verifies() {
    let module = Module::at_sequence_five().await;
    let before = on_disk(&module.store);
    let active = [model_key(KID, false, None), model_key(NEW, false, None)];
    let mut module = module.change_root(1, &active);
    let trust = module
        .assert(CatalogTrustState::Verified, false, Reads::Unavailable)
        .await;
    assert_eq!(
        trust,
        CatalogTrust {
            key_list_seq: 1,
            ..before
        }
    );
    assert!(drain_events(&module.signals).is_empty());

    module.fixture.serve_keys(1, &active);
    assert!(module.tick().await);
    let served = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(served, trust);

    // The old root has no say any more, not even with a higher sequence.
    let file = bytes_on_disk(&module.store);
    module.serve_under_old_root(
        6,
        &[model_key(KID, true, None), model_key(NEW, false, None)],
    );
    assert!(!module.tick().await);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(bytes_on_disk(&module.store), file);

    module.fixture.serve_keys(2, &active);
    assert!(module.tick().await);
    let renewed = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!((renewed.id, renewed.key_list_seq), (trust.id, 2));
}

#[tokio::test]
async fn fleet_trust_new_root_withdraws_a_catalog_that_no_longer_verifies() {
    // Under another root, even the same sequence is a different list.
    for seq in [1, 5] {
        let module = Module::at_sequence_five().await;
        let before = on_disk(&module.store);
        let closed = [model_key(KID, true, None), model_key(NEW, false, None)];
        let mut module = module.change_root(seq, &closed);
        let withdrawn = module
            .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
            .await;
        assert_ne!(withdrawn.id, before.id);
        assert_eq!(withdrawn.key_list_seq, seq);

        // The old root cannot bring the catalog back.
        let active = [model_key(KID, false, None), model_key(NEW, false, None)];
        module.serve_under_old_root(6, &active);
        for _ in 0..2 {
            assert!(!module.tick().await);
            module = module.restart(|_| {});
            assert_eq!(
                module
                    .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
                    .await,
                withdrawn
            );
        }
    }
}

#[tokio::test]
async fn fleet_trust_new_root_can_end_a_withdrawal_from_a_higher_old_sequence() {
    let mut module = Module::at_sequence_five().await;
    module.fixture.list(6, true, None);
    assert!(!module.tick().await);
    let withdrawn = module
        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
        .await;
    assert_eq!(withdrawn.key_list_seq, 6);

    let active = [model_key(KID, false, None), model_key(NEW, false, None)];
    let mut module = module.change_root(1, &active);
    let kept = module
        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
        .await;
    assert_eq!(kept.id, withdrawn.id);
    module.fixture.serve_keys(1, &active);
    assert!(module.tick().await);
    let recovered = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_ne!(recovered.id, withdrawn.id);
    assert_eq!(recovered.key_list_seq, 1);
}

#[tokio::test]
async fn fleet_trust_newer_bundled_list_is_judged_before_it_is_saved() {
    let mut module = Module::new(fixture()).await;
    module.take(LIST);
    let closed = [model_key(KID, true, None), model_key(NEW, false, None)];
    module.fixture.bundled = Some(module.fixture.sign_keys(2, &closed));
    let mut module = module.restart(|_| {});
    let withdrawn = module
        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
        .await;
    assert_eq!(withdrawn.key_list_seq, 2);
    assert_eq!(saved_seq(&module.store), 1);
    assert!(!module.tick().await);
    assert_eq!(saved_seq(&module.store), 2);
    assert_eq!(on_disk(&module.store), withdrawn);
}
