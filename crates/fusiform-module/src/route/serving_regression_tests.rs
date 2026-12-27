use super::*;

thread_local! {
    pub(super) static AFTER_UPSTREAM_READ: std::cell::Cell<Option<fn(&CatalogStore)>> = const { std::cell::Cell::new(None) };
}

type StoreHook = Box<dyn FnOnce(&CatalogStore) + Send>;

/// Runs once, right after the counts of a status reply were read. Status is served
/// on the blocking pool, where a hook of the test's own thread would not run, so
/// this one names the store it is for.
static AFTER_STATUS_COUNTS: Mutex<Option<(u64, StoreHook)>> = Mutex::new(None);

pub(super) fn after_status_counts(store: &CatalogStore) {
    let hook = AFTER_STATUS_COUNTS
        .lock()
        .unwrap()
        .take_if(|(instance, _)| *instance == store.instance_id());
    if let Some((_, write)) = hook {
        write(store);
    }
}

/// Runs once, after a tool call was answered and before its reply goes out.
static AFTER_ANSWER: Mutex<Option<(u64, StoreHook)>> = Mutex::new(None);

pub(crate) fn after_answer(store: &CatalogStore) {
    let hook = AFTER_ANSWER
        .lock()
        .unwrap()
        .take_if(|(instance, _)| *instance == store.instance_id());
    if let Some((_, close)) = hook {
        close(store);
    }
}

#[tokio::test]
async fn a_saved_write_says_so_when_the_catalog_closes_before_the_reply() {
    use fusiform_store::{ReleaseArrival, StoreRelease};
    use std::sync::Arc;
    use subc_client_rs::HandlerOutcome;

    let dir = crate::test_tempdir();
    let store = CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("writes.db").to_str().unwrap().into(),
        },
    })
    .unwrap();
    let base = [
        (
            "observation",
            json!({"id":1, "source":"models.dev", "observed_at_ms":1000, "outcome":"seeded"}),
        ),
        (
            "era",
            json!({"id":1, "source":"models.dev", "provider_id":"p", "model_id":"m",
                "fact_key":"existence", "value_json":"\"present\"", "boundary_at_ms":1000,
                "boundary_kind":"seed"}),
        ),
        (
            "model_mark_era",
            json!({"id":1, "model":"p/m", "decommissioned":true, "marked_by":"operator",
                "reason":"published", "recorded_at_ms":1000}),
        ),
    ];
    let base = base
        .map(|(table, row)| (table.to_owned(), vec![row.as_object().unwrap().clone()]))
        .into();
    store
        .apply_store_releases(
            Some(&base),
            &[ReleaseArrival {
                published_at_ms: 1000,
                release: StoreRelease {
                    release: 1,
                    state_hash: "a".repeat(64),
                    curation_hash: "b".repeat(64),
                    applied_at_ms: 2000,
                },
                rows: Default::default(),
                upstream: None,
            }],
        )
        .unwrap();
    let signals = Arc::new(crate::signals::Signals::for_store(
        "https://example.test/".into(),
    ));
    signals.record_store_applied_release(1);
    signals
        .catalog_trust
        .start(dir.path().join("catalog-trust.json"), None, &store, 2000)
        .unwrap();
    let store = Arc::new(store);
    let call = |tool: &str, arguments: serde_json::Value| {
        let closing = signals.clone();
        *AFTER_ANSWER.lock().unwrap() = Some((
            store.instance_id(),
            Box::new(move |_| closing.set_catalog_read_refusal(Some("closed".into()))),
        ));
        let body = json!({"name":tool, "arguments":arguments}).to_string();
        let (store, signals) = (store.clone(), signals.clone());
        async move {
            let outcome = crate::serve_request(store, signals.clone(), body.into()).await;
            assert!(signals.catalog_read_refusal().is_some(), "it never closed");
            signals.set_catalog_read_refusal(None);
            match outcome {
                HandlerOutcome::Response(bytes) => {
                    Ok(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap())
                }
                HandlerOutcome::ErrorWithDetail { code, message, .. } => Err((code, message)),
                other => panic!("{other:?}"),
            }
        }
    };

    for (withdraw, decommissioned) in [(false, true), (true, false)] {
        let arguments =
            json!({"model":"p/m", "reason":"mine", "withdraw":withdraw, "dry_run":false});
        let mut saved = call("quality.decommission", arguments).await.unwrap();
        assert!(saved["new"]["recorded_at_ms"].take().is_i64());
        assert_eq!(
            saved,
            json!({"dry_run":false, "model":"p/m", "current":null,
                "new":{"model":"p/m", "decommissioned":decommissioned, "marked_by":"user",
                    "reason":"mine", "recorded_at_ms":null},
                "affected_count":0, "affected_ids":[], "catalog_withheld":true}),
            "neither the published mark nor what it reaches"
        );
    }
    let written = rusqlite::Connection::open(store.path()).unwrap().query_row(
        "SELECT COUNT(*) FROM override_mark_era",
        [],
        |row| row.get::<_, i64>(0),
    );
    assert_eq!(written.unwrap(), 2);
    let mark = json!({"observation_id":1, "reason":"mine", "dry_run":false});
    let mark = call("catalog.mark_artifact", mark).await.unwrap();
    assert_eq!(mark["committed"], true);

    let closed: Result<serde_json::Value, (String, String)> =
        Err(("unavailable".into(), "closed".into()));
    for (tool, arguments) in [
        (
            "quality.decommission",
            json!({"model":"p/m", "reason":"mine"}),
        ),
        (
            "catalog.mark_artifact",
            json!({"observation_id":1, "reason":"mine"}),
        ),
        ("catalog.get", json!({"provider_id":"p", "model_id":"m"})),
        ("quality.marks", json!({})),
    ] {
        assert_eq!(call(tool, arguments).await, closed, "{tool}");
    }

    let corrected = ToolResponse::Correct(CorrectResponse {
        written: true,
        facts: vec![CorrectedFact {
            fact_key: "limit.context".into(),
            value: json!(1),
            current_since_ms: 1000,
        }],
        affected_from_ms: 1,
        affected_until_ms: 2,
        reason: "mine".into(),
        catalog_withheld: false,
    });
    let Some(ToolResponse::Correct(saved)) = without_catalog(b"", &corrected) else {
        panic!("a saved correction");
    };
    assert!(saved.written && saved.facts.is_empty() && saved.catalog_withheld);
}

#[tokio::test]
async fn status_describes_one_release_when_the_next_commits_meanwhile() {
    use fusiform_store::{CurationSkip, ReleaseArrival, StoreRelease};
    use std::sync::Arc;

    let dir = crate::test_tempdir();
    let store = CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("status.db").to_str().unwrap().into(),
        },
    })
    .unwrap();
    // Each release brings one model.
    let release = |number: u64| {
        let at = number as i64 * 1000;
        let row = json!({"source":"models.dev", "provider_id":"p", "model_id":format!("m{number}"),
            "fact_key":"existence", "value_json":"\"present\"", "boundary_at_ms":at,
            "boundary_kind":"asserted"});
        ReleaseArrival {
            published_at_ms: at,
            release: StoreRelease {
                release: number,
                state_hash: format!("{number:064x}"),
                curation_hash: format!("{number:064x}"),
                applied_at_ms: at,
            },
            rows: [("era".into(), vec![row.as_object().unwrap().clone()])].into(),
            upstream: None,
        }
    };
    store
        .apply_store_releases(Some(&Default::default()), &[release(1)])
        .unwrap();
    let report = json!({"count":1, "release":2, "entries":[
        {"document":"fact-overrides", "entry":"p/m2 capability.future", "reason":"unknown fact key"}]});
    let mut spool = Vec::new();
    release(2)
        .spool(
            &mut spool,
            Some(CurationSkip {
                reader_revision: 1,
                report,
            }),
        )
        .unwrap();
    *AFTER_STATUS_COUNTS.lock().unwrap() = Some((
        store.instance_id(),
        Box::new(move |store| {
            store
                .apply_spooled_store_releases(
                    None::<std::io::Cursor<Vec<u8>>>,
                    spool.as_slice(),
                    2,
                    None,
                )
                .unwrap();
        }),
    ));

    let store = Arc::new(store);
    let signals = Arc::new(crate::signals::Signals::for_store(
        "https://example.test/".into(),
    ));
    let mut seen = Vec::new();
    for _ in 0..2 {
        let outcome = crate::serve_request(
            store.clone(),
            signals.clone(),
            br#"{"name":"catalog.status"}"#.to_vec(),
        )
        .await;
        let subc_client_rs::HandlerOutcome::Response(bytes) = outcome else {
            panic!("expected status: {outcome:?}");
        };
        let status: StatusResponse = serde_json::from_slice(&bytes).unwrap();
        let published = status.store.unwrap();
        seen.push((
            status.model_count,
            status.catalog_version,
            published.release,
            published.applied_at_ms,
            status.curation_skipped.map(|skipped| skipped.release),
        ));
    }
    assert_eq!(
        seen,
        [
            (1, 1000, Some(1), Some(1000), None),
            (2, 2000, Some(2), Some(2000), Some(2)),
        ],
        "each reply belongs to one release"
    );
}

/// The note is a side detail: damaged, or in the shape of another build, it is
/// left out, and an operator still gets the rest.
#[tokio::test]
async fn status_answers_without_a_skip_report_that_it_cannot_read() {
    use fusiform_store::{ReleaseArrival, StoreRelease};
    use std::sync::Arc;

    let dir = crate::test_tempdir();
    let store = CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("note.db").to_str().unwrap().into(),
        },
    })
    .unwrap();
    let row = json!({"source":"models.dev", "provider_id":"p", "model_id":"m",
        "fact_key":"existence", "value_json":"\"present\"", "boundary_at_ms":1000,
        "boundary_kind":"asserted"});
    store
        .apply_store_releases(
            Some(&Default::default()),
            &[ReleaseArrival {
                published_at_ms: 1000,
                release: StoreRelease {
                    release: 1,
                    state_hash: "a".repeat(64),
                    curation_hash: "b".repeat(64),
                    applied_at_ms: 1000,
                },
                rows: [("era".into(), vec![row.as_object().unwrap().clone()])].into(),
                upstream: None,
            }],
        )
        .unwrap();
    let store = Arc::new(store);
    let signals = Arc::new(crate::signals::Signals::for_store(
        "https://example.test/".into(),
    ));
    for note in [
        json!({"skip":{"report":{"count":1}}}),
        json!({"skip":{"reader_revision":1, "report":{"count":1}}, "high_water":{}}),
    ] {
        rusqlite::Connection::open(store.path())
            .unwrap()
            .execute(
                "UPDATE store_release SET curation_skips_json = ?1",
                [note.to_string()],
            )
            .unwrap();
        let outcome = crate::serve_request(
            store.clone(),
            signals.clone(),
            br#"{"name":"catalog.status"}"#.to_vec(),
        )
        .await;
        let subc_client_rs::HandlerOutcome::Response(bytes) = outcome else {
            panic!("expected status: {outcome:?}");
        };
        let status: StatusResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status.store.unwrap().release, Some(1), "{note}");
        assert_eq!(status.model_count, 1);
        assert!(status.curation_skipped.is_none());
    }
}

/// Serve page one of two providers as a consumer gets it. The second one carries
/// `padding` bytes.
async fn first_page_on_the_wire(padding: usize) -> (CatalogGetResponse, usize) {
    use fusiform_store::{ReleaseArrival, StoreRelease};
    use std::sync::Arc;

    let dir = crate::test_tempdir();
    let store = CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("page.db").to_str().unwrap().into(),
        },
    })
    .unwrap();
    let row = |provider: &str, key: &str, value: String| {
        json!({"source":"models.dev", "provider_id":provider, "model_id":"m", "fact_key":key,
            "value_json":json!(value).to_string(), "boundary_at_ms":1000,
            "boundary_kind":"asserted"})
        .as_object()
        .unwrap()
        .clone()
    };
    let rows = vec![
        row("a", "existence", "present".into()),
        row("b", "existence", "present".into()),
        row("b", "model.family", "x".repeat(padding)),
    ];
    store
        .apply_store_releases(
            Some(&Default::default()),
            &[ReleaseArrival {
                published_at_ms: 1000,
                release: StoreRelease {
                    release: 1,
                    state_hash: "a".repeat(64),
                    curation_hash: "b".repeat(64),
                    applied_at_ms: 2000,
                },
                rows: [("era".into(), rows)].into(),
                upstream: None,
            }],
        )
        .unwrap();
    let signals = Arc::new(crate::signals::Signals::for_store(
        "https://example.test/".into(),
    ));
    signals.record_store_applied_release(1);
    signals
        .catalog_trust
        .start(dir.path().join("catalog-trust.json"), None, &store, 2000)
        .unwrap();
    let outcome = crate::serve_request(
        Arc::new(store),
        signals,
        br#"{"name":"catalog.get","arguments":{"paged":true}}"#.to_vec(),
    )
    .await;
    let subc_client_rs::HandlerOutcome::Response(bytes) = outcome else {
        panic!("expected a page: {outcome:?}");
    };
    let page: CatalogGetResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(page.trust_id.is_some());
    (page, bytes.len())
}

#[tokio::test]
async fn a_page_with_its_trust_id_stays_within_the_page_size() {
    const PAGE: usize = 3 * 1024 * 1024;
    let (_, size) = first_page_on_the_wire(1000).await;
    let room = PAGE - size + 1000;

    let (full, size) = first_page_on_the_wire(room).await;
    assert_eq!(size, PAGE);
    assert_eq!(full.models.len(), 2);
    assert!(full.next_page_token.is_none());

    let (split, size) = first_page_on_the_wire(room + 1).await;
    assert_eq!(split.models.keys().collect::<Vec<_>>(), ["a/m"]);
    assert!(split.next_page_token.is_some());
    assert!(size <= PAGE);
}

#[test]
fn store_mode_read_keeps_one_snapshot_when_a_write_commits_during_render() {
    let (store, _dir) = paging_tests::fixture_in_mode(true);
    let version = store.catalog_version().unwrap();
    AFTER_UPSTREAM_READ.with(|hook| {
        hook.set(Some(|store| {
            let before = store.catalog_version().unwrap();
            let marks = store.local_overrides_at(None).unwrap().marks;
            store
                .append_override_mark("p00/m", Some(true), "committed during render", now_ms())
                .unwrap();
            assert_eq!(
                store.catalog_version().unwrap(),
                before,
                "snapshot saw a concurrent commit"
            );
            assert_eq!(
                store.local_overrides_at(None).unwrap().marks.len(),
                marks.len(),
                "snapshot saw a new judgment"
            );
        }))
    });
    let before = CATALOG_RENDER_COUNT.with(std::cell::Cell::get);
    let read = serve_catalog_get_with_limits(&store, b"{}", usize::MAX, usize::MAX);
    AFTER_UPSTREAM_READ.with(|hook| hook.set(None));
    assert_eq!(
        CATALOG_RENDER_COUNT.with(std::cell::Cell::get) - before,
        1,
        "store-mode read rerendered despite using one committed snapshot"
    );
    let read = read.unwrap();
    assert_eq!(read.catalog_version, version);
    assert!(!read.models["p00/m"].contains_key("quality.decommissioned"));
    assert!(store.catalog_version().unwrap() > version);
    assert_eq!(store.local_overrides_at(None).unwrap().marks.len(), 1);
}
use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{BoundaryKind, ObservationOutcome, TokenClass};
use fusiform_store::{NewCuratedModel, NewEra, NewObservation};
use serde_json::{json, Value};

fn fixture() -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_str().unwrap().into(),
        },
    })
    .unwrap();
    let observation = store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(1000),
            outcome: ObservationOutcome::Seeded,
            normalized_hash: None,
            raw_hash: None,
            etag: None,
            duration_ms: None,
            detail: None,
        })
        .unwrap();
    store
        .advance_catalog_version(observation, Timestamp(1000))
        .unwrap();
    (store, dir)
}

fn era(provider: &str, key: &str, value: Value, at: i64) -> NewEra {
    NewEra {
        source: SourceId::ModelsDev,
        provider_id: provider.into(),
        model_id: "model".into(),
        fact_key: FactKey::from_stored(key.into()),
        value_json: value.to_string(),
        boundary_at: Timestamp(at),
        boundary_kind: if at == 1000 {
            BoundaryKind::Seed
        } else {
            BoundaryKind::Observed
        },
        observation_id: None,
    }
}

fn get(store: &CatalogStore, args: Value) -> CatalogGetResponse {
    serve_catalog_get(store, &serde_json::to_vec(&args).unwrap()).unwrap()
}

#[test]
fn decommission_projection_follows_the_canonical_key() {
    let (store, _dir) = fixture();
    store
        .append_eras(&[
            era("reseller", "existence", json!("present"), 1000),
            era("reseller", "model.canonical_id", json!("lab/model"), 1000),
        ])
        .unwrap();
    store
        .append_override_mark("lab/model", Some(true), "test veto", 1200)
        .unwrap();

    for at in [None, Some(1500)] {
        let mut args = json!({"provider_id":"reseller", "model_id":"model", "at_ms":at});
        let full = get(&store, args.clone());
        assert_eq!(
            full.models["reseller/model"]["quality.decommissioned"],
            true
        );
        args["fact_prefixes"] = json!(["quality.decommissioned"]);
        let filtered = get(&store, args);
        assert_eq!(
            filtered.models["reseller/model"],
            BTreeMap::from([("quality.decommissioned".into(), json!(true))]),
            "at_ms={at:?}"
        );
    }
}

#[test]
fn narrow_chat_scores_still_respect_the_row_type() {
    let (store, _dir) = fixture();
    store
        .append_quality_grade(
            "lab/model",
            None,
            Some(&fusiform_store::QualityGrade::Chat {
                elo: 1200.into(),
                eq: 1300.into(),
            }),
            "test grade",
            1200,
        )
        .unwrap();
    store
        .append_eras(&[
            era("chat", "existence", json!("present"), 1000),
            era("chat", "model.canonical_id", json!("lab/model"), 1000),
            era("search", "existence", json!("present"), 1000),
            era("search", "model.canonical_id", json!("lab/model"), 1000),
            era("search", "model.type", json!("search"), 1000),
        ])
        .unwrap();
    for at in [None, Some(1500)] {
        for key in ["quality.elo", "quality.eq"] {
            let mut args = json!({"provider_id":"search", "model_id":"model", "at_ms":at});
            let full = get(&store, args.clone());
            assert!(!full.models["search/model"].contains_key(key));
            args["fact_prefixes"] = json!([key]);
            let filtered = get(&store, args.clone());
            assert!(filtered.models["search/model"].is_empty(), "at_ms={at:?}");
            args["provider_id"] = json!("chat");
            let chat = get(&store, args);
            assert!(chat.models["chat/model"].contains_key(key), "at_ms={at:?}");
        }
    }
}

#[test]
fn dated_pages_keep_trailing_historical_curated_providers() {
    let (store, _dir) = fixture();
    store
        .append_eras(&[era("upstream", "existence", json!("present"), 1000)])
        .unwrap();
    let row = NewCuratedModel {
        provider_id: "zzzz-curated-only".into(),
        model_id: "model".into(),
        facts: BTreeMap::from([
            ("existence".into(), json!("present")),
            ("model.name".into(), json!("Curated")),
        ]),
        auth_methods: vec!["apikey".into()],
        source_ref: "https://example.test/catalog".into(),
        established_by: Some("fixture".into()),
        established_at_ms: 1100,
        review_by_ms: 10_000,
    };
    store.append_curated_models(&[row], &[], 1200).unwrap();
    store.append_curated_models(&[], &[], 2000).unwrap();
    let full = get(&store, json!({"at_ms":1500}));
    assert!(full.models.contains_key("zzzz-curated-only/model"));
    let mut args = json!({"at_ms":1500,"paged":true});
    let mut models = BTreeMap::new();
    loop {
        let page = get(&store, args.clone());
        models.extend(page.models);
        let Some(token) = page.next_page_token else {
            break;
        };
        args["page_token"] = json!(token);
    }
    assert_eq!(models, full.models);
}

#[test]
fn named_dated_retirement_uses_the_boundary_in_force() {
    let (store, _dir) = fixture();
    store
        .append_eras(&[
            era("upstream", "existence", json!("present"), 1000),
            era("upstream", "existence", json!("absent"), 2000),
            era("upstream", "existence", json!("present"), 3000),
        ])
        .unwrap();
    let response = get(
        &store,
        json!({"provider_id":"upstream", "model_id":"model", "at_ms":2500}),
    );
    assert_eq!(response.retired.len(), 1);
    assert_eq!(response.retired[0].retired_at_ms, 2000);
}

#[test]
fn retirement_lookup_failure_is_unavailable() {
    let (store, _dir) = fixture();
    store
        .append_eras(&[
            era("upstream", "existence", json!("present"), 1000),
            era("upstream", "existence", json!("absent"), 2000),
        ])
        .unwrap();
    rusqlite::Connection::open(store.path())
        .unwrap()
        .execute("DROP TABLE observation_artifact_event", [])
        .unwrap();
    let error = serve_catalog_get(
        &store,
        br#"{"provider_id":"upstream","model_id":"model","at_ms":2500}"#,
    )
    .unwrap_err();
    assert_eq!(error.code, "unavailable");
    assert!(error.message.contains("observation_artifact_event"));
}

#[test]
fn artifact_marks_change_named_retirement_times_but_not_dated_pages() {
    let (store, _dir) = fixture();
    let observation_id = store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(3000),
            outcome: ObservationOutcome::Changed { snapshot_seq: 1 },
            normalized_hash: None,
            raw_hash: None,
            etag: None,
            duration_ms: None,
            detail: None,
        })
        .unwrap();
    store
        .append_eras(&[
            era("a", "existence", json!("present"), 1000),
            era("b", "existence", json!("present"), 1000),
            era("b", "existence", json!("absent"), 2000),
            NewEra {
                observation_id: Some(observation_id),
                ..era("b", "existence", json!("absent"), 3000)
            },
        ])
        .unwrap();
    let retired_at = || {
        get(
            &store,
            json!({"provider_id":"b","model_id":"model","at_ms":3500}),
        )
        .retired[0]
            .retired_at_ms
    };
    let page = |args: Value| {
        serve_catalog_get_with_budget(&store, &serde_json::to_vec(&args).unwrap(), 1).unwrap()
    };
    let mut args = json!({"at_ms":3500,"paged":true,"include_retired":true});
    args["page_token"] = json!(page(args.clone()).next_page_token.unwrap());
    let before = page(args.clone());
    assert_eq!(before.models["b/model"]["existence"], "absent");
    assert_eq!(retired_at(), 3000);

    let mark =
        json!({"observation_id":observation_id,"reason":"restated presence","dry_run":false});
    let mark = serde_json::to_vec(&mark).unwrap();
    assert!(serve_mark_artifact(&store, &mark).unwrap().committed);
    assert_eq!(retired_at(), 2000);
    assert_eq!(
        serde_json::to_vec(&page(args.clone())).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );

    assert!(serve_retract_artifact(&store, &mark).unwrap().committed);
    assert_eq!(retired_at(), 3000);
    assert_eq!(
        serde_json::to_vec(&page(args)).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );
}

#[test]
fn committed_correction_invalidates_a_dated_page_token() {
    let (store, _dir) = fixture();
    let rate = FactKey::rate(TokenClass::Input);
    store
        .append_eras(&[
            era("a", "existence", json!("present"), 1000),
            era("a", rate.as_str(), json!({"state":"stated_zero"}), 1000),
            era("b", "existence", json!("present"), 1000),
            era("a", rate.as_str(), json!({"state":"absent"}), 3000),
        ])
        .unwrap();
    // Keep page one to a single provider without needing MiBs of input facts.
    let page =
        |args: Value| serve_catalog_get_with_budget(&store, &serde_json::to_vec(&args).unwrap(), 1);
    let first = page(json!({"at_ms":1500, "paged":true})).unwrap();
    assert!(first.models["a/model"].contains_key(rate.as_str()));
    let token = first.next_page_token.unwrap();
    let correction = json!({"name":"catalog.correct","arguments":{
        "provider_id":"a", "model_id":"model", "fields":[{"field":"rate","class":"input"}],
        "affected_from_ms":1000, "affected_until_ms":2000, "reason":"invalid price", "dry_run":false
    }});
    let reply = serve_tool_call(&store, &serde_json::to_vec(&correction).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(reply).unwrap()["written"], true);
    let corrected = get(&store, json!({"at_ms":1500}));
    assert!(corrected
        .withheld
        .iter()
        .any(|r| r.model == "a/model" && r.fact_key == rate.as_str()));
    let after = page(json!({"at_ms":1500,"paged":true,"page_token":token}));
    let Err(error) = after else {
        panic!("continuation accepted a page token issued before the correction");
    };
    assert_eq!(error.code, fusiform_protocol::CODE_CATALOG_CHANGED);
    assert!(corrected.catalog_version > first.catalog_version);
}
