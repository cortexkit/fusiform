use cortexkit_trust::{issuer, TrustRoot};
use ed25519_dalek::Signer;
use fusiform_release::{sign_history_attestation, HistoryAttestation, HistoryFile};
use subc_protocol::session::HealthStatus;

use crate::source::Source;

use super::{
    super::key_list::tests::{http, serve_list, Replies, Requests, Response},
    *,
};

const NEW: &str = "new-models-key";
const LATER_CUTOFF_KEY: &str = "later-cutoff-key";
const ROOT: &str = "model-fixture-root";
const LIST: &str = "/.well-known/cortexkit-keys.json";
const DAY_TWO: &str = "/v1/history/days/2026-11-19.json";

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

struct Fixture {
    url: Url,
    replies: Replies,
    requests: Requests,
    snapshot: Snapshot,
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

    fn serve_keys(&self, seq: u64, keys: &[Value]) -> Vec<u8> {
        let root = key(25);
        let document =
            json!({"format": "cortexkit-keys/v1", "seq": seq, "issued_at": "2026-12-01T00:00:00Z",
            "keys": keys})
            .to_string();
        let signature = root.sign(&issuer::signing_input(document.as_bytes()));
        let bytes = serde_json::to_vec(&json!({"document": document, "key_id": ROOT, "signature": hex::encode(signature.to_bytes())})).unwrap();
        serve_list(&self.replies, &bytes);
        bytes
    }

    fn poller(&self, store: &CatalogStore) -> StorePoller {
        Source::with_trust_root(
            self.url.to_string(),
            TrustRoot {
                key_id: ROOT.into(),
                public_key: key(25).verifying_key(),
            },
        )
        .into_poller(store.path())
        .unwrap()
    }

    fn store(&self, dir: &tempfile::TempDir) -> Arc<CatalogStore> {
        poll_store(&descriptor(dir, "store.db"))
    }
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
    let mut poller = fixture.poller(&store);
    let signals = Arc::new(Signals::for_store(fixture.url.to_string()));
    signals.store_opened();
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
async fn fleet_model_refuses_a_closed_current_head_even_at_the_checkpoint() {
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
    // The active head wrapper cannot promote the closed release it names.
    fixture.head(2, NEW);
    assert!(poller
        .poll(&store)
        .await
        .unwrap_err()
        .contains("not active"));
    assert!(store.latest_store_release().unwrap().is_none());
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
    let mut poller = fixture.poller(&store);
    fixture.list(1, false, None);
    assert_eq!(poller.poll(&store).await.unwrap(), 2);
    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    fixture.next(NEW, None);
    fixture.head(3, NEW);
    fixture.list(2, true, Some(cutoff));
    fixture.requests.lock().unwrap().clear();
    assert_eq!(poller.poll(&store).await.unwrap(), 4);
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
async fn fleet_model_closing_the_applied_signer_forces_recovery_without_writes() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let mut poller = fixture.poller(&store);
    let signals = Arc::new(Signals::for_store(fixture.url.to_string()));
    signals.store_opened();
    fixture.next(KID, None);
    fixture.head(2, KID);
    fixture.list(1, false, None);
    assert!(poller.poll_tick(&store, &signals).await);
    assert_eq!(signals.store_applied_release(), Some(3));
    let seen_at = fixture.snapshot.envelope.upstream_observed_at_ms;
    let before = store.catalog_version().unwrap();

    fixture.next(NEW, None);
    fixture.head(2, NEW);
    fixture.list(2, true, Some(fixture.cutoff_two()));
    fixture.requests.lock().unwrap().clear();
    assert!(!poller.poll_tick(&store, &signals).await);
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == "/v1/snapshots/2")
            .count(),
        2
    );
    let health = crate::health::report(&signals, crate::route::now_ms());
    assert_eq!(health.status, HealthStatus::Degraded);
    assert!(health.detail.unwrap().contains("applied release 3: its signer is no longer authorized at that release under key-list sequence 2; separately approved recovery is needed"));
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 3);
    assert_eq!(store.catalog_version().unwrap(), before);
    assert_eq!(model_name_at(&store, seen_at), "Mini 3");
}

#[tokio::test]
async fn fleet_model_revalidation_compares_more_than_the_applied_head_signature() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let mut poller = fixture.poller(&store);
    fixture.list(1, false, None);
    assert_eq!(poller.poll(&store).await.unwrap(), 2);
    let before = store.catalog_version().unwrap();

    // The applied release's data and signature are unchanged. Re-signing an
    // earlier artifact still creates a different signed history.
    let mut genesis: Release = serde_json::from_slice(FIRST).unwrap();
    genesis.signatures = sign_envelope(&genesis.envelope, NEW, &signer(NEW)).unwrap();
    fixture.object("/v1/releases/1", serde_json::to_vec(&genesis).unwrap());
    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    fixture.head(3, NEW);
    fixture.list(2, true, Some(cutoff));
    let error = poller.poll(&store).await.unwrap_err();
    assert!(
        error.contains("does not preserve the applied signed prefix"),
        "{error}"
    );
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
    assert_eq!(store.catalog_version().unwrap(), before);
}
