//! Peak additional live Rust allocations while applying a warm signed release.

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
use fusiform_module::store_poll::StorePoller;
use fusiform_release::{
    sign_envelope, sign_head, state_hash, upstream_state_hash, Change, ChangeOp, Head, HeadBody,
    ProviderFacts, Release, SigningKey, Snapshot,
};
use fusiform_store::CatalogStore;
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

const KID: &str = "release-format-v1-test-key";

fn publish(
    files: &mut BTreeMap<String, Vec<u8>>,
    state: &mut Snapshot,
    key: &SigningKey,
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
    let head = HeadBody {
        latest_snapshot: 2,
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
        .unwrap(),
    );
    files.insert(
        format!("/v1/releases/{}", envelope.release),
        serde_json::to_vec(&release).unwrap(),
    );
}

fn server(files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>) -> reqwest::Url {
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
            let (status, body) =
                body.map_or(("404 Not Found", Vec::new()), |body| ("200 OK", body));
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    url.parse().unwrap()
}

#[tokio::test]
async fn warm_apply_bounds_peak_live_bytes() {
    let key = SigningKey::from_bytes(&[42; 32]);
    let snapshot =
        include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/snapshot.json");
    let mut state: Snapshot = serde_json::from_slice(snapshot).unwrap();
    let mut files = BTreeMap::from([
        ("/v1/snapshots/2".into(), snapshot.to_vec()),
        (
            "/v1/releases/1".into(),
            include_bytes!(
                "../../fusiform-release/fixtures/release-format-v1/chain/release-1.json"
            )
            .to_vec(),
        ),
        (
            "/v1/history/base.json".into(),
            include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/base.json")
                .to_vec(),
        ),
        (
            "/v1/history/days/2026-11-19.json".into(),
            include_bytes!(
                "../../fusiform-release/fixtures/release-format-v1/chain/days/2026-11-19.json"
            )
            .to_vec(),
        ),
    ]);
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
    publish(&mut files, &mut state, &key, ops);
    let files = Arc::new(Mutex::new(files));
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
    let mut poller = StorePoller::new(
        server(Arc::clone(&files)),
        BTreeMap::from([(KID.into(), key.verifying_key())]),
    )
    .unwrap();
    assert_eq!(poller.poll(&store).await.unwrap(), 3);

    let value = json!("Renamed model");
    state
        .state
        .upstream
        .get_mut("provider-00")
        .unwrap()
        .models
        .get_mut("model-00")
        .unwrap()
        .insert("model.name".into(), value.clone());
    publish(
        &mut files.lock().unwrap(),
        &mut state,
        &key,
        vec![ChangeOp::Set {
            provider: "provider-00".into(),
            model: "model-00".into(),
            fact: "model.name".into(),
            value,
        }],
    );
    let expected_hash = state.envelope.state_hash.to_string();
    drop(state);
    files
        .lock()
        .unwrap()
        .retain(|route, _| route == "/v1/head" || route == "/v1/releases/4");

    let baseline = LIVE.load(SeqCst);
    PEAK.store(baseline, SeqCst);
    assert_eq!(poller.poll(&store).await.unwrap(), 4);
    let increase = PEAK.load(SeqCst) - baseline;
    assert_eq!(
        store.latest_store_release().unwrap().unwrap().state_hash,
        expected_hash
    );
    println!("warm apply added {increase} peak live bytes");
    // On Linux this fixture used 4.28 MiB with the full-tree replay and about
    // 0.14 MiB with partitioning. Leave room for runtime/HTTP allocations while
    // holding the budget to the work of decoding only a few 64-model providers.
    assert!(
        increase < 1024 * 1024,
        "warm apply added {increase} peak live bytes"
    );
}
