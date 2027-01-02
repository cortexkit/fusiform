use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    num::NonZeroU64,
    sync::{Arc, Mutex},
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use flate2::{write::GzEncoder, Compression};
use fusiform_release::{
    canonical_json, sha256, sign_envelope, sign_head, Release, SigningKey, Snapshot,
};
use serde_json::{json, Value};

use super::*;

mod download_tests;
mod first_start;
mod fleet;
mod tls;

#[test]
fn poll_deadline_uses_wall_time_after_sleep() {
    let start = Instant::now();
    let wall = 10_000_000;
    let mut next = PollDeadline::after(start, wall, 600_000);
    let first_minute = start + Duration::from_secs(60);
    assert!(!next.due(first_minute, wall + 60_000));
    assert!(next.due(first_minute, wall + 3_600_000));
}

#[test]
fn poll_deadline_survives_a_clock_set_back() {
    let start = Instant::now();
    let wall = 10_000_000;
    let earlier = wall - 3_600_000;
    let mut next = PollDeadline::after(start, wall, 600_000);
    let first_minute = start + Duration::from_secs(60);
    assert!(!next.due(first_minute, earlier));
    assert!(!next.due(start + Duration::from_millis(599_999), earlier + 539_999));
    assert!(next.due(start + Duration::from_secs(600), earlier + 540_000));

    let mut next = PollDeadline::after(start, wall, 600_000);
    assert!(!next.due(first_minute, earlier));
    assert!(
        next.due(first_minute, earlier + 540_000),
        "slept after the reset"
    );
}

const FIRST: &[u8] =
    include_bytes!("../../../fusiform-release/fixtures/release-format-v1/chain/release-1.json");
const BASE: &[u8] =
    include_bytes!("../../../fusiform-release/fixtures/release-format-v1/chain/base.json");
const DAY: &[u8] = include_bytes!(
    "../../../fusiform-release/fixtures/release-format-v1/chain/days/2026-11-19.json"
);
const SNAPSHOT: &[u8] =
    include_bytes!("../../../fusiform-release/fixtures/release-format-v1/chain/snapshot.json");
const KID: &str = "release-format-v1-test-key";

#[test]
fn catalog_tls_prefers_hybrid_with_x25519_fallback() {
    use rustls::NamedGroup::{X25519, X25519MLKEM768};

    let config = catalog_tls_config();
    let groups = &config.crypto_provider().kx_groups;
    assert_eq!(
        groups.first().map(|group| group.name()),
        Some(X25519MLKEM768)
    );
    assert!(groups.iter().any(|group| group.name() == X25519));
}

fn poll_store(descriptor: &StorageDescriptor) -> Arc<CatalogStore> {
    Arc::new(CatalogStore::open_for_store(descriptor).unwrap())
}

/// A temporary folder for poller tests that simulate process stops in-process.
/// Flushes are skipped inside it: closing and reopening handles still sees the OS
/// page cache and atomic renames, so power-loss durability is not what these tests
/// check. Linux puts the folder on tmpfs as well. Tests that check durable file
/// barriers keep using `tempfile::tempdir()` directly.
pub(super) fn folder() -> tempfile::TempDir {
    crate::test_tempdir()
}

/// The code of the first thing that health has to say.
fn health_cause(signals: &Signals) -> Option<String> {
    let causes = crate::health::causes(signals, crate::route::now_ms())?;
    Some(causes.first().code.clone())
}

fn server(files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>) -> Url {
    server_with_requests(files, Arc::default())
}

fn server_with_requests(
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    requests: Arc<Mutex<Vec<String>>>,
) -> Url {
    encoding_server(files, requests, false)
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn encoding_server(
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    requests: Arc<Mutex<Vec<String>>>,
    compressed: bool,
) -> Url {
    server_with_truncation(files, requests, compressed, |_| false)
}

fn server_with_truncation(
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    requests: Arc<Mutex<Vec<String>>>,
    compressed: bool,
    mut truncate: impl FnMut(&str) -> bool + Send + 'static,
) -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut line = String::new();
            let mut reader = BufReader::new(&mut stream);
            if reader.read_line(&mut line).ok() == Some(0) {
                break;
            }
            let route = line.split_ascii_whitespace().nth(1).unwrap_or("");
            requests.lock().unwrap().push(route.into());
            let body = files.lock().unwrap().get(route).cloned();
            let mut accepts_gzip = false;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    accepts_gzip |= name.eq_ignore_ascii_case("accept-encoding")
                        && value.split(',').any(|encoding| encoding.trim() == "gzip");
                }
            }
            let (status, bytes, encoding) = match body {
                None => ("404 Not Found", Vec::new(), ""),
                Some(_) if compressed && !accepts_gzip => {
                    ("406 No Accept-Encoding: gzip", Vec::new(), "")
                }
                Some(body) if compressed => ("200 OK", gzip(&body), "Content-Encoding: gzip\r\n"),
                Some(body) => ("200 OK", body, ""),
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{encoding}Connection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            let len = if truncate(route) {
                bytes.len() / 2
            } else {
                bytes.len()
            };
            stream.write_all(&bytes[..len]).unwrap();
        }
    });
    url
}

fn signed_head(snapshot: &Snapshot, latest_snapshot: u64, key: &SigningKey) -> Vec<u8> {
    let head = HeadBody {
        release: NonZeroU64::new(snapshot.envelope.release).unwrap(),
        latest_snapshot,
        state_hash: snapshot.envelope.state_hash,
        published_at_ms: snapshot.envelope.published_at_ms,
    };
    let signatures = sign_head(&head, KID, key).unwrap();
    canonical_json(&serde_json::to_value(Head { head, signatures }).unwrap())
}

fn model_name_at(store: &CatalogStore, at_ms: i64) -> Value {
    let request = json!({"provider_id":"zeta","model_id":"mini","fact_prefixes":["model.name"],"at_ms":at_ms});
    crate::route::serve_catalog_get(store, &serde_json::to_vec(&request).unwrap())
        .unwrap()
        .models["zeta/mini"]["model.name"]
        .clone()
}

fn next_named_release(snapshot: &mut Snapshot, key: &SigningKey) -> Release {
    let name = format!("Mini {}", (snapshot.envelope.release + 1) % 10);
    next_release_with_name(snapshot, key, &name)
}

fn next_release_with_name(snapshot: &mut Snapshot, key: &SigningKey, name: &str) -> Release {
    let envelope = &mut snapshot.envelope;
    envelope.parent = Some(envelope.release);
    envelope.release += 1;
    envelope.published_at_ms += 120_000;
    envelope.upstream_observed_at_ms += 120_000;
    let value = json!(name);
    snapshot
        .state
        .upstream
        .get_mut("zeta")
        .unwrap()
        .models
        .get_mut("mini")
        .unwrap()
        .insert("model.name".into(), value.clone());
    let change = fusiform_release::Change {
        upstream: vec![fusiform_release::ChangeOp::Set {
            provider: "zeta".into(),
            model: "mini".into(),
            fact: "model.name".into(),
            value,
        }],
        curation_set: None,
    };
    envelope.upstream_hash = fusiform_release::upstream_state_hash(&snapshot.state.upstream);
    envelope.state_hash =
        fusiform_release::state_hash(envelope.curation_hash, envelope.upstream_hash);
    envelope.change_hash = change.change_hash();
    Release {
        envelope: envelope.clone(),
        signatures: sign_envelope(envelope, KID, key).unwrap(),
        change,
    }
}

fn archive_files(snapshot: &Snapshot, key: &SigningKey) -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([
        ("/v1/head".into(), signed_head(snapshot, 2, key)),
        ("/v1/snapshots/2".into(), SNAPSHOT.to_vec()),
        ("/v1/releases/1".into(), FIRST.to_vec()),
        ("/v1/history/base.json".into(), BASE.to_vec()),
        ("/v1/history/days/2026-11-19.json".into(), DAY.to_vec()),
    ])
}

#[tokio::test]
async fn store_poll_retries_a_truncated_history_day_before_failing_the_install() {
    const DAY_PATH: &str = "/v1/history/days/2026-11-19.json";
    let key = SigningKey::from_bytes(&[42; 32]);
    let snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let dir = folder();

    for (always, db) in [(false, "once.db"), (true, "always.db")] {
        let files = Arc::new(Mutex::new(archive_files(&snapshot, &key)));
        let requests = Arc::default();
        let mut first = true;
        let url = server_with_truncation(files, Arc::clone(&requests), true, move |path| {
            path == DAY_PATH && (always || std::mem::take(&mut first))
        });
        let mut poller =
            StorePoller::new(url, BTreeMap::from([(KID.into(), key.verifying_key())])).unwrap();
        let store = poll_store(&descriptor(&dir, db));
        let polled = tokio::time::timeout(Duration::from_secs(5), poller.poll(&store))
            .await
            .expect("a closed response must not stall the install");

        if always {
            let error = polled.unwrap_err();
            assert!(error.contains(DAY_PATH.trim_start_matches('/')), "{error}");
            assert!(error.contains("download failed"), "{error}");
            assert!(store.latest_store_release().unwrap().is_none());
        } else {
            assert_eq!(polled.unwrap(), 2);
            assert!(store.has_complete_history().unwrap());
            let at = snapshot.envelope.upstream_observed_at_ms;
            assert_eq!(model_name_at(&store, at), "Mini 2");
        }
        let mut expected = vec![
            "/v1/head",
            "/v1/snapshots/2",
            "/v1/releases/1",
            "/v1/history/base.json",
        ];
        expected.extend(std::iter::repeat_n(DAY_PATH, if always { 3 } else { 2 }));
        assert_eq!(*requests.lock().unwrap(), expected);
    }
}

#[tokio::test]
async fn store_poll_applies_gzip_and_plain_files() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let mut files = archive_files(&snapshot, &key);
    let release = next_named_release(&mut snapshot, &key);
    files.insert("/v1/head".into(), signed_head(&snapshot, 2, &key));
    files.insert(
        "/v1/releases/3".into(),
        serde_json::to_vec(&release).unwrap(),
    );
    let files = Arc::new(Mutex::new(files));
    let dir = tempfile::tempdir().unwrap();

    for (compressed, db) in [(false, "plain.db"), (true, "gzip.db")] {
        let requests = Arc::default();
        let url = encoding_server(Arc::clone(&files), Arc::clone(&requests), compressed);
        let mut poller =
            StorePoller::new(url, BTreeMap::from([(KID.into(), key.verifying_key())])).unwrap();
        let store = poll_store(&descriptor(&dir, db));
        assert_eq!(poller.poll(&store).await.unwrap(), 3);
        let cursor = store.latest_store_release().unwrap().unwrap();
        assert_eq!(cursor.state_hash, release.envelope.state_hash.to_string());
        assert_eq!(
            cursor.curation_hash,
            release.envelope.curation_hash.to_string()
        );
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            [
                "/v1/head",
                "/v1/snapshots/2",
                "/v1/releases/1",
                "/v1/history/base.json",
                "/v1/history/days/2026-11-19.json",
                "/v1/releases/3",
            ]
        );
        assert_eq!(poller.read_verified_head().await.unwrap().release, 3);
    }
}

#[tokio::test]
async fn store_poll_health_ignores_archived_poll_failures() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let mut files = archive_files(&snapshot, &key);
    let mut archive: Value = serde_json::from_slice(BASE).unwrap();
    let observations = archive["tables"]["observation"].as_array_mut().unwrap();
    let mut failure = observations[0].clone();
    let archived_at = failure["observed_at_ms"].as_i64().unwrap() + 1;
    failure["id"] = json!(2);
    failure["observed_at_ms"] = json!(archived_at);
    failure["outcome"] = json!("failed");
    failure["failure_class"] = json!("network");
    observations.push(failure);
    let base = canonical_json(&archive);
    let attestation = snapshot.history_attestation.as_mut().unwrap();
    attestation.body.history[0].sha256 = sha256(&base);
    attestation.signatures =
        fusiform_release::sign_history_attestation(&attestation.body, KID, &key);
    files.insert("/v1/history/base.json".into(), base);
    files.insert(
        "/v1/snapshots/2".into(),
        serde_json::to_vec(&snapshot).unwrap(),
    );

    let dir = tempfile::tempdir().unwrap();
    let store = poll_store(&descriptor(&dir, "fresh.db"));
    let url = server(Arc::new(Mutex::new(files)));
    let signals = Arc::new(Signals::for_store(url.to_string()));
    let poller = StorePoller::new(
        url.clone(),
        BTreeMap::from([(KID.into(), key.verifying_key())]),
    )
    .unwrap();
    let task = tokio::spawn(poller.run(store.clone(), signals.clone(), || ()));
    // Long for a busy machine, but shorter than the wait for a second poll.
    tokio::time::timeout(Duration::from_secs(30), async {
        // The current catalog comes first, without the archive.
        while signals.store_applied_release().is_none() || signals.history_is_loading() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "archive install did not finish: {:?}",
            signals.store_poll_error()
        )
    });
    task.abort();

    let status = crate::route::serve_status(&store, b"").unwrap();
    assert_eq!(status.failures.unwrap().last_at_ms, archived_at);
    assert!(status.recent_polls.iter().any(|poll| {
        poll.observed_at_ms == archived_at && poll.failure_class.as_deref() == Some("network")
    }));

    let now = crate::route::now_ms();
    let report = |signals: &Signals| crate::health::report(signals, now).metrics.unwrap();
    let health = report(&signals);
    assert_eq!(
        health["failures_ever"], 0,
        "archive install is not a local poll failure"
    );
    assert_eq!(health["last_failure_age_ms"], Value::Null);
    assert_eq!(health["last_failure_class"], Value::Null);

    signals.attempted(now - 100);
    signals.store_poll_result(Some("connection timed out".into()));
    signals.store_poll_result(None);
    signals.adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
    let health = report(&signals);
    assert_eq!(health["failures_ever"], 1);
    assert_eq!(health["last_failure_age_ms"], 100);
    assert_eq!(health["last_failure_class"], Value::Null);

    let restarted = Signals::for_store(url.to_string());
    restarted.adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
    let health = report(&restarted);
    assert_eq!(health["failures_ever"], 0);
    assert_eq!(health["last_failure_age_ms"], Value::Null);
    assert_eq!(health["last_failure_class"], Value::Null);
}

fn add_unknown_override(
    files: &mut BTreeMap<String, Vec<u8>>,
    snapshot: &mut Snapshot,
    key: &SigningKey,
) -> (i64, i64) {
    let at = snapshot.envelope.published_at_ms + 120_000;
    let override_row = |fact_key, value| {
        json!({
            "provider_id":"zeta", "model_id":"mini", "fact_key":fact_key,
            "value":value, "replaces":null, "reason":"Fixture override",
            "source_ref":"https://example.test/fixture", "quote":"Fixture quote",
            "established_by":"fusiform", "established_at_ms":at,
            "review_by_ms":at + 60 * 86_400_000_i64,
        })
    };
    snapshot.state.curation_set.vendor_facts.insert(
        "fact-overrides".into(),
        json!({"schema":"fact-overrides/v1","overrides":[
            override_row("model.status", json!("deprecated")),
            override_row("capability.preserved_reasoning", json!(true))
        ]}),
    );
    add_curation_release(files, snapshot, key);
    let followed = next_named_release(snapshot, key);
    files.extend([
        (
            format!("/v1/releases/{}", followed.envelope.release),
            serde_json::to_vec(&followed).unwrap(),
        ),
        ("/v1/head".into(), signed_head(snapshot, 2, key)),
    ]);
    (at, followed.envelope.upstream_observed_at_ms)
}

fn add_curation_release(
    files: &mut BTreeMap<String, Vec<u8>>,
    snapshot: &mut Snapshot,
    key: &SigningKey,
) {
    let envelope = &mut snapshot.envelope;
    envelope.parent = Some(envelope.release);
    envelope.release += 1;
    envelope.published_at_ms += 120_000;
    let set = &mut snapshot.state.curation_set;
    set.version += 1;
    let change = fusiform_release::Change {
        upstream: Vec::new(),
        curation_set: Some(set.clone()),
    };
    envelope.curation_version = set.version;
    envelope.curation_hash = set.curation_hash();
    envelope.state_hash =
        fusiform_release::state_hash(envelope.curation_hash, envelope.upstream_hash);
    envelope.change_hash = change.change_hash();
    let release = Release {
        envelope: envelope.clone(),
        signatures: sign_envelope(envelope, KID, key).unwrap(),
        change,
    };
    files.insert(
        format!("/v1/releases/{}", envelope.release),
        serde_json::to_vec(&release).unwrap(),
    );
}

#[tokio::test]
async fn credit_billing_replays_signed_history_and_advances_rates_version() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let files = Arc::new(Mutex::new(archive_files(&snapshot, &key)));
    let url = server(Arc::clone(&files));
    let make_poller = || {
        StorePoller::new(
            url.clone(),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let store = poll_store(&descriptor(&dir, "credit-billing.db"));
    let mut poller = make_poller();
    assert_eq!(poller.poll(&store).await.unwrap(), 2);

    let read = |store: &CatalogStore, date: Option<i64>| {
        let request = json!({"name":"plan.prices", "arguments":{"at_ms":date}});
        let value =
            crate::route::serve_tool_call(store, &serde_json::to_vec(&request).unwrap()).unwrap();
        serde_json::to_value(value).unwrap()
    };
    let first = 1_798_790_400_000_i64;
    let second = first + 86_400_000;
    assert!(read(&store, None).get("credit_billing").is_none());
    let row = |date, quote| {
        json!({
            "provider_id":"zeta", "auth_method":"oauth", "basis":"list_price",
            "established_at_ms":date, "review_by_ms":date + 5_184_000_000_i64,
            "source":{"ref":"https://example.test/credits", "quote":quote},
        })
    };
    let older = row(first, "First claim");
    let newer = row(second, "Second claim");
    let publish = |snapshot: &mut Snapshot, rows| {
        snapshot.state.curation_set.vendor_facts.insert(
            "credit-billing".into(),
            json!({
                "schema":"credit-billing/v1", "entries":rows,
            }),
        );
        let mut files = files.lock().unwrap();
        add_curation_release(&mut files, snapshot, &key);
        files.insert("/v1/head".into(), signed_head(snapshot, 2, &key));
    };
    let version = store.rates_version();
    publish(&mut snapshot, vec![older.clone()]);
    assert_eq!(poller.poll(&store).await.unwrap(), 3);
    let first_version = store.rates_version();
    assert!(first_version > version);
    assert_eq!(
        read(&store, Some(first - 1))["credit_billing"],
        json!([older])
    );

    publish(&mut snapshot, vec![newer.clone(), older.clone()]);
    assert_eq!(poller.poll(&store).await.unwrap(), 4);
    assert!(store.rates_version() > first_version);
    let mut previous = older;
    previous["until_ms"] = json!(second);
    let expected = json!([previous, newer]);

    let rebuilt = poll_store(&descriptor(&dir, "rebuilt.db"));
    assert_eq!(make_poller().poll(&rebuilt).await.unwrap(), 4);
    for store in [&store, &rebuilt] {
        for date in [
            None,
            Some(first - 1),
            Some(first),
            Some(second - 1),
            Some(second),
            Some(second + 1),
        ] {
            assert_eq!(read(store, date)["credit_billing"], expected, "{date:?}");
        }
    }
}

fn descriptor(dir: &tempfile::TempDir, name: &str) -> StorageDescriptor {
    StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: name.into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join(name).to_string_lossy().into_owned(),
        },
    }
}

#[tokio::test]
async fn store_poll_applies_signed_releases_past_an_unknown_override_key() {
    use subc_client_rs::HandlerOutcome;
    use subc_protocol::session::HealthStatus;

    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let files = Arc::new(Mutex::new(archive_files(&snapshot, &key)));
    let url = server(Arc::clone(&files));
    let make_poller = || {
        let mut poller = StorePoller::new(
            url.clone(),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap();
        poller.rules.unknown_override = Some("capability.preserved_reasoning");
        poller
    };
    let dir = tempfile::tempdir().unwrap();
    let open = |name| poll_store(&descriptor(&dir, name));
    let store = open("existing.db");
    let mut poller = make_poller();
    assert_eq!(poller.poll(&store).await.unwrap(), 2);

    let (at, followed_at) = add_unknown_override(&mut files.lock().unwrap(), &mut snapshot, &key);
    let fresh = open("fresh.db");
    assert_eq!(poller.poll(&store).await.unwrap(), 4);
    assert_eq!(make_poller().poll(&fresh).await.unwrap(), 4);
    for store in [&store, &fresh] {
        for at_ms in [Some(at), None] {
            let request = json!({"provider_id":"zeta","model_id":"mini","at_ms":at_ms});
            let response =
                crate::route::serve_catalog_get(store, &serde_json::to_vec(&request).unwrap())
                    .unwrap();
            let row = &response.models["zeta/mini"];
            assert_eq!(row["model.status"], "deprecated");
            assert!(!row.contains_key("capability.preserved_reasoning"));
        }
        assert_eq!(model_name_at(store, followed_at), "Mini 4");
    }

    let signals = Arc::new(Signals::for_store(url.to_string()));
    signals.store_opened();
    let (done, ready) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(poller.run(store.clone(), signals.clone(), move || {
        done.send(()).unwrap()
    }));
    tokio::time::timeout(Duration::from_secs(30), ready)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let health = crate::health::report(&signals, crate::route::now_ms());
    assert_eq!(health.status, HealthStatus::Ok);
    assert_eq!(health.metrics.unwrap()["curation_skipped_count"], 1);
    let status =
        crate::serve_request(store, signals, br#"{"name":"catalog.status"}"#.to_vec()).await;
    let HandlerOutcome::Response(bytes) = status else {
        panic!("expected status: {status:?}")
    };
    let status: fusiform_protocol::StatusResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status.store.unwrap().release, Some(4));
    let skipped = status.curation_skipped.unwrap();
    assert_eq!((skipped.count, skipped.release), (1, 3));
    assert_eq!(skipped.entries[0].document, "fact-overrides");
    assert_eq!(
        skipped.entries[0].entry,
        "zeta/mini capability.preserved_reasoning"
    );
    assert!(skipped.entries[0].reason.contains("unknown fact key"));
}

#[tokio::test]
async fn store_poll_clears_replaced_curation_skips_across_restart_and_upgrade() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let mut initial = archive_files(&snapshot, &key);
    let (skipped_at, _) = add_unknown_override(&mut initial, &mut snapshot, &key);
    let files = Arc::new(Mutex::new(initial));
    let url = server(Arc::clone(&files));
    let make_poller = || {
        StorePoller::new(
            url.clone(),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let descriptor = descriptor(&dir, "cleared.db");
    let store = poll_store(&descriptor);
    let mut poller = make_poller();
    poller.rules.unknown_override = Some("capability.preserved_reasoning");
    assert_eq!(poller.poll(&store).await.unwrap(), 4);
    let signals = Arc::new(Signals::for_store(url.to_string()));
    signals.store_opened();
    signals.adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
    let health_count = |signals| {
        crate::health::report(signals, crate::route::now_ms())
            .metrics
            .unwrap()["curation_skipped_count"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(health_count(&signals), 1);

    {
        let mut files = files.lock().unwrap();
        snapshot.state.curation_set.vendor_facts.insert(
            "fact-overrides".into(),
            json!({"schema":"fact-overrides/v1","overrides":[]}),
        );
        add_curation_release(&mut files, &mut snapshot, &key);
        let followed = next_named_release(&mut snapshot, &key);
        files.insert(
            "/v1/releases/6".into(),
            serde_json::to_vec(&followed).unwrap(),
        );
        files.insert("/v1/head".into(), signed_head(&snapshot, 2, &key));
    }
    let (done, ready) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(poller.run(store.clone(), signals.clone(), move || {
        done.send(()).unwrap()
    }));
    tokio::time::timeout(Duration::from_secs(30), ready)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 6);
    let live_count = health_count(&signals);
    drop(store);

    let store = poll_store(&descriptor);
    let restarted = Signals::for_store(url.to_string());
    restarted.store_opened();
    restarted.adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
    assert_eq!(
        (live_count, health_count(&restarted)),
        (0, 0),
        "live and restarted health"
    );
    assert!(restarted.curation_skipped().is_none());
    assert_eq!(
        store.curation_skip_state().unwrap().unwrap().first_release,
        3
    );

    let copy = dir.path().join("pre-clear-marker.db");
    let legacy_descriptor = StorageDescriptor {
        backend: StorageBackend::Sqlite {
            path: copy.to_string_lossy().into_owned(),
        },
        ..descriptor.clone()
    };
    rusqlite::Connection::open(store.path())
        .unwrap()
        .backup(rusqlite::MAIN_DB, &copy, rusqlite::backup::NO_PROGRESS)
        .unwrap();
    drop(store);
    // Older builds stored no marker when clean curation replaced a skip.
    // A restart must ignore the stale report but retain the replay watermark.
    let conn = rusqlite::Connection::open(copy).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE store_release SET curation_skips_json = NULL
             WHERE release = 5 AND json_extract(curation_skips_json, '$.skip.report.count') = 0",
            [],
        )
        .unwrap(),
        1,
        "release 5 must persist an explicit clear"
    );
    drop(conn);
    let legacy = poll_store(&legacy_descriptor);
    let state = legacy.curation_skip_state().unwrap().unwrap();
    assert_eq!(state.first_release, 3);
    assert!(state.latest_report.is_none());
    drop(legacy);

    let store = poll_store(&descriptor);
    let request = json!({"provider_id":"zeta","model_id":"mini","at_ms":skipped_at});
    let request = serde_json::to_vec(&request).unwrap();
    let historical_fact = || {
        crate::route::serve_catalog_get(&store, &request)
            .unwrap()
            .models["zeta/mini"]
            .get("capability.preserved_reasoning")
            .cloned()
    };
    assert_eq!(historical_fact(), None);
    assert_eq!(make_poller().poll(&store).await.unwrap(), 6);
    assert_eq!(
        historical_fact(),
        Some(json!(true)),
        "upgrade must replay from the first positive skip marker"
    );
    assert!(store.curation_skip_state().unwrap().is_none());
}

const HELD_SINCE: i64 = 1_700_000_000_000;

/// A curated row that is the only one of its provider.
fn lone_model(held: bool) -> Value {
    let mut doc = json!({"schema":"curated-models/v1","models":[{
        "provider_id":"lone","model_id":"m","auth_methods":["apikey"],
        "facts":{"model.name":"Lone"},"source_ref":"https://example.test/lone",
        "established_at_ms":1,"review_by_ms":1 + 60 * 86_400_000_i64}]});
    if held {
        doc["held"] = json!([{"provider_id":"lone","model_id":"m",
            "held_since_ms":HELD_SINCE,"reason":"held by a test"}]);
    }
    doc
}

fn check_lone_model(store: &CatalogStore, held: bool) {
    let read = |arguments: Value| {
        crate::route::serve_catalog_get(store, &serde_json::to_vec(&arguments).unwrap())
            .unwrap_or_else(|error| panic!("{arguments}: {error:?}"))
    };
    let named = read(json!({"provider_id":"lone","model_id":"m"}));
    let retired: Vec<_> = named.retired.iter().map(|row| row.retired_at_ms).collect();
    assert_eq!(retired, if held { vec![HELD_SINCE] } else { vec![] });
    for arguments in [json!({}), json!({"provider_id":"lone"})] {
        assert_eq!(read(arguments).models.contains_key("lone/m"), !held);
    }
    for mut arguments in [
        json!({}),
        json!({"provider_id":"lone"}),
        json!({"provider_id":"lone","model_id":"m"}),
        json!({"paged":true}),
    ] {
        arguments["include_retired"] = json!(true);
        let response = read(arguments);
        let facts = &response.models["lone/m"];
        assert_eq!(
            facts.get("existence"),
            held.then(|| json!("absent")).as_ref()
        );
        assert_eq!(facts.contains_key("model.name"), !held);
    }
}

#[tokio::test]
async fn store_poll_reports_a_held_model_as_retired_until_the_hold_ends() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let files = Arc::new(Mutex::new(archive_files(&snapshot, &key)));
    let url = server(Arc::clone(&files));
    let poller = || {
        let keys = BTreeMap::from([(KID.into(), key.verifying_key())]);
        StorePoller::new(url.clone(), keys).unwrap()
    };
    let mut publish = |held: Option<bool>| {
        let mut files = files.lock().unwrap();
        if let Some(held) = held {
            let documents = &mut snapshot.state.curation_set.vendor_facts;
            documents.insert("curated-models".into(), lone_model(held));
            add_curation_release(&mut files, &mut snapshot, &key);
        } else {
            let release = next_named_release(&mut snapshot, &key);
            files.insert(
                format!("/v1/releases/{}", release.envelope.release),
                serde_json::to_vec(&release).unwrap(),
            );
        }
        files.insert("/v1/head".into(), signed_head(&snapshot, 2, &key));
    };
    let dir = folder();
    let store = poll_store(&descriptor(&dir, "store.db"));
    let mut following = poller();
    for (release, held) in [(3, true), (4, false), (5, true)] {
        publish(Some(held));
        assert_eq!(following.poll(&store).await.unwrap(), release);
        check_lone_model(&store, held);
        // The provider is known, also while its only row was never served.
        let request = br#"{"provider_id":"lone","model_id":"never"}"#;
        let refusal = crate::route::serve_catalog_get(&store, request).unwrap_err();
        assert_eq!(refusal.code, "no_coverage");
        assert!(
            refusal.message.contains("Model Catalog doesn't know model"),
            "{refusal:?}"
        );
    }

    // Builds from before the list was recorded applied the hold without it. The
    // next release of any kind brings it.
    let db = rusqlite::Connection::open(store.path()).unwrap();
    let forgotten = db.execute(
        "DELETE FROM store_document_era WHERE document = 'curated-holds'",
        [],
    );
    assert!(forgotten.unwrap() > 0);
    drop(db);
    publish(None);
    assert_eq!(poller().poll(&store).await.unwrap(), 6);
    check_lone_model(&store, true);
    publish(Some(false));
    assert_eq!(poller().poll(&store).await.unwrap(), 7);
    check_lone_model(&store, false);

    // Such a build can also have ended the hold, and then the list still names it. No
    // release has come since, so a poll doesn't correct the list.
    let db = rusqlite::Connection::open(store.path()).unwrap();
    let forgotten = db.execute(
        "DELETE FROM store_document_era WHERE document = 'curated-holds' AND document_json IS NULL",
        [],
    );
    assert_eq!(forgotten.unwrap(), 1);
    drop((db, store));
    let store = poll_store(&descriptor(&dir, "store.db"));
    assert_eq!(poller().poll(&store).await.unwrap(), 7);
    check_lone_model(&store, false);
    let dated = json!({"provider_id":"lone","model_id":"m","at_ms":crate::route::now_ms()});
    let dated = crate::route::serve_catalog_get(&store, dated.to_string().as_bytes()).unwrap();
    assert!(dated.models.contains_key("lone/m"));
}

#[tokio::test]
async fn store_poll_rederives_skipped_curation_after_reader_upgrade_at_same_head() {
    use subc_protocol::session::HealthStatus;

    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let mut files = archive_files(&snapshot, &key);
    let vendor_date = snapshot.envelope.published_at_ms - 1;
    let cell = |date, amount| {
        json!({"provider_id":"zeta","tier":"pro","boundary_at_ms":date,
            "established_by":"operator","source_ref":"https://example.test/prices",
            "established_at_ms":vendor_date,"review_by_ms":vendor_date+86_400_000,
            "price":{"currency":"USD","exponent":2,"period":"month","minor_units":amount}})
    };
    snapshot.state.curation_set.vendor_facts.insert(
        "plan-prices".into(),
        json!({"cells":[cell(vendor_date, 200)]}),
    );
    add_curation_release(&mut files, &mut snapshot, &key);
    snapshot.state.curation_set.vendor_facts.insert(
        "plan-prices".into(),
        json!({"cells":[cell(vendor_date, 200), cell(vendor_date - 1, 100)]}),
    );
    let (at, followed_at) = add_unknown_override(&mut files, &mut snapshot, &key);
    let files = Arc::new(Mutex::new(files));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let url = server_with_requests(Arc::clone(&files), Arc::clone(&requests));
    let poller = || {
        StorePoller::new(
            url.clone(),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let upgraded = descriptor(&dir, "upgraded.db");
    let store = poll_store(&upgraded);
    let mut old = poller();
    old.rules.unknown_override = Some("capability.preserved_reasoning");
    assert_eq!(old.poll(&store).await.unwrap(), 5);
    let control = poll_store(&descriptor(&dir, "control.db"));
    assert_eq!(poller().poll(&control).await.unwrap(), 5);
    let grade = fusiform_store::QualityGrade::Chat {
        elo: 1200.into(),
        eq: 91.into(),
    };
    for store in [&store, &control] {
        store
            .append_override_grade("zeta/mini", None, Some(&grade), "local grade", at, None)
            .unwrap();
    }
    let readings = |store: &CatalogStore| {
        [Some(at - 1), Some(at), Some(followed_at), None].map(|at_ms| {
            let request = json!({"provider_id":"zeta","model_id":"mini","at_ms":at_ms});
            let response =
                crate::route::serve_catalog_get(store, &serde_json::to_vec(&request).unwrap())
                    .unwrap();
            serde_json::to_vec(&response.models["zeta/mini"]).unwrap()
        })
    };
    let expected = readings(&control);
    assert_ne!(
        readings(&store),
        expected,
        "the older reader must skip the new fact"
    );
    let rows = |table, filter| {
        let db = rusqlite::Connection::open(dir.path().join("upgraded.db")).unwrap();
        let mut query = db
            .prepare(&format!("SELECT * FROM {table} {filter} ORDER BY id"))
            .unwrap();
        let width = query.column_count();
        query
            .query_map([], |row| {
                (0..width)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let prefix = format!(
        "WHERE boundary_at_ms = {vendor_date} AND id = (SELECT MIN(id) FROM plan_price_era)"
    );
    let protected = || {
        [
            rows("observation", ""),
            rows("era", ""),
            rows("override_grade_era", ""),
            rows("plan_price_era", prefix.as_str()),
        ]
    };
    let before = protected();
    assert_eq!(before[2].len(), 1);
    assert_eq!(before[3].len(), 1);
    assert_eq!(rows("plan_price_era", "").len(), 3);
    drop(store);

    let store = poll_store(&upgraded);
    let signals = Arc::new(Signals::for_store(url.to_string()));
    signals.store_opened();
    signals.adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
    requests.lock().unwrap().clear();
    let mut restarted = poller();
    restarted.rules = old.rules;
    assert_eq!(restarted.poll(&store).await.unwrap(), 5);
    assert_eq!(&*requests.lock().unwrap(), &["/v1/head"]);
    let status = crate::serve_request(
        store.clone(),
        signals.clone(),
        br#"{"name":"catalog.status"}"#.to_vec(),
    )
    .await;
    let subc_client_rs::HandlerOutcome::Response(bytes) = status else {
        panic!("expected status: {status:?}");
    };
    let status: fusiform_protocol::StatusResponse = serde_json::from_slice(&bytes).unwrap();
    let skipped = status.curation_skipped.unwrap();
    assert_eq!((skipped.count, skipped.release), (1, 4));
    assert_eq!(
        crate::health::report(&signals, crate::route::now_ms())
            .metrics
            .unwrap()["curation_skipped_count"],
        1
    );

    signals.store_startup_status("waiting for verified store head".into());
    let mut new = poller();
    let path = "/v1/history/days/2026-11-19.json";
    let archive_day = files
        .lock()
        .unwrap()
        .insert(path.into(), b"invalid".to_vec())
        .unwrap();
    let health = || crate::health::report(&signals, crate::route::now_ms());
    assert_eq!(health().status, HealthStatus::Degraded);
    let stored = readings(&store);
    let mut during = None;
    let succeeded = {
        let mut tick = std::pin::pin!(new.poll_tick(&store, &signals));
        loop {
            tokio::select! {
                biased;
                succeeded = &mut tick => break succeeded,
                () = tokio::task::yield_now(), if during.is_none() => {
                    if signals.curation_is_replaying() {
                        during = Some((health(), readings(&store)));
                    }
                }
            }
        }
    };
    assert!(!succeeded);
    let (during, served) = during.expect("the replay was seen");
    assert_eq!(during.status, HealthStatus::Ok, "{during:?}");
    assert!(during.detail.unwrap().contains("stay available"));
    assert_eq!(served, stored, "reads go on during the replay");
    let failed = health();
    assert_eq!(failed.status, HealthStatus::Degraded);
    let detail = failed.detail.unwrap();
    assert!(detail.contains(path.trim_start_matches('/')), "{detail}");
    assert_ne!(readings(&store), expected);
    assert_eq!(protected(), before);
    assert_eq!(
        store.curation_skip_state().unwrap().unwrap().first_release,
        4
    );
    files.lock().unwrap().insert(path.into(), archive_day);

    requests.lock().unwrap().clear();
    assert!(new.poll_tick(&store, &signals).await);
    let done = health();
    assert_eq!(done.status, HealthStatus::Ok, "{done:?}");
    assert!(!done.detail.unwrap().contains("brought up to date"));
    assert_eq!(
        readings(&store),
        expected,
        "the same-head poll must rederive the dated and current curation"
    );
    assert!(requests
        .lock()
        .unwrap()
        .iter()
        .any(|request| request == path));
    assert_eq!(protected(), before, "upstream observations and eras, local user grades and the pre-watermark backdated plan row must be byte-for-byte unchanged");
    assert_eq!(
        rows("plan_price_era", "").len(),
        3,
        "replay must remove the old backfill before reapplying it"
    );
    signals.adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
    assert!(signals.curation_skipped().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn store_poll_replay_leaves_the_async_worker_responsive() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let files = Arc::new(Mutex::new(BTreeMap::from([
        ("/v1/head".into(), signed_head(&snapshot, 2, &key)),
        ("/v1/snapshots/2".into(), SNAPSHOT.to_vec()),
        ("/v1/releases/1".into(), FIRST.to_vec()),
        ("/v1/history/base.json".into(), BASE.to_vec()),
        ("/v1/history/days/2026-11-19.json".into(), DAY.to_vec()),
    ])));
    let dir = tempfile::tempdir().unwrap();
    let store = poll_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into_owned(),
        },
    });
    let mut poller = StorePoller::new(
        server(files),
        BTreeMap::from([(KID.into(), key.verifying_key())]),
    )
    .unwrap();
    let (started, replaying) = tokio::sync::oneshot::channel();
    let (reply, replied) = std::sync::mpsc::channel();
    let probe = Mutex::new(Some((started, replied)));
    let request = tokio::spawn(async move {
        replaying.await.unwrap();
        reply.send(()).unwrap();
    });

    assert_eq!(
        poller
            .poll_with_progress(&store, move |event| {
                if event != ProgressEvent::Verified {
                    return;
                }
                // Hold the first replay stage until another task can answer. A replay
                // on the sole async worker prevents the reply until the timeout.
                if let Some((started, replied)) = probe.lock().unwrap().take() {
                    started.send(()).unwrap();
                    assert_eq!(
                        replied.recv_timeout(Duration::from_secs(2)),
                        Ok(()),
                        "the async worker could not answer while replay was in progress"
                    );
                }
            })
            .await
            .unwrap(),
        2
    );
    request.await.unwrap();
}

#[tokio::test]
async fn store_poll_restart_uses_snapshot_instead_of_full_history() {
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::Instant,
    };

    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let mut files = BTreeMap::from([
        ("/v1/head".into(), signed_head(&snapshot, 2, &key)),
        ("/v1/snapshots/2".into(), SNAPSHOT.to_vec()),
        ("/v1/releases/1".into(), FIRST.to_vec()),
        ("/v1/history/base.json".into(), BASE.to_vec()),
        ("/v1/history/days/2026-11-19.json".into(), DAY.to_vec()),
    ]);
    for day in ["2026-11-21", "2026-11-23", "2026-11-25"] {
        publish_snapshot_day(&mut files, &mut snapshot, &key, day);
    }
    let dir = tempfile::tempdir().unwrap();
    let store = poll_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into_owned(),
        },
    });
    let files = Arc::new(Mutex::new(files));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let url = server_with_requests(files.clone(), requests.clone());
    let poller = || {
        StorePoller::new(
            url.clone(),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap()
    };
    assert_eq!(poller().poll(&store).await.unwrap(), 5);

    let mut restarts = Vec::new();
    for number in 6..=7 {
        let release = next_named_release(&mut snapshot, &key);
        {
            let mut files = files.lock().unwrap();
            files.insert(
                format!("/v1/releases/{number}"),
                serde_json::to_vec(&release).unwrap(),
            );
            files.insert("/v1/head".into(), signed_head(&snapshot, 5, &key));
        }
        requests.lock().unwrap().clear();
        let mut restarted = poller();
        let started = Instant::now();
        let progress = Arc::new(AtomicU64::new(0));
        let stamp = Arc::clone(&progress);
        assert_eq!(
            restarted
                .poll_with_progress(&store, move |event| {
                    if event == ProgressEvent::Verified {
                        stamp.fetch_add(1, Ordering::Relaxed);
                    }
                })
                .await
                .unwrap(),
            number
        );
        let seen = requests.lock().unwrap().clone();
        println!(
            "restart at cursor {} applied {number} in {:?}: {} requests {seen:?}",
            number - 1,
            started.elapsed(),
            seen.len()
        );
        assert_eq!(progress.load(Ordering::Relaxed), 1 + number - 5);
        restarts.push(seen);
    }
    assert_eq!(
        restarts,
        [
            vec!["/v1/head", "/v1/snapshots/5", "/v1/releases/6"],
            vec![
                "/v1/head",
                "/v1/snapshots/5",
                "/v1/releases/6",
                "/v1/releases/7",
            ],
        ],
        "cold replay must start at the signed snapshot, not release 1"
    );

    let bootstrap = poll_store(&descriptor(&dir, "bootstrap.db"));
    assert_eq!(poller().poll(&bootstrap).await.unwrap(), 7);
    let cursor = |store: &CatalogStore| {
        let row = store.latest_store_release().unwrap().unwrap();
        (row.release, row.state_hash, row.curation_hash)
    };
    let expected = (
        snapshot.envelope.release,
        snapshot.envelope.state_hash.to_string(),
        snapshot.envelope.curation_hash.to_string(),
    );
    assert_eq!(cursor(&store), expected);
    assert_eq!(cursor(&bootstrap), expected);
    let served = |store: &CatalogStore| {
        let request = json!({"at_ms": snapshot.envelope.published_at_ms});
        let mut reply =
            crate::route::serve_catalog_get(store, &serde_json::to_vec(&request).unwrap()).unwrap();
        // Catalog versions may differ with each database's commit clock.
        reply.catalog_version = 0;
        serde_json::to_vec(&reply).unwrap()
    };
    assert_eq!(served(&store), served(&bootstrap));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "measures peak RSS; run alone so other tests do not affect it"]
async fn store_poll_large_curation_backlog_has_bounded_peak_rss() {
    fn peak_kib() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix("VmHWM:")?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .unwrap()
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("http");
    for folder in ["v1/history/days", "v1/releases", "v1/snapshots"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    for (path, bytes) in [
        ("v1/head", signed_head(&snapshot, 2, &key).as_slice()),
        ("v1/snapshots/2", SNAPSHOT),
        ("v1/releases/1", FIRST),
        ("v1/history/base.json", BASE),
        ("v1/history/days/2026-11-19.json", DAY),
    ] {
        std::fs::write(root.join(path), bytes).unwrap();
    }
    // Serve response files from disk so the server does not contribute a
    // copy of the backlog to the consumer's measured peak.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let server_root = root.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = String::new();
            let mut reader = BufReader::new(&mut stream);
            if reader.read_line(&mut request).unwrap() == 0 {
                continue;
            }
            let file = request
                .split_ascii_whitespace()
                .nth(1)
                .unwrap()
                .trim_start_matches('/');
            while {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap() > 0 && header != "\r\n"
            } {}
            let mut response = File::open(server_root.join(file)).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.metadata().unwrap().len()
            )
            .unwrap();
            std::io::copy(&mut response, &mut stream).unwrap();
        }
    });
    let store = poll_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into_owned(),
        },
    });
    let mut poller =
        StorePoller::new(url, BTreeMap::from([(KID.into(), key.verifying_key())])).unwrap();
    assert_eq!(poller.poll(&store).await.unwrap(), 2);

    const BACKLOG: u64 = 32;
    snapshot.state.curation_set.vendor_facts.insert(
        "curated-providers".into(),
        json!({"schema":"curated-providers/v1", "providers":[], "padding":"x".repeat(1024 * 1024)}),
    );
    for n in 3..3 + BACKLOG {
        let mut release = next_named_release(&mut snapshot, &key);
        let set = &mut snapshot.state.curation_set;
        set.version += 1;
        release.change.curation_set = Some(set.clone());
        let envelope = &mut snapshot.envelope;
        envelope.curation_version = set.version;
        envelope.curation_hash = set.curation_hash();
        envelope.state_hash =
            fusiform_release::state_hash(envelope.curation_hash, envelope.upstream_hash);
        envelope.change_hash = release.change.change_hash();
        release.signatures = sign_envelope(envelope, KID, &key).unwrap();
        release.envelope = envelope.clone();
        let mut output =
            std::io::BufWriter::new(File::create(root.join(format!("v1/releases/{n}"))).unwrap());
        serde_json::to_writer(&mut output, &release).unwrap();
        output.flush().unwrap();
    }
    std::fs::write(root.join("v1/head"), signed_head(&snapshot, 2, &key)).unwrap();
    let before = peak_kib();
    assert_eq!(poller.poll(&store).await.unwrap(), 2 + BACKLOG);
    let after = peak_kib();
    println!("{BACKLOG} releases × 1 MiB: peak RSS before catch-up {before} KiB, after catch-up {after} KiB");
    assert!(
        after - before < 20 * 1024,
        "peak RSS grew by {} KiB",
        after - before
    );
}

fn publish_snapshot_day(
    files: &mut BTreeMap<String, Vec<u8>>,
    snapshot: &mut Snapshot,
    key: &SigningKey,
    day: &str,
) -> Release {
    // A quiet gap longer than one day must not force an already current
    // consumer to replay older releases.
    snapshot.envelope.published_at_ms += 2 * 86_400_000;
    snapshot.envelope.upstream_observed_at_ms += 2 * 86_400_000;
    let release = next_named_release(snapshot, key);
    attest_day(files, snapshot, key, day, std::slice::from_ref(&release));
    release
}

/// Publish a snapshot after the releases of a day. The last one gives its number.
fn attest_day(
    files: &mut BTreeMap<String, Vec<u8>>,
    snapshot: &mut Snapshot,
    key: &SigningKey,
    day: &str,
    releases: &[Release],
) {
    use fusiform_release::{
        history_day_bytes, sign_history_attestation, HistoryAttestation, HistoryFile,
    };

    let release = releases.last().unwrap();
    let mut lines = Vec::new();
    for release in releases {
        serde_json::to_writer(&mut lines, release).unwrap();
        lines.push(b'\n');
    }
    let bytes = history_day_bytes(day, &lines).unwrap();
    let file = format!("days/{day}.json");
    let mut body = snapshot.history_attestation.as_ref().unwrap().body.clone();
    body.release = NonZeroU64::new(release.envelope.release).unwrap();
    body.state_hash = release.envelope.state_hash;
    body.history.push(HistoryFile {
        file: file.clone(),
        sha256: sha256(&bytes),
    });
    snapshot.history_attestation = Some(HistoryAttestation {
        signatures: sign_history_attestation(&body, KID, key),
        body,
    });
    snapshot.signatures = release.signatures.clone();
    let number = release.envelope.release;
    files.insert(format!("/v1/history/{file}"), bytes);
    files.insert(
        format!("/v1/releases/{number}"),
        serde_json::to_vec(release).unwrap(),
    );
    files.insert(
        format!("/v1/snapshots/{number}"),
        serde_json::to_vec(snapshot).unwrap(),
    );
    files.insert("/v1/head".into(), signed_head(snapshot, number, key));
}

#[tokio::test]
async fn store_poll_warm_catch_up_reads_only_the_missing_suffix() {
    for prior_days in [0, 2] {
        let key = SigningKey::from_bytes(&[42; 32]);
        let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
        let mut files = BTreeMap::from([
            ("/v1/head".into(), signed_head(&snapshot, 2, &key)),
            ("/v1/snapshots/2".into(), SNAPSHOT.to_vec()),
            ("/v1/releases/1".into(), FIRST.to_vec()),
            ("/v1/history/base.json".into(), BASE.to_vec()),
            ("/v1/history/days/2026-11-19.json".into(), DAY.to_vec()),
        ]);
        let mut days = ["2026-11-21", "2026-11-23", "2026-11-25", "2026-11-27"].into_iter();
        for day in days.by_ref().take(prior_days) {
            publish_snapshot_day(&mut files, &mut snapshot, &key, day);
        }
        let dir = tempfile::tempdir().unwrap();
        let store = poll_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        });
        let files = Arc::new(Mutex::new(files));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let mut poller = StorePoller::new(
            server_with_requests(files.clone(), requests.clone()),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap();
        let previous = poller.poll(&store).await.unwrap();
        requests.lock().unwrap().clear();

        let release = publish_snapshot_day(
            &mut files.lock().unwrap(),
            &mut snapshot,
            &key,
            days.next().unwrap(),
        );
        let next = previous + 1;
        let next_path = format!("/v1/releases/{next}");
        if prior_days == 0 {
            let mut bad = release.clone();
            bad.signatures.sig.clear();
            files
                .lock()
                .unwrap()
                .insert(next_path.clone(), serde_json::to_vec(&bad).unwrap());
            assert!(poller.poll(&store).await.unwrap_err().contains("signature"));
            assert_eq!(
                store.latest_store_release().unwrap().unwrap().release,
                previous
            );
            assert!(poller.verified.is_none());
            files
                .lock()
                .unwrap()
                .insert(next_path.clone(), serde_json::to_vec(&release).unwrap());
            requests.lock().unwrap().clear();
        }
        assert_eq!(poller.poll(&store).await.unwrap(), next);
        if prior_days == 0 {
            // A rejected individual object invalidates the warm path. The
            // next poll verifies the archived copy instead.
            assert_eq!(
                *requests.lock().unwrap(),
                [
                    "/v1/head".to_owned(),
                    format!("/v1/snapshots/{next}"),
                    "/v1/releases/1".into(),
                    "/v1/history/days/2026-11-19.json".into(),
                    "/v1/history/days/2026-11-21.json".into(),
                ]
            );
        } else {
            assert_eq!(*requests.lock().unwrap(), ["/v1/head".into(), next_path]);
        }

        let archived = publish_snapshot_day(
            &mut files.lock().unwrap(),
            &mut snapshot,
            &key,
            days.next().unwrap(),
        );
        let number = archived.envelope.release;
        if prior_days == 0 {
            // The individual object is missing but the signed snapshot covers it.
            files
                .lock()
                .unwrap()
                .remove(&format!("/v1/releases/{number}"));
        } else {
            // Replay must reconstruct and verify the state at the local
            // cursor if no matching state was retained.
            Arc::get_mut(poller.verified.as_mut().unwrap())
                .unwrap()
                .envelope
                .curation_hash = fusiform_release::Hash::from_bytes([0; 32]);
        }
        requests.lock().unwrap().clear();
        assert_eq!(poller.poll(&store).await.unwrap(), number);
        assert!(requests
            .lock()
            .unwrap()
            .contains(&format!("/v1/snapshots/{number}")));
    }
}

#[test]
fn store_poll_writes_the_same_model_eras_as_direct_ingest() {
    use fusiform_core::{
        normalize_models_dev_with, BoundaryKind, ChargeUnitEvidence, ObservationOutcome, SourceId,
        Timestamp,
    };
    use fusiform_publish::{publish_step, FactIndex};
    use fusiform_release::{state_hash, Change};
    use fusiform_store::{ingest::plan_ingest, ImportedTables, NewObservation};

    let dir = tempfile::tempdir().unwrap();
    let poll_path = dir.path().join("poll.db");
    let store_path = dir.path().join("store.db");
    let descriptor = |path: &std::path::Path, namespace: &str| StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: namespace.into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: path.to_string_lossy().into_owned(),
        },
    };
    let direct = CatalogStore::open(&descriptor(&poll_path, "poll")).unwrap();
    let published = CatalogStore::open_for_store(&descriptor(&store_path, "store")).unwrap();
    let curation: fusiform_release::CurationSet = serde_json::from_value(json!({
        "version": 1, "approved_at_ms": null, "approved_drafts": [], "grades": {},
        "effort_grades": {}, "kind_grades": {}, "workload_efforts": {},
        "decommissioned": {}, "vendor_facts": {},
    }))
    .unwrap();
    let key = SigningKey::from_bytes(&[42; 32]);
    let keys = BTreeMap::from([(KID.into(), key.verifying_key())]);
    let mut index = FactIndex::from_snapshot_upstream(&Default::default()).unwrap();
    let mut previous: Option<Verified> = None;
    let mut last_observation = 1;

    let mut document = json!({
        "p": {"name": "P", "models": {
            "m": {"name": "Model", "type": "chat", "api": {}, "capabilities": {},
                "cost": {"text": {"input": {"price": 1}, "output": {"price": 2}}},
                "limit": {"context": 100}},
            "other": {"name": "Other", "type": "chat", "api": {}, "capabilities": {}},
        }},
        "q": {"name": "Q", "models": {
            "untouched": {"name": "Untouched", "type": "chat", "api": {}, "capabilities": {}}
        }},
    });
    let rows_at = |path: &std::path::Path, at| {
        let conn =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT provider_id, model_id, fact_key, value_json, boundary_kind
            FROM era WHERE source = 'models.dev' AND boundary_at_ms = ?1
            ORDER BY provider_id, model_id, fact_key",
            )
            .unwrap();
        stmt.query_map([at], |row| {
            let value: String = row.get(3)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                serde_json::from_str::<Value>(&value).unwrap(),
                row.get::<_, String>(4)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    };
    let mut held = Value::Null;
    let mut arrival_checks = Vec::new();
    for (i, (label, expected)) in [
        ("seed", vec![]),
        ("fact change", vec![("m", "rate.input")]),
        ("fact removal", vec![("m", "limit.context")]),
        ("whole-model withdrawal", vec![("m", "existence")]),
        ("unchanged reappearance", vec![("m", "existence")]),
        ("second withdrawal", vec![("m", "existence")]),
        (
            "changed reappearance",
            vec![
                ("m", "existence"),
                ("m", "rate.input"),
                ("m", "rate.output"),
            ],
        ),
        (
            "provider removal",
            vec![("m", "existence"), ("other", "existence")],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        match i {
            0 => {}
            1 => document["p"]["models"]["m"]["cost"]["text"]["input"]["price"] = json!(3),
            2 => {
                document["p"]["models"]["m"]
                    .as_object_mut()
                    .unwrap()
                    .remove("limit");
            }
            3 | 5 => {
                held = document["p"]["models"]
                    .as_object_mut()
                    .unwrap()
                    .remove("m")
                    .unwrap()
            }
            4 => document["p"]["models"]["m"] = held.clone(),
            6 => {
                document["p"]["models"]["m"] = held.clone();
                document["p"]["models"]["m"]["cost"] = json!({"text": {"input": {"price": 4}}});
            }
            7 => {
                document.as_object_mut().unwrap().remove("p");
            }
            _ => unreachable!(),
        }
        let at = 1000 * (i as i64 + 1);
        let body = serde_json::to_vec(&document).unwrap();
        let step = publish_step(&body, &index, &ChargeUnitEvidence::default(), at).unwrap();
        index = step.index;
        let change = Change {
            upstream: step.ops,
            curation_set: (i == 0).then(|| serde_json::to_value(&curation).unwrap()),
        };
        let curation_hash = curation.curation_hash();
        let envelope = ReleaseEnvelope {
            format: fusiform_release::ReleaseFormat::V1,
            release: i as u64 + 1,
            parent: previous.as_ref().map(|previous| previous.envelope.release),
            published_at_ms: at,
            upstream_observed_at_ms: at,
            upstream_hash: step.upstream_hash,
            curation_version: curation.version,
            curation_hash,
            state_hash: state_hash(curation_hash, step.upstream_hash),
            change_hash: change.change_hash(),
        };
        let release = Release {
            signatures: sign_envelope(&envelope, KID, &key).unwrap(),
            envelope,
            change,
        };
        let previous_at = previous
            .as_ref()
            .map(|previous| previous.envelope.upstream_observed_at_ms);
        let (next, before) = if let Some(mut previous) = previous.take() {
            let before = previous
                .advance(&release, &keys, &ReaderRules::default())
                .unwrap();
            (previous, before)
        } else {
            (
                Verified::first(release.clone(), &keys, &ReaderRules::default()).unwrap(),
                None,
            )
        };
        let arrival = translate::arrival(
            previous_at,
            before.as_ref(),
            (&next).into(),
            &release.change.upstream,
            i == 0,
            &mut last_observation,
        )
        .unwrap();
        previous = Some(next);

        let observation = direct
            .record_observation(&NewObservation {
                source: SourceId::ModelsDev,
                observed_at: Timestamp(at),
                outcome: if i == 0 {
                    ObservationOutcome::Seeded
                } else {
                    ObservationOutcome::Changed { snapshot_seq: 1 }
                },
                normalized_hash: None,
                raw_hash: None,
                etag: None,
                duration_ms: None,
                detail: None,
            })
            .unwrap();
        let catalog =
            normalize_models_dev_with(&body, &ChargeUnitEvidence::default(), Timestamp(at))
                .unwrap()
                .catalog;
        let plan = plan_ingest(
            &direct,
            &catalog,
            Timestamp(at),
            if i == 0 {
                BoundaryKind::Seed
            } else {
                BoundaryKind::Observed
            },
            (i != 0).then_some(observation),
        )
        .unwrap();
        if i == 0 {
            direct.append_eras(&plan.eras).unwrap();
            let seed_rows = plan.eras.iter().enumerate().map(|(n, era)| {
                json!({"id": n+1, "source": "models.dev", "provider_id": era.provider_id,
                    "model_id": era.model_id, "fact_key": era.fact_key.as_str(), "value_json": era.value_json,
                    "boundary_at_ms": at, "boundary_kind": "seed"}).as_object().unwrap().clone()
            }).collect();
            let seed_observation = json!({"id": observation, "source": "models.dev", "observed_at_ms": at, "outcome": "seeded"});
            let base = ImportedTables::from([
                (
                    "observation".into(),
                    vec![seed_observation.as_object().unwrap().clone()],
                ),
                ("era".into(), seed_rows),
            ]);
            published
                .apply_store_releases(Some(&base), &[arrival])
                .unwrap();
        } else {
            direct
                .append_poll_eras(&plan.eras, observation, Timestamp(at))
                .unwrap();
            arrival_checks.push((label, at, expected, arrival));
        }
    }

    // Apply several verified observations in one transaction, as on catch-up.
    let (checks, arrivals): (Vec<_>, Vec<_>) = arrival_checks
        .into_iter()
        .map(|(label, at, expected, arrival)| ((label, at, expected), arrival))
        .unzip();
    published.apply_store_releases(None, &arrivals).unwrap();
    for (label, at, expected) in checks {
        let poll_rows = rows_at(&poll_path, at);
        assert_eq!(
            poll_rows
                .iter()
                .map(|r| (r.1.as_str(), r.2.as_str()))
                .collect::<Vec<_>>(),
            expected,
            "poll fixture: {label}"
        );
        assert_eq!(rows_at(&store_path, at), poll_rows, "{label}");
    }
}

#[tokio::test]
async fn store_poll_reports_silence_after_a_successful_head_check() {
    use subc_protocol::session::HealthStatus;

    let key = SigningKey::from_bytes(&[42; 32]);
    let snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let url = server(Arc::new(Mutex::new(BTreeMap::from([
        ("/v1/head".into(), signed_head(&snapshot, 2, &key)),
        ("/v1/snapshots/2".into(), SNAPSHOT.to_vec()),
        ("/v1/releases/1".into(), FIRST.to_vec()),
        ("/v1/history/base.json".into(), BASE.to_vec()),
        ("/v1/history/days/2026-11-19.json".into(), DAY.to_vec()),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        })
        .unwrap(),
    );
    let signals = Arc::new(Signals::for_store(url.to_string()));
    signals.store_opened();

    // The first run has two polls: one for the current catalog, one for its history.
    for expected_attempts in [2, 3] {
        let poller = StorePoller::new(
            url.clone(),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(
            poller.run(Arc::clone(&store), Arc::clone(&signals), move || {
                tx.send(()).unwrap()
            }),
        );
        tokio::time::timeout(Duration::from_secs(30), rx)
            .await
            .expect("poll did not verify the head")
            .unwrap();
        while signals.history_is_loading() || signals.model_counts().0.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
        assert_eq!(signals.store_applied_release(), Some(2));
        let now = crate::route::now_ms();
        assert_eq!(
            crate::health::report(&signals, now).status,
            HealthStatus::Ok
        );
        let silent = crate::health::report(&signals, now + 13 * 60_000);
        assert_eq!(silent.status, HealthStatus::Degraded, "{:?}", silent.detail);
        assert!(silent.detail.unwrap().contains("poll loop"));

        let metrics = silent.metrics.unwrap();
        assert_eq!(metrics["process_poll_attempts"], expected_attempts);
        assert_eq!(metrics["process_polls_recorded"], 2);
        let observed_at = store
            .last_confirming_observation(fusiform_core::SourceId::ModelsDev)
            .unwrap()
            .unwrap();
        assert_eq!(
            metrics["observation_age_ms"],
            now + 13 * 60_000 - observed_at.0
        );
        assert!(metrics["model_count"].is_number());
    }
}

#[tokio::test]
async fn store_poll_verifies_attested_history_and_keeps_last_good_release() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let wrong_base = [b" ".as_slice(), BASE].concat();
    let files = Arc::new(Mutex::new(BTreeMap::from([
        ("/v1/head".into(), signed_head(&snapshot, 2, &key)),
        ("/v1/snapshots/2".into(), SNAPSHOT.to_vec()),
        ("/v1/releases/1".into(), FIRST.to_vec()),
        ("/v1/history/base.json".into(), wrong_base),
        ("/v1/history/days/2026-11-19.json".into(), DAY.to_vec()),
    ])));
    let dir = tempfile::tempdir().unwrap();
    let store = poll_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into_owned(),
        },
    });
    let mut poller = StorePoller::new(
        server(Arc::clone(&files)),
        BTreeMap::from([(KID.into(), key.verifying_key())]),
    )
    .unwrap();
    let mut unattested = snapshot.clone();
    unattested.history_attestation = None;
    files.lock().unwrap().insert(
        "/v1/snapshots/2".into(),
        serde_json::to_vec(&unattested).unwrap(),
    );
    assert!(poller
        .poll(&store)
        .await
        .unwrap_err()
        .contains("missing history_attestation"));
    files
        .lock()
        .unwrap()
        .insert("/v1/snapshots/2".into(), SNAPSHOT.to_vec());
    let mut invalid_anchor: Release = serde_json::from_slice(FIRST).unwrap();
    invalid_anchor.envelope.published_at_ms -= 1;
    files.lock().unwrap().insert(
        "/v1/releases/1".into(),
        serde_json::to_vec(&invalid_anchor).unwrap(),
    );
    assert!(poller
        .poll(&store)
        .await
        .unwrap_err()
        .contains("verify release 1"));
    assert!(store.latest_store_release().unwrap().is_none());
    files
        .lock()
        .unwrap()
        .insert("/v1/releases/1".into(), FIRST.to_vec());
    assert!(poller
        .poll(&store)
        .await
        .unwrap_err()
        .contains("history/base.json"));
    assert_eq!(store.catalog_version().unwrap(), 0);
    assert!(store.latest_store_release().unwrap().is_none());
    files
        .lock()
        .unwrap()
        .insert("/v1/history/base.json".into(), BASE.to_vec());
    assert_eq!(poller.poll(&store).await.unwrap(), 2);
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
    let at_release_two = snapshot.envelope.upstream_observed_at_ms;
    assert_eq!(model_name_at(&store, at_release_two), "Mini 2");

    let mut curation_set = snapshot.state.curation_set.clone();
    curation_set.version += 1;
    curation_set.workload_efforts.insert(
        "zeta/mini".into(),
        BTreeMap::from([(
            "code".into(),
            fusiform_release::WorkloadEffort {
                default: None,
                minimum: None,
                excluded: true,
            },
        )]),
    );
    curation_set.kind_grades.insert(
        "zeta/mini".into(),
        BTreeMap::from([
            ("decision".into(), 83.into()),
            ("transcription".into(), 98.into()),
        ]),
    );
    snapshot.state.curation_set = curation_set.clone();
    let mut set_fact = |provider: &str, model: &str, fact: &str, value: Value| {
        snapshot
            .state
            .upstream
            .get_mut(provider)
            .unwrap()
            .models
            .get_mut(model)
            .unwrap()
            .insert(fact.into(), value.clone());
        fusiform_release::ChangeOp::Set {
            provider: provider.into(),
            model: model.into(),
            fact: fact.into(),
            value,
        }
    };
    let change = fusiform_release::Change {
        upstream: vec![
            set_fact("alpha", "-", "capability.input_modalities", json!(["text"])),
            set_fact("alpha", "-", "model.canonical_id", json!("zeta/mini")),
            set_fact(
                "zeta",
                "mini",
                "capability.input_modalities",
                json!(["audio", "text"]),
            ),
            set_fact("zeta", "mini", "model.canonical_id", json!("zeta/mini")),
            set_fact("zeta", "mini", "model.kind", json!("decision")),
            set_fact("zeta", "mini", "model.name", json!("Mini 3")),
        ],
        curation_set: Some(curation_set),
    };
    let envelope = &mut snapshot.envelope;
    envelope.parent = Some(2);
    envelope.release = 3;
    envelope.published_at_ms += 20_000;
    envelope.upstream_observed_at_ms += 20_000;
    envelope.upstream_hash = fusiform_release::upstream_state_hash(&snapshot.state.upstream);
    envelope.curation_version = snapshot.state.curation_set.version;
    envelope.curation_hash = snapshot.state.curation_set.curation_hash();
    envelope.state_hash =
        fusiform_release::state_hash(envelope.curation_hash, envelope.upstream_hash);
    envelope.change_hash = change.change_hash();
    let third = Release {
        envelope: envelope.clone(),
        change,
        signatures: sign_envelope(envelope, KID, &key).unwrap(),
    };
    files
        .lock()
        .unwrap()
        .insert("/v1/head".into(), signed_head(&snapshot, 2, &key));
    let version = store.catalog_version().unwrap();
    let error = poller.poll(&store).await.unwrap_err();
    assert!(
        error.contains("v1/releases/3") && error.contains("404"),
        "{error}"
    );
    assert_eq!(store.catalog_version().unwrap(), version);
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
    files
        .lock()
        .unwrap()
        .insert("/v1/releases/3".into(), serde_json::to_vec(&third).unwrap());
    assert_eq!(poller.poll(&store).await.unwrap(), 3);
    let version = store.catalog_version().unwrap();
    assert_eq!(
        model_name_at(&store, third.envelope.upstream_observed_at_ms),
        "Mini 3"
    );
    assert_eq!(model_name_at(&store, at_release_two), "Mini 2");
    let decision = crate::route::serve_catalog_get(
        &store,
        br#"{"provider_id":"zeta","model_id":"mini","fact_prefixes":["quality.grade.decision"]}"#,
    )
    .unwrap();
    assert_eq!(decision.models["zeta/mini"]["quality.grade.decision"], 83);
    assert_eq!(
        decision.quality_scores.unwrap().graded_at_ms,
        third.envelope.published_at_ms
    );
    let transcription = crate::route::serve_catalog_get(
        &store,
        br#"{"fact_prefixes":["quality.grade.transcription","existence"]}"#,
    )
    .unwrap();
    assert_eq!(
        transcription.models["zeta/mini"]["quality.grade.transcription"],
        98
    );
    assert_eq!(
        transcription.models["alpha/-"],
        BTreeMap::from([("existence".into(), json!("present"))]),
    );
    assert_eq!(
        transcription.quality_scores.unwrap().graded_at_ms,
        third.envelope.published_at_ms
    );
    let get = |at_ms| {
        let args = json!({"provider_id":"zeta","model_id":"mini","fact_prefixes":["workload.","existence"],"at_ms":at_ms});
        crate::route::serve_catalog_get(&store, &serde_json::to_vec(&args).unwrap()).unwrap()
    };
    let published_at = third.envelope.published_at_ms;
    let before = get(published_at - 1);
    assert!(!before.models["zeta/mini"].contains_key("workload.code.excluded"));
    assert!(before.quality_scores.is_none());
    let published = get(published_at);
    assert_eq!(
        published.models["zeta/mini"]["workload.code.excluded"],
        true
    );
    assert_eq!(published.quality_scores.unwrap().graded_at_ms, published_at);

    let mut head: Value = serde_json::from_slice(&signed_head(&snapshot, 2, &key)).unwrap();
    head["head"]["published_at_ms"] = json!(0);
    files
        .lock()
        .unwrap()
        .insert("/v1/head".into(), serde_json::to_vec(&head).unwrap());
    assert!(poller.poll(&store).await.unwrap_err().contains("signature"));
    assert_eq!(store.catalog_version().unwrap(), version);
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 3);

    let mut row = fusiform_store::WorkloadEffortEra {
        model: "zeta/mini".into(),
        workload: "quick".into(),
        effort_default: None,
        effort_minimum: None,
        excluded: true,
        reason: "local evaluation".into(),
        recorded_at_ms: published_at + 1,
    };
    store.append_override_workload(&row).unwrap();
    let local = get(row.recorded_at_ms);
    assert_eq!(local.models["zeta/mini"]["workload.quick.excluded"], true);
    assert!(local
        .overrides
        .iter()
        .any(|row| row.fact == "workload.quick.excluded"
            && row.published.is_none()
            && row.local == Some(json!(true))));
    row.excluded = false;
    row.recorded_at_ms += 1;
    store.append_override_workload(&row).unwrap();
    let after = get(row.recorded_at_ms);
    assert!(!after.models["zeta/mini"].contains_key("workload.quick.excluded"));
    assert_eq!(after.models["zeta/mini"]["workload.code.excluded"], true);
}

#[tokio::test]
async fn store_poll_partitioned_warm_applies_match_snapshot_replay() {
    use fusiform_release::{state_hash, upstream_state_hash, Change, ChangeOp, ProviderFacts};

    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let keys = BTreeMap::from([(KID.into(), key.verifying_key())]);
    let rules = ReaderRules::default();
    let mut uncached =
        Verified::from_snapshot(serde_json::from_slice(SNAPSHOT).unwrap(), &keys, &rules).unwrap();
    let files = Arc::new(Mutex::new(archive_files(&snapshot, &key)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let url = server_with_requests(Arc::clone(&files), Arc::clone(&requests));
    let poller = || {
        StorePoller::new(
            url.clone(),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let warm_store = poll_store(&descriptor(&dir, "warm.db"));
    let full_store = poll_store(&descriptor(&dir, "full.db"));
    let catchup_store = poll_store(&descriptor(&dir, "catchup.db"));
    let mut warm = poller();
    let mut catchup = poller();
    assert_eq!(warm.poll(&warm_store).await.unwrap(), 2);
    assert_eq!(poller().poll(&full_store).await.unwrap(), 2);
    assert_eq!(catchup.poll(&catchup_store).await.unwrap(), 2);

    let plan = |provider: &str, at: i64| {
        json!({"cells": [{
            "provider_id": provider, "tier": "pro", "name": "Pro", "boundary_at_ms": at,
            "price": {"minor_units": 2000, "exponent": 2, "currency": "USD", "period": "month"},
            "source_ref": "https://example.test/prices", "established_by": "fixture",
            "established_at_ms": at, "review_by_ms": at + 86_400_000,
            "model_service_tiers": [{
                "mode": "fast", "models": [format!("{provider}/mini"), format!("{provider}/missing")],
                "included_usage_rate": {"units": 2, "exponent": 0},
                "source_ref": "https://example.test/prices", "quote": "Synthetic model rate",
                "established_at_ms": at, "review_by_ms": at + 86_400_000,
            }]
        }]})
    };
    let rows = |db: &str, table: &str| {
        let db = rusqlite::Connection::open(dir.path().join(db)).unwrap();
        let mut query = db
            .prepare(&format!("SELECT * FROM {table} ORDER BY id"))
            .unwrap();
        let width = query.column_count();
        query
            .query_map([], |row| {
                (0..width)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };

    for (number, add, remove, plan_provider) in [
        (3, &["aardvark", "omega"][..], None, None),
        (4, &[][..], Some("aardvark"), Some("omega")),
        (5, &[][..], Some("omega"), None),
        (6, &[][..], None, Some("zeta")),
    ] {
        let mut ops = Vec::new();
        for &provider in add {
            let name = json!(format!("{provider} Mini"));
            snapshot.state.upstream.insert(
                provider.into(),
                ProviderFacts {
                    provider: BTreeMap::from([("provider.name".into(), json!(provider))]),
                    models: BTreeMap::from([(
                        "mini".into(),
                        BTreeMap::from([("model.name".into(), name.clone())]),
                    )]),
                },
            );
            ops.extend([
                ChangeOp::SetProvider {
                    provider: provider.into(),
                    fact: "provider.name".into(),
                    value: json!(provider),
                },
                ChangeOp::Set {
                    provider: provider.into(),
                    model: "mini".into(),
                    fact: "model.name".into(),
                    value: name,
                },
            ]);
        }
        if let Some(provider) = remove {
            snapshot.state.upstream.remove(provider).unwrap();
            ops.extend([
                ChangeOp::RemoveProvider {
                    provider: provider.into(),
                    fact: "provider.name".into(),
                },
                ChangeOp::Remove {
                    provider: provider.into(),
                    model: "mini".into(),
                    fact: "model.name".into(),
                },
            ]);
        }
        if number == 4 {
            let value = json!("Omega Mini \"Updated\"\nβ");
            snapshot
                .state
                .upstream
                .get_mut("omega")
                .unwrap()
                .models
                .get_mut("mini")
                .unwrap()
                .insert("model.name".into(), value.clone());
            ops.push(ChangeOp::Set {
                provider: "omega".into(),
                model: "mini".into(),
                fact: "model.name".into(),
                value,
            });
        }
        let envelope = &mut snapshot.envelope;
        envelope.parent = Some(envelope.release);
        envelope.release = number;
        envelope.published_at_ms += 120_000;
        if !ops.is_empty() {
            envelope.upstream_observed_at_ms += 120_000;
        }
        let curation_set = plan_provider.map(|provider| {
            let set = &mut snapshot.state.curation_set;
            set.version += 1;
            set.vendor_facts.insert(
                "plan-prices".into(),
                plan(provider, envelope.published_at_ms),
            );
            set.clone()
        });
        let change = Change {
            upstream: ops,
            curation_set,
        };
        envelope.upstream_hash = upstream_state_hash(&snapshot.state.upstream);
        envelope.curation_hash = snapshot.state.curation_set.curation_hash();
        envelope.curation_version = snapshot.state.curation_set.version;
        envelope.state_hash = state_hash(envelope.curation_hash, envelope.upstream_hash);
        envelope.change_hash = change.change_hash();
        let release = Release {
            signatures: sign_envelope(envelope, KID, &key).unwrap(),
            envelope: envelope.clone(),
            change,
        };
        let release_bytes = serde_json::to_vec(&release).unwrap();
        uncached
            .advance(
                &serde_json::from_slice(&release_bytes).unwrap(),
                &keys,
                &rules,
            )
            .unwrap();
        let release_path = format!("/v1/releases/{number}");
        files.lock().unwrap().extend([
            (release_path.clone(), release_bytes),
            ("/v1/head".into(), signed_head(&snapshot, 2, &key)),
        ]);

        requests.lock().unwrap().clear();
        assert_eq!(warm.poll(&warm_store).await.unwrap(), number);
        assert_eq!(
            *requests.lock().unwrap(),
            ["/v1/head".to_owned(), release_path]
        );
        let mut full = poller();
        assert_eq!(full.poll(&full_store).await.unwrap(), number);
        let decode = |poller: &StorePoller| poller.verified.as_ref().unwrap().decode_for_test();
        let (warm_state, full_state) = (decode(&warm), decode(&full));
        assert_eq!(warm_state.envelope, full_state.envelope);
        assert_eq!(warm_state.envelope, snapshot.envelope);
        // Both pollers checked this digest before applying the release.
        assert_eq!(
            full_state.envelope.upstream_hash,
            upstream_state_hash(&uncached.upstream),
            "release {number}"
        );
        assert_eq!(warm_state.upstream, full_state.upstream);
        assert_eq!(warm_state.upstream, snapshot.state.upstream);
        // A two-release catch-up uses the cache. First start from retained
        // state, then restart from the older snapshot and replay to the cursor.
        if number == 4 || number == 6 {
            if number == 6 {
                catchup = poller();
            }
            assert_eq!(catchup.poll(&catchup_store).await.unwrap(), number);
            let caught_up = decode(&catchup);
            assert_eq!(caught_up.envelope, uncached.envelope);
            assert_eq!(caught_up.upstream, uncached.upstream);
        }
        assert_eq!(
            serde_json::to_vec(&warm_state.curation).unwrap(),
            serde_json::to_vec(&full_state.curation).unwrap()
        );
        if number >= 4 {
            let doc = &warm_state.curation.set.vendor_facts["plan-prices"];
            let member = if number == 6 {
                "zeta/mini"
            } else {
                "omega/mini"
            };
            assert_eq!(
                doc["cells"][0]["model_service_tiers"][0]["models"],
                json!([member])
            );
        }
        for table in ["observation", "era", "plan_price_era"] {
            assert_eq!(
                rows("warm.db", table),
                rows("full.db", table),
                "release {number}, {table}"
            );
        }
        let served = |store: &CatalogStore| {
            let request = json!({"at_ms": snapshot.envelope.published_at_ms});
            let mut response =
                crate::route::serve_catalog_get(store, &serde_json::to_vec(&request).unwrap())
                    .unwrap();
            // Separate databases can commit at different wall-clock times.
            response.catalog_version = 0;
            serde_json::to_vec(&response).unwrap()
        };
        assert_eq!(served(&warm_store), served(&full_store));
    }
}

#[test]
fn store_poll_cached_hash_matches_the_uncached_archive_chain() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let keys = BTreeMap::from([(KID.into(), key.verifying_key())]);
    let rules = ReaderRules::default();
    let first: SignedRelease = serde_json::from_slice(FIRST).unwrap();
    let mut uncached = Verified::first(first.clone(), &keys, &rules).unwrap();
    let mut cached = Current::first(first, &keys, &rules, true).unwrap();

    let compare = |cached: &Current, uncached: &Verified| {
        // A successful verification means the cached calculation matched the
        // signed digest. Check it against a fresh walk over the decoded state.
        assert_eq!(
            cached.envelope().upstream_hash,
            fusiform_release::upstream_state_hash(&uncached.upstream),
            "release {}",
            cached.envelope().release,
        );
    };
    compare(&cached, &uncached);
    history_day::read(DAY, "2026-11-19", |release| {
        cached.advance(&release, &keys, &rules)?;
        uncached.advance(&release, &keys, &rules)?;
        compare(&cached, &uncached);
        cached.finish_release()
    })
    .unwrap();

    let snapshot: PackedSnapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let from_snapshot = Current::from_snapshot(snapshot, &keys, &rules).unwrap();
    assert_eq!(from_snapshot.envelope(), cached.envelope());
    compare(&from_snapshot, &uncached);
}

#[tokio::test]
async fn store_poll_keeps_one_state_and_refuses_tampered_bytes() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let files = Arc::new(Mutex::new(BTreeMap::from([
        ("/v1/head".into(), signed_head(&snapshot, 2, &key)),
        ("/v1/snapshots/2".into(), SNAPSHOT.to_vec()),
        ("/v1/releases/1".into(), FIRST.to_vec()),
        ("/v1/history/base.json".into(), BASE.to_vec()),
        ("/v1/history/days/2026-11-19.json".into(), DAY.to_vec()),
    ])));
    let dir = tempfile::tempdir().unwrap();
    let store = poll_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into_owned(),
        },
    });
    let mut poller = StorePoller::new(
        server(Arc::clone(&files)),
        BTreeMap::from([(KID.into(), key.verifying_key())]),
    )
    .unwrap();
    assert_eq!(poller.poll(&store).await.unwrap(), 2);
    let retained = poller.verified.as_ref().unwrap();
    let bytes_at_bootstrap = retained.encoded_len();
    let unpacked = retained.decode_for_test();
    let json_bytes = serde_json::to_vec(&unpacked.curation).unwrap().len()
        + unpacked
            .upstream
            .values()
            .map(|provider| serde_json::to_vec(provider).unwrap().len())
            .sum::<usize>();
    assert!(
        bytes_at_bootstrap * 3 < json_bytes * 2,
        "retained blobs hold {bytes_at_bootstrap} bytes for {json_bytes} JSON bytes"
    );
    let publish = |snapshot: &mut Snapshot, number| {
        let release = next_named_release(snapshot, &key);
        assert_eq!(release.envelope.release, number);
        let mut files = files.lock().unwrap();
        files.insert("/v1/head".into(), signed_head(snapshot, 2, &key));
        files.insert(
            format!("/v1/releases/{number}"),
            serde_json::to_vec(&release).unwrap(),
        );
    };
    for number in 3..=32 {
        publish(&mut snapshot, number);
        assert_eq!(poller.poll(&store).await.unwrap(), number);
        let held = poller.verified.as_ref().unwrap().encoded_len();
        // Each release changes one digit in a model name. Its compressed size
        // may vary slightly, but the poller must not keep earlier versions.
        assert!(held <= bytes_at_bootstrap + 32, "release {number}: {held}");
    }

    assert_eq!(poller.poll(&store).await.unwrap(), 32);
    let version = store.catalog_version().unwrap();
    publish(&mut snapshot, 33);
    let path = "/v1/releases/33";
    let release = files.lock().unwrap().remove(path).unwrap();
    assert!(poller.poll(&store).await.unwrap_err().contains("404"));
    assert!(
        poller.verified.is_some(),
        "a transport miss keeps the anchor"
    );
    files.lock().unwrap().insert(path.into(), release);

    // The incoming operation overwrites this fact, so the final upstream hash
    // alone would accept the release despite the corrupted anchor.
    Arc::get_mut(poller.verified.as_mut().unwrap())
        .unwrap()
        .tamper_provider("zeta", |provider| {
            provider
                .models
                .get_mut("mini")
                .unwrap()
                .insert("model.name".into(), json!("Tampered"));
        });
    assert!(poller
        .poll(&store)
        .await
        .unwrap_err()
        .contains("retained blob digest mismatch"));
    assert_eq!(store.catalog_version().unwrap(), version);
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 32);

    assert_eq!(
        poller.poll(&store).await,
        Ok(33),
        "the next poll must rebuild the rejected retained state from signed releases"
    );
    assert_eq!(
        model_name_at(&store, snapshot.envelope.upstream_observed_at_ms),
        "Mini 3"
    );
}
