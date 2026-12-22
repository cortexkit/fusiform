//! A new computer serves the current catalog, and its history takes that place.

use std::sync::atomic::{AtomicBool, Ordering};

use fusiform_release::{upstream_state_hash, Change, ChangeOp, Upstream};
use subc_client_rs::HandlerOutcome;
use subc_protocol::session::HealthStatus;

use super::*;
use crate::{
    files::faults::{Fault, Watch},
    route::HISTORY_LOADING,
};

const TRUST: &str = "catalog-trust.json";

/// A release that brings what `edit` changes in the published state.
fn release_with(
    snapshot: &mut Snapshot,
    key: &SigningKey,
    edit: impl FnOnce(&mut Upstream),
) -> Release {
    let facts = |upstream: &Upstream| -> BTreeMap<(String, String, String), Value> {
        let mut facts = BTreeMap::new();
        for (provider, row) in upstream {
            for (model, values) in &row.models {
                for (fact, value) in values {
                    let key = (provider.clone(), model.clone(), fact.clone());
                    facts.insert(key, value.clone());
                }
            }
        }
        facts
    };
    let upstream = &mut snapshot.state.upstream;
    let before = facts(upstream);
    edit(upstream);
    upstream.retain(|_, row| !row.models.is_empty());
    let after = facts(upstream);
    let keys: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    let operations = keys
        .into_iter()
        .filter(|key| before.get(key) != after.get(key));
    let upstream = operations
        .map(|key| {
            let (provider, model, fact) = key.clone();
            match after.get(key) {
                Some(value) => ChangeOp::Set {
                    provider,
                    model,
                    fact,
                    value: value.clone(),
                },
                None => ChangeOp::Remove {
                    provider,
                    model,
                    fact,
                },
            }
        })
        .collect();
    let change = Change {
        upstream,
        curation_set: None,
    };
    let envelope = &mut snapshot.envelope;
    envelope.parent = Some(envelope.release);
    envelope.release += 1;
    envelope.published_at_ms += 120_000;
    envelope.upstream_observed_at_ms += 120_000;
    envelope.upstream_hash = upstream_state_hash(&snapshot.state.upstream);
    envelope.state_hash =
        fusiform_release::state_hash(envelope.curation_hash, envelope.upstream_hash);
    envelope.change_hash = change.change_hash();
    Release {
        envelope: envelope.clone(),
        signatures: sign_envelope(envelope, KID, key).unwrap(),
        change,
    }
}

/// What the publisher serves.
struct Published {
    key: SigningKey,
    snapshot: Snapshot,
    latest_snapshot: u64,
    /// The releases since then, which are all from one day.
    today: Vec<Release>,
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    requests: Arc<Mutex<Vec<String>>>,
    url: Url,
}

impl Published {
    /// Release 5, two after the newest snapshot. In between, `gone/old` came and was
    /// withdrawn, and so was a price of `zeta/mini`.
    fn new() -> Self {
        let key = SigningKey::from_bytes(&[42; 32]);
        let snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
        let files = Arc::new(Mutex::new(archive_files(&snapshot, &key)));
        let requests = Arc::default();
        let url = server_with_requests(Arc::clone(&files), Arc::clone(&requests));
        let mut published = Self {
            key,
            snapshot,
            latest_snapshot: 2,
            today: Vec::new(),
            files,
            requests,
            url,
        };
        let price = json!({"state":"priced","currency":"USD","exponent":9,"units":300_000_000,
            "unit_provenance":{"kind":"assumed_by_policy","policy":"models-dev-usd-v1"}});
        published.day(|upstream| {
            let mut old = upstream["zeta"].clone();
            let facts = old.models.remove("mini").unwrap();
            old.models.insert("old".into(), facts);
            upstream.insert("gone".into(), old);
            let mini = upstream.get_mut("zeta").unwrap().models.get_mut("mini");
            mini.unwrap().insert("rate.input".into(), price);
        });
        published.day(|upstream| {
            upstream.remove("gone");
            let mini = upstream.get_mut("zeta").unwrap().models.get_mut("mini");
            mini.unwrap().remove("rate.input");
        });
        published.release();
        published
    }

    /// The last release of a day, with its snapshot.
    fn day(&mut self, edit: impl FnOnce(&mut Upstream)) {
        self.next_day();
        let release = release_with(&mut self.snapshot, &self.key, edit);
        self.latest_snapshot = release.envelope.release;
        let since = release.envelope.published_at_ms - 1_795_046_400_000;
        let day = format!("2026-11-{}", 19 + since / 86_400_000);
        self.today.push(release);
        attest_day(
            &mut self.files.lock().unwrap(),
            &mut self.snapshot,
            &self.key,
            &day,
            &std::mem::take(&mut self.today),
        );
    }

    fn next_day(&mut self) {
        if self.today.is_empty() {
            self.snapshot.envelope.published_at_ms += 2 * 86_400_000;
            self.snapshot.envelope.upstream_observed_at_ms += 2 * 86_400_000;
        }
    }

    /// One more release, without a snapshot.
    fn release(&mut self) -> u64 {
        self.next_day();
        let release = next_named_release(&mut self.snapshot, &self.key);
        let number = release.envelope.release;
        self.put(
            &format!("/v1/releases/{number}"),
            serde_json::to_vec(&release).unwrap(),
        );
        self.today.push(release);
        let head = signed_head(&self.snapshot, self.latest_snapshot, &self.key);
        self.put("/v1/head", head);
        number
    }

    fn put(&self, path: &str, bytes: Vec<u8>) {
        self.files.lock().unwrap().insert(path.into(), bytes);
    }

    fn take(&self, path: &str) -> Vec<u8> {
        self.files.lock().unwrap().remove(path).unwrap()
    }

    fn requests(&self) -> Vec<String> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }

    fn poller(&self) -> StorePoller {
        let keys = BTreeMap::from([(KID.into(), self.key.verifying_key())]);
        StorePoller::new(self.url.clone(), keys).unwrap()
    }

    /// A computer that installs everything at once, without the first step.
    async fn plain(&self) -> Computer {
        let mut plain = Computer::start(self, tempfile::tempdir().unwrap());
        assert!(plain.history().await, "{:?}", plain.error());
        plain
    }
}

struct Computer {
    poller: StorePoller,
    store: Arc<CatalogStore>,
    signals: Arc<Signals>,
    dir: tempfile::TempDir,
}

impl Computer {
    /// Start the module as `main` does.
    fn start(published: &Published, dir: tempfile::TempDir) -> Self {
        let store = poll_store(&descriptor(&dir, "store.db"));
        let signals = Arc::new(Signals::for_store(published.url.to_string()));
        signals.store_opened();
        if let Some(cursor) = store.latest_store_release().unwrap() {
            signals.record_store_applied_release(cursor.release);
        }
        signals.adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
        let at = crate::route::now_ms().max(store.rates_version() as i64 + 1);
        // A stop in one of the tests also stops this.
        let _ = store.advance_catalog_version_at_start(fusiform_core::Timestamp(at));
        let _ = signals
            .catalog_trust
            .start(dir.path().join(TRUST), None, &store, at);
        Scratch::remove_leftovers(store.path());
        Self {
            poller: published.poller(),
            store,
            signals,
            dir,
        }
    }

    /// The process ends, and starts again.
    fn restart(self, published: &Published) -> Self {
        let Self {
            poller,
            store,
            signals,
            dir,
        } = self;
        drop((poller, signals));
        while Arc::strong_count(&store) > 1 {
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(store);
        Self::start(published, dir)
    }

    async fn current(&mut self) -> bool {
        self.poller
            .serve_current_first(&self.store, &self.signals)
            .await
    }

    async fn history(&mut self) -> bool {
        self.poller.poll_tick(&self.store, &self.signals).await
    }

    fn error(&self) -> Option<Arc<String>> {
        self.signals.store_poll_error()
    }

    fn complete(&self) -> bool {
        self.store.has_complete_history().unwrap()
    }

    fn release(&self) -> Option<u64> {
        let cursor = self.store.latest_store_release().unwrap();
        cursor.map(|cursor| cursor.release)
    }

    fn versions(&self) -> (i64, u64) {
        (
            self.store.catalog_version().unwrap(),
            self.store.rates_version(),
        )
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<Value, (String, String)> {
        let body = json!({"name":tool,"arguments":arguments}).to_string();
        let (store, signals) = (self.store.clone(), self.signals.clone());
        match crate::serve_request(store, signals, body.into()).await {
            HandlerOutcome::Response(bytes) => Ok(serde_json::from_slice(&bytes).unwrap()),
            HandlerOutcome::Error { code, message } => Err((code, message)),
            other => panic!("{tool}: {other:?}"),
        }
    }

    async fn name(&self) -> Value {
        let reply = self
            .call("catalog.get", json!({"provider_id":"zeta"}))
            .await;
        reply.unwrap()["models"]["zeta/mini"]["model.name"].clone()
    }

    async fn status(&self) -> Value {
        self.call("catalog.status", json!({})).await.unwrap()
    }

    fn health(&self) -> (HealthStatus, String) {
        let report = crate::health::report(&self.signals, crate::route::now_ms());
        (report.status, report.detail.unwrap_or_default())
    }

    /// Every kind of reply about now, without the versions and times of this process.
    async fn replies(&self) -> Vec<Value> {
        let mut replies = Vec::new();
        for (tool, arguments) in [
            ("catalog.get", json!({})),
            ("catalog.get", json!({"include_retired":true})),
            ("catalog.get", json!({"paged":true,"include_retired":true})),
            (
                "catalog.get",
                json!({"provider_id":"zeta","model_id":"mini"}),
            ),
            (
                "catalog.get",
                json!({"provider_id":"gone","model_id":"old"}),
            ),
            ("catalog.get", json!({"at_ms":1795046400000_i64})),
            (
                "catalog.history",
                json!({"provider_id":"zeta","model_id":"mini","fact_prefix":"model."}),
            ),
            ("plan.prices", json!({})),
            ("quality.grades", json!({})),
            ("quality.grades", json!({"model":"mini"})),
            ("quality.marks", json!({})),
            ("catalog.status", json!({})),
        ] {
            let mut reply = self
                .call(tool, arguments)
                .await
                .unwrap_or_else(|error| json!([error.0, error.1]));
            if let Some(reply) = reply.as_object_mut() {
                for own in [
                    "catalog_version",
                    "rates_version",
                    "resolved_at_ms",
                    "trust_id",
                    "trust",
                ] {
                    reply.remove(own);
                }
                if let Some(store) = reply.get_mut("store") {
                    store["applied_at_ms"].take();
                }
            }
            replies.push(reply);
        }
        replies
    }

    fn scratch_folders(&self) -> usize {
        let entries = std::fs::read_dir(self.dir.path()).unwrap();
        entries
            .filter(|entry| entry.as_ref().unwrap().path().is_dir())
            .count()
    }
}

fn unavailable(message: &str) -> Result<Value, (String, String)> {
    Err(("unavailable".into(), message.into()))
}

#[tokio::test]
async fn first_start_answers_current_reads_before_the_history_is_there() {
    let published = Published::new();
    let mut computer = Computer::start(&published, tempfile::tempdir().unwrap());
    let get = |arguments| computer.call("catalog.get", arguments);
    assert_eq!(
        get(json!({})).await,
        unavailable(crate::FIRST_CATALOG_PENDING)
    );

    assert!(computer.current().await, "{:?}", computer.error());
    assert_eq!(
        published.requests(),
        ["/v1/head", "/v1/snapshots/4", "/v1/releases/5"]
    );
    assert!(!computer.complete());
    assert_eq!(computer.name().await, "Mini 5");
    let whole = computer
        .call("catalog.get", json!({"include_retired":true}))
        .await
        .unwrap();
    assert_eq!(whole["models"].as_object().unwrap().len(), 2);
    assert!(whole["models"]["zeta/mini"].get("rate.input").is_none());
    let grades = computer.call("quality.grades", json!({})).await.unwrap();
    assert_eq!(grades["grades"][0]["model"], "mini");
    assert!(computer.call("plan.prices", json!({})).await.is_ok());
    assert!(computer.call("quality.marks", json!({})).await.is_ok());

    for (tool, arguments) in [
        ("catalog.get", json!({"at_ms":1795046400000_i64})),
        ("catalog.get", json!({"at_ms":i64::MAX,"paged":true})),
        (
            "catalog.get",
            json!({"provider_id":"gone","model_id":"old"}),
        ),
        ("catalog.get", json!({"provider_id":"gone"})),
        (
            "catalog.get",
            json!({"provider_id":"zeta","model_id":"never"}),
        ),
        ("plan.prices", json!({"at_ms":1795046400000_i64})),
        (
            "catalog.history",
            json!({"provider_id":"zeta","model_id":"mini","fact_key":"model.name"}),
        ),
        ("quality.grades", json!({"model":"mini"})),
        ("quality.marks", json!({"model":"mini"})),
        (
            "quality.grade",
            json!({"model":"mini","elo":1,"eq":1,"reason":"r","dry_run":false}),
        ),
        (
            "quality.withdraw",
            json!({"model":"mini","reason":"r","dry_run":false}),
        ),
        ("quality.decommission", json!({"model":"mini","reason":"r"})),
        ("quality.restore", json!({"model":"mini","reason":"r"})),
        (
            "quality.workload",
            json!({"model":"mini","workload":"code","reason":"r"}),
        ),
        ("catalog.correct", json!({})),
        (
            "catalog.mark_artifact",
            json!({"observation_id":1,"reason":"r","dry_run":false}),
        ),
        (
            "catalog.retract_artifact",
            json!({"observation_id":1,"reason":"r","dry_run":false}),
        ),
    ] {
        assert!(crate::route::TOOLS.contains(&tool), "{tool}");
        let reply = computer.call(tool, arguments.clone()).await;
        assert_eq!(reply, unavailable(HISTORY_LOADING), "{tool} {arguments}");
    }

    let before = computer.status().await;
    assert_eq!(before["history_loading"], true);
    assert_eq!(before["store"]["release"], 5);
    assert!(before.get("history_begins_at_ms").is_none());
    assert_eq!(before["trust"]["state"], "verified");
    let (status, detail) = computer.health();
    assert_eq!(status, HealthStatus::Ok, "{detail}");
    assert!(
        detail.contains("the price history is still loading"),
        "{detail}"
    );
    let versions = computer.versions();
    let page = computer
        .call("catalog.get", json!({"paged":true}))
        .await
        .unwrap();
    let token = format!(
        "v1:{}:{}:alpha",
        page["catalog_version"], page["resolved_at_ms"]
    );
    let next = json!({"paged":true,"page_token":token});
    assert!(computer.call("catalog.get", next.clone()).await.is_ok());

    assert!(computer.history().await, "{:?}", computer.error());
    assert!(computer.complete());
    let after = computer.status().await;
    assert!(after.get("history_loading").is_none());
    assert_eq!(after["history_begins_at_ms"], 1795046399998_i64);
    assert_eq!(after["trust"], before["trust"], "no new trust period");
    let now = computer.versions();
    assert!(
        now.0 > versions.0 && now.1 > versions.1,
        "{versions:?} {now:?}"
    );
    let (code, _) = computer.call("catalog.get", next).await.unwrap_err();
    assert_eq!(code, "catalog_changed");
    let (status, detail) = computer.health();
    assert_eq!(status, HealthStatus::Ok, "{detail}");
    assert!(!detail.contains("history"), "{detail}");
    let health = crate::health::report(&computer.signals, crate::route::now_ms());
    assert_eq!(health.metrics.unwrap()["model_count"], after["model_count"]);

    // `gone/old` was withdrawn, and so was the price.
    let replies = computer.replies().await;
    assert_eq!(replies, published.plain().await.replies().await);
    assert_eq!(
        replies[1]["models"]["zeta/mini"]["rate.input"]["state"],
        "unpriced"
    );
    assert_eq!(replies[1]["models"]["gone/old"]["existence"], "absent");
    assert!(
        replies[2]["models"].get("gone/old").is_some(),
        "a page left it out"
    );
    assert_eq!(computer.scratch_folders(), 0);

    // From here on it is a computer like any other.
    let mut published = published;
    published.release();
    published.requests();
    assert!(!computer.current().await);
    assert_eq!(published.requests(), [""; 0]);
    assert!(computer.history().await);
    assert_eq!(computer.release(), Some(6));
}

#[tokio::test]
async fn first_start_versions_rise_with_a_clock_that_went_back() {
    let published = Published::new();
    let mut computer = Computer::start(&published, tempfile::tempdir().unwrap());
    assert!(computer.current().await);
    let far = fusiform_core::Timestamp(crate::route::now_ms() + 86_400_000);
    computer
        .store
        .advance_catalog_version_at_start(far)
        .unwrap();
    assert!(computer.history().await);
    let (catalog, rates) = computer.versions();
    assert!(catalog > far.0 && rates > far.0 as u64);
}

#[tokio::test]
async fn first_start_keeps_serving_new_releases_while_the_history_fails() {
    let mut published = Published::new();
    let base = published.take("/v1/history/base.json");
    let mut computer = Computer::start(&published, tempfile::tempdir().unwrap());
    let mut served = 0;
    for tick in 1..=4 {
        assert!(computer.current().await);
        assert!(!computer.history().await);
        assert!(computer.versions().0 > served);
        served = computer.versions().0;
        assert_eq!(computer.name().await, format!("Mini {}", 4 + tick));
        let (status, detail) = computer.health();
        let expected = [HealthStatus::Ok, HealthStatus::Degraded][usize::from(tick == 4)];
        assert_eq!(status, expected, "after {tick} failures: {detail}");
        assert!(detail.contains("base.json"), "{detail}");
        published.release();
    }
    // The next day has its own snapshot. The releases before it are only in days now.
    published.day(|upstream| {
        upstream.remove("alpha");
    });
    published.take("/v1/releases/8");
    published.take("/v1/releases/9");
    // An attempt that failed left nothing in memory to continue from.
    assert!(computer.current().await);
    assert_eq!(computer.release(), Some(10));
    assert!(!computer.complete());
    assert!(computer.versions().0 > served);
    let models = computer.call("catalog.get", json!({})).await.unwrap()["models"].clone();
    assert_eq!(
        models.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["zeta/mini"]
    );

    // The same without a network, after a restart.
    let head = published.take("/v1/head");
    let mut computer = computer.restart(&published);
    assert!(!computer.current().await);
    assert!(!computer.history().await);
    assert_eq!(computer.status().await["history_loading"], true);
    assert_eq!(computer.release(), Some(10));
    assert!(computer.call("catalog.get", json!({})).await.is_ok());
    published.put("/v1/head", head);

    published.put("/v1/history/base.json", base);
    assert!(computer.current().await);
    assert!(computer.history().await, "{:?}", computer.error());
    let replies = computer.replies().await;
    assert_eq!(replies, published.plain().await.replies().await);
}

/// A cache can return an older head for a moment.
#[tokio::test]
async fn first_start_never_replaces_the_catalog_with_an_older_one() {
    let mut published = Published::new();
    let old = published.files.lock().unwrap()["/v1/head"].clone();
    published.release();
    let new = published.files.lock().unwrap()["/v1/head"].clone();
    let mut computer = Computer::start(&published, tempfile::tempdir().unwrap());
    assert!(computer.current().await);
    published.put("/v1/head", old);
    assert!(!computer.history().await);
    assert_eq!((computer.release(), computer.complete()), (Some(6), false));
    assert!(!computer.current().await);
    assert_eq!(computer.name().await, "Mini 6");
    published.put("/v1/head", new);
    assert!(computer.history().await);
    assert_eq!((computer.release(), computer.complete()), (Some(6), true));
}

#[tokio::test]
async fn first_start_installs_all_at_once_without_room_or_a_usable_snapshot() {
    let published = Published::new();
    let mut computer = Computer::start(&published, tempfile::tempdir().unwrap());
    computer.poller.machine.free_space = Arc::new(|_| Some((1 << 30) - 1));
    assert!(!computer.current().await);
    assert_eq!(published.requests(), [""; 0]);
    assert!(computer.history().await);
    assert!(computer.complete());

    for damage in ["signature", "state"] {
        let mut computer = Computer::start(&published, tempfile::tempdir().unwrap());
        let good = published.files.lock().unwrap()["/v1/snapshots/4"].clone();
        let mut bad: Value = serde_json::from_slice(&good).unwrap();
        if damage == "signature" {
            bad["envelope"]["published_at_ms"] = json!(1);
        } else {
            bad["state"]["upstream"]["zeta"]["models"]["mini"]["model.name"] = json!("Forged");
        }
        published.put("/v1/snapshots/4", serde_json::to_vec(&bad).unwrap());
        assert!(!computer.current().await);
        assert_eq!(computer.release(), None, "{damage}");
        assert_eq!(
            computer.call("catalog.get", json!({})).await,
            unavailable(crate::FIRST_CATALOG_PENDING)
        );
        published.put("/v1/snapshots/4", good);
        assert!(computer.history().await);
    }
}

#[tokio::test]
async fn first_start_is_not_used_by_a_store_with_history_or_under_a_key_list() {
    let mut published = Published::new();
    let mut computer = published.plain().await.restart(&published);
    published.release();
    published.requests();
    assert!(!computer.current().await);
    assert_eq!(published.requests(), [""; 0]);

    let root = cortexkit_trust::TrustRoot {
        key_id: "root".into(),
        public_key: published.key.verifying_key(),
    };
    let mut computer = Computer::start(&published, tempfile::tempdir().unwrap());
    computer.poller = StorePoller::with_trust_root(published.url.clone(), root, None).unwrap();
    assert!(!computer.current().await);
    assert_eq!(published.requests(), [""; 0]);
    assert_eq!(computer.release(), None);
}

/// Everything about one reply comes from the same side of the replacement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_start_finishes_a_read_on_the_content_it_began_with() {
    let published = Published::new();
    let mut computer = Computer::start(&published, tempfile::tempdir().unwrap());
    assert!(computer.current().await);
    let store = computer.store.clone();
    let (began, wait) = tokio::sync::oneshot::channel();
    let replaced = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&replaced);
    let reader = std::thread::spawn(move || {
        let get = |body: &str| {
            crate::route::serve_tool_call(&store, body.as_bytes())
                .map(|reply| serde_json::to_value(reply).unwrap())
                .map_err(|error| error.code)
        };
        let all = r#"{"name":"catalog.get","arguments":{"include_retired":true}}"#;
        let old = r#"{"name":"catalog.get","arguments":{"provider_id":"gone","model_id":"old"}}"#;
        let read = || (get(all).unwrap()["models"].clone(), get(old));
        let during = store.with_read_snapshot(|| {
            let first = read();
            began.send(()).unwrap();
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            (first, read())
        });
        (during.unwrap(), read())
    });
    wait.await.unwrap();
    assert!(computer.history().await, "{:?}", computer.error());
    replaced.store(true, Ordering::Release);
    let ((first, second), after) = reader.join().unwrap();
    assert_eq!(first, second);
    assert_eq!(first.1, Err("unavailable"));
    assert_ne!(first.0, after.0);
    assert!(after.1.is_ok());
}

/// Stop at every write, start again without a network, and then with one.
#[tokio::test]
async fn first_start_survives_a_stop_at_each_write() {
    let published = Published::new();
    let expected = published.plain().await.replies().await;
    let dir = tempfile::tempdir().unwrap();
    let watch = Watch::new(dir.path(), None);
    let mut computer = Computer::start(&published, dir);
    let start = watch.seen().len();
    assert!(computer.current().await);
    assert!(computer.history().await);
    let writes = watch.seen();
    drop(watch);
    let named = |what: &str| {
        writes
            .iter()
            .filter(|write| write.starts_with(what))
            .count()
    };
    for what in [
        "current",
        "after current",
        "scratch",
        "commit",
        "after commit",
    ] {
        assert!(named(what) > 0, "{what}: {writes:?}");
    }

    for at in start..writes.len() {
        let dir = tempfile::tempdir().unwrap();
        let watch = Watch::new(dir.path(), Some((at, Fault::Stop)));
        let mut computer = Computer::start(&published, dir);
        let mut served = (0, 0);
        for step in 0..2 {
            let _ = match step {
                0 => computer.current().await,
                _ => computer.history().await,
            };
            if computer.call("catalog.get", json!({})).await.is_ok() {
                served = computer.versions();
            }
        }
        drop(watch);
        // What a process leaves behind that has no time to clean up.
        let left = computer.dir.path().join("catalog-install-left");
        std::fs::create_dir(&left).unwrap();
        std::fs::write(left.join("new.db"), "half of a database").unwrap();

        let head = published.take("/v1/head");
        let mut computer = computer.restart(&published);
        let at = &writes[at];
        assert_eq!(computer.scratch_folders(), 0, "{at}");
        assert!(!computer.current().await);
        assert!(!computer.history().await);
        match computer.release() {
            None => assert_eq!(
                computer.call("catalog.get", json!({})).await,
                unavailable(crate::FIRST_CATALOG_PENDING),
                "{at}"
            ),
            Some(_) => assert_eq!(computer.name().await, "Mini 5", "{at}"),
        }
        if served.0 > 0 {
            assert!(
                computer.release().is_some(),
                "{at}: the served catalog is lost"
            );
        }

        published.put("/v1/head", head);
        computer.current().await;
        assert!(computer.history().await, "{at}: {:?}", computer.error());
        assert_eq!(computer.replies().await, expected, "{at}");
        let now = computer.versions();
        assert!(now.0 > served.0 && now.1 > served.1, "{at}");
        assert_eq!(computer.scratch_folders(), 0, "{at}");
        let trust = computer.status().await["trust"]["id"].clone();
        let file = fusiform_protocol::read_catalog_trust(&computer.dir.path().join(TRUST));
        assert_eq!(trust, file.unwrap().id, "{at}");
    }
}

/// The bus and other readers must not wait for the history.
#[tokio::test]
async fn first_start_reports_the_catalog_before_its_history() {
    let published = Published::new();
    published.take("/v1/history/base.json");
    let computer = Computer::start(&published, tempfile::tempdir().unwrap());
    let left = computer.dir.path().join("catalog-install-left");
    std::fs::create_dir(&left).unwrap();
    let (installed, wait) = tokio::sync::oneshot::channel();
    let (store, signals) = (&computer.store, &computer.signals);
    let task = tokio::spawn(published.poller().run(store.clone(), signals.clone(), || {
        installed.send(()).unwrap();
    }));
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .unwrap()
        .unwrap();
    assert!(!store.has_complete_history().unwrap());
    assert!(!left.exists());
    task.abort();
}
