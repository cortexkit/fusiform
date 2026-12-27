use cortexkit_trust::{issuer, TrustRoot};
use ed25519_dalek::Signer;
use fusiform_release::{
    sign_history_attestation, HistoryAttestation, HistoryAttestationBody, HistoryFile,
};
use subc_client_rs::HandlerOutcome;
use subc_protocol::session::HealthStatus;

use fusiform_protocol::{
    refusal::CODE_CATALOG_WITHDRAWN,
    CatalogTrust,
    CatalogTrustState::{self, Verified, Withdrawn},
    CatalogTrustStatus,
};

use crate::source::Source;

use super::{
    super::key_list::tests::{http, serve_list, Replies, Requests, Response, STOP},
    *,
};

mod approved;
mod cadence;
mod daemon;
mod damaged;
mod early;
mod interrupted;
mod jump;
mod module;
mod pinned_start;
mod recovery;
mod restart;
mod trust;
mod two_versions;

use module::{execute, Module, Reads, Vaults};

const NEW: &str = "new-models-key";
const LATER_CUTOFF_KEY: &str = "later-cutoff-key";
const ROOT: &str = "model-fixture-root";
const LIST: &str = "/.well-known/cortexkit-keys.json";
const DAY_TWO: &str = "/v1/history/days/2026-11-19.json";

const CLOSED: &str = "is closed without a cutoff in key-list sequence 2";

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
    let (HandlerOutcome::Error { code, message }
    | HandlerOutcome::ErrorWithDetail { code, message, .. }) = response
    else {
        panic!(
            "expected unavailable, not catalog data: {}",
            String::from_utf8_lossy(body)
        );
    };
    assert_eq!(code, "unavailable");
    assert!(message.contains(expected), "{message}");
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
    vaults: Vaults,
    pinned_start_key: Option<&'static str>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let address = ("127.0.0.1", self.url.port().unwrap());
        let _ = std::net::TcpStream::connect(address)
            .and_then(|mut server| server.write_all(STOP.as_bytes()));
    }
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
            vaults: Vaults::default(),
            pinned_start_key: None,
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
        self.object(day_path, day);
        self.attest(body, attester)
    }

    /// Put a snapshot of the first release, whose history is only the base.
    fn attest_first(&mut self) {
        let history = self.snapshot.history_attestation.as_ref().unwrap();
        self.attest(history.body.clone(), KID);
    }

    fn attest(&mut self, mut body: HistoryAttestationBody, attester: &str) -> Value {
        let number = self.snapshot.envelope.release;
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

    /// Publish as if nothing had come after this snapshot.
    fn back_to(&mut self, release: u64) {
        let replies = self.replies.lock().unwrap();
        let bytes = &replies[&format!("/v1/snapshots/{release}")].body;
        self.snapshot = serde_json::from_slice(bytes).unwrap();
    }

    fn cutoff_two(&self) -> Value {
        self.cutoff_at(2)
    }

    fn cutoff_at(&self, release: u64) -> Value {
        #[derive(serde::Deserialize)]
        struct Raw {
            history_attestation: Box<serde_json::value::RawValue>,
        }
        let replies = self.replies.lock().unwrap();
        let bytes = &replies[&format!("/v1/snapshots/{release}")].body;
        let raw: Raw = serde_json::from_slice(bytes).unwrap();
        let snapshot: Snapshot = serde_json::from_slice(bytes).unwrap();
        json!({"release": release, "state_hash": snapshot.envelope.state_hash,
            "snapshot_sha256": sha256(bytes), "history_sha256": sha256(raw.history_attestation.get().as_bytes())})
    }

    /// The cutoff in the list that is published now.
    fn list_cutoff(&self) -> Value {
        let list = self.replies.lock().unwrap()[LIST].body.clone();
        let list: Value = serde_json::from_slice(&list).unwrap();
        let document: Value = serde_json::from_str(list["document"].as_str().unwrap()).unwrap();
        document["keys"][0]["cutoff"].clone()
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

    /// Each computer has its own vault.
    fn vault(&self, store: &CatalogStore) -> Arc<module::Vault> {
        let mut vaults = self.vaults.lock().unwrap();
        Arc::clone(vaults.entry(store.path().to_owned()).or_default())
    }

    fn poller(&self, store: &CatalogStore) -> StorePoller {
        let mut poller = Source::with_trust_root(
            self.url.to_string(),
            TrustRoot {
                key_id: self.root.0.into(),
                public_key: key(self.root.1).verifying_key(),
            },
            self.bundled.clone(),
        )
        .into_poller()
        .unwrap();
        if let Some(kid) = self.pinned_start_key {
            poller.use_pinned_start_key(signer(kid).verifying_key());
        }
        poller.use_vault(self.vault(store));
        poller
    }

    fn start(&self, store: &Arc<CatalogStore>) -> (StorePoller, Arc<Signals>) {
        let mut poller = self.poller(store);
        let signals = start_signals(&self.url, store, &mut poller);
        (poller, signals)
    }

    fn store(&self, dir: &tempfile::TempDir) -> Arc<CatalogStore> {
        poll_store(&descriptor(dir, "store.db"))
    }
}

/// Do what the module does at its start: hold back unproven rows, then read the
/// trust files, and only then let requests reach the store.
fn start_signals(url: &Url, store: &Arc<CatalogStore>, poller: &mut StorePoller) -> Arc<Signals> {
    let signals = Arc::new(Signals::for_store(url.to_string()));
    if let Some(cursor) = store.latest_store_release().unwrap() {
        poller.block_unproven_start(&signals, cursor.release);
        signals.record_store_applied_release(cursor.release);
    }
    let _ = signals.catalog_trust.start(
        store.path().with_file_name(module::TRUST),
        poller.trust_root(),
        store,
        crate::route::now_ms(),
    );
    signals.store_opened();
    poller.use_signals(&signals);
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
    let dir = super::folder();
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
    let dir = super::folder();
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
            "not the one in the key list (state_hash)",
        ),
        (
            "snapshot_sha256",
            json!(sha256(b"different snapshot")),
            "not the one in the key list (snapshot_sha256)",
        ),
        (
            "history_sha256",
            json!(sha256(b"different history")),
            "not the one in the key list (history_sha256)",
        ),
    ] {
        let mut bad = cutoff.clone();
        bad[field] = wrong;
        let dir = super::folder();
        let store = fixture.store(&dir);
        fixture.list(1, true, Some(bad));
        let error = fixture.poller(&store).poll(&store).await.unwrap_err();
        assert!(error.contains(expected), "{field}: {error}");
        assert!(store.latest_store_release().unwrap().is_none());
        assert_eq!(store.catalog_version().unwrap(), 0);
    }
    let dir = super::folder();
    let store = fixture.store(&dir);
    fixture.list(1, true, Some(cutoff));
    assert_eq!(fixture.poller(&store).poll(&store).await.unwrap(), 2);
    assert_eq!(
        model_name_at(&store, fixture.snapshot.envelope.upstream_observed_at_ms),
        "Mini 2"
    );
}

#[tokio::test]
async fn fleet_model_refuses_a_closed_signer_beyond_its_cutoff() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let fixture = &mut module.fixture;
    fixture.next(KID, Some("2026-11-21"));
    fixture.next(NEW, Some("2026-11-23"));
    fixture.head(2, NEW);
    fixture.list(2, true, Some(fixture.cutoff_two()));
    let refused = format!("key {KID:?} closed at release 2 and cannot sign release 3");
    // With the state in memory, and with a snapshot after a restart.
    for _ in 0..2 {
        assert!(!module.tick().await);
        assert!(module.issue().contains(&refused), "{}", module.issue());
        module.assert_served(2).await;
        assert_eq!(module.public().key_list_seq, 2);
        module = module.restart(|_| {});
    }
    // The signed history of a new installation refuses it as well.
    module.fixture.head(4, NEW);
    let dir = super::folder();
    let store = module.fixture.store(&dir);
    let error = module
        .fixture
        .poller(&store)
        .poll(&store)
        .await
        .unwrap_err();
    assert!(error.contains(&refused), "{error}");
    assert!(store.latest_store_release().unwrap().is_none());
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
    let dir = super::folder();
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
    let dir = super::folder();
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
    let dir = super::folder();
    let store = fixture.store(&dir);
    fixture.list(1, true, Some(fixture.cutoff_two()));
    assert_eq!(fixture.poller(&store).poll(&store).await.unwrap(), 2);

    let cutoff = fixture.next(NEW, Some("2026-11-21")).unwrap();
    fixture.head(2, NEW);
    let fresh = super::folder();
    let store = fixture.store(&fresh);
    fixture.list(1, true, Some(cutoff));
    let error = fixture.poller(&store).poll(&store).await.unwrap_err();
    assert!(
        error.contains("attestation signer") && error.contains("no matching checkpoint"),
        "{error}"
    );
    assert!(store.latest_store_release().unwrap().is_none());
}

/// A planned key change: the cutoff is past the release applied here.
#[tokio::test]
async fn fleet_model_planned_rotation_installs_beside_the_catalog_in_use() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let before = module.public();
    let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
    module.fixture.next(NEW, None);
    module.fixture.head(3, NEW);
    module.fixture.list(2, true, Some(cutoff));
    let proof = module.take("/v1/snapshots/3");
    assert!(!module.tick().await);
    assert_eq!(
        module.cursor(),
        2,
        "nothing new before the cutoff is checked"
    );
    let trust = module.assert(Verified, true, Reads::Served).await;
    assert_eq!((&trust.id, trust.key_list_seq), (&before.id, 2));

    module.fixture.object("/v1/snapshots/3", proof);
    module.machine.pass(1);
    let signals = Arc::clone(&module.signals);
    let during = move |_| assert_eq!(signals.catalog_read_refusal(), None);
    let polled = module.poller.poll_with_progress(&module.store, during);
    assert_eq!(polled.await.unwrap(), 4);
    module.assert_served(4).await;
    assert_eq!(module.public(), trust);
    assert!(module.events().is_empty());
    // The checked cutoff needs no second installation, here or after a restart.
    let installed = module.installations();
    assert!(module.tick().await);
    assert_eq!(module.installations(), installed);
    let mut module = module.restart(|_| {});
    assert!(module.tick().await);
    assert_eq!(module.installations(), 0);
}

/// At the cutoff, with the state it names, there is nothing left to check.
#[tokio::test]
async fn fleet_model_retired_signer_at_its_cutoff_changes_nothing() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let before = module.public();
    module
        .fixture
        .list(2, true, Some(module.fixture.cutoff_two()));
    module.fixture.head(2, NEW);
    assert!(module.tick().await, "{}", module.issue());
    let trust = module.assert(Verified, false, Reads::Served).await;
    assert_eq!((trust.id, trust.key_list_seq), (before.id, 2));
    assert_eq!(module.installations(), 1);
}

#[tokio::test]
async fn fleet_model_compromised_signer_withdraws_until_its_cutoff_was_checked() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let before = module.public();
    let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
    module.fixture.compromised_list(cutoff);
    // The compromised key cannot name the head any more.
    assert!(!module.tick().await);
    assert!(module.issue().contains("is not active: compromised"));
    let withdrawn = module.assert(Withdrawn, true, Reads::Withdrawn).await;
    assert_ne!(withdrawn.id, before.id);
    assert!(withdrawn.reason.contains("its signer is compromised"));

    module.fixture.head(3, NEW);
    let day = module.take(DAY_TWO);
    let mut altered = day.clone();
    altered.push(b' ');
    module.fixture.object(DAY_TWO, altered);
    assert!(!module.tick().await);
    let issue = module.issue();
    assert!(issue.contains("history file does not match its attested hash"));
    assert_eq!(module.public(), withdrawn);

    module.fixture.object(DAY_TWO, day);
    module.machine.pass(1);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    assert_ne!(module.public().id, withdrawn.id);
    assert_eq!(module.events(), [Withdrawn, Verified]);
    // The next list repeats the cutoff, which was checked.
    let proven = module.public();
    let mut key = model_key(KID, true, Some(module.fixture.list_cutoff()));
    key["state"] = json!("compromised");
    let keys = [
        key,
        model_key(NEW, false, None),
        model_key(LATER_CUTOFF_KEY, false, None),
    ];
    module.fixture.serve_keys(3, &keys);
    let installed = module.installations();
    assert!(module.tick().await);
    assert_eq!(module.public().id, proven.id);
    assert_eq!(module.installations(), installed);
}

/// Without a cutoff there is no approved history to install.
#[tokio::test]
async fn fleet_model_signer_closed_without_a_cutoff_withdraws_until_a_newer_list() {
    let mut fixture = Fixture::new(KID, KID);
    fixture.next(KID, None);
    fixture.head(2, KID);
    let mut module = Module::new(fixture).await;
    let version = module.store.catalog_version().unwrap();
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    let list = module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    // The published history might do without that key. Here its snapshot does not.
    assert_eq!(module.requested(), [LIST, "/v1/head", "/v1/snapshots/2"]);
    let withdrawn = module.assert(Withdrawn, false, Reads::Withdrawn).await;
    assert_eq!(module.events(), [Withdrawn]);
    assert!(module.store.catalog_version().unwrap() > version);
    let health = crate::health::report(&module.signals, crate::route::now_ms());
    assert_eq!(health.status, HealthStatus::Degraded);
    assert!(health.detail.unwrap().contains(CLOSED));
    for body in [
        b"".as_slice(),
        br#"{"name":"catalog.get","arguments":{"model_id":"mini","provider_id":"zeta"}}"#,
        br#"{"name":"catalog.history","arguments":{"model_id":"mini","provider_id":"zeta","fact_key":"model.name"}}"#,
        br#"{"name":"plan.prices"}"#,
        br#"{"name":"quality.grades"}"#,
        br#"{"name":"quality.marks"}"#,
    ] {
        assert_withdrawn(&module.store, &module.signals, body, CLOSED).await;
    }
    assert_eq!(module.cursor(), 3, "no row was changed");

    // Offline, it says the same from the first moment on.
    module.go_offline();
    let mut module = module.restart(|_| {});
    for _ in 0..2 {
        let kept = module.assert(Withdrawn, false, Reads::Withdrawn).await;
        assert_eq!(kept, withdrawn);
        assert!(!module.tick().await);
        assert_eq!(module.requested(), [LIST]);
    }
    // The list itself refuses the signer for good, whatever is published.
    serve_list(&module.fixture.replies, &list);
    assert!(!module.tick().await);
    assert_eq!(module.public(), withdrawn);
    assert_eq!(module.installations(), 0);
}

#[tokio::test]
async fn fleet_model_ineligible_new_head_keeps_serving_the_applied_release() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let file = std::fs::read(module.trust_file()).unwrap();
    // The list does not name this key.
    module.fixture.next(LATER_CUTOFF_KEY, None);
    module.fixture.head(2, LATER_CUTOFF_KEY);
    assert!(!module.tick().await);
    module.assert_served(2).await;
    module.go_offline();
    assert!(!module.tick().await);
    module.assert_served(2).await;
    assert_eq!(std::fs::read(module.trust_file()).unwrap(), file);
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
    let dir = super::folder();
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
async fn fleet_model_revalidation_accepts_an_applied_release_signed_again() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = super::folder();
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
