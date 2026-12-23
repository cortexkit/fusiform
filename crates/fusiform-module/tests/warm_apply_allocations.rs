//! Peak additional live Rust allocations while applying releases: warm, after a restart
//! and on a new computer.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc, Mutex,
    },
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::Timestamp;
use fusiform_module::{signals::Signals, store_poll::StorePoller};
use fusiform_release::{
    sign_envelope, sign_head, state_hash, upstream_state_hash, Change, ChangeOp, Head, HeadBody,
    ProviderFacts, Release, SigningKey, Snapshot,
};
use fusiform_store::{CatalogStore, FactKey, ReleaseArrival, ReleaseObservation, StoreRelease};
use serde_json::json;

struct CountLive;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn allocated(size: usize) {
    let live = LIVE.fetch_add(size, SeqCst) + size;
    PEAK.fetch_max(live, SeqCst);
}

// This isolated test binary counts requested bytes, not allocator arenas or
// resident pages. Allocation accounting itself must not allocate.
unsafe impl GlobalAlloc for CountLive {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forward the original layout to the system allocator.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), SeqCst);
        // SAFETY: forward the system allocation and its original layout.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: forward the system allocation, original layout and new size.
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            if size > layout.size() {
                allocated(size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - size, SeqCst);
            }
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: CountLive = CountLive;

/// The counters see every thread, so only one test may run at a time.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const KID: &str = "release-format-v1-test-key";
type Files = BTreeMap<String, Arc<[u8]>>;

fn publish(
    files: &mut Files,
    state: &mut Snapshot,
    key: &SigningKey,
    latest_snapshot: u64,
    ops: Vec<ChangeOp>,
) {
    let change: Change = Change {
        upstream: ops,
        curation_set: None,
    };
    let envelope = &mut state.envelope;
    envelope.parent = Some(envelope.release);
    envelope.release += 1;
    envelope.published_at_ms += 120_000;
    envelope.upstream_observed_at_ms += 120_000;
    envelope.upstream_hash = upstream_state_hash(&state.state.upstream);
    envelope.state_hash = state_hash(envelope.curation_hash, envelope.upstream_hash);
    envelope.change_hash = change.change_hash();
    let release = Release {
        envelope: envelope.clone(),
        signatures: sign_envelope(envelope, KID, key).unwrap(),
        change,
    };
    state.signatures = release.signatures.clone();
    let head = HeadBody {
        latest_snapshot,
        release: envelope.release.try_into().unwrap(),
        state_hash: envelope.state_hash,
        published_at_ms: envelope.published_at_ms,
    };
    files.insert(
        "/v1/head".into(),
        serde_json::to_vec(&Head {
            signatures: sign_head(&head, KID, key).unwrap(),
            head,
        })
        .unwrap()
        .into(),
    );
    files.insert(
        format!("/v1/releases/{}", envelope.release),
        serde_json::to_vec(&release).unwrap().into(),
    );
}

/// 64 providers with 64 models each, as the operations that bring them.
fn add_many_models(state: &mut Snapshot) -> Vec<ChangeOp> {
    let mut ops = Vec::new();
    for p in 0..64 {
        let provider = format!("provider-{p:02}");
        let row = ProviderFacts {
            provider: BTreeMap::new(),
            models: (0..64)
                .map(|m| {
                    let model = format!("model-{m:02}");
                    let facts = BTreeMap::from([
                        ("model.name".into(), json!(model)),
                        ("model.family".into(), json!(format!("family-{m}"))),
                        (
                            "model.description".into(),
                            json!("A synthetic model for measuring warm apply memory."),
                        ),
                    ]);
                    (model, facts)
                })
                .collect(),
        };
        for (model, facts) in &row.models {
            for (fact, value) in facts {
                ops.push(ChangeOp::Set {
                    provider: provider.clone(),
                    model: model.clone(),
                    fact: fact.clone(),
                    value: value.clone(),
                });
            }
        }
        state.state.upstream.insert(provider, row);
    }
    ops
}

fn open_store(dir: &std::path::Path) -> Arc<CatalogStore> {
    let store = CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.join("store.db").to_string_lossy().into_owned(),
        },
    });
    Arc::new(store.unwrap())
}

/// The most that `work` had allocated at once, beyond what was there before.
fn peak_of<T>(work: impl FnOnce() -> T) -> (usize, T) {
    let baseline = LIVE.load(SeqCst);
    PEAK.store(baseline, SeqCst);
    let result = work();
    (PEAK.load(SeqCst) - baseline, result)
}

fn server(files: Arc<Mutex<Files>>) -> reqwest::Url {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let Some(path) = line.split_ascii_whitespace().nth(1) else {
                continue;
            };
            let body = files.lock().unwrap().get(path).cloned();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let (status, body) = body
                .as_deref()
                .map_or(("404 Not Found", &[][..]), |body| ("200 OK", body));
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
        }
    });
    url.parse().unwrap()
}

#[tokio::test]
async fn warm_and_restart_apply_bound_peak_live_bytes() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let key = SigningKey::from_bytes(&[42; 32]);
    let snapshot =
        include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/snapshot.json");
    let mut state: Snapshot = serde_json::from_slice(snapshot).unwrap();
    let mut files = BTreeMap::from([
        ("/v1/snapshots/2".into(), snapshot.as_slice().into()),
        (
            "/v1/releases/1".into(),
            include_bytes!(
                "../../fusiform-release/fixtures/release-format-v1/chain/release-1.json"
            )
            .as_slice()
            .into(),
        ),
        (
            "/v1/history/base.json".into(),
            include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/base.json")
                .as_slice()
                .into(),
        ),
        (
            "/v1/history/days/2026-11-19.json".into(),
            include_bytes!(
                "../../fusiform-release/fixtures/release-format-v1/chain/days/2026-11-19.json"
            )
            .as_slice()
            .into(),
        ),
    ]);
    let ops = add_many_models(&mut state);
    publish(&mut files, &mut state, &key, 2, ops);
    let files = Arc::new(Mutex::new(files));
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path());
    let url = server(Arc::clone(&files));
    let poller = || {
        StorePoller::new(
            url.clone(),
            BTreeMap::from([(KID.into(), key.verifying_key())]),
        )
        .unwrap()
    };
    let mut warm = poller();
    assert_eq!(warm.poll(&store).await.unwrap(), 3);

    // At restart the latest snapshot holds the large catalog, and the cursor
    // is one release beyond it. Only the next release should reach SQLite.
    state.history_attestation = None;
    let latest_snapshot = serde_json::to_vec(&state).unwrap();
    let snapshot_len = latest_snapshot.len();
    // What a restart would cost if it decoded the whole snapshot again: the
    // regression the restart budget below has to catch.
    let full_decode = {
        let baseline = LIVE.load(SeqCst);
        PEAK.store(baseline, SeqCst);
        let decoded: Snapshot = serde_json::from_slice(&latest_snapshot).unwrap();
        let peak = PEAK.load(SeqCst) - baseline;
        drop(decoded);
        peak
    };
    files
        .lock()
        .unwrap()
        .insert("/v1/snapshots/3".into(), latest_snapshot.into());

    let rename = |state: &mut Snapshot, name: &str| {
        let value = json!(name);
        state
            .state
            .upstream
            .get_mut("provider-00")
            .unwrap()
            .models
            .get_mut("model-00")
            .unwrap()
            .insert("model.name".into(), value.clone());
        vec![ChangeOp::Set {
            provider: "provider-00".into(),
            model: "model-00".into(),
            fact: "model.name".into(),
            value,
        }]
    };

    let ops = rename(&mut state, "Renamed model");
    publish(&mut files.lock().unwrap(), &mut state, &key, 3, ops);

    let baseline = LIVE.load(SeqCst);
    PEAK.store(baseline, SeqCst);
    assert_eq!(warm.poll(&store).await.unwrap(), 4);
    let increase = PEAK.load(SeqCst) - baseline;
    assert_eq!(
        store.latest_store_release().unwrap().unwrap().state_hash,
        state.envelope.state_hash.to_string()
    );
    println!("warm apply added {increase} peak live bytes");
    // On Linux this fixture used 4.28 MiB with the full-tree replay and about
    // 0.14 MiB with partitioning. Leave room for runtime/HTTP allocations while
    // holding the budget to the work of decoding only a few 64-model providers.
    assert!(
        increase < 1024 * 1024,
        "warm apply added {increase} peak live bytes"
    );

    drop(warm);
    let mut restarted = poller();
    assert_eq!(restarted.poll(&store).await.unwrap(), 4);
    let ops = rename(&mut state, "Renamed after restart");
    publish(&mut files.lock().unwrap(), &mut state, &key, 3, ops);
    let expected = state.envelope;
    drop(state.state);
    files.lock().unwrap().retain(|route, _| {
        matches!(
            route.as_str(),
            "/v1/head" | "/v1/snapshots/3" | "/v1/releases/4" | "/v1/releases/5"
        )
    });

    let baseline = LIVE.load(SeqCst);
    PEAK.store(baseline, SeqCst);
    assert_eq!(restarted.poll(&store).await.unwrap(), 5);
    let increase = PEAK.load(SeqCst) - baseline;
    let cursor = store.latest_store_release().unwrap().unwrap();
    assert_eq!(cursor.release, expected.release);
    assert_eq!(cursor.state_hash, expected.state_hash.to_string());
    assert_eq!(cursor.curation_hash, expected.curation_hash.to_string());
    // The counter sees every thread, so the HTTP client, the test server and
    // the update thread overlap the window by varying amounts: 1.2-1.75 MB
    // across runs on Linux and macOS for this fixture. The budget allows the
    // raw snapshot body plus half of a whole-snapshot decode (about 3.4 MB
    // here), so a restart that decodes everything again still fails.
    let budget = snapshot_len + full_decode / 2;
    println!(
        "restart apply added {increase} peak live bytes (budget {budget}, full decode {full_decode})"
    );
    assert!(
        snapshot_len + full_decode > budget + 1024 * 1024,
        "the budget must stay well below the cost of a full decode"
    );
    assert!(
        increase < budget,
        "restart apply exceeded its decoded memory budget"
    );
}

/// The first content of a store touches every model. Its eras are planned one model at a
/// time, so storing them needs little more than reading the arrival does.
#[tokio::test]
async fn storing_a_whole_catalog_does_not_plan_all_models_at_once() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let fact = |name: &str| {
        let value = json!(format!("{name} of a synthetic model")).to_string();
        (FactKey::from_stored(name.into()), value)
    };
    let models = (0..4096).map(|model| {
        let facts = ["model.name", "model.family", "wire.api", "wire.npm"].map(fact);
        let id = ("provider".to_owned(), format!("model-{model:04}"));
        (id, Some(facts.to_vec()))
    });
    let arrival = ReleaseArrival {
        published_at_ms: 2_000,
        release: StoreRelease {
            release: 2,
            state_hash: "b".repeat(64),
            curation_hash: "a".repeat(64),
            applied_at_ms: 2_000,
        },
        rows: serde_json::from_value(json!({"observation": [{"id": 1, "source": "models.dev",
            "outcome": "changed", "observed_at_ms": 1_000, "normalized_hash": "c"}]}))
        .unwrap(),
        upstream: Some(ReleaseObservation {
            id: 1,
            at: Timestamp(1_000),
            prior_at: Timestamp(999),
            models: models.collect(),
        }),
    };
    let mut spool = Vec::new();
    arrival.spool(&mut spool, None).unwrap();
    drop(arrival);
    let (reading, _) = peak_of(|| {
        #[derive(serde::Deserialize)]
        struct Spooled {
            arrival: ReleaseArrival,
        }
        let spooled: Spooled = serde_json::from_slice(&spool).unwrap();
        assert_eq!(spooled.arrival.upstream.unwrap().models.len(), 4096);
    });
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path());
    let (storing, rows) = peak_of(|| store.apply_current_catalog(&spool[..], 2, 2));
    rows.unwrap();
    println!("reading {reading}, storing {storing} peak live bytes");
    assert!(storing < reading * 5 / 4);
}

/// A new computer decodes the snapshot one provider at a time, also when it translates
/// all of its facts for the store.
#[tokio::test]
async fn the_first_models_do_not_need_the_whole_decoded_snapshot() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let key = SigningKey::from_bytes(&[42; 32]);
    let snapshot =
        include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/snapshot.json");
    let mut state: Snapshot = serde_json::from_slice(snapshot).unwrap();
    let ops = add_many_models(&mut state);
    let mut files = Files::new();
    publish(&mut files, &mut state, &key, 3, ops);
    let snapshot = serde_json::to_vec(&state).unwrap();
    drop(state);
    let (decoded, _) = peak_of(|| serde_json::from_slice::<Snapshot>(&snapshot).unwrap());
    let encoded = snapshot.len();
    files.insert("/v1/snapshots/3".into(), snapshot.into());
    let url = server(Arc::new(Mutex::new(files)));

    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path());
    let keys = BTreeMap::from([(KID.into(), key.verifying_key())]);
    let poller = StorePoller::new(url, keys).unwrap();
    let baseline = LIVE.load(SeqCst);
    PEAK.store(baseline, SeqCst);
    let (served, serves) = tokio::sync::oneshot::channel();
    let run = tokio::spawn(
        poller.run(Arc::clone(&store), Arc::new(Signals::new()), move || {
            served.send(PEAK.load(SeqCst) - baseline).unwrap()
        }),
    );
    let first_models = serves.await.unwrap();
    run.abort();
    assert_eq!(store.latest_store_release().unwrap().unwrap().release, 3);
    println!("first models {first_models}, decoded {decoded}, encoded {encoded} peak live bytes");
    assert!(first_models < decoded);
}
