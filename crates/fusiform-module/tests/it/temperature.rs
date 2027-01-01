use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::normalize::normalize_models_dev;
use fusiform_core::{BoundaryKind, ObservationOutcome, SourceId, Timestamp};
use fusiform_module::route::{serve_catalog_get, serve_history};
use fusiform_store::ingest::plan_ingest;
use fusiform_store::{CatalogStore, NewObservation};
use serde_json::{json, Value};

const ESTABLISHED: i64 = 1794441600000;

#[test]
fn temperature_corrections_cover_exactly_the_seed_google_gemini_36_and_newer_rows() {
    let rows: Vec<_> = fusiform_module::fact_overrides::overrides()
        .values()
        .filter(|row| row.fact_key == "capability.temperature")
        .collect();
    assert_eq!(rows.len(), 5);
    let seed: Value =
        serde_json::from_str(include_str!("../../data/models-dev-seed.json")).unwrap();
    let ids = [
        "gemini-3.6-flash",
        "gemini-3.7-flash",
        "gemini-3.8-flash",
        "gemini-4-argon",
        "gemini-4-carbon",
    ];
    for id in ids {
        let row = rows
            .iter()
            .find(|row| row.provider_id == "google" && row.model_id == id)
            .unwrap();
        assert_eq!(row.replaces, true);
        assert_eq!(row.value, false);
        assert_eq!(
            seed["google"]["models"][id]["capabilities"]["temperature"],
            true
        );
    }
    let upstream = json!({"google":{"models":ids.into_iter().map(|id| (id.to_string(), model(Some(true)))).collect::<serde_json::Map<_, _>>()}});
    let (store, _dir) = store(upstream);
    for id in ids {
        let response = get(&store, json!({"provider_id":"google","model_id":id}));
        let facts = &response["models"][format!("google/{id}")];
        assert_eq!(facts["capability.temperature"], false);
        assert!(facts.get("limit.temperature_min").is_none());
    }
}

pub(super) fn store(document: Value) -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = super::store_fixture::open_with_curation(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into(),
        },
    })
    .unwrap();
    store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(1_000),
            outcome: ObservationOutcome::Seeded,
            normalized_hash: Some("temperature".into()),
            raw_hash: Some("temperature".into()),
            etag: None,
            duration_ms: None,
            detail: None,
        })
        .unwrap();
    ingest(&store, document, 1_000);
    (store, dir)
}

fn ingest(store: &CatalogStore, document: Value, at: i64) {
    let catalog = normalize_models_dev(&serde_json::to_vec(&document).unwrap())
        .unwrap()
        .catalog;
    let plan = plan_ingest(store, &catalog, Timestamp(at), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
}

fn get(store: &CatalogStore, args: Value) -> Value {
    serde_json::to_value(serve_catalog_get(store, &serde_json::to_vec(&args).unwrap()).unwrap())
        .unwrap()
}

fn model(temperature: Option<bool>) -> Value {
    let mut row = json!({"type": "chat", "api": {}, "capabilities": {}});
    if let Some(temperature) = temperature {
        row["capabilities"]["temperature"] = json!(temperature);
    }
    row
}

#[test]
fn temperature_published_boolean_reaches_wire_and_absence_stays_unknown() {
    let (store, _dir) = store(json!({"acme":{"models":{
        "unknown":model(None), "supported":model(Some(true)), "unsupported":model(Some(false))
    }}}));
    let response = get(
        &store,
        json!({"provider_id":"acme", "fact_prefixes":["capability.temperature"]}),
    );
    assert_eq!(
        response["models"]["acme/supported"]["capability.temperature"],
        true
    );
    assert_eq!(
        response["models"]["acme/unsupported"]["capability.temperature"],
        false
    );
    assert!(response["models"]
        .as_object()
        .unwrap()
        .values()
        .all(|facts| facts.get("capability.temperature") != Some(&Value::Null)));
    assert!(response["models"]
        .get("acme/unknown")
        .is_none_or(|facts| facts.get("capability.temperature").is_none()));
}

/// Prices are left out: a withdrawn one says that no rate is published any more.
#[test]
fn facts_that_upstream_withdrew_are_served_like_those_it_never_stated() {
    let mut first = json!({"acme":{"name":"Acme", "models":{"m":{
        "type":"chat", "name":"M", "family":"f", "canonical_id":"acme/m", "status":"beta",
        "release_date":"2026-01-02", "open_weights":true,
        "limit":{"context":1000, "output":100},
        "modalities":{"input":["text", "image"], "output":["text"]},
        "api":{"interactions":{"base_url":"https://example.test/v1", "sdk":{"aisdk":"@ai-sdk/google"}}},
        "capabilities":{"reasoning":{"supported":true, "effort":["low"]}, "tools":{"supported":true},
            "structured_output":true, "temperature":true}
    }}}});
    // In a provider of its own: all rows of a provider share its `provider.name`.
    let nothing = || json!({"models":{"m":model(None)}});
    first["quiet"] = nothing();
    let (store, _dir) = store(first.clone());
    let card = |provider: &str, at: Option<i64>| {
        let mut args = json!({"provider_id":provider, "model_id":"m"});
        if let Some(at) = at {
            args["at_ms"] = json!(at);
        }
        get(&store, args)["models"][format!("{provider}/m")].clone()
    };
    let stated = card("acme", None);
    for key in ["model.name", "provider.name", "wire.shape", "wire.family"] {
        assert!(
            stated[key].is_string() || stated[key].is_object(),
            "{key}: {stated}"
        );
    }
    assert_eq!(stated["capability.temperature"], true);

    ingest(&store, json!({"acme":nothing(), "quiet":nothing()}), 2_000);
    for at in [None, Some(2_000)] {
        let withdrawn = card("acme", at);
        assert_eq!(withdrawn, card("quiet", at), "{at:?}");
        assert_eq!(withdrawn.get("limit.context"), Some(&Value::Null));
    }
    assert_eq!(card("acme", Some(1_999))["capability.temperature"], true);
    let narrow = json!({"provider_id":"acme", "fact_prefixes":["capability.temperature"]});
    assert_eq!(get(&store, narrow)["models"], json!({}));
    let history = json!({"provider_id":"acme", "model_id":"m",
        "fact_key":"capability.temperature", "served":true});
    let history = serve_history(&store, history.to_string().as_bytes()).unwrap();
    let history = serde_json::to_value(history).unwrap();
    let eras = history["eras"].as_array().unwrap();
    assert_eq!(eras.len(), 2);
    assert_eq!(
        eras[1]["value"],
        Value::Null,
        "the withdrawal stays recorded"
    );
    let last = history["served"].as_array().unwrap().last().unwrap();
    assert_eq!(
        (&last["from_ms"], &last["state"]),
        (&json!(2_000), &json!("absent"))
    );

    ingest(&store, first, 3_000);
    assert_eq!(card("acme", None), stated);
}

#[test]
fn temperature_ranges_are_current_first_party_and_guarded_before_prefix_filtering() {
    let (store, _dir) = store(json!({
        "openai":{"models":{"gpt-4.1":model(Some(true)), "unknown":model(None), "none":model(Some(false))}},
        "gateway":{"models":{"gpt-4.1":model(Some(true))}}
    }));
    for prefixes in [json!(["limit."]), json!(["limit.temperature_"])] {
        let response = get(&store, json!({"fact_prefixes":prefixes}));
        assert_eq!(
            response["models"]["openai/gpt-4.1"]["limit.temperature_min"],
            0
        );
        assert_eq!(
            response["models"]["openai/gpt-4.1"]["limit.temperature_max"],
            2
        );
        assert_eq!(
            response["models"]["openai/unknown"]["limit.temperature_max"],
            2
        );
        for id in ["openai/none", "gateway/gpt-4.1"] {
            assert!(response["models"][id]
                .get("limit.temperature_max")
                .is_none());
        }
    }
    let historical = get(
        &store,
        json!({"provider_id":"openai","model_id":"gpt-4.1","at_ms":1_000}),
    );
    assert!(historical["models"]["openai/gpt-4.1"]
        .get("limit.temperature_max")
        .is_none());
}

#[test]
fn temperature_google_correction_is_dated_and_stops_when_upstream_moves() {
    let document =
        |temperature| json!({"google":{"models":{"gemini-4-carbon":model(Some(temperature))}}});
    // The instant the override file gives the Carbon correction.
    const CORRECTED: i64 = 1_798_761_600_000;
    let (store, _dir) = store(document(true));
    fusiform_module::fact_overrides::apply_to_store(
        &store,
        fusiform_module::fact_overrides::overrides(),
        CORRECTED,
    )
    .unwrap();
    let args = json!({"provider_id":"google","model_id":"gemini-4-carbon"});
    let current = get(&store, args.clone());
    assert_eq!(
        current["models"]["google/gemini-4-carbon"]["capability.temperature"],
        false
    );
    assert!(current["models"]["google/gemini-4-carbon"]
        .get("limit.temperature_max")
        .is_none());
    assert!(current["fact_overrides"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["fact_key"] == "capability.temperature"));
    let mut historical = args.clone();
    historical["at_ms"] = json!(CORRECTED - 1);
    assert_eq!(
        get(&store, historical.clone())["models"]["google/gemini-4-carbon"]
            ["capability.temperature"],
        true
    );
    historical["at_ms"] = json!(CORRECTED);
    assert_eq!(
        get(&store, historical.clone())["models"]["google/gemini-4-carbon"]
            ["capability.temperature"],
        false
    );
    ingest(&store, document(false), CORRECTED + 1);
    historical["at_ms"] = json!(CORRECTED + 1);
    for response in [get(&store, args), get(&store, historical)] {
        assert!(!response["fact_overrides"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| row["fact_key"] == "capability.temperature"));
    }
}

#[test]
fn temperature_aliases_inherit_only_safe_false_and_never_ranges() {
    let (store, _dir) = store(json!({
        "anthropic":{"models":{"claude-sonnet-5-5":model(Some(false)), "claude-opus-5-5":model(Some(false))}},
        "google":{"models":{"gemini-4-carbon":model(Some(true)), "gemini-4-argon":model(Some(true)), "gemini-4-hydrogen":model(Some(true))}}
    }));
    for alias in [
        "antigravity-claude-sonnet-5-5",
        "antigravity-claude-opus-5-5",
        "antigravity-gemini-4-carbon",
    ] {
        let response = get(&store, json!({"provider_id":"google","model_id":alias}));
        let facts = &response["models"][format!("google/{alias}")];
        assert_eq!(facts["capability.temperature"], false, "{alias}");
        assert!(facts.get("limit.temperature_max").is_none());
    }
    let target = get(
        &store,
        json!({"provider_id":"google","model_id":"gemini-4-hydrogen"}),
    );
    assert_eq!(
        target["models"]["google/gemini-4-hydrogen"]["capability.temperature"],
        true
    );
    let response = get(
        &store,
        json!({"provider_id":"google","model_id":"antigravity-gemini-4-hydrogen"}),
    );
    let facts = response["models"]["google/antigravity-gemini-4-hydrogen"]
        .as_object()
        .expect("the alias must serve the target");
    assert!(facts.get("capability.temperature").is_none());
    assert!(facts.get("limit.temperature_max").is_none());
}
