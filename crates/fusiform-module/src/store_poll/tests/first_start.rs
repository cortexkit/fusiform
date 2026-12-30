//! A new computer serves the current catalog, and its history takes that place.

use std::sync::atomic::{AtomicBool, Ordering};

use fusiform_release::{upstream_state_hash, Change, ChangeOp, Upstream};
use fusiform_store::{ReplaceOptions, ReplaceStep, SignedRows};
use subc_client_rs::HandlerOutcome;
use subc_protocol::session::HealthStatus;

use super::*;
use crate::{
    files::faults::{Fault, Watch},
    route::HISTORY_LOADING,
};

const TRUST: &str = "catalog-trust.json";

/// A release that brings what `edit` changes in the published state.
pub(super) fn release_with(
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
    /// Release 5, one after the newest snapshot. Before that, `zone/old` came and was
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
            upstream.insert("zone".into(), old);
            let mini = upstream.get_mut("zeta").unwrap().models.get_mut("mini");
            mini.unwrap().insert("rate.input".into(), price);
        });
        published.day(|upstream| {
            upstream.remove("zone");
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
        let at = fusiform_store::utc_minute(release.envelope.published_at_ms);
        let day = at[..10].to_owned();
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
        let mut plain = Computer::start(self, super::folder());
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
            HandlerOutcome::Error { code, message }
            | HandlerOutcome::ErrorWithDetail { code, message, .. } => Err((code, message)),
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

    fn cause(&self) -> Option<String> {
        super::health_cause(&self.signals)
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
                json!({"provider_id":"zone","model_id":"old"}),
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
    let mut computer = Computer::start(&published, super::folder());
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
            json!({"provider_id":"zone","model_id":"old"}),
        ),
        ("catalog.get", json!({"provider_id":"zone"})),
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
    let polls = |status: &Value| status["recent_polls"].as_array().unwrap().clone();
    assert!(!polls(&before).is_empty());
    for poll in polls(&before) {
        assert!(poll.get("observation_id").is_none(), "{poll}");
    }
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
    for poll in polls(&after) {
        assert!(poll["observation_id"].is_i64(), "{poll}");
    }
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

    // `zone/old` was withdrawn, and so was the price.
    let replies = computer.replies().await;
    assert_eq!(replies, published.plain().await.replies().await);
    assert_eq!(
        replies[1]["models"]["zeta/mini"]["rate.input"]["state"],
        "unpriced"
    );
    assert_eq!(replies[1]["models"]["zone/old"]["existence"], "absent");
    assert!(
        replies[2]["models"].get("zone/old").is_some(),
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
async fn first_start_reports_a_model_that_the_snapshot_holds() {
    let mut published = Published::new();
    let documents = &mut published.snapshot.state.curation_set.vendor_facts;
    documents.insert("curated-models".into(), lone_model(true));
    let release = {
        let mut files = published.files.lock().unwrap();
        add_curation_release(&mut files, &mut published.snapshot, &published.key);
        serde_json::from_slice(&files["/v1/releases/6"]).unwrap()
    };
    published.today.push(release);
    published.day(|upstream| {
        upstream.remove("alpha");
    });
    let mut computer = Computer::start(&published, super::folder());
    assert!(computer.current().await, "{:?}", computer.error());
    assert_eq!((computer.release(), computer.complete()), (Some(7), false));
    check_lone_model(&computer.store, true);
    assert!(computer.history().await, "{:?}", computer.error());
    assert!(computer.complete());
    check_lone_model(&computer.store, true);
}

/// The clock can't be set here, so the last release comes from its future.
#[tokio::test]
async fn first_start_reads_as_of_the_newest_release_when_the_clock_is_behind() {
    let price = |units: i64| {
        move |upstream: &mut Upstream| {
            let price = json!({"state":"priced","currency":"USD","exponent":9,"units":units,
                "unit_provenance":{"kind":"assumed_by_policy","policy":"models-dev-usd-v1"}});
            let mini = upstream.get_mut("zeta").unwrap().models.get_mut("mini");
            mini.unwrap().insert("rate.input".into(), price);
        }
    };
    let mut published = Published::new();
    published.day(price(1));
    let earlier = published.snapshot.envelope.upstream_observed_at_ms;
    let clock = crate::route::now_ms();
    let envelope = &mut published.snapshot.envelope;
    let shift = clock - envelope.published_at_ms;
    envelope.published_at_ms += shift;
    envelope.upstream_observed_at_ms += shift;
    // Two days later.
    published.day(price(2));
    let last = published.snapshot.envelope.clone();

    let mut computer = Computer::start(&published, super::folder());
    assert!(computer.current().await, "{:?}", computer.error());
    let named = json!({"provider_id":"zeta","model_id":"mini"});
    for arguments in [json!({}), json!({"paged":true}), named.clone()] {
        let reply = computer.call("catalog.get", arguments).await.unwrap();
        assert_eq!(reply["models"]["zeta/mini"]["rate.input"]["units"], 2);
        assert_eq!(reply["resolved_at_ms"], last.published_at_ms);
    }
    let plans = computer.call("plan.prices", json!({})).await.unwrap();
    assert_eq!(plans["resolved_at_ms"], last.published_at_ms);
    assert_eq!(computer.status().await["model_count"], 2);
    let (status, detail) = computer.health();
    assert_eq!(status, HealthStatus::Ok);
    assert!(detail.contains("about 2 days behind"), "{detail}");

    // A computer that had the earlier price. The last release brought it no curation, so
    // the observation is its newest date.
    assert!(computer.history().await, "{:?}", computer.error());
    let now = last.upstream_observed_at_ms;
    let reply = computer.call("catalog.get", named.clone()).await.unwrap();
    assert_eq!(reply["models"]["zeta/mini"]["rate.input"]["units"], 2);
    assert_eq!(reply["resolved_at_ms"], now);
    let mut dated = named.clone();
    dated["at_ms"] = json!(clock);
    let reply = computer.call("catalog.get", dated).await.unwrap();
    assert_eq!(reply["models"]["zeta/mini"]["rate.input"]["units"], 1);
    assert_eq!(reply["resolved_at_ms"], clock);

    let mut correction = named.clone();
    correction["fields"] = json!([{"field":"rate","class":"input"}]);
    correction["affected_from_ms"] = json!(earlier);
    correction["affected_until_ms"] = json!(now - 1);
    correction["reason"] = json!("r");
    correction["dry_run"] = json!(false);
    let reply = computer.call("catalog.correct", correction).await.unwrap();
    assert_eq!(reply["written"], true);
    assert_eq!(reply["facts"][0]["value"]["units"], 2);
    let reply = computer.call("catalog.get", named).await.unwrap();
    assert_eq!(reply["models"]["zeta/mini"]["rate.input"]["units"], 2);
    assert_eq!(reply["resolved_at_ms"], now);
}

/// The current catalog and the history number their rows differently. What was
/// measured for the pages of one must not decide what is new in the other.
#[tokio::test]
async fn first_start_pages_show_a_provider_that_only_the_history_has() {
    let mut published = Published::new();
    published.day(|upstream| {
        let mut late = upstream["zeta"].clone();
        for model in ["a", "b"] {
            late.models
                .insert(model.into(), late.models["mini"].clone());
        }
        upstream.insert("late".into(), late);
    });
    let mut computer = Computer::start(&published, super::folder());
    let pages = json!({"paged":true,"include_retired":true});
    assert!(computer.current().await);
    let before = computer.call("catalog.get", pages.clone()).await.unwrap();
    assert!(before["models"].get("zone/old").is_none());
    assert!(computer.history().await);
    let after = computer.call("catalog.get", pages).await.unwrap();
    assert_eq!(after["models"]["zone/old"]["existence"], "absent");
}

/// Readers see the new content before the replacement returns.
#[tokio::test]
async fn first_start_pages_are_whole_as_soon_as_the_history_can_be_seen() {
    let mut published = Published::new();
    published.day(|upstream| {
        let mut late = upstream["zeta"].clone();
        for model in ["a", "b"] {
            late.models
                .insert(model.into(), late.models["mini"].clone());
        }
        upstream.insert("late".into(), late);
    });
    let walk = |store: &CatalogStore| {
        let mut arguments = json!({"paged":true,"include_retired":true});
        let mut pages = Vec::new();
        loop {
            let body = json!({"name":"catalog.get","arguments":arguments}).to_string();
            let page = crate::route::serve_tool_call(store, body.as_bytes()).unwrap();
            let mut page = serde_json::to_value(page).unwrap();
            page["resolved_at_ms"].take();
            let token = page.as_object_mut().unwrap().remove("next_page_token");
            pages.push(page);
            match token {
                Some(token) => arguments["page_token"] = token,
                None => return pages,
            }
        }
    };
    let mut computer = Computer::start(&published, super::folder());
    assert!(computer.current().await);
    assert!(walk(&computer.store)[0]["models"].get("zone/old").is_none());

    // Nobody has read any pages of this second store yet.
    let whole = published.plain().await;
    let pages = std::cell::RefCell::new(None);
    let options = ReplaceOptions {
        keep_old: false,
        free_space: None,
        progress: &|step| {
            if step == ReplaceStep::Swapped {
                *pages.borrow_mut() = Some((walk(&computer.store), walk(&whole.store)));
            }
        },
    };
    let base = SignedRows {
        era: i64::MAX,
        observation: i64::MAX,
        observation_artifact_event: i64::MAX,
    };
    computer
        .store
        .replace_with(&whole.store, base, &options, &mut |_| Ok(()))
        .unwrap();
    let (warm, cold) = pages.into_inner().unwrap();
    assert_eq!(cold[0]["models"]["zone/old"]["existence"], "absent");
    assert_eq!(warm, cold);
}

#[tokio::test]
async fn first_start_versions_rise_with_a_clock_that_went_back() {
    let published = Published::new();
    let mut computer = Computer::start(&published, super::folder());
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
    let mut computer = Computer::start(&published, super::folder());
    let mut served = 0;
    assert!(computer.current().await);
    assert_eq!(computer.cause(), None, "nothing failed yet");
    for tick in 1..=4 {
        assert!(computer.current().await);
        assert!(!computer.history().await);
        assert!(computer.versions().0 > served);
        served = computer.versions().0;
        assert_eq!(computer.name().await, format!("Mini {}", 4 + tick));
        let (status, detail) = computer.health();
        assert_eq!(status, HealthStatus::Ok, "after {tick} failures: {detail}");
        assert!(detail.contains("base.json"), "{detail}");
        assert_eq!(computer.cause().as_deref(), Some("price_history_delayed"));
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
    assert_eq!(computer.cause(), None, "the history is there");
    let replies = computer.replies().await;
    assert_eq!(replies, published.plain().await.replies().await);

    // From here on, a head that can't be reached is a problem like on any computer.
    published.take("/v1/head");
    for _ in 0..4 {
        assert!(!computer.history().await);
    }
    assert_eq!(computer.health().0, HealthStatus::Degraded);
    let cause = computer.cause();
    assert_eq!(cause.as_deref(), Some("server_answer_unusable"));
}

/// Only a missing download is no problem. Without room, a person has to do something.
#[tokio::test]
async fn first_start_health_is_degraded_without_room_or_a_right_history() {
    let published = Published::new();
    let mut computer = Computer::start(&published, super::folder());
    assert!(computer.current().await);
    let base = published.take("/v1/history/base.json");
    assert!(!computer.history().await);
    assert_eq!(computer.cause().as_deref(), Some("price_history_delayed"));

    published.put("/v1/history/base.json", base);
    computer.poller.machine.free_space = Arc::new(|_| Some(0));
    for _ in 0..4 {
        assert!(!computer.history().await);
    }
    assert!(!computer.complete());
    let (status, detail) = computer.health();
    assert_eq!(status, HealthStatus::Degraded, "{detail}");
    assert_eq!(computer.cause().as_deref(), Some("disk_full"), "{detail}");

    // The file arrives, and it isn't the one that was signed.
    computer.poller.machine.free_space = Arc::new(|_| None);
    published.put("/v1/history/base.json", b"{}".to_vec());
    for _ in 0..4 {
        assert!(!computer.history().await);
    }
    let (status, detail) = computer.health();
    assert_eq!(status, HealthStatus::Degraded, "{detail}");
    let cause = computer.cause();
    assert_eq!(cause.as_deref(), Some("catalog_update_unusable"));
}

/// A cache can return an older head for a moment.
#[tokio::test]
async fn first_start_never_replaces_the_catalog_with_an_older_one() {
    let mut published = Published::new();
    let old = published.files.lock().unwrap()["/v1/head"].clone();
    published.release();
    let new = published.files.lock().unwrap()["/v1/head"].clone();
    let mut computer = Computer::start(&published, super::folder());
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
    let mut computer = Computer::start(&published, super::folder());
    computer.poller.machine.free_space = Arc::new(|_| Some((1 << 30) - 1));
    assert!(!computer.current().await);
    assert_eq!(published.requests(), [""; 0]);
    assert!(computer.history().await);
    assert!(computer.complete());

    for damage in ["signature", "state"] {
        let mut computer = Computer::start(&published, super::folder());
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
async fn first_start_is_not_used_by_a_store_with_history_or_under_a_key_list_without_a_vault() {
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
    let mut computer = Computer::start(&published, super::folder());
    computer.poller = StorePoller::with_trust_root(published.url.clone(), root, None).unwrap();
    assert!(!computer.current().await);
    assert_eq!(published.requests(), [""; 0]);
    assert_eq!(computer.release(), None);
}

/// Everything about one reply comes from the same side of the replacement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_start_finishes_a_read_on_the_content_it_began_with() {
    let published = Published::new();
    let mut computer = Computer::start(&published, super::folder());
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
        let old = r#"{"name":"catalog.get","arguments":{"provider_id":"zone","model_id":"old"}}"#;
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
    let dir = super::folder();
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

    for (number, at) in writes.iter().enumerate().skip(start) {
        let dir = super::folder();
        let watch = Watch::new(dir.path(), Some((number, Fault::Stop)));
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
    let computer = Computer::start(&published, super::folder());
    let left = computer.dir.path().join("catalog-install-left");
    std::fs::create_dir(&left).unwrap();
    let (installed, wait) = tokio::sync::oneshot::channel();
    let (store, signals) = (&computer.store, &computer.signals);
    let task = tokio::spawn(published.poller().run(store.clone(), signals.clone(), || {
        installed.send(()).unwrap();
    }));
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .unwrap()
        .unwrap();
    assert!(!store.has_complete_history().unwrap());
    assert!(!left.exists());
    task.abort();
}

/// Both depend on what an id had before: an alias must not answer for a withdrawn
/// id, and a creator's price must not replace a withdrawn one.
#[tokio::test]
async fn first_start_leaves_out_what_only_the_history_can_decide() {
    let era = |provider: &str, model: &str, fact: &str, value: Value| {
        json!({"source":"models.dev","provider_id":provider,"model_id":model,"fact_key":fact,
            "value_json":value.to_string(),"boundary_at_ms":1000,"boundary_kind":"asserted"})
    };
    let mut aliases: Value =
        serde_json::from_str(include_str!("../../../data/model-aliases.json")).unwrap();
    let alias = aliases["aliases"][0].clone();
    aliases["aliases"] = json!([alias]);
    aliases["retired"] = json!([]);
    let id = |row: &Value| {
        let text = |key: &str| row[key].as_str().unwrap().to_owned();
        (text("provider_id"), text("model_id"))
    };
    let (alias, target) = (id(&alias), id(&alias["target"]));
    let creators = json!({"creators":[{"family":"glm","creator_provider_id":"zai"}]});
    let price = json!({"state":"stated_zero"});
    let eras = [
        era(&target.0, &target.1, "existence", json!("present")),
        era("reseller", "m", "existence", json!("present")),
        era("reseller", "m", "model.family", json!("glm")),
        era("reseller", "m", "model.open_weights", json!(true)),
        era("zai", "m", "existence", json!("present")),
        era("zai", "m", "rate.input", price),
    ];
    let documents = [("model-aliases", aliases), ("model-creators", creators)].map(
        |(name, document)| {
            json!({"document":name,"document_json":document.to_string(),"recorded_at_ms":1000})
        },
    );
    let rows = |rows: &[Value]| -> Vec<_> {
        rows.iter()
            .map(|row| row.as_object().unwrap().clone())
            .collect()
    };
    let arrival = |release| ReleaseArrival {
        published_at_ms: 1000,
        release: StoreRelease {
            release,
            state_hash: "a".repeat(64),
            curation_hash: "b".repeat(64),
            applied_at_ms: 1000,
        },
        rows: [
            ("era".into(), rows(&eras)),
            ("store_document_era".into(), rows(&documents)),
        ]
        .into(),
        upstream: None,
    };
    let dir = super::folder();
    let current = poll_store(&descriptor(&dir, "current.db"));
    let mut spool = Vec::new();
    arrival(5).spool(&mut spool, None).unwrap();
    current
        .apply_current_catalog(spool.as_slice(), 5, 5)
        .unwrap();
    let full = poll_store(&descriptor(&dir, "full.db"));
    full.apply_store_releases(Some(&Default::default()), &[arrival(1)])
        .unwrap();
    let get = |store: &CatalogStore, arguments: Value| {
        let body = json!({"name":"catalog.get","arguments":arguments}).to_string();
        crate::route::serve_tool_call(store, body.as_bytes())
            .map(|reply| serde_json::to_value(reply).unwrap()["models"].clone())
            .map_err(|error| error.code)
    };
    let alias_key = format!("{}/{}", alias.0, alias.1);
    let named = json!({"provider_id":alias.0,"model_id":alias.1});
    for arguments in [json!({}), json!({"paged":true})] {
        let models = get(&full, arguments.clone()).unwrap();
        assert!(models.get(&alias_key).is_some());
        assert_eq!(
            models["reseller/m"]["rate.input"]["inherited_from"]["provider_id"],
            "zai"
        );
        let models = get(&current, arguments).unwrap();
        assert!(models.get(&alias_key).is_none());
        assert!(models["reseller/m"].get("rate.input").is_none());
    }
    assert!(get(&full, named.clone()).is_ok());
    assert_eq!(get(&current, named), Err("unavailable"));
}

#[test]
fn first_start_keeps_the_vendor_dates_of_plan_prices() {
    let mut snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let plans: Value =
        serde_json::from_str(include_str!("../../../data/plan-prices.json")).unwrap();
    let grades = json!({"mini":{"elo":1.0,"eq":1.0}});
    let curation = |grades: Value, documents: Value| {
        let raw = json!({"version":1,"approved_at_ms":null,"approved_drafts":[],
            "grades":grades,"effort_grades":{},"kind_grades":{},"workload_efforts":{},
            "decommissioned":{},"vendor_facts":documents});
        ReaderRules::default().project(&raw).unwrap()
    };
    snapshot.envelope.published_at_ms = i64::MAX / 2;
    let state = Verified {
        envelope: snapshot.envelope,
        upstream: snapshot.state.upstream,
        curation: curation(grades, json!({"plan-prices":plans})),
    };
    let nothing = curation(json!({}), json!({}));
    let arrival =
        translate::snapshot_arrival((&state).into(), std::iter::empty(), &nothing).unwrap();
    let prices = &arrival.rows["plan_price_era"];
    assert!(prices.len() >= plans["cells"].as_array().unwrap().len());
    for price in prices {
        let at = price["boundary_at_ms"].as_i64().unwrap();
        assert!(
            at < 4_000_000_000_000,
            "{price:?} seems to begin with the snapshot"
        );
    }
    assert_eq!(arrival.rows["quality_grade_era"].len(), 1);
}

/// Translating the providers one after the other gives the same rows as all at once.
#[test]
fn a_snapshot_arrives_the_same_whether_whole_or_by_provider() {
    let mut snapshot: SignedSnapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let facts = json!({"provider":{"provider.name":"P"},
        "models":{"m":{"model.name":"M"},"n":{"model.name":"N"}}});
    for id in ["a-provider", "z-provider"] {
        let facts = serde_json::from_value(facts.clone()).unwrap();
        snapshot.state.upstream.insert(id.into(), facts);
    }
    let rules = ReaderRules::default();
    let state = Verified {
        curation: rules.project(&snapshot.state.curation_set).unwrap(),
        envelope: snapshot.envelope,
        upstream: snapshot.state.upstream,
    };
    let mut nothing = snapshot.state.curation_set;
    for (field, entries) in nothing.as_object_mut().unwrap() {
        if entries.is_object() {
            *entries = json!({});
        } else if field == "version" {
            *entries = json!(0);
        }
    }
    let nothing = rules.project(&nothing).unwrap();
    let providers = state.upstream.iter();
    let providers = providers.map(|(id, facts)| Ok((id.clone(), facts.clone())));
    let parts = translate::snapshot_arrival((&state).into(), providers, &nothing).unwrap();
    let whole = translate::arrival(
        Some(state.envelope.upstream_observed_at_ms - 1),
        Some(&nothing),
        (&state).into(),
        &translate::everything(&state.upstream),
        true,
        &mut 0,
    )
    .unwrap();
    assert!(state.upstream.len() > 2);
    assert_eq!(whole.rows["era"].len(), 2, "the facts of two providers");
    assert_eq!(parts.rows, whole.rows);
    let (parts, whole) = (parts.upstream.unwrap(), whole.upstream.unwrap());
    assert_eq!((parts.id, parts.at), (whole.id, whole.at));
    assert_eq!(parts.prior_at, whole.prior_at);
    assert_eq!(parts.models, whole.models);
}

#[tokio::test]
async fn first_start_says_where_the_reason_is_after_some_failures() {
    let published = Published::new();
    let head = published.take("/v1/head");
    let mut computer = Computer::start(&published, super::folder());
    let get = json!({});
    for _ in 0..3 {
        assert!(!computer.history().await);
        assert_eq!(
            computer.call("catalog.get", get.clone()).await,
            unavailable("Model Catalog is downloading its first catalog; try again shortly")
        );
    }
    assert!(!computer.history().await);
    assert_eq!(
        computer.call("catalog.get", get.clone()).await,
        unavailable(
            "Model Catalog can't download its first catalog. Run `ck models status` to see why."
        )
    );
    let error = computer.status().await["store"]["last_error"].clone();
    assert!(error.as_str().unwrap().contains("404"), "{error}");
    let untrusted = "The certificate of a.b isn't trusted by this computer. v1/head: failed";
    computer.signals.store_poll_result(Some(untrusted.into()));
    assert_eq!(
        computer.call("catalog.get", get.clone()).await,
        unavailable(
            "Model Catalog can't download its first catalog. If this network has a sign-in page, \
             open it in your browser first. Run `ck models status` to see why."
        )
    );

    // The current catalog arrives, and then its history doesn't.
    published.put("/v1/head", head);
    assert!(computer.current().await, "{:?}", computer.error());
    let first = published.take("/v1/releases/1");
    computer.signals.store_poll_result(None);
    let history = json!({"provider_id":"zeta","model_id":"mini","fact_prefix":"model."});
    for failures in 1..=5 {
        assert!(!computer.history().await);
        let reply = computer.call("catalog.history", history.clone()).await;
        let expected = if failures < 4 {
            "Model Catalog is still loading its price history; try again shortly"
        } else {
            "Model Catalog can't load its price history. Run `ck models status` to see why."
        };
        assert_eq!(reply, unavailable(expected), "{failures}");
        assert_eq!(computer.name().await, "Mini 5");
    }
    published.put("/v1/releases/1", first);
    assert!(computer.history().await);
    let reply = computer.call("catalog.history", history).await;
    assert!(reply.is_ok(), "{reply:?}");
}

#[tokio::test]
async fn the_log_names_an_outage_once_and_its_end() {
    use cortexkit_doctor::{EvidenceKind, Manifest};
    use tracing_subscriber::layer::SubscriberExt;

    let logs = tempfile::tempdir().unwrap();
    let (layer, handle) = crate::logging::layer_in(logs.path().join("logs")).unwrap();
    let subscriber = tracing_subscriber::Registry::default().with(layer);
    // As long as there is only one, a line that another test reaches first without a
    // subscriber is switched off for this one too.
    let _second = tracing::Dispatch::new(tracing_subscriber::Registry::default());
    let _guard = tracing::subscriber::set_default(subscriber);
    let lines = || -> Vec<String> {
        let raw = std::fs::read_to_string(handle.path()).unwrap_or_default();
        raw.lines()
            .map(|line| cortexkit_log::parse_line(line).unwrap().body.to_owned())
            .filter(|line| !line.starts_with("no current catalog"))
            .collect()
    };

    let published = Published::new();
    let mut computer = Computer::start(&published, super::folder());
    let head = published.take("/v1/head");
    for _ in 0..3 {
        assert!(!computer.current().await);
        assert!(!computer.history().await);
    }
    assert_eq!(lines().len(), 1, "{:?}", lines());
    // A page of the network instead of the file, and the first failure once more.
    published.put("/v1/head", b"<html>".to_vec());
    assert!(!computer.history().await);
    assert!(!computer.history().await);
    published.take("/v1/head");
    assert!(!computer.history().await);
    published.put("/v1/head", head);
    assert!(computer.history().await);
    assert!(computer.history().await);

    let lines = lines();
    assert_eq!(lines.len(), 3, "{lines:?}");
    let begins = "checks of the model store fail kind=http_status error=";
    assert!(lines[0].starts_with(begins), "{lines:?}");
    assert!(lines[0].contains("404"), "{lines:?}");
    let changes = "checks of the model store fail kind=unreadable error=";
    assert!(lines[1].starts_with(changes), "{lines:?}");
    assert_eq!(lines[2], "checks of the model store work again count=6");
    let raw = std::fs::read_to_string(handle.path()).unwrap();
    assert_eq!(raw.matches("no current catalog").count(), 1, "{raw}");

    // The text of the error stays on this computer.
    let manifest = Manifest::decode(include_bytes!("../../../doctor-manifest.json")).unwrap();
    for (text, field, kind) in [
        ("checks of the model store fail", "kind", EvidenceKind::Code),
        (
            "checks of the model store work again",
            "count",
            EvidenceKind::Count,
        ),
    ] {
        let mut templates = manifest.templates().iter();
        let template = templates.find(|template| template.text() == text).unwrap();
        let fields = template.fields().iter();
        let fields: Vec<_> = fields.map(|field| (field.name(), field.kind())).collect();
        assert_eq!(fields, [(field, kind)]);
    }
}
