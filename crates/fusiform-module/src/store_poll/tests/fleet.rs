use cortexkit_trust::{issuer, HistoryEvidence, Purpose, RefusalKind, TrustRoot};
use ed25519_dalek::Signer;
use fusiform_release::{sign_history_attestation, HistoryAttestation, HistoryFile};
use subc_client_rs::HandlerOutcome;
use subc_protocol::session::HealthStatus;

use fusiform_protocol::{
    refusal::CODE_CATALOG_WITHDRAWN, CatalogTrust, CatalogTrustState, CatalogTrustStatus,
};

use crate::source::Source;

use super::{
    super::key_list::tests::{http, serve_list, Replies, Requests, Response},
    *,
};

mod approved;
mod daemon;
mod jump;
mod recovery;
mod restart;
mod trust;
mod two_versions;

const NEW: &str = "new-models-key";
const LATER_CUTOFF_KEY: &str = "later-cutoff-key";
const ROOT: &str = "model-fixture-root";
const LIST: &str = "/.well-known/cortexkit-keys.json";
const DAY_TWO: &str = "/v1/history/days/2026-11-19.json";

/// The local copy of a history file, by the name that its content gives it.
fn day_copy(fixture: &Fixture, path: &str) -> String {
    let hash = sha256(&fixture.replies.lock().unwrap()[path].body);
    Archive::history_name(path.trim_start_matches('/'), hash)
}

const WITHDRAWN: &str = "applied release 1: its signer is no longer authorized at that release under key-list sequence 2; separately approved recovery is needed";
const PROOF_PENDING: &str = "waiting for cutoff proof";
const PROOF_FAILED: &str = "cutoff proof failed";

async fn request(store: &Arc<CatalogStore>, signals: &Arc<Signals>, body: &[u8]) -> HandlerOutcome {
    crate::serve_request(store.clone(), signals.clone(), body.to_vec()).await
}

async fn assert_catalog_serves(store: &Arc<CatalogStore>, signals: &Arc<Signals>) {
    let response = request(
        store,
        signals,
        br#"{"name":"catalog.get","arguments":{"provider_id":"zeta","model_id":"mini"}}"#,
    )
    .await;
    assert!(
        matches!(response, HandlerOutcome::Response(_)),
        "{response:?}"
    );
}

async fn assert_refused(
    store: &Arc<CatalogStore>,
    signals: &Arc<Signals>,
    body: &[u8],
    expected: &str,
) {
    let response = request(store, signals, body).await;
    let HandlerOutcome::Error { code, message } = response else {
        panic!(
            "expected unavailable, not catalog data: {}",
            String::from_utf8_lossy(body)
        );
    };
    assert_eq!(code, "unavailable");
    assert!(message.contains(expected), "{message}");
}

fn proof_pending(signals: &Signals) -> bool {
    signals.catalog_trust.snapshot().unwrap().proof_pending
}

fn is_withdrawn(signals: &Signals) -> bool {
    signals.catalog_trust.snapshot().unwrap().trust.state == CatalogTrustState::Withdrawn
}

/// Remove the verified copies, so that a check has to download every file.
fn forget_local_files(store: &CatalogStore) {
    let _ = std::fs::remove_dir_all(store.path().with_file_name("signed-archive"));
}

async fn assert_withdrawn(
    store: &Arc<CatalogStore>,
    signals: &Arc<Signals>,
    body: &[u8],
    expected: &str,
) {
    let response = request(store, signals, body).await;
    let HandlerOutcome::ErrorWithDetail { code, detail, .. } = response else {
        panic!("expected {CODE_CATALOG_WITHDRAWN}, got {response:?}");
    };
    assert_eq!(code, CODE_CATALOG_WITHDRAWN);
    let reason = detail["trust"]["reason"].as_str().unwrap();
    assert!(reason.contains(expected), "{reason}");
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

struct Fixture {
    url: Url,
    replies: Replies,
    requests: Requests,
    snapshot: Snapshot,
    root: (&'static str, u8),
    bundled: Option<Vec<u8>>,
}

impl Fixture {
    fn new(release_signer: &str, attestation_signer: &str) -> Self {
        let (url, replies, requests) = http();
        let snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
        let mut fixture = Self {
            url,
            replies,
            requests,
            snapshot,
            root: (ROOT, 25),
            bundled: None,
        };
        fixture.object("/v1/history/base.json", BASE.to_vec());
        fixture.object("/v1/releases/1", FIRST.to_vec());
        let mut day: Value = serde_json::from_slice(DAY).unwrap();
        let mut release: Release = serde_json::from_value(day["releases"][0].clone()).unwrap();
        release.signatures =
            sign_envelope(&release.envelope, release_signer, &signer(release_signer)).unwrap();
        day["releases"][0] = serde_json::to_value(&release).unwrap();
        fixture.snapshot.signatures = release.signatures.clone();
        fixture.object("/v1/releases/2", serde_json::to_vec(&release).unwrap());
        let day = serde_json::to_vec(&day).unwrap();
        fixture.put_snapshot(DAY_TWO, day, attestation_signer, true);
        fixture.head(2, release_signer);
        fixture
    }

    fn object(&self, path: &str, body: Vec<u8>) {
        self.replies.lock().unwrap().insert(
            path.into(),
            Response {
                status: 200,
                headers: String::new(),
                body,
            },
        );
    }

    fn put_snapshot(
        &mut self,
        day_path: &str,
        day: Vec<u8>,
        attester: &str,
        replace_day: bool,
    ) -> Value {
        let number = self.snapshot.envelope.release;
        let mut body = self
            .snapshot
            .history_attestation
            .as_ref()
            .unwrap()
            .body
            .clone();
        let file = day_path.trim_start_matches("/v1/history/").into();
        if replace_day {
            body.history.pop().unwrap();
        }
        body.history.push(HistoryFile {
            file,
            sha256: sha256(&day),
        });
        body.release = NonZeroU64::new(number).unwrap();
        body.state_hash = self.snapshot.envelope.state_hash;
        let attestation = HistoryAttestation {
            signatures: sign_history_attestation(&body, attester, &signer(attester)),
            body,
        };
        let raw_attestation = serde_json::to_string_pretty(&attestation).unwrap();
        self.snapshot.history_attestation = None;
        let without_history = serde_json::to_string(&self.snapshot).unwrap();
        let raw_snapshot = format!(
            "{},\"history_attestation\": \n {raw_attestation} \n}}\n",
            without_history.strip_suffix('}').unwrap()
        );
        self.snapshot.history_attestation = Some(attestation);
        self.object(day_path, day);
        self.object(
            &format!("/v1/snapshots/{number}"),
            raw_snapshot.as_bytes().to_vec(),
        );
        json!({
            "release": number,
            "state_hash": self.snapshot.envelope.state_hash,
            "snapshot_sha256": sha256(raw_snapshot.as_bytes()),
            "history_sha256": sha256(raw_attestation.as_bytes()),
        })
    }

    fn next(&mut self, kid: &str, day: Option<&str>) -> Option<Value> {
        if day.is_some() {
            self.snapshot.envelope.published_at_ms += 2 * 86_400_000;
            self.snapshot.envelope.upstream_observed_at_ms += 2 * 86_400_000;
        }
        let mut release = next_named_release(&mut self.snapshot, &signer(kid));
        release.signatures = sign_envelope(&release.envelope, kid, &signer(kid)).unwrap();
        self.snapshot.signatures = release.signatures.clone();
        let bytes = serde_json::to_vec(&release).unwrap();
        self.object(&format!("/v1/releases/{}", release.envelope.release), bytes);
        day.map(|day| {
            let path = format!("/v1/history/days/{day}.json");
            self.put_snapshot(
                &path,
                serde_json::to_vec(&json!({"day": day, "releases": [release]})).unwrap(),
                kid,
                false,
            )
        })
    }

    fn head(&self, latest_snapshot: u64, kid: &str) {
        let envelope = &self.snapshot.envelope;
        let head = HeadBody {
            release: NonZeroU64::new(envelope.release).unwrap(),
            latest_snapshot,
            state_hash: envelope.state_hash,
            published_at_ms: envelope.published_at_ms,
        };
        let signatures = sign_head(&head, kid, &signer(kid)).unwrap();
        self.object(
            "/v1/head",
            serde_json::to_vec(&Head { head, signatures }).unwrap(),
        );
    }

    fn cutoff_two(&self) -> Value {
        #[derive(serde::Deserialize)]
        struct Raw {
            history_attestation: Box<serde_json::value::RawValue>,
        }
        let replies = self.replies.lock().unwrap();
        let bytes = &replies["/v1/snapshots/2"].body;
        let raw: Raw = serde_json::from_slice(bytes).unwrap();
        let snapshot: Snapshot = serde_json::from_slice(bytes).unwrap();
        json!({"release": 2, "state_hash": snapshot.envelope.state_hash,
            "snapshot_sha256": sha256(bytes), "history_sha256": sha256(raw.history_attestation.get().as_bytes())})
    }

    fn list(&self, seq: u64, closed: bool, cutoff: Option<Value>) -> Vec<u8> {
        self.serve_keys(
            seq,
            &[model_key(KID, closed, cutoff), model_key(NEW, false, None)],
        )
    }

    fn compromised_list(&self, cutoff: Value) {
        let mut compromised = model_key(KID, true, Some(cutoff));
        compromised["state"] = json!("compromised");
        self.serve_keys(2, &[compromised, model_key(NEW, false, None)]);
    }

    fn with_base_plan_price(mut self) -> Self {
        let mut base: Value = serde_json::from_slice(BASE).unwrap();
        base["tables"]["plan_price_era"] = json!([{
            "id": 1, "provider_id": "zeta", "tier": "team", "minor_units": 2000,
            "exponent": 2, "currency": "USD", "period": "month", "boundary_kind": "asserted",
            "boundary_at_ms": 1795046399998_i64, "established_by": "fixture",
            "established_at_ms": 1795046399998_i64, "review_by_ms": 1826582399998_i64,
            "source_ref": "https://example.test/plan"
        }]);
        let base = serde_json::to_vec(&base).unwrap();
        self.snapshot
            .history_attestation
            .as_mut()
            .unwrap()
            .body
            .history[0]
            .sha256 = sha256(&base);
        self.object("/v1/history/base.json", base);
        let day = self.replies.lock().unwrap()[DAY_TWO].body.clone();
        self.put_snapshot(DAY_TWO, day, KID, true);
        self
    }

    fn serve_keys(&self, seq: u64, keys: &[Value]) -> Vec<u8> {
        let bytes = self.sign_keys(seq, keys);
        serve_list(&self.replies, &bytes);
        bytes
    }

    fn sign_keys(&self, seq: u64, keys: &[Value]) -> Vec<u8> {
        let (root_id, seed) = self.root;
        let root = key(seed);
        let document =
            json!({"format": "cortexkit-keys/v1", "seq": seq, "issued_at": "2026-12-01T00:00:00Z",
            "keys": keys})
            .to_string();
        let signature = root.sign(&issuer::signing_input(document.as_bytes()));
        serde_json::to_vec(&json!({"document": document, "key_id": root_id, "signature": hex::encode(signature.to_bytes())})).unwrap()
    }

    fn poller(&self, store: &CatalogStore) -> StorePoller {
        Source::with_trust_root(
            self.url.to_string(),
            TrustRoot {
                key_id: self.root.0.into(),
                public_key: key(self.root.1).verifying_key(),
            },
            self.bundled.clone(),
        )
        .into_poller(store.path())
        .unwrap()
    }

    fn start(&self, store: &Arc<CatalogStore>) -> (StorePoller, Arc<Signals>) {
        self.start_poller(store, self.poller(store))
    }

    fn start_poller(
        &self,
        store: &Arc<CatalogStore>,
        poller: StorePoller,
    ) -> (StorePoller, Arc<Signals>) {
        let signals = start_signals(&self.url, store, &poller);
        (poller, signals)
    }

    fn store(&self, dir: &tempfile::TempDir) -> Arc<CatalogStore> {
        poll_store(&descriptor(dir, "store.db"))
    }
}

/// Do what the module does at its start: hold back unproven rows, then judge the
/// stored catalog, and only then let requests reach it.
fn start_signals(url: &Url, store: &Arc<CatalogStore>, poller: &StorePoller) -> Arc<Signals> {
    let signals = Arc::new(Signals::for_store(url.to_string()));
    if let Some(cursor) = store.latest_store_release().unwrap() {
        poller.block_unproven_start(&signals, cursor.release);
        signals.record_store_applied_release(cursor.release);
    }
    let _ = signals.catalog_trust.start(
        trust::file(store),
        poller.start_check(),
        store,
        crate::route::now_ms(),
    );
    signals.store_opened();
    signals
}

fn signer(kid: &str) -> SigningKey {
    match kid {
        KID => key(42),
        NEW => key(43),
        LATER_CUTOFF_KEY => key(44),
        _ => panic!("unknown fixture signer"),
    }
}

fn model_key(kid: &str, closed: bool, cutoff: Option<Value>) -> Value {
    let mut entry = json!({
        "purpose": "models-release",
        "key_id": kid,
        "public_key": hex::encode(signer(kid).verifying_key().as_bytes()),
        "state": if closed { "retired" } else { "active" },
    });
    if let Some(cutoff) = cutoff {
        entry["cutoff"] = cutoff;
    }
    entry
}

#[tokio::test]
async fn fleet_model_active_head_refresh_failure_and_restart() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    let original_list = fixture.list(1, false, None);
    assert!(poller.poll_tick(&store, &signals).await);
    assert_eq!(signals.store_applied_release(), Some(2));
    let before = store.catalog_version().unwrap();

    fixture.next(NEW, None);
    fixture.head(2, NEW);
    fixture.replies.lock().unwrap().insert(
        LIST.into(),
        Response {
            status: 503,
            headers: String::new(),
            body: Vec::new(),
        },
    );
    fixture.requests.lock().unwrap().clear();
    assert!(!poller.poll_tick(&store, &signals).await);
    let health = crate::health::report(&signals, crate::route::now_ms());
    assert_eq!(health.status, HealthStatus::Degraded);
    assert!(health
        .detail
        .unwrap()
        .contains("store signing key list: HTTP 503"));
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
    assert_eq!(store.catalog_version().unwrap(), before);
    assert_catalog_serves(&store, &signals).await;
    let tag = format!("\"{}\"", sha256(&original_list));
    assert_eq!(
        *fixture.requests.lock().unwrap(),
        [(LIST.into(), Some(tag.clone()))]
    );

    fixture.replies.lock().unwrap().insert(
        LIST.into(),
        Response {
            status: 304,
            headers: format!("ETag: {tag}\r\n"),
            body: Vec::new(),
        },
    );
    fixture.requests.lock().unwrap().clear();
    let mut restarted = fixture.poller(&store);
    assert_eq!(restarted.poll(&store).await.unwrap(), 3);
    assert_eq!(
        fixture.requests.lock().unwrap()[0],
        (LIST.into(), Some(tag))
    );
}

#[tokio::test]
async fn fleet_model_needs_an_active_signer_for_a_head_at_the_checkpoint() {
    let fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let mut poller = fixture.poller(&store);
    fixture.list(1, true, Some(fixture.cutoff_two()));
    assert!(poller
        .poll(&store)
        .await
        .unwrap_err()
        .contains("not active"));
    assert!(store.latest_store_release().unwrap().is_none());
    // Authoring reads the head with pinned keys, and this poller has none.
    let error = poller.read_verified_head().await.err().unwrap();
    assert!(error.contains("only with pinned keys"), "{error}");
    // The next key can confirm the end of the approved history as the head.
    fixture.head(2, NEW);
    assert_eq!(poller.poll(&store).await.unwrap(), 2);
}

#[tokio::test]
async fn fleet_model_checkpoint_signed_by_another_key_requires_all_four_fields() {
    let fixture = Fixture::new(NEW, NEW);
    let cutoff = fixture.cutoff_two();
    for (field, wrong, expected) in [
        ("release", json!(3), "v1/snapshots/3"),
        (
            "state_hash",
            json!(sha256(b"unrelated state")),
            "state hashes to",
        ),
        (
            "snapshot_sha256",
            json!(sha256(b"different snapshot")),
            "snapshot_sha256 mismatch",
        ),
        (
            "history_sha256",
            json!(sha256(b"different history")),
            "history_sha256 mismatch",
        ),
    ] {
        let mut bad = cutoff.clone();
        bad[field] = wrong;
        let dir = tempfile::tempdir().unwrap();
        let store = fixture.store(&dir);
        fixture.list(1, true, Some(bad));
        let error = fixture.poller(&store).poll(&store).await.unwrap_err();
        assert!(error.contains(expected), "{field}: {error}");
        assert!(store.latest_store_release().unwrap().is_none());
        assert_eq!(store.catalog_version().unwrap(), 0);
    }
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    fixture.list(1, true, Some(cutoff));
    assert_eq!(fixture.poller(&store).poll(&store).await.unwrap(), 2);
    assert_eq!(
        model_name_at(&store, fixture.snapshot.envelope.upstream_observed_at_ms),
        "Mini 2"
    );
}

#[tokio::test]
async fn fleet_model_warm_catch_up_refuses_a_closed_signer_beyond_its_cutoff() {
    refuse_middle_release_beyond_signer_cutoff(false).await;
}

#[tokio::test]
async fn fleet_model_archive_rebuild_refuses_a_closed_signer_beyond_its_cutoff() {
    refuse_middle_release_beyond_signer_cutoff(true).await;
}

async fn refuse_middle_release_beyond_signer_cutoff(restart: bool) {
    let mut fixture = Fixture::new(NEW, NEW);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let mut poller = fixture.poller(&store);
    let active = model_key(NEW, false, None);
    fixture.serve_keys(
        1,
        &[
            model_key(KID, false, None),
            active.clone(),
            model_key(LATER_CUTOFF_KEY, false, None),
        ],
    );
    assert_eq!(poller.poll(&store).await.unwrap(), 2);
    let before = store.catalog_version().unwrap();

    fixture.next(KID, Some("2026-11-21"));
    let later_cutoff = fixture.next(NEW, Some("2026-11-23")).unwrap();
    fixture.head(4, NEW);
    // The later cutoff brings release 3 into the prefix that both replay paths
    // must verify. It cannot extend the authority of the signer closed at 2.
    fixture.serve_keys(
        2,
        &[
            model_key(KID, true, Some(fixture.cutoff_two())),
            active,
            model_key(LATER_CUTOFF_KEY, true, Some(later_cutoff)),
        ],
    );
    if restart {
        poller = fixture.poller(&store);
    }
    let error = poller
        .poll(&store)
        .await
        .expect_err("replay accepted a signer past its own cutoff");
    assert!(
        error.contains(&format!(
            "key {KID:?} closed at release 2 and cannot sign release 3"
        )),
        "{error}"
    );
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
    assert_eq!(store.catalog_version().unwrap(), before);
}

#[tokio::test]
async fn fleet_model_proof_checks_each_day_and_release_signature() {
    let mut fixture = Fixture::new(NEW, NEW);
    let cutoff = fixture.cutoff_two();
    let day = fixture.replies.lock().unwrap()[DAY_TWO].body.clone();
    let mut changed = day.clone();
    changed.push(b' ');
    fixture.object(DAY_TWO, changed);
    fixture.list(1, true, Some(cutoff));
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let error = fixture.poller(&store).poll(&store).await.unwrap_err();
    assert!(
        error.contains("history file does not match its attested hash"),
        "{error}"
    );
    assert!(store.latest_store_release().unwrap().is_none());

    let mut day: Value = serde_json::from_slice(&day).unwrap();
    day["releases"][0]["signatures"]["sig"] = json!("not-a-signature");
    let cutoff = fixture.put_snapshot(DAY_TWO, serde_json::to_vec(&day).unwrap(), NEW, true);
    fixture.list(1, true, Some(cutoff));
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let error = fixture.poller(&store).poll(&store).await.unwrap_err();
    assert!(
        error.contains("verify release 2") && error.contains("signature"),
        "{error}"
    );
    assert!(store.latest_store_release().unwrap().is_none());
}

#[tokio::test]
async fn fleet_model_requires_the_exact_pinned_attestation_for_a_closed_signer() {
    let mut fixture = Fixture::new(NEW, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    fixture.list(1, true, Some(fixture.cutoff_two()));
    assert_eq!(fixture.poller(&store).poll(&store).await.unwrap(), 2);

    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    fixture.head(2, NEW);
    let fresh = tempfile::tempdir().unwrap();
    let store = fixture.store(&fresh);
    fixture.list(1, true, Some(cutoff));
    let error = fixture.poller(&store).poll(&store).await.unwrap_err();
    assert!(
        error.contains("attestation signer") && error.contains("no matching checkpoint"),
        "{error}"
    );
    assert!(store.latest_store_release().unwrap().is_none());
}

#[tokio::test]
async fn fleet_model_planned_rotation_keeps_the_authorized_applied_prefix() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    fixture.list(1, false, None);
    assert!(poller.poll_tick(&store, &signals).await);
    assert_eq!(signals.store_applied_release(), Some(2));
    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    fixture.next(NEW, None);
    fixture.head(3, NEW);
    fixture.list(2, true, Some(cutoff));
    fixture.requests.lock().unwrap().clear();
    assert!(poller.poll_tick(&store, &signals).await);
    assert_eq!(signals.store_applied_release(), Some(4));
    assert_catalog_serves(&store, &signals).await;
    let requests = fixture.requests.lock().unwrap();
    // One download for the new cutoff proof, not another to rebuild the store.
    assert_eq!(
        requests
            .iter()
            .filter(|(path, _)| path == "/v1/snapshots/3")
            .count(),
        1
    );
    assert!(!requests.iter().any(|(path, _)| path == "/v1/snapshots/2"));
}

#[tokio::test]
async fn fleet_model_compromised_signer_withdraws_until_its_cutoff_proves_the_applied_prefix() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    fixture.list(1, false, None);
    assert!(poller.poll_tick(&store, &signals).await);
    assert_eq!(signals.store_applied_release(), Some(2));

    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    assert_eq!(cutoff["release"], 3);
    fixture.compromised_list(cutoff);
    let checkpoint = fixture
        .replies
        .lock()
        .unwrap()
        .remove("/v1/snapshots/3")
        .unwrap();
    assert!(!poller.poll_tick(&store, &signals).await);
    assert!(proof_pending(&signals));
    assert!(is_withdrawn(&signals));
    assert_withdrawn(&store, &signals, b"", PROOF_PENDING).await;

    fixture.object("/v1/snapshots/3", checkpoint.body);
    let during_proof = Arc::clone(&signals);
    let error = poller
        .poll_with_progress(&store, Some(&signals), move |event| {
            // The head is downloaded after the proof has ended the withdrawal.
            if event != ProgressEvent::Verified {
                return;
            }
            let trust = during_proof.catalog_trust.snapshot().unwrap().trust;
            assert_eq!(trust.state, CatalogTrustState::Withdrawn);
            assert!(trust.reason.contains(PROOF_PENDING), "{trust:?}");
        })
        .await
        .unwrap_err();
    // The verified cutoff restores reads, but cannot authorize a new head
    // signed by the compromised key. The server still advertises that head.
    assert!(String::from(error).contains("is not active: compromised"));
    assert!(!proof_pending(&signals));
    assert!(!is_withdrawn(&signals));
    assert_eq!(signals.store_applied_release(), Some(2));
    assert_catalog_serves(&store, &signals).await;
}

#[tokio::test]
async fn fleet_model_retired_signer_with_cutoff_keeps_serving_during_proof() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    fixture.list(1, false, None);
    assert!(poller.poll_tick(&store, &signals).await);

    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    fixture.list(2, true, Some(cutoff));
    let checkpoint = fixture
        .replies
        .lock()
        .unwrap()
        .remove("/v1/snapshots/3")
        .unwrap();
    assert!(!poller.poll_tick(&store, &signals).await);
    assert!(proof_pending(&signals));
    assert!(!is_withdrawn(&signals));
    assert_catalog_serves(&store, &signals).await;

    fixture.object("/v1/snapshots/3", checkpoint.body);
    let during_proof = Arc::clone(&signals);
    let error = poller
        .poll_with_progress(&store, Some(&signals), move |_| {
            assert!(during_proof.catalog_read_refusal().is_none());
            let trust = during_proof.catalog_trust.snapshot().unwrap().trust;
            assert_eq!(trust.state, CatalogTrustState::Verified);
        })
        .await
        .unwrap_err();
    assert!(String::from(error).contains("is not active: not_active"));
    assert!(!proof_pending(&signals));
    assert!(!is_withdrawn(&signals));
    assert_eq!(signals.store_applied_release(), Some(2));
    assert_catalog_serves(&store, &signals).await;
}

#[tokio::test]
async fn fleet_model_retired_signer_without_cutoff_withdraws_the_applied_catalog() {
    let fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    fixture.list(1, false, None);
    assert!(poller.poll_tick(&store, &signals).await);

    fixture.list(2, true, None);
    fixture.requests.lock().unwrap().clear();
    assert!(!poller.poll_tick(&store, &signals).await);
    assert!(!proof_pending(&signals));
    assert!(is_withdrawn(&signals));
    assert_withdrawn(
        &store,
        &signals,
        b"",
        "applied release 1: its signer is no longer authorized at that release under key-list sequence 2; separately approved recovery is needed",
    )
    .await;
    assert_eq!(signals.store_applied_release(), Some(2));
    let list = poller
        .key_list
        .as_ref()
        .unwrap()
        .cached(&poller.worker)
        .await
        .unwrap()
        .unwrap();
    let refusal = list
        .for_history(
            &Purpose::ModelsRelease,
            KID,
            &HistoryEvidence::ModelCheckpoint {
                release: 2,
                state_hash: [0; 32],
                snapshot_sha256: [0; 32],
                history_sha256: [0; 32],
            },
        )
        .unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::NoHistoryException);
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, LIST);
}

#[tokio::test]
async fn fleet_model_compromised_signer_stays_withdrawn_when_cutoff_proof_fails() {
    reject_corrupt_cutoff(true, PROOF_PENDING).await;
}

#[tokio::test]
async fn fleet_model_retired_signer_withdraws_when_cutoff_proof_fails() {
    reject_corrupt_cutoff(false, PROOF_FAILED).await;
}

async fn reject_corrupt_cutoff(compromised: bool, refusal: &str) {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    fixture.list(1, false, None);
    assert!(poller.poll_tick(&store, &signals).await);

    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    if compromised {
        fixture.compromised_list(cutoff);
    } else {
        fixture.list(2, true, Some(cutoff));
    }
    forget_local_files(&store);
    let day = fixture.replies.lock().unwrap()[DAY_TWO].body.clone();
    let mut altered = day.clone();
    altered.push(b' ');
    fixture.object(DAY_TWO, altered);

    let error = poller
        .poll_with_progress(&store, Some(&signals), |_| {})
        .await
        .unwrap_err();
    assert!(String::from(error).contains("history file does not match its attested hash"));
    assert!(proof_pending(&signals));
    assert!(is_withdrawn(&signals));
    assert_withdrawn(&store, &signals, b"", refusal).await;
    assert_eq!(signals.store_applied_release(), Some(2));

    fixture.object(DAY_TWO, day);
    fixture.head(3, NEW);
    assert!(poller.poll_tick(&store, &signals).await);
    assert!(!proof_pending(&signals));
    assert!(!is_withdrawn(&signals));
    assert_eq!(signals.store_applied_release(), Some(3));
    assert_catalog_serves(&store, &signals).await;
}

#[tokio::test]
async fn fleet_model_closing_the_applied_signer_forces_recovery_without_writes() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    fixture.next(KID, None);
    fixture.head(2, KID);
    fixture.list(1, false, None);
    assert!(poller.poll_tick(&store, &signals).await);
    assert_eq!(signals.store_applied_release(), Some(3));
    let seen_at = fixture.snapshot.envelope.upstream_observed_at_ms;
    let before = store.catalog_version().unwrap();

    fixture.next(NEW, None);
    fixture.head(2, NEW);
    // Without a cutoff there is no approved history to return to.
    fixture.list(2, true, None);
    fixture.requests.lock().unwrap().clear();
    assert!(!poller.poll_tick(&store, &signals).await);
    let health = crate::health::report(&signals, crate::route::now_ms());
    assert_eq!(health.status, HealthStatus::Degraded);
    assert!(health.detail.unwrap().contains(WITHDRAWN));
    let status = request(&store, &signals, br#"{"name":"catalog.status"}"#).await;
    let HandlerOutcome::Response(bytes) = status else {
        panic!("expected status while reads refuse: {status:?}");
    };
    let status: fusiform_protocol::StatusResponse = serde_json::from_slice(&bytes).unwrap();
    let status = status.store.unwrap();
    assert_eq!(status.release, Some(3));
    assert!(status.last_error.unwrap().contains(WITHDRAWN));
    for body in [
        b"".as_slice(),
        br#"{"name":"catalog.get","arguments":{"model_id":"mini","provider_id":"zeta"}}"#,
        br#"{"name":"catalog.history","arguments":{"model_id":"mini","provider_id":"zeta","fact_key":"model.name"}}"#,
        br#"{"name":"plan.prices"}"#,
        br#"{"name":"quality.grades"}"#,
        br#"{"name":"quality.marks"}"#,
    ] {
        assert_withdrawn(&store, &signals, body, WITHDRAWN).await;
    }
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 3);
    // The withdrawal wakes readers, but writes no catalog row.
    assert!(store.catalog_version().unwrap() > before);
    assert_eq!(model_name_at(&store, seen_at), "Mini 3");
}

#[tokio::test]
async fn fleet_model_withdrawal_survives_an_offline_restart() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let mut poller = fixture.poller(&store);
    fixture.next(KID, None);
    fixture.head(2, KID);
    fixture.list(1, false, None);
    assert_eq!(poller.poll(&store).await.unwrap(), 3);
    // Without a cutoff there is no approved history to return to.
    fixture.list(2, true, None);
    assert!(poller.poll(&store).await.is_err());
    drop(poller);
    drop(store);

    fixture.replies.lock().unwrap().clear();
    fixture.requests.lock().unwrap().clear();
    let store = fixture.store(&dir);
    let (mut restarted, signals) = fixture.start(&store);
    assert!(!restarted.poll_tick(&store, &signals).await);
    assert_withdrawn(&store, &signals, b"", WITHDRAWN).await;
    assert_eq!(
        crate::health::report(&signals, crate::route::now_ms()).status,
        HealthStatus::Degraded
    );
    // Only a newer list can change this, so every poll asks for one.
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        [LIST]
    );
}

#[tokio::test]
async fn fleet_model_ineligible_new_head_keeps_serving_the_applied_release() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let (mut poller, signals) = fixture.start(&store);
    fixture.serve_keys(1, &[model_key(KID, false, None)]);
    assert!(poller.poll_tick(&store, &signals).await);
    fixture.next(NEW, None);
    fixture.head(2, NEW);
    assert!(!poller.poll_tick(&store, &signals).await);
    assert_eq!(signals.store_applied_release(), Some(2));
    assert_catalog_serves(&store, &signals).await;
}

#[tokio::test]
async fn fleet_model_restart_rebuilds_tampered_price_history() {
    let mut fixture = Fixture::new(KID, KID).with_base_plan_price();
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    fixture.list(1, false, None);
    assert_eq!(fixture.poller(&store).poll(&store).await.unwrap(), 2);
    let db = rusqlite::Connection::open(store.path()).unwrap();
    assert_eq!(
        db.execute("UPDATE plan_price_era SET minor_units = 1 WHERE id = 1", [])
            .unwrap(),
        1
    );
    drop(db);
    drop(store);
    fixture.next(KID, None);
    fixture.head(2, KID);

    let store = fixture.store(&dir);
    let (mut restarted, signals) = fixture.start(&store);
    assert!(restarted.poll_tick(&store, &signals).await);
    assert_catalog_serves(&store, &signals).await;
    assert_eq!(signals.store_applied_release(), Some(3));
    let db = rusqlite::Connection::open(store.path()).unwrap();
    let price: i64 = db
        .query_row(
            "SELECT minor_units FROM plan_price_era WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(price, 2000, "restart served tampered price history");
    let fault = signals.catalog_fault().unwrap();
    assert!(
        fault.contains("release 1: stored plan_price_era"),
        "{fault}"
    );
}

/// Mark the value before the change at `changed_at` as misread.
fn correct_model_name(store: &CatalogStore, changed_at: i64) -> i64 {
    let version = store.catalog_version().unwrap();
    let request = json!({"provider_id":"zeta","model_id":"mini","fields":[{"field":"model","attribute":"name"}],
        "affected_from_ms":changed_at - 2,"affected_until_ms":changed_at - 1,"reason":"fixture defect","dry_run":false});
    crate::route::serve_correct(store, request.to_string().as_bytes())
        .unwrap_or_else(|error| panic!("{}: {}", error.code, error.message));
    assert!(store.catalog_version().unwrap() > version);
    crate::route::now_ms()
}

#[tokio::test]
async fn fleet_model_restart_accepts_a_correction_that_repeats_the_value_in_force() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    fixture.list(1, false, None);
    fixture.next(KID, None);
    fixture.head(2, KID);
    let (mut poller, signals) = fixture.start(&store);
    assert!(poller.poll_tick(&store, &signals).await);
    let changed_at = fixture.snapshot.envelope.upstream_observed_at_ms;
    let corrected_at = correct_model_name(&store, changed_at);

    // The next release was observed before the correction was written, but
    // arrives after it. The correction must not hide the signed change.
    fixture.next(KID, None);
    assert!(fixture.snapshot.envelope.upstream_observed_at_ms < corrected_at);
    fixture.head(2, KID);
    assert!(poller.poll_tick(&store, &signals).await);
    assert_eq!(model_name_at(&store, corrected_at), "Mini 4");
    drop((poller, signals, store));

    let store = fixture.store(&dir);
    let (mut restarted, signals) = fixture.start(&store);
    assert!(restarted.poll_tick(&store, &signals).await);
    assert_catalog_serves(&store, &signals).await;
}

#[tokio::test]
async fn fleet_model_restart_drops_a_correction_that_changes_a_value() {
    let fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    fixture.list(1, false, None);
    assert_eq!(fixture.poller(&store).poll(&store).await.unwrap(), 2);
    let db = rusqlite::Connection::open(store.path()).unwrap();
    let at = crate::route::now_ms();
    assert_eq!(
        db.execute(
            "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
             boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, correction_reason) \
             VALUES ('models.dev', 'zeta', 'mini', 'model.name', '\"Forged\"', ?1, 'corrected', '[]', 1, 2, 'x')",
            [at],
        )
        .unwrap(),
        1
    );
    drop(db);
    assert_eq!(model_name_at(&store, at), "Forged", "readers use the row");

    let (mut restarted, signals) = fixture.start(&store);
    assert!(restarted.poll_tick(&store, &signals).await);
    assert_catalog_serves(&store, &signals).await;
    assert_eq!(model_name_at(&store, at), "Mini 2");
    let fault = signals.catalog_fault().unwrap();
    assert!(
        fault.contains("does not repeat the signed value in force"),
        "{fault}"
    );
    assert!(fault.contains("local rows dropped: 1"), "{fault}");
}

#[tokio::test]
async fn fleet_model_restart_of_single_key_store_requires_archive_proof() {
    let fixture = Fixture::new(KID, KID).with_base_plan_price();
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let mut pinned = StorePoller::new(
        fixture.url.clone(),
        ReleaseKeys::from([(KID.into(), signer(KID).verifying_key())]),
    )
    .unwrap();
    assert_eq!(pinned.poll(&store).await.unwrap(), 2);
    let version = store.catalog_version().unwrap();

    let (mut restarted, signals) = fixture.start(&store);
    assert_refused(
        &store,
        &signals,
        b"",
        "waiting for proof of stored catalog history",
    )
    .await;
    assert!(!restarted.poll_tick(&store, &signals).await);
    assert_refused(
        &store,
        &signals,
        b"",
        "waiting for proof of stored catalog history",
    )
    .await;

    fixture.list(1, false, None);
    assert!(restarted.poll_tick(&store, &signals).await);
    assert_catalog_serves(&store, &signals).await;
    assert_eq!(store.catalog_version().unwrap(), version);
    assert_eq!(fixture.poller(&store).poll(&store).await.unwrap(), 2);
}

#[tokio::test]
async fn fleet_model_restart_compares_store_release_rows_before_the_cursor() {
    let fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    fixture.list(1, false, None);
    assert_eq!(fixture.poller(&store).poll(&store).await.unwrap(), 2);
    let db = rusqlite::Connection::open(store.path()).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE store_release SET state_hash = ?1 WHERE release = 1",
            ["0".repeat(64)]
        )
        .unwrap(),
        1
    );
    drop(db);

    let (mut restarted, signals) = fixture.start(&store);
    assert!(restarted.poll_tick(&store, &signals).await);
    assert_catalog_serves(&store, &signals).await;
    let first = &store.store_releases().unwrap()[0];
    assert_ne!(first.state_hash, "0".repeat(64));
    let fault = signals.catalog_fault().unwrap();
    assert!(
        fault.contains("release 1: stored release identity differs from signed replay"),
        "{fault}"
    );
}

#[tokio::test]
async fn fleet_model_revalidation_accepts_an_applied_release_signed_again() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let mut poller = fixture.poller(&store);
    fixture.list(1, false, None);
    assert_eq!(poller.poll(&store).await.unwrap(), 2);
    let before = store.catalog_version().unwrap();

    // Signing the same document again changes nothing about the history.
    let mut genesis: Release = serde_json::from_slice(FIRST).unwrap();
    genesis.signatures = sign_envelope(&genesis.envelope, NEW, &signer(NEW)).unwrap();
    fixture.object("/v1/releases/1", serde_json::to_vec(&genesis).unwrap());
    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    fixture.head(3, NEW);
    fixture.list(2, true, Some(cutoff));
    assert_eq!(poller.poll(&store).await.unwrap(), 3);
    assert!(store.catalog_version().unwrap() > before);
}
