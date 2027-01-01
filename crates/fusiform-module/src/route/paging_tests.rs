use super::*;
use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{BoundaryKind, Correction, ObservationOutcome, TokenClass};
use fusiform_store::{ingest::plan_ingest, NewEra, NewObservation};
use serde_json::{json, Value};

fn empty_store() -> (CatalogStore, tempfile::TempDir) {
    empty_store_in_mode(false)
}

fn empty_store_in_mode(store_mode: bool) -> (CatalogStore, tempfile::TempDir) {
    let dir = crate::test_tempdir();
    let descriptor = StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("paging.db").to_string_lossy().into(),
        },
    };
    let store = if store_mode {
        CatalogStore::open_for_store(&descriptor)
    } else {
        super::open_with_curation(&descriptor)
    }
    .unwrap();
    (store, dir)
}

fn observation(store: &CatalogStore, at: i64) -> i64 {
    store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(at),
            outcome: ObservationOutcome::Seeded,
            normalized_hash: None,
            raw_hash: None,
            etag: None,
            duration_ms: None,
            detail: None,
        })
        .unwrap()
}

pub(super) fn fixture() -> (CatalogStore, tempfile::TempDir) {
    fixture_in_mode(false)
}

pub(super) fn fixture_in_mode(store_mode: bool) -> (CatalogStore, tempfile::TempDir) {
    let (store, dir) = empty_store_in_mode(store_mode);
    let mut upstream = serde_json::Map::new();
    for i in 0..6 {
        let provider = format!("p{i:02}");
        upstream.insert(
            provider.clone(),
            json!({
                "id": provider, "name": provider,
                "models": {"m": {"id":"m", "type":"chat", "name":"Synthetic model", "family":"x".repeat(400),
                    "capabilities":{}, "api":{},
                    "limit":{"context":1000}, "cost":{"text":{"input":{"price":1},"output":{"price":2}}}}}
            }),
        );
    }
    upstream.insert(
        "google".into(),
        json!({
            "id":"google", "name":"Synthetic alias target", "models":{
                "gemini-4-carbon":{"id":"gemini-4-carbon","type":"chat","name":"Synthetic model",
                    "capabilities":{}, "api":{},
                    "family":"gemini","limit":{"context":1000},
                    "cost":{"text":{"input":{"price":1},"output":{"price":2}}}}}
        }),
    );
    let catalog =
        fusiform_core::normalize::normalize_models_dev(&serde_json::to_vec(&upstream).unwrap())
            .unwrap()
            .catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    let obs = observation(&store, 1000);
    store.advance_catalog_version(obs, Timestamp(1000)).unwrap();
    for i in 0..6 {
        let provider = format!("p{i:02}");
        store
            .append_eras(&[
                NewEra {
                    source: SourceId::ModelsDev,
                    provider_id: provider.clone(),
                    model_id: "m".into(),
                    fact_key: FactKey::rate(TokenClass::Input),
                    value_json: r#"{"state":"stated_zero"}"#.into(),
                    boundary_at: Timestamp(8000),
                    boundary_kind: BoundaryKind::Corrected(Correction {
                        fields: vec![FieldId::Rate {
                            class: TokenClass::Input,
                        }],
                        affected_from: Timestamp(2000),
                        affected_until: Timestamp(8000),
                        reason: "synthetic correction".into(),
                    }),
                    observation_id: None,
                },
                NewEra {
                    source: SourceId::ModelsDev,
                    provider_id: provider,
                    model_id: "m".into(),
                    fact_key: FactKey::rate(TokenClass::Output),
                    value_json: r#"{"state":"stated_zero"}"#.into(),
                    boundary_at: Timestamp(8000),
                    boundary_kind: BoundaryKind::Observed,
                    observation_id: None,
                },
            ])
            .unwrap();
    }
    let obs = observation(&store, 8000);
    store.advance_catalog_version(obs, Timestamp(8000)).unwrap();
    (store, dir)
}

fn get(store: &CatalogStore, args: Value, budget: usize) -> CatalogGetResponse {
    serve_catalog_get_with_budget(store, &serde_json::to_vec(&args).unwrap(), budget).unwrap()
}

thread_local! {
    pub(super) static PUBLISHED_QUALITY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static LOCAL_OVERRIDE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn cold_and_warm_pages_only_load_selected_judgments_once() {
    let (store, _dir) = fixture();
    store
        .append_quality_grade(
            "p00/m",
            None,
            Some(&fusiform_store::QualityGrade::Chat {
                elo: 1.into(),
                eq: 2.into(),
            }),
            "fixture",
            9000,
        )
        .unwrap();
    let read = |prefixes: &[&str], paged| {
        PUBLISHED_QUALITY_READS.with(|count| count.set(0));
        LOCAL_OVERRIDE_READS.with(|count| count.set(0));
        let result = get(
            &store,
            json!({"at_ms": 9999, "fact_prefixes": prefixes, "paged": paged}),
            usize::MAX,
        );
        assert!(!result.models.is_empty());
        let want_quality = prefixes.contains(&"quality.elo");
        assert_eq!(
            result.quality_scores.map(|scores| scores.graded_at_ms),
            want_quality.then_some(9000)
        );
        (
            PUBLISHED_QUALITY_READS.with(std::cell::Cell::get),
            LOCAL_OVERRIDE_READS.with(std::cell::Cell::get),
        )
    };
    let counts = |prefixes: &[&str]| {
        let whole = read(prefixes, false);
        let cold = read(prefixes, true);
        let warm = read(prefixes, true);
        println!("{prefixes:?} (published, local override) loads: whole={whole:?}, cold={cold:?}, warm={warm:?}");
        [whole, cold, warm]
    };
    let family = counts(&["model.family"]);
    let with_quality = counts(&["model.family", "quality.elo"]);
    assert_eq!(family, [(0, 0); 3]);
    assert_eq!(with_quality, [(1, 1); 3]);
}

/// Providers `a` and `c` with a price, and a price window of `c` that starts at 5000.
/// With `creator_changes`, also `b`, which borrows its price from `zai`, and a change
/// of that price at 5000.
pub(super) fn store_with_a_change_at_5000(
    creator_changes: bool,
) -> (CatalogStore, tempfile::TempDir) {
    let (store, dir) = empty_store_in_mode(true);
    let price = |units: i64| {
        json!({"state":"priced", "currency":"USD", "exponent":9, "units":units,
            "unit_provenance":{"kind":"assumed_by_policy", "policy":"models-dev-usd-v1"}})
    };
    let era = |provider: &str, key: &str, value: Value, at: i64| NewEra {
        source: SourceId::ModelsDev,
        provider_id: provider.into(),
        model_id: "m".into(),
        fact_key: FactKey::from_stored(key.into()),
        value_json: value.to_string(),
        boundary_at: Timestamp(at),
        boundary_kind: BoundaryKind::Asserted,
        observation_id: None,
    };
    let mut eras = Vec::new();
    for provider in ["a", "c"] {
        eras.push(era(provider, "existence", json!("present"), 1000));
        eras.push(era(provider, "rate.input", price(100_000_000), 1000));
    }
    if creator_changes {
        eras.push(era("b", "existence", json!("present"), 1000));
        eras.push(era("b", "model.family", json!("glm"), 1000));
        eras.push(era("b", "model.open_weights", json!(true), 1000));
        eras.push(era("zai", "existence", json!("present"), 1000));
        eras.push(era("zai", "rate.input", price(300_000_000), 1000));
        eras.push(era("zai", "rate.input", price(500_000_000), 5000));
    }
    store.append_eras(&eras).unwrap();
    crate::curation::append_snapshot_documents(
        &store,
        &BTreeMap::from([
            (
                "model-creators".into(),
                json!({"creators":[{"family":"glm", "creator_provider_id":"zai"}]}),
            ),
            (
                "time-windows".into(),
                json!({"schema":curate::time_windows::SCHEMA, "entries":[{
                    "provider":"c", "window":"peak", "timezone":"UTC",
                    "multiplier":{"numerator":2, "denominator":1},
                    "spans":[{"weekdays":[1], "start_minute":60, "end_minute":240}],
                    "established_at_ms":5000, "review_by_ms":9000,
                    "source_ref":"https://example.test/pricing", "quote":"Peak hours."}]}),
            ),
        ]),
        1000,
    )
    .unwrap();
    let obs = observation(&store, 1000);
    store.advance_catalog_version(obs, Timestamp(1000)).unwrap();
    (store, dir)
}

#[test]
fn every_page_of_a_current_read_describes_the_instant_of_page_one() {
    let (store, _dir) = store_with_a_change_at_5000(true);
    let read_at = |now, args| {
        TEST_CLOCK.set(Some(Timestamp(now)));
        let page = get(&store, args, 1);
        TEST_CLOCK.set(None);
        page
    };
    let before = read_at(4000, json!({}));
    assert_eq!(before.models["b/m"]["rate.input"]["units"], 300_000_000);
    assert!(!before.models["c/m"].contains_key("rate.input.window.peak"));
    let after = read_at(6000, json!({}));
    assert_eq!(after.models["b/m"]["rate.input"]["units"], 500_000_000);
    assert!(after.models["c/m"].contains_key("rate.input.window.peak"));

    let mut page = read_at(4000, json!({"paged":true}));
    let mut models = BTreeMap::new();
    let mut pages = 1;
    loop {
        assert_eq!(page.resolved_at_ms, 4000);
        assert!(page.time_windows.is_empty());
        models.append(&mut page.models);
        let Some(token) = page.next_page_token else {
            break;
        };
        // The clock moves on between the pages.
        page = read_at(6000, json!({"paged":true, "page_token":token}));
        pages += 1;
    }
    assert_eq!(pages, 4);
    assert_eq!(models, before.models);
}

#[test]
fn dated_pages_read_the_curation_once_for_any_number_of_providers() {
    const AT: i64 = 1_798_848_000_000; // 2027-01-02, after the curation was established.
    let reads = |providers: usize| {
        let (store, _dir) = empty_store_in_mode(true);
        let tables = crate::curation::embedded();
        crate::curated_models::apply_to_store(&store, tables.curated_models, AT).unwrap();
        crate::fact_overrides::apply_to_store(&store, tables.fact_overrides, AT).unwrap();
        let rules = crate::cache_lifetimes::stored_rules(tables.cache_lifetimes);
        store.append_cache_lifetimes(&rules, AT).unwrap();
        let eras: Vec<_> = (0..providers)
            .map(|i| NewEra {
                source: SourceId::ModelsDev,
                provider_id: format!("synthetic-{i:02}"),
                model_id: "m".into(),
                fact_key: FactKey::existence(),
                value_json: r#""present""#.into(),
                boundary_at: Timestamp(AT),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            })
            .collect();
        store.append_eras(&eras).unwrap();
        observation(&store, AT);

        let args = json!({"at_ms":AT + 1});
        let whole = get(&store, args.clone(), usize::MAX);
        assert!(!whole.curated.is_empty());
        assert!(whole.models.len() > providers);
        let mut paged = args;
        paged["paged"] = true.into();
        let (page, reads) =
            fusiform_store::test_support::count_reads(|| get(&store, paged, usize::MAX));
        assert_eq!(page.models, whole.models);
        assert_eq!(page.curated, whole.curated);
        assert_eq!(page.fact_overrides, whole.fact_overrides);
        reads
    };
    let few = reads(2);
    for table in [
        "curated_model_era",
        "fact_override_era",
        "cache_lifetime_era",
    ] {
        assert_eq!(few[table], 1, "{table}");
    }
    let mut many = reads(40);
    // Each provider's own upstream rows are searched for uncertain values.
    let uncertain = "uncertainty";
    assert!(many.remove(uncertain) > few.get(uncertain).copied());
    let shared: BTreeMap<_, _> = few
        .into_iter()
        .filter(|(part, _)| *part != uncertain)
        .collect();
    assert!(
        shared["model"] > 0,
        "curated rows are checked against upstream"
    );
    assert_eq!(many, shared);
}

#[test]
fn disjoint_fact_filters_omit_retired_only_rows_from_bulk_and_pages() {
    let (store, _dir) = fixture();
    let provider = "google";
    let model = "antigravity-claude-sonnet-4-6-thinking";
    let id = format!("{provider}/{model}");
    let baseline = get(
        &store,
        json!({"provider_id": provider, "include_retired": true, "fact_prefixes": ["existence"]}),
        usize::MAX,
    );
    assert_eq!(baseline.models[&id]["existence"], "absent");

    let mut args = json!({"include_retired": true, "fact_prefixes": ["fixture.unmatched."]});
    for paged in [false, true] {
        args["paged"] = paged.into();
        let result = get(&store, args.clone(), usize::MAX);
        assert!(
            !result.models.contains_key(&id),
            "empty retirement in paged={paged}"
        );
    }

    args["paged"] = false.into();
    args["provider_id"] = provider.into();
    args["model_id"] = model.into();
    assert!(get(&store, args, usize::MAX).models[&id].is_empty());
}

#[test]
fn pages_cover_whole_providers_in_order_and_scope_disclosures() {
    let (store, _dir) = fixture();
    for at in [None, Some(5000)] {
        let mut args = json!({});
        if let Some(at) = at {
            args["at_ms"] = at.into();
        }
        let full = get(&store, args.clone(), usize::MAX);
        if at.is_some() {
            assert_eq!(full.withheld.len(), 6);
            assert_eq!(full.uncertain.len(), 6);
        } else {
            assert!(!full.curated.is_empty());
            assert!(!full.aliased.is_empty());
        }
        args["paged"] = true.into();
        let budget = 2600;
        let mut models = BTreeMap::new();
        let mut seen = Vec::new();
        let mut withheld = Vec::new();
        let mut uncertain = Vec::new();
        let mut curated = Vec::new();
        let mut aliased = Vec::new();
        let mut pages = 0;
        let mut resolved = None;
        loop {
            let page = get(&store, args.clone(), budget);
            assert_eq!(page.catalog_version, full.catalog_version);
            assert_eq!(
                *resolved.get_or_insert(page.resolved_at_ms),
                page.resolved_at_ms
            );
            let providers: BTreeSet<_> = page
                .models
                .keys()
                .map(|m| model_provider(m).to_string())
                .collect();
            assert!(!providers.is_empty());
            assert!(serde_json::to_vec(&page).unwrap().len() <= budget || providers.len() == 1);
            assert_eq!(
                serde_json::to_vec(&page).unwrap(),
                serde_json::to_vec(&ToolResponse::Catalog(page.clone())).unwrap()
            );
            if let Some(token) = &page.next_page_token {
                let cursor = parse_page_token(token).unwrap();
                let all: BTreeSet<_> = full
                    .models
                    .keys()
                    .map(|m| model_provider(m).to_string())
                    .collect();
                let next = all.iter().find(|p| *p > &cursor.provider).unwrap();
                let mut expanded_providers = providers.clone();
                expanded_providers.insert(next.clone());
                let mut expanded = full.clone();
                expanded.resolved_at_ms = page.resolved_at_ms;
                scope_page(&mut expanded, &expanded_providers);
                expanded.next_page_token = all.iter().any(|p| p > next).then(|| {
                    page_token(
                        cursor.dated,
                        page.catalog_version,
                        page.resolved_at_ms,
                        next,
                    )
                });
                assert!(
                    serde_json::to_vec(&expanded).unwrap().len() > budget,
                    "greedy packing must not leave room for the next provider"
                );
            }
            assert!(page
                .withheld
                .iter()
                .all(|r| providers.contains(model_provider(&r.model))));
            assert!(page
                .uncertain
                .iter()
                .all(|r| providers.contains(&r.provider_id)));
            assert!(page
                .curated
                .iter()
                .all(|r| providers.contains(model_provider(&r.model))));
            assert!(page
                .retired
                .iter()
                .all(|r| providers.contains(model_provider(&r.model))));
            assert!(page
                .aliased
                .iter()
                .all(|r| providers.contains(model_provider(&r.model))));
            assert!(page
                .billing_rules
                .iter()
                .all(|r| providers.contains(model_provider(&r.model))));
            seen.extend(providers);
            for (model, facts) in page.models {
                assert!(models.insert(model, facts).is_none());
            }
            withheld.extend(page.withheld);
            uncertain.extend(page.uncertain);
            curated.extend(page.curated);
            aliased.extend(page.aliased);
            pages += 1;
            match page.next_page_token {
                Some(token) => args["page_token"] = token.into(),
                None => break,
            }
        }
        assert!(pages >= 2);
        assert!(
            seen.windows(2).all(|pair| pair[0] < pair[1]),
            "providers exactly once in order"
        );
        assert_eq!(
            serde_json::to_vec(&models).unwrap(),
            serde_json::to_vec(&full.models).unwrap()
        );
        assert_eq!(withheld, full.withheld);
        assert_eq!(uncertain, full.uncertain);
        curated.sort_by(|a, b| a.model.cmp(&b.model));
        let mut full_curated = full.curated;
        full_curated.sort_by(|a, b| a.model.cmp(&b.model));
        assert_eq!(curated, full_curated);
        aliased.sort_by(|a, b| a.model.cmp(&b.model));
        let mut full_aliased = full.aliased;
        full_aliased.sort_by(|a, b| a.model.cmp(&b.model));
        assert_eq!(aliased, full_aliased);
    }
}

#[test]
fn disclosure_only_providers_survive_and_oversized_providers_are_not_split() {
    let (store, _dir) = fixture();
    let full = get(
        &store,
        json!({"at_ms":5000,"fact_prefixes":["rate.input"]}),
        usize::MAX,
    );
    assert_eq!(full.withheld.len(), 6);
    let mut args = json!({"paged":true,"at_ms":5000,"fact_prefixes":["rate.input"]});
    let mut withheld = Vec::new();
    let mut pages = 0;
    loop {
        let page = get(&store, args.clone(), 1);
        let providers: BTreeSet<_> = page
            .models
            .keys()
            .map(|m| model_provider(m))
            .chain(page.withheld.iter().map(|r| model_provider(&r.model)))
            .collect();
        assert_eq!(
            providers.len(),
            1,
            "a provider exceeding the budget must be returned alone"
        );
        assert!(serde_json::to_vec(&page).unwrap().len() > 1);
        withheld.extend(page.withheld);
        pages += 1;
        match page.next_page_token {
            Some(token) => args["page_token"] = token.into(),
            None => break,
        }
    }
    assert!(pages >= 6);
    assert_eq!(withheld, full.withheld);
}

#[test]
fn pages_explain_a_local_restoration_that_leaves_its_provider_without_facts() {
    let (store, dir) = empty_store_in_mode(true);
    for provider in ["a", "z"] {
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: provider.into(),
                model_id: "m".into(),
                fact_key: FactKey::existence(),
                value_json: json!("present").to_string(),
                boundary_at: Timestamp(1000),
                boundary_kind: BoundaryKind::Asserted,
                observation_id: None,
            }])
            .unwrap();
    }
    let obs = observation(&store, 1000);
    store.advance_catalog_version(obs, Timestamp(1000)).unwrap();
    rusqlite::Connection::open(dir.path().join("paging.db"))
        .unwrap()
        .execute(
            "INSERT INTO model_mark_era (model, decommissioned, marked_by, reason, recorded_at_ms)
             VALUES ('a/m', 1, 'operator', 'retired', 1000), ('z/m', 1, 'operator', 'retired', 1000)",
            [],
        )
        .unwrap();
    store
        .append_override_mark("z/m", Some(false), "still running here", 2000)
        .unwrap();

    let prefixes = json!(["quality.decommissioned"]);
    let plain = get(&store, json!({"fact_prefixes": prefixes}), usize::MAX);
    assert_eq!(plain.models.keys().collect::<Vec<_>>(), ["a/m"]);
    assert_eq!(plain.overrides.len(), 1);
    assert_eq!(plain.overrides[0].key, "z/m");

    // One page for everything, then a budget that puts each provider on its own page.
    for (budget, expected_pages) in [(usize::MAX, 1), (1, 2)] {
        let mut args = json!({"paged": true, "fact_prefixes": prefixes});
        let mut models = BTreeMap::new();
        let mut overrides = Vec::new();
        let mut pages = 0;
        loop {
            let page = get(&store, args.clone(), budget);
            models.extend(page.models);
            overrides.extend(page.overrides);
            pages += 1;
            match page.next_page_token {
                Some(token) => args["page_token"] = token.into(),
                None => break,
            }
        }
        assert_eq!(models, plain.models);
        assert_eq!(
            serde_json::to_value(overrides).unwrap(),
            serde_json::to_value(&plain.overrides).unwrap()
        );
        assert_eq!(pages, expected_pages);
    }
}

#[test]
fn named_uncertainty_is_only_read_for_a_requested_instant() {
    let (store, dir) = fixture();
    let future = now_ms() + 86_400_000;
    for provider in ["p00", "p01"] {
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: provider.into(),
                model_id: "m".into(),
                fact_key: FactKey::from_stored("limit.context".into()),
                value_json: "2000".into(),
                boundary_at: Timestamp(future),
                boundary_kind: BoundaryKind::Observed,
                observation_id: None,
            }])
            .unwrap();
    }
    let db = rusqlite::Connection::open(dir.path().join("paging.db")).unwrap();
    db.execute(
        "UPDATE era SET prior_observation_at_ms=8000 WHERE boundary_at_ms=?1",
        [future],
    )
    .unwrap();
    assert_eq!(
        store
            .uncertain_facts_at(SourceId::ModelsDev, Timestamp(9000))
            .unwrap()
            .len(),
        2
    );
    let dated = get(
        &store,
        json!({"provider_id":"p00","model_id":"m","at_ms":9000}),
        usize::MAX,
    );
    assert_eq!(dated.uncertain.len(), 1);
    assert_eq!(dated.uncertain[0].provider_id, "p00");
    let current = get(
        &store,
        json!({"provider_id":"p00","model_id":"m"}),
        usize::MAX,
    );
    assert!(
        current.uncertain.is_empty(),
        "current read included a historical uncertainty window"
    );
}

#[test]
fn continuation_must_repeat_the_first_pages_at_ms() {
    let (store, _dir) = fixture();
    let budget = 2600;
    let at = 5000;
    let first = get(&store, json!({"paged":true,"at_ms":at}), budget);
    let token = first.next_page_token.unwrap();
    let second = get(
        &store,
        json!({"paged":true,"page_token":token,"at_ms":at}),
        budget,
    );
    assert_eq!(second.resolved_at_ms, at);
    let assert_refused = |args: Value| {
        let error =
            serve_catalog_get_with_budget(&store, &serde_json::to_vec(&args).unwrap(), budget)
                .expect_err("continuation silently switched the first page's read mode or instant");
        assert_eq!(error.code, "bad_request");
        assert!(
            error.message.contains("repeat page one's at_ms"),
            "{}",
            error.message
        );
    };
    assert_refused(json!({"paged":true,"page_token":token}));
    assert_refused(json!({"paged":true,"page_token":token,"at_ms":at + 1}));

    let current = get(&store, json!({"paged":true}), budget);
    let token = current.next_page_token.unwrap();
    assert!(token.starts_with(&format!(
        "v1:{}:{}:",
        current.catalog_version, current.resolved_at_ms
    )));
    assert_eq!(
        get(&store, json!({"paged":true,"page_token":token}), budget).resolved_at_ms,
        current.resolved_at_ms
    );
    assert_refused(json!({"paged":true,"page_token":token,"at_ms":current.resolved_at_ms}));
}

#[test]
fn continuation_after_era_write_is_refused() {
    let (store, _dir) = fixture();
    let first = get(&store, json!({"paged":true}), 2600);
    let token = first.next_page_token.unwrap();
    let catalog = fusiform_core::normalize::normalize_models_dev(
        br#"{"new":{"id":"new","name":"new","models":{"m":{"id":"m","type":"chat","name":"new","capabilities":{},"api":{}}}}}"#,
    )
    .unwrap()
    .catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(9000), BoundaryKind::Seed, None).unwrap();
    assert!(!plan.eras.is_empty());
    store.append_eras(&plan.eras).unwrap();
    let obs = observation(&store, 9000);
    store.advance_catalog_version(obs, Timestamp(9000)).unwrap();
    let error = serve_catalog_get_with_budget(
        &store,
        &serde_json::to_vec(&json!({"paged":true,"page_token":token})).unwrap(),
        2600,
    )
    .unwrap_err();
    assert_eq!(error.code, fusiform_protocol::CODE_CATALOG_CHANGED);
    assert!(error.message.contains("restart from page one"));
}

#[test]
fn an_unpaged_whole_catalog_over_the_frame_limit_is_refused_never_truncated() {
    let (store, _dir) = fixture();
    let call = |args: Value, limit: usize| {
        serve_catalog_get_with_limits(
            &store,
            &serde_json::to_vec(&args).unwrap(),
            CATALOG_PAGE_BYTES,
            limit,
        )
    };
    let whole = call(json!({}), usize::MAX).unwrap();
    let size = serde_json::to_vec(&whole).unwrap().len();

    // Control: a reply exactly at the limit is served whole and unchanged.
    let at_limit = call(json!({}), size).unwrap();
    assert_eq!(at_limit.models, whole.models);

    // One byte over: refused, naming the paged form, and nothing partial.
    let error = call(json!({}), size - 1).unwrap_err();
    assert_eq!(error.code, fusiform_protocol::CODE_BAD_REQUEST);
    assert!(
        error.message.contains("\"paged\": true"),
        "{}",
        error.message
    );

    // A provider-scoped read is never checked: paging does not apply to it.
    let provider = whole
        .models
        .keys()
        .next()
        .unwrap()
        .split_once('/')
        .unwrap()
        .0
        .to_string();
    assert!(call(json!({"provider_id": provider}), 1).is_ok());

    // A paged read is bounded by its page budget instead, so the frame limit
    // never refuses it.
    assert!(call(json!({"paged": true}), 1).is_ok());
}

fn cached_get(
    store: &CatalogStore,
    cache: &Mutex<Option<OversizedCatalog>>,
    args: Value,
    limit: usize,
) -> Result<CatalogGetResponse, RouteError> {
    serve_catalog_get_with_cache(
        store,
        &serde_json::to_vec(&args).unwrap(),
        CATALOG_PAGE_BYTES,
        limit,
        cache,
    )
}

fn render_count() -> usize {
    CATALOG_RENDER_COUNT.with(|count| count.get())
}

#[test]
fn repeated_oversized_catalog_refusal_skips_rendering() {
    let (store, _dir) = fixture();
    let cache = Mutex::new(None);
    let before = render_count();
    let first = cached_get(&store, &cache, json!({}), 1).unwrap_err();
    assert_eq!(render_count(), before + 1);
    let second = cached_get(&store, &cache, json!({"source":"models.dev"}), 1).unwrap_err();
    assert_eq!(second.code, first.code);
    assert_eq!(second.message.as_bytes(), first.message.as_bytes());
    assert_eq!(render_count(), before + 1, "a retry must not render again");

    let full = cached_get(&store, &cache, json!({}), usize::MAX).unwrap();
    let size = serde_json::to_vec(&full).unwrap().len();
    assert_eq!(first.code, fusiform_protocol::CODE_BAD_REQUEST);
    assert_eq!(
        first.message,
        format!(
            "the whole catalog is {size} bytes, over the 1-byte reply \
             limit; read it in pages with \"paged\": true and follow \
             next_page_token, or name a provider_id"
        )
    );

    let prefixes = json!({"fact_prefixes":["rate.","limit."]});
    cached_get(&store, &cache, prefixes, 1).unwrap_err();
    let before = render_count();
    let equivalent = json!({"fact_prefixes":["limit.","rate.","rate."]});
    cached_get(&store, &cache, equivalent, 1).unwrap_err();
    assert_eq!(render_count(), before);
}

#[test]
fn different_whole_catalog_filters_are_measured_separately() {
    let (store, _dir) = fixture();
    for different in [
        json!({"fact_prefixes":["rate."]}),
        json!({"include_retired":true}),
        json!({"at_ms":1000}),
    ] {
        let cache = Mutex::new(None);
        cached_get(&store, &cache, json!({}), 1).unwrap_err();
        let before = render_count();
        cached_get(&store, &cache, different, 1).unwrap_err();
        assert_eq!(render_count(), before + 1);
    }
    let cache = Mutex::new(None);
    cached_get(&store, &cache, json!({"at_ms":1000}), 1).unwrap_err();
    let before = render_count();
    cached_get(&store, &cache, json!({"at_ms":2000}), 1).unwrap_err();
    assert_eq!(render_count(), before + 1);
}

#[test]
fn version_changes_remeasure_current_and_point_in_time_refusals() {
    let (store, _dir) = fixture();
    for args in [json!({}), json!({"at_ms":1000})] {
        let cache = Mutex::new(None);
        cached_get(&store, &cache, args.clone(), 1).unwrap_err();
        let version = store.catalog_version().unwrap();
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: "new".into(),
                model_id: format!("m{version}"),
                fact_key: FactKey::existence(),
                value_json: r#""present""#.into(),
                boundary_at: Timestamp(1000),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            }])
            .unwrap();
        let obs = observation(&store, 9000);
        store.advance_catalog_version(obs, Timestamp(9000)).unwrap();
        assert!(store.catalog_version().unwrap() > version);
        let before = render_count();
        cached_get(&store, &cache, args, 1).unwrap_err();
        assert_eq!(render_count(), before + 1);
    }
}

#[test]
fn corrections_remeasure_refusals_even_without_a_version_change() {
    let (store, _dir) = fixture();
    for (i, args) in [json!({}), json!({"at_ms":1500})].into_iter().enumerate() {
        let cache = Mutex::new(None);
        cached_get(&store, &cache, args.clone(), 1).unwrap_err();
        let version = store.catalog_version().unwrap();
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: format!("p{i:02}"),
                model_id: "m".into(),
                fact_key: FactKey::rate(TokenClass::Input),
                value_json: r#"{"state":"stated_zero"}"#.into(),
                boundary_at: Timestamp(9000),
                boundary_kind: BoundaryKind::Corrected(Correction {
                    fields: vec![FieldId::Rate {
                        class: TokenClass::Input,
                    }],
                    affected_from: Timestamp(1000),
                    affected_until: Timestamp(8000),
                    reason: "synthetic correction without a public version change".into(),
                }),
                observation_id: None,
            }])
            .unwrap();
        assert_eq!(store.catalog_version().unwrap(), version);
        let before = render_count();
        let refreshed = cached_get(&store, &cache, args.clone(), 1).unwrap_err();
        assert_eq!(render_count(), before + 1);
        let uncached = cached_get(&store, &Mutex::new(None), args, 1).unwrap_err();
        assert_eq!(refreshed.message, uncached.message);
    }
}

#[test]
fn fitting_catalogs_and_other_read_forms_are_never_cached_as_refusals() {
    let (store, _dir) = fixture();
    let cache = Mutex::new(None);
    let args = json!({"at_ms":1000});
    let full = cached_get(&store, &cache, args.clone(), usize::MAX).unwrap();
    assert!(cache.lock().unwrap().is_none());
    let bytes = serde_json::to_vec(&full).unwrap();
    cached_get(&store, &cache, args.clone(), bytes.len() - 1).unwrap_err();
    let before = render_count();
    for _ in 0..2 {
        let fits = cached_get(&store, &cache, args.clone(), bytes.len()).unwrap();
        assert_eq!(serde_json::to_vec(&fits).unwrap(), bytes);
    }
    assert_eq!(render_count(), before + 2);

    let filtered = json!({"at_ms":1000,"fact_prefixes":[]});
    let filtered_size =
        serde_json::to_vec(&cached_get(&store, &cache, filtered.clone(), usize::MAX).unwrap())
            .unwrap()
            .len();
    assert!(filtered_size < bytes.len() - 1);
    cached_get(&store, &cache, filtered, bytes.len() - 1).unwrap();
    assert!(cached_get(&store, &cache, json!({"provider_id":"p00"}), 1).is_ok());
    assert!(cached_get(&store, &cache, json!({"paged":true}), 1).is_ok());
    let invalid = cached_get(&store, &cache, json!({"auth_method":"apikey"}), 1).unwrap_err();
    assert_eq!(invalid.message, "auth_method requires provider_id");
}

#[test]
fn oversized_refusals_do_not_cross_requested_projections() {
    let (store, _dir) = fixture();
    let cache = Mutex::new(None);
    let narrow = json!({"fact_prefixes": ["quality.elo"]});
    let wide =
        json!({"fact_prefixes": ["quality.elo", "model.canonical_id", "model.type", "existence"]});
    let read = |args, limit| cached_get(&store, &cache, args, limit);
    let limit = compact_size(&read(narrow.clone(), usize::MAX).unwrap()).unwrap();
    assert!(compact_size(&read(wide.clone(), usize::MAX).unwrap()).unwrap() > limit);
    assert!(read(narrow.clone(), limit).is_ok(), "narrow control");
    let error = read(wide, limit).unwrap_err();
    assert_eq!(error.code, "bad_request");
    assert!(error.message.contains("reply limit"));
    assert!(
        read(narrow, limit).is_ok(),
        "the small response must still fit after the broad projection exceeds the limit"
    );
}

#[test]
fn oversized_refusals_do_not_cross_store_instances() {
    let (store, _dir) = fixture();
    let cache = Mutex::new(None);
    cached_get(&store, &cache, json!({}), 1).unwrap_err();
    let (other, _other_dir) = fixture();
    assert_eq!(
        store.catalog_version().unwrap(),
        other.catalog_version().unwrap()
    );
    let before = render_count();
    cached_get(&other, &cache, json!({}), 1).unwrap_err();
    assert_eq!(render_count(), before + 1);
}

#[test]
fn historical_coverage_is_checked_even_when_a_refusal_is_cached() {
    let (store, _dir) = empty_store();
    let cache = Mutex::new(None);
    let args = json!({"at_ms":500});
    cached_get(&store, &cache, args.clone(), 1).unwrap_err();
    let version = store.catalog_version().unwrap();
    observation(&store, 1000);
    assert_eq!(store.catalog_version().unwrap(), version);
    let before = render_count();
    let error = cached_get(&store, &cache, args, 1).unwrap_err();
    assert_eq!(error.code, fusiform_protocol::CODE_NO_COVERAGE);
    assert_eq!(render_count(), before);
}

#[test]
fn invalid_paging_requests_are_bad_requests() {
    let (store, _dir) = fixture();
    for args in [
        json!({"page_token":"v1:8000:5000:p00"}),
        json!({"paged":true,"provider_id":"p00"}),
        json!({"paged":true,"model_id":"m"}),
        json!({"paged":true,"auth_method":"apikey"}),
    ] {
        let error = serve_catalog_get(&store, &serde_json::to_vec(&args).unwrap()).unwrap_err();
        assert_eq!(error.code, fusiform_protocol::CODE_BAD_REQUEST);
    }
    for token in [
        "",
        "p00",
        "v2:8000:5000:p00",
        "v1:abc:5000:p00",
        "v1:8000:05000:p00",
        "v1:8000:5000:",
        "v1:8000:5000",
        "v1:9223372036854775808:5000:p00",
    ] {
        let error = serve_catalog_get(
            &store,
            &serde_json::to_vec(&json!({"paged":true,"page_token":token})).unwrap(),
        )
        .unwrap_err();
        assert_eq!(error.code, fusiform_protocol::CODE_BAD_REQUEST, "{token}");
    }
    assert_eq!(
        parse_page_token("v1:8000:5000:provider:with:colons")
            .unwrap()
            .provider,
        "provider:with:colons"
    );
}

#[test]
fn embedded_seed_paging_measurement_and_unpaged_compatibility() {
    let (store, _dir) = empty_store();
    crate::seed::seed_if_empty(&store).unwrap();
    // The unpaged baseline is read with no frame limit, so the pages below can
    // be compared with the whole catalog.
    let unlimited = |args: Value| {
        serve_catalog_get_with_limits(
            &store,
            &serde_json::to_vec(&args).unwrap(),
            CATALOG_PAGE_BYTES,
            usize::MAX,
        )
        .unwrap()
    };
    let full = unlimited(json!({}));
    let full_bytes = serde_json::to_vec(&full).unwrap();
    assert!(
        full_bytes.len() > REPLY_FRAME_LIMIT_BYTES,
        "control: the seed catalog is over the reply frame limit, so the \
         refusal below is exercised by real data"
    );
    // At the real limit the same unpaged read is refused, naming paging.
    let error = serve_catalog_get_with_budget(&store, b"{}", CATALOG_PAGE_BYTES).unwrap_err();
    assert_eq!(error.code, fusiform_protocol::CODE_BAD_REQUEST);
    assert!(
        error.message.contains("\"paged\": true"),
        "{}",
        error.message
    );
    let explicit = unlimited(json!({"paged":false}));
    let mut expected = full.clone();
    expected.resolved_at_ms = explicit.resolved_at_ms;
    assert_eq!(
        serde_json::to_vec(&expected).unwrap(),
        serde_json::to_vec(&explicit).unwrap()
    );
    let mut args = json!({"paged":true});
    let mut models = BTreeMap::new();
    let mut pages = 0;
    let mut largest = 0;
    let mut resolved = None;
    loop {
        let page = get(&store, args.clone(), CATALOG_PAGE_BYTES);
        let size = serde_json::to_vec(&page).unwrap().len();
        assert!(size <= CATALOG_PAGE_BYTES);
        assert_eq!(
            *resolved.get_or_insert(page.resolved_at_ms),
            page.resolved_at_ms
        );
        largest = largest.max(size);
        pages += 1;
        models.extend(page.models);
        match page.next_page_token {
            Some(token) => args["page_token"] = token.into(),
            None => break,
        }
    }
    assert_eq!(models, full.models);
    assert!(pages >= 2);
    println!(
        "embedded seed: unpaged={} bytes, pages={pages}, largest={largest} bytes",
        full_bytes.len()
    );
}

// Retained only as an independent compatibility oracle: this is the previous
// candidate-by-candidate algorithm, not the production size-accounting path.
fn candidate_reference_page(
    response: CatalogGetResponse,
    cursor: Option<&PageCursor>,
    budget: usize,
    dated: bool,
) -> CatalogGetResponse {
    let mut providers: BTreeSet<String> = response
        .models
        .keys()
        .chain(response.withheld.iter().map(|row| &row.model))
        .chain(response.curated.iter().map(|row| &row.model))
        .chain(response.retired.iter().map(|row| &row.model))
        .chain(response.aliased.iter().map(|row| &row.model))
        .chain(response.billing_rules.iter().map(|row| &row.model))
        .chain(response.canonical_links.iter().map(|row| &row.model))
        .chain(response.speed_twins.iter().map(|row| &row.model))
        .chain(response.fact_overrides.iter().map(|row| &row.model))
        .map(|model| model_provider(model).to_owned())
        .chain(response.uncertain.iter().map(|row| row.provider_id.clone()))
        .chain(
            response
                .wire_corrections
                .iter()
                .map(|row| row.provider.clone()),
        )
        .collect();
    if let Some(cursor) = cursor {
        providers.retain(|provider| provider > &cursor.provider);
    }
    let mut selected = BTreeSet::new();
    let mut page = response.clone();
    scope_page(&mut page, &selected);
    for (index, provider) in providers.iter().enumerate() {
        selected.insert(provider.clone());
        let mut candidate = response.clone();
        scope_page(&mut candidate, &selected);
        candidate.next_page_token = (index + 1 < providers.len()).then(|| {
            page_token(
                dated,
                response.catalog_version,
                response.resolved_at_ms,
                provider,
            )
        });
        let size = serde_json::to_vec(&candidate).unwrap().len();
        if size > budget && selected.len() > 1 {
            break;
        }
        page = candidate;
        if size > budget {
            break;
        }
    }
    page
}

#[test]
fn linear_packing_matches_candidate_reference_boundaries() {
    let (store, _dir) = fixture();
    for args in [
        json!({}),
        json!({"at_ms":5000}),
        json!({"at_ms":5000,"fact_prefixes":["rate.input"]}),
    ] {
        let dated = args.get("at_ms").is_some();
        let mut full = get(&store, args, usize::MAX);
        // JSON escaping changes byte counts in both entry keys and page tokens.
        full.models.insert(
            "provider:\"\\μ/m".into(),
            BTreeMap::from([("model.family".into(), json!("escaped\"\\value\nμ"))]),
        );
        for model in ["p00/m", "z-canonical-only/m"] {
            full.canonical_links
                .push(fusiform_protocol::CanonicalLinkWire {
                    model: model.into(),
                    canonical_id: "lab/model".into(),
                    source_ref: "https://example.com/library/model".into(),
                    quote: "A quoted identity with escaping: \"model\".".into(),
                    lab_source_ref: "https://models.dev/models.json".into(),
                    lab_quote: r#"{"id":"lab/model","name":"Model"}"#.into(),
                    review_by_ms: 1_797_552_000_000,
                });
        }
        assert!(full
            .wire_corrections
            .is_sorted_by(|left, right| left.provider <= right.provider));
        for provider in ["p00", "z-wire-only"] {
            let row = crate::wire_corrections::corrections()
                .values()
                .next()
                .unwrap();
            let index = full
                .wire_corrections
                .partition_point(|row| row.provider.as_str() <= provider);
            full.wire_corrections.insert(
                index,
                fusiform_protocol::WireCorrectionWire {
                    provider: provider.into(),
                    model: "m".into(),
                    field: "wire.api".into(),
                    withheld: true,
                    source_ref: row.source_ref.clone(),
                    established_by: row.established_by.clone(),
                    established_at_ms: row.established_at_ms,
                    review_by_ms: row.review_by_ms,
                    notes: Some("not routed".into()),
                },
            );
        }
        for model in ["p00/m", "z-speed-only/m"] {
            full.speed_twins.push(fusiform_protocol::SpeedTwinWire {
                model: model.into(),
                twin: format!("{model}-fast"),
                mode: fusiform_protocol::ServiceTier::Fast,
                label: "Highspeed".into(),
                source_ref: "https://example.com/speed".into(),
                review_by_ms: 1_799_884_800_000,
            });
        }
        for model in ["p00/m", "z-override-only/m"] {
            let row = crate::fact_overrides::overrides().values().next().unwrap();
            full.fact_overrides
                .push(fusiform_protocol::FactOverrideWire {
                    model: model.into(),
                    provider_id: row.provider_id.clone(),
                    model_id: row.model_id.clone(),
                    fact_key: row.fact_key.clone(),
                    value: row.value.clone(),
                    replaces: row.replaces.clone(),
                    reason: "An escaped \"reason\" μ".into(),
                    source_ref: row.source_ref.clone(),
                    quote: row.quote.clone(),
                    notes: row.notes.clone(),
                    established_by: row.established_by.clone(),
                    established_at_ms: row.established_at_ms,
                    review_by_ms: row.review_by_ms,
                });
        }
        let all: BTreeSet<_> = full
            .models
            .keys()
            .map(|m| model_provider(m).to_owned())
            .chain(
                full.withheld
                    .iter()
                    .map(|row| model_provider(&row.model).to_owned()),
            )
            .chain(
                full.canonical_links
                    .iter()
                    .map(|row| model_provider(&row.model).to_owned()),
            )
            .chain(full.wire_corrections.iter().map(|row| row.provider.clone()))
            .chain(
                full.speed_twins
                    .iter()
                    .map(|row| model_provider(&row.model).to_owned()),
            )
            .chain(
                full.fact_overrides
                    .iter()
                    .map(|row| model_provider(&row.model).to_owned()),
            )
            .collect();
        let mut budgets = BTreeSet::from([1, 2600, 4096]);
        let mut selected = BTreeSet::new();
        for (index, provider) in all.iter().enumerate() {
            selected.insert(provider.clone());
            let mut candidate = full.clone();
            scope_page(&mut candidate, &selected);
            candidate.next_page_token = (index + 1 < all.len())
                .then(|| page_token(dated, full.catalog_version, full.resolved_at_ms, provider));
            let size = serde_json::to_vec(&candidate).unwrap().len();
            budgets.extend([size - 1, size, size + 1]);
        }
        let mut multi_page = false;
        for budget in budgets {
            let mut cursor = None;
            let mut page_count = 0;
            loop {
                let expected =
                    candidate_reference_page(full.clone(), cursor.as_ref(), budget, dated);
                let actual = page_catalog(full.clone(), cursor.as_ref(), budget, dated).unwrap();
                assert_eq!(
                    actual.models.keys().collect::<Vec<_>>(),
                    expected.models.keys().collect::<Vec<_>>(),
                    "budget {budget}, page {page_count}"
                );
                assert_eq!(
                    actual.next_page_token, expected.next_page_token,
                    "budget {budget}, page {page_count}"
                );
                assert_eq!(
                    actual.canonical_links, expected.canonical_links,
                    "canonical disclosures at budget {budget}, page {page_count}"
                );
                assert_eq!(actual.wire_corrections, expected.wire_corrections);
                assert_eq!(
                    actual.fact_overrides, expected.fact_overrides,
                    "override disclosures at budget {budget}, page {page_count}"
                );
                page_count += 1;
                match actual.next_page_token {
                    Some(token) => cursor = Some(parse_page_token(&token).unwrap()),
                    None => break,
                }
            }
            multi_page |= page_count > 1;
        }
        assert!(
            multi_page,
            "reference comparison must cross page boundaries"
        );
    }
}
