//! `rate.input_audio`, served only where a provider's own pricing page bills
//! audio input per token.
//!
//! The test rows come from the embedded seed, with a synthetic control.
//! The store is first seeded without the
//! input-audio evidence (what a store written before this fact existed
//! holds), then a poll is ingested with the shipped evidence, which is what
//! the first poll after deploying this change does.

use std::collections::{BTreeMap, BTreeSet};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{
    normalize_models_dev, normalize_models_dev_with, BoundaryKind, ObservationOutcome, SourceId,
    Timestamp,
};
use fusiform_module::route::{serve_tool_call, ToolResponse};
use fusiform_store::ingest::{catalog_digest, plan_ingest};
use fusiform_store::{CatalogStore, NewObservation};

const SEED: &str = include_str!("../../data/models-dev-seed.json");

/// Rows cut from the embedded seed: evidenced Google rows (including alias
/// targets) and reseller rows that publish the same price but have no evidence.
const ROWS: &[(&str, &str)] = &[
    ("google", "gemini-3.8-flash"),
    ("google", "gemini-4-argon"),
    ("google", "gemini-4-hydrogen"),
    ("ofox", "google/gemini-3.8-flash"),
    ("aihubmix", "gemini-3.8-flash"),
    ("google-vertex", "gemini-3.8-flash"),
    ("openai", "gpt-realtime-2.1"),
];

const SEEDED_AT: i64 = 1_000;
const POLLED_AT: i64 = 5_000;

fn doc(with_audio: bool) -> String {
    let seed: serde_json::Value = serde_json::from_str(SEED).unwrap();
    let mut out = serde_json::Map::new();
    for (provider, model) in ROWS {
        let mut row = seed[provider]["models"][model].clone();
        assert!(
            row.is_object(),
            "{provider}/{model} must be in the embedded seed"
        );
        let cost = row["cost"].as_object_mut().unwrap();
        if !with_audio {
            assert!(cost.remove("audio").is_some());
        }
        out.entry(provider.to_string())
            .or_insert_with(|| serde_json::json!({"id": provider, "models": {}}))["models"]
            [model] = row;
    }
    out.get_mut("openai").unwrap()["models"]["future-audio-model"] = serde_json::json!({
        "name":"Control", "type":"realtime", "api":{}, "capabilities":{},
        "cost":{"text":{"input":{"price":4}}}
    });
    if with_audio {
        out.get_mut("openai").unwrap()["models"]["future-audio-model"]["cost"]["audio"] =
            serde_json::json!({"input":{"price":32}});
    }
    serde_json::Value::Object(out).to_string()
}

fn observe(store: &CatalogStore, at: i64, outcome: ObservationOutcome) -> i64 {
    store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(at),
            outcome,
            normalized_hash: Some(format!("h{at}")),
            raw_hash: Some(format!("r{at}")),
            etag: None,
            duration_ms: Some(10),
            detail: None,
        })
        .unwrap()
}

/// A store seeded before the fact existed, then polled with the evidence.
fn store() -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = super::store_fixture::open_with_curation(&StorageDescriptor {
        module_id: "fusiform".to_string(),
        storage_namespace: "default".to_string(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().to_string(),
        },
    })
    .unwrap();
    observe(&store, SEEDED_AT, ObservationOutcome::Seeded);
    let before = fusiform_core::normalize_models_dev(doc(false).as_bytes())
        .unwrap()
        .catalog;
    let plan = plan_ingest(
        &store,
        &before,
        Timestamp(SEEDED_AT),
        BoundaryKind::Seed,
        None,
    )
    .unwrap();
    store.append_eras(&plan.eras).unwrap();

    let id = observe(
        &store,
        POLLED_AT,
        ObservationOutcome::Changed { snapshot_seq: 1 },
    );
    let evidence = fusiform_module::input_audio::evidence()
        .with_input_audio_model("openai", "gpt-realtime-2.1");
    let after = fusiform_core::normalize_models_dev_v2_with(doc(true).as_bytes(), &evidence)
        .unwrap()
        .catalog;
    let plan = plan_ingest(
        &store,
        &after,
        Timestamp(POLLED_AT),
        BoundaryKind::Observed,
        Some(id),
    )
    .unwrap();
    store.append_eras(&plan.eras).unwrap();
    (store, dir)
}

fn read(store: &CatalogStore, args: serde_json::Value) -> serde_json::Value {
    let body = serde_json::json!({"name": "catalog.get", "arguments": args}).to_string();
    match serve_tool_call(store, body.as_bytes()).expect("must serve") {
        ToolResponse::Catalog(c) => serde_json::to_value(c).unwrap(),
        other => panic!("expected a catalog, got {other:?}"),
    }
}

pub(super) fn current_audio_response() -> serde_json::Value {
    let (store, _dir) = store();
    read(&store, serde_json::json!({"provider_id": "google"}))
}

#[test]
fn astra_serves_its_sourced_audio_input_rates_and_conversion() {
    use serde_json::json;

    let (store, _dir) = super::media_catalog::v2_seed_store(&[
        ("openai", "gpt-6.3-astra"),
        ("openai", "gpt-realtime-2.1"),
    ]);
    let response = read(&store, json!({"provider_id": "openai"}));
    let astra = &response["models"]["openai/gpt-6.3-astra"];
    let price = |units: u64| {
        json!({"state": "priced", "units": units, "exponent": 9, "currency": "USD",
            "unit_provenance": {"kind": "assumed_by_policy", "policy": "models-dev-usd-v1"}})
    };
    assert_eq!(
        json!([
            astra["rate.input_audio"],
            astra["rate.cached_input_audio"],
            astra["limit.audio_tokens_per_second"],
        ]),
        json!([price(8_000_000_000), price(400_000_000), 20]),
    );
    let realtime = &response["models"]["openai/gpt-realtime-2.1"];
    assert_eq!(realtime["rate.input_audio"], price(32_000_000_000));
    assert!(realtime.get("limit.audio_tokens_per_second").is_none());

    let conversion = read(
        &store,
        json!({"provider_id": "openai", "fact_prefixes": ["limit.audio_tokens_per_second"]}),
    );
    assert_eq!(
        conversion["models"]["openai/gpt-6.3-astra"],
        json!({"limit.audio_tokens_per_second": 20}),
    );
    assert_eq!(conversion["fact_overrides"].as_array().unwrap().len(), 1);
    assert_eq!(
        conversion["fact_overrides"][0]["fact_key"],
        "limit.audio_tokens_per_second"
    );

    // Older stores may not have ingested the cached audio rate yet.
    let mut facts = BTreeMap::new();
    let cached = "rate.cached_input_audio";
    let additions = fusiform_module::fact_overrides::apply(
        "openai",
        "gpt-6.3-astra",
        &mut facts,
        Some(&vec![cached.into()]),
        &[],
    );
    assert_eq!(additions.len(), 1);
    let mut stated = price(400_000_000);
    stated["unit_provenance"] = json!({"kind": "stated"});
    assert_eq!(facts[cached], stated);
}

#[test]
fn realtime_audio_input_is_ingested_only_for_the_documented_model() {
    const MODEL: &str = "gpt-realtime-2.1";
    let (store, _dir) = store();
    let before = rates(&store, "openai", MODEL, Some(POLLED_AT - 1));
    assert!(before.get("rate.input_audio").is_none());
    for at in [None, Some(POLLED_AT), Some(POLLED_AT + 1)] {
        let facts = rates(&store, "openai", MODEL, at);
        let audio = &facts["rate.input_audio"];
        assert_eq!(audio["state"], "priced");
        assert_eq!(audio["units"], 32_000_000_000i64);
        assert_eq!(audio["exponent"], 9);
        assert_eq!(audio["currency"], "USD");
        assert_eq!(
            audio["unit_provenance"],
            facts["rate.input"]["unit_provenance"]
        );
        assert_eq!(facts["rate.cache_read"]["units"], 400_000_000);
    }
    let history = store
        .fact_history(
            fusiform_core::SourceId::ModelsDev,
            "openai",
            MODEL,
            &fusiform_store::FactKey::from_stored("rate.input_audio".into()),
        )
        .unwrap();
    assert_eq!(history.len(), 1);
    let control = rates(&store, "openai", "future-audio-model", None);
    assert_eq!(control["rate.input"]["units"], 4_000_000_000i64);
    assert_unknown_audio_charge_basis(&control);
}

fn assert_unknown_audio_charge_basis(facts: &serde_json::Value) {
    assert_eq!(
        facts["rate.input_audio"],
        serde_json::json!({"state":"unpriced", "reason":"unknown_charge_basis"}),
        "no audio amount may be served without charge-unit evidence: {facts}"
    );
}

fn rates(
    store: &CatalogStore,
    provider: &str,
    model: &str,
    at_ms: Option<i64>,
) -> serde_json::Value {
    let mut args = serde_json::json!({
        "provider_id": provider, "model_id": model, "fact_prefixes": ["rate."],
    });
    if let Some(at) = at_ms {
        args["at_ms"] = at.into();
    }
    let response = read(store, args);
    response["models"][format!("{provider}/{model}")].clone()
}

#[test]
fn audio_tokens_per_second_uses_model_override_and_preserves_provider_default() {
    let (store, _dir) = store();
    for (model, expected) in [
        ("gemini-3.8-flash", 25),
        ("gemini-4-argon", 32),
        ("gemini-4-hydrogen", 31),
        ("antigravity-gemini-4-hydrogen", 31),
    ] {
        let response = read(
            &store,
            serde_json::json!({"provider_id": "google", "model_id": model}),
        );
        let facts = &response["models"][format!("google/{model}")];
        assert!(facts.get("rate.input_audio").is_some(), "{response}");
        assert_eq!(facts["limit.audio_tokens_per_second"], expected, "{model}");
    }
}

#[test]
fn audio_tokens_per_second_is_current_only_and_never_stored() {
    let (store, _dir) = store();
    let args = serde_json::json!({"provider_id": "google", "model_id": "gemini-3.8-flash"});
    let current = read(&store, args.clone());
    let facts = &current["models"]["google/gemini-3.8-flash"];
    assert!(facts.get("rate.input_audio").is_some());
    assert_eq!(facts["limit.audio_tokens_per_second"], 25);

    let mut historical_args = args;
    historical_args["at_ms"] = POLLED_AT.into();
    let historical = read(&store, historical_args);
    let facts = &historical["models"]["google/gemini-3.8-flash"];
    assert!(facts.get("rate.input_audio").is_some());
    assert!(facts.get("limit.audio_tokens_per_second").is_none());
    let stored = store
        .read_model(SourceId::ModelsDev, "google", "gemini-3.8-flash", None)
        .unwrap()
        .0
        .unwrap();
    assert!(!stored
        .facts
        .keys()
        .any(|key| key.as_str() == "limit.audio_tokens_per_second"));
}

#[test]
fn audio_tokens_per_second_requires_a_served_audio_rate_and_provider_evidence() {
    let (store, _dir) = store();
    for (provider, model) in [
        ("google-vertex", "gemini-3.8-flash"),
        ("ofox", "google/gemini-3.8-flash"),
    ] {
        let response = read(
            &store,
            serde_json::json!({"provider_id": provider, "model_id": model}),
        );
        let facts = &response["models"][format!("{provider}/{model}")];
        assert!(facts.get("rate.input").is_some(), "{response}");
        assert_unknown_audio_charge_basis(facts);
        assert!(
            facts.get("limit.audio_tokens_per_second").is_none(),
            "{response}"
        );
    }
}

#[test]
fn audio_tokens_per_second_survives_prefix_only_and_plane_reads_including_aliases() {
    let (store, _dir) = store();
    for (model, expected) in [
        ("gemini-3.8-flash", 25),
        ("antigravity-gemini-4-hydrogen", 31),
    ] {
        for (named, auth_method) in [
            (true, None),
            (true, Some("apikey")),
            (false, Some("apikey")),
        ] {
            let mut args = serde_json::json!({
                "provider_id": "google",
                "fact_prefixes": ["limit.audio_tokens_per_second"],
            });
            if named {
                args["model_id"] = model.into();
            }
            if let Some(method) = auth_method {
                args["auth_method"] = method.into();
            }
            let response = read(&store, args);
            let row = &response["models"][format!("google/{model}")];
            // The Antigravity alias lists only the Antigravity sign-in, so an
            // API-key read withholds the whole alias row.
            if model.starts_with("antigravity-") && auth_method == Some("apikey") {
                assert!(row.is_null(), "{response}");
                continue;
            }
            let facts = row.as_object().unwrap();
            assert_eq!(facts.len(), 1, "{response}");
            assert_eq!(
                facts["limit.audio_tokens_per_second"], expected,
                "{response}"
            );
        }
    }
}

#[test]
fn audio_tokens_per_second_survives_paged_prefix_only_reads() {
    let (store, _dir) = store();
    let response = read(
        &store,
        serde_json::json!({"paged": true, "fact_prefixes": ["limit.audio_tokens_per_second"]}),
    );
    for (model, expected) in [
        ("gemini-3.8-flash", 25),
        ("antigravity-gemini-4-hydrogen", 31),
    ] {
        assert_eq!(
            response["models"][format!("google/{model}")]["limit.audio_tokens_per_second"],
            expected,
            "{response}"
        );
    }
    for facts in response["models"].as_object().unwrap().values() {
        assert!(facts
            .as_object()
            .unwrap()
            .keys()
            .all(|key| key == "limit.audio_tokens_per_second"));
    }
}

/// An evidenced provider serves `rate.input_audio` on a `--rates` read, with
/// the published amount and the same value shape as `rate.input`.
#[test]
fn an_evidenced_provider_serves_input_audio_on_a_rate_read() {
    let (store, _dir) = store();
    for (model, units) in [
        ("gemini-3.8-flash", 750_000_000u64),
        ("gemini-4-argon", 4_000_000_000),
    ] {
        let facts = rates(&store, "google", model, None);
        let audio = &facts["rate.input_audio"];
        assert_eq!(audio["state"], "priced", "{model}: {facts}");
        assert_eq!(audio["units"], units, "{model}: {audio}");
        assert_eq!(audio["exponent"], 9, "{model}: {audio}");
        assert_eq!(audio["currency"], "USD", "{model}: {audio}");
        assert_eq!(
            audio["unit_provenance"], facts["rate.input"]["unit_provenance"],
            "{model}: the serve path attaches the same currency policy"
        );
        assert!(audio.get("inherited_from").is_none(), "{model}: {audio}");
        let shape = |v: &serde_json::Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(shape(audio), shape(&facts["rate.input"]), "{model}");
    }
}

/// A provider without evidence serves no audio price, even when it publishes
/// an audio number, and keeps its text rates.
#[test]
fn a_provider_without_evidence_serves_no_input_audio() {
    let (store, _dir) = store();
    for (provider, model) in [
        ("ofox", "google/gemini-3.8-flash"),
        ("aihubmix", "gemini-3.8-flash"),
        ("google-vertex", "gemini-3.8-flash"),
    ] {
        assert!(
            !fusiform_module::input_audio::evidence().bills_input_audio_per_token(provider, model),
            "{provider} must not be in the shipped table for this test to mean anything"
        );
        let facts = rates(&store, provider, model, None);
        assert!(
            facts.get("rate.input").is_some(),
            "{provider}/{model}: {facts}"
        );
        assert_unknown_audio_charge_basis(&facts);
    }
}

/// A point-in-time read before the fact was first stored lacks it; one after
/// carries it. The fact is an observation with a history, not today's
/// curation replayed onto the past.
#[test]
fn a_point_in_time_read_before_the_fact_existed_lacks_it() {
    let (store, _dir) = store();
    let before = rates(&store, "google", "gemini-3.8-flash", Some(POLLED_AT - 1));
    assert!(before.get("rate.input").is_some(), "{before}");
    assert!(before.get("rate.input_audio").is_none(), "{before}");
    let after = rates(&store, "google", "gemini-3.8-flash", Some(POLLED_AT));
    assert_eq!(after["rate.input_audio"]["units"], 750_000_000, "{after}");
}

/// The Antigravity alias serves its target's audio rate like its other rates,
/// marked as borrowed through the alias.
#[test]
fn the_alias_carries_its_targets_input_audio_marked() {
    let (store, _dir) = store();
    let facts = rates(&store, "google", "antigravity-gemini-4-hydrogen", None);
    let audio = &facts["rate.input_audio"];
    assert_eq!(audio["units"], 1_500_000_000, "{facts}");
    assert_eq!(audio["inherited_from"]["basis"], "alias", "{audio}");
    assert_eq!(audio["inherited_from"]["provider_id"], "google", "{audio}");
    assert_eq!(
        audio["inherited_from"]["model_id"], "gemini-4-hydrogen",
        "{audio}"
    );
    assert_eq!(
        facts["rate.input"]["inherited_from"], audio["inherited_from"],
        "the audio rate is borrowed exactly as the input rate is"
    );
}

/// Ingesting the embedded seed with the shipped evidence over a store seeded
/// without it writes exactly one era per evidenced input, cached input, or
/// output audio key and nothing for any other fact.
///
/// This is the first poll after deploy, at full size. Base keys are checked
/// against the raw seed JSON and conditional keys are pinned independently.
#[test]
fn the_first_poll_with_evidence_writes_only_the_new_audio_eras() {
    let dir = tempfile::tempdir().unwrap();
    let store = super::store_fixture::open_with_curation(&StorageDescriptor {
        module_id: "fusiform".to_string(),
        storage_namespace: "default".to_string(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().to_string(),
        },
    })
    .unwrap();
    observe(&store, SEEDED_AT, ObservationOutcome::Seeded);
    let without = normalize_models_dev(SEED.as_bytes()).unwrap().catalog;
    let seeded = plan_ingest(
        &store,
        &without,
        Timestamp(SEEDED_AT),
        BoundaryKind::Seed,
        None,
    )
    .unwrap();
    store.append_eras(&seeded.eras).unwrap();

    let evidence = fusiform_module::input_audio::evidence();
    let with = normalize_models_dev_with(SEED.as_bytes(), &evidence, Timestamp(POLLED_AT))
        .unwrap()
        .catalog;
    assert_ne!(
        catalog_digest(&with),
        catalog_digest(&without),
        "the new facts must move the digest, or the first poll records Unchanged"
    );
    let id = observe(
        &store,
        POLLED_AT,
        ObservationOutcome::Changed { snapshot_seq: 1 },
    );
    let plan = plan_ingest(
        &store,
        &with,
        Timestamp(POLLED_AT),
        BoundaryKind::Observed,
        Some(id),
    )
    .unwrap();

    let seed: serde_json::Value = serde_json::from_str(SEED).unwrap();
    let mut expected = BTreeMap::new();
    for (pointer, fact, sources) in [
        (
            "/cost/audio/input/price",
            "rate.input_audio",
            fusiform_module::input_audio::sources(),
        ),
        (
            "/cost/audio/input/cache/read",
            "rate.cached_input_audio",
            fusiform_module::input_audio::sources(),
        ),
        (
            "/cost/audio/output/price",
            "rate.output_audio",
            fusiform_module::output_audio::sources(),
        ),
    ] {
        for (provider, row) in sources {
            for (model, published) in seed[provider]["models"].as_object().unwrap() {
                let excluded = row.excluded_models.iter().any(|m| &m.model_id == model);
                let included = row
                    .included_models
                    .as_ref()
                    .is_none_or(|ids| ids.contains(model));
                if published.pointer(pointer).is_some() && !excluded && included {
                    expected.insert((provider.clone(), model.clone(), fact.to_owned()), ());
                }
            }
        }
    }
    // The upstream audio input and cache-read overrides both apply above
    // 272,000 context tokens for Astra.
    const ASTRA_AUDIO_TIERS: [&str; 2] = [
        "rate.input_audio.above_context.272000",
        "rate.cached_input_audio.above_context.272000",
    ];
    for key in ASTRA_AUDIO_TIERS {
        expected.insert(("openai".into(), "gpt-6.3-astra".into(), key.into()), ());
    }
    let written: BTreeMap<(String, String, String), ()> = plan
        .eras
        .iter()
        .map(|era| {
            (
                (
                    era.provider_id.clone(),
                    era.model_id.clone(),
                    era.fact_key.as_str().into(),
                ),
                (),
            )
        })
        .collect();
    assert_eq!(
        written.len(),
        plan.eras.len(),
        "one era per model and audio direction"
    );
    let mut modes = BTreeMap::new();
    let mut base_and_context = BTreeMap::new();
    let mut combined = BTreeSet::new();
    for ((provider, model, key), ()) in &written {
        if let Some((base_or_band, mode)) = key.split_once(".mode.") {
            let identity = |fact: &str| (provider.clone(), model.clone(), fact.to_owned());
            assert!(
                expected.contains_key(&identity(base_or_band)),
                "{provider}/{model} {key}: no evidenced audio rate {base_or_band}"
            );
            if let Some((base, _)) = base_or_band.split_once(".above_context.") {
                let mode_key = format!("{base}.mode.{mode}");
                assert!(
                    written.contains_key(&identity(&mode_key)),
                    "{provider}/{model} {key}: no evidenced audio mode rate {mode_key}"
                );
                combined.insert((provider.as_str(), model.as_str(), key.as_str()));
            } else {
                *modes.entry(key.as_str()).or_insert(0) += 1;
            }
        } else {
            base_and_context.insert((provider.clone(), model.clone(), key.clone()), ());
        }
    }
    assert_eq!(base_and_context, expected);
    assert_eq!(
        modes,
        BTreeMap::from([
            ("rate.cached_input_audio.mode.fast", 1),
            ("rate.cached_input_audio.mode.flex", 11),
            ("rate.cached_input_audio.mode.priority", 13),
            ("rate.input_audio.mode.fast", 1),
            ("rate.input_audio.mode.flex", 14),
            ("rate.input_audio.mode.priority", 14),
            ("rate.output_audio.mode.flex", 2),
            ("rate.output_audio.mode.priority", 2),
        ])
    );
    for key in [
        "rate.input_audio.mode.fast",
        "rate.cached_input_audio.mode.fast",
    ] {
        assert!(written.contains_key(&("openai".into(), "gpt-6.3-astra".into(), key.into())));
    }
    assert_eq!(
        combined,
        BTreeSet::from([
            (
                "openai",
                "gpt-6.3-astra",
                "rate.input_audio.above_context.272000.mode.fast",
            ),
            (
                "openai",
                "gpt-6.3-astra",
                "rate.cached_input_audio.above_context.272000.mode.fast",
            ),
        ])
    );
    assert_eq!(plan.new_models, 0);
    assert_eq!(plan.disappeared_models, 0);
    // The seed has 57 evidenced base rates, 58 named-mode rates, 2 context
    // tiers, and 2 rates for the Astra tiers in Fast mode.
    assert_eq!(plan.eras.len(), 119, "{:?}", written.keys());
    assert_eq!(
        written
            .keys()
            .filter(|(_, _, key)| key == "rate.input_audio")
            .count(),
        31
    );
    for model in [
        "gemini-4-hydrogen",
        "gemini-4-neon",
        "gemini-3.5-flash-lite",
        "gemini-flash-lite-latest",
        "gemini-transcribe-1",
        "gemini-transcribe-live-1",
    ] {
        assert!(written.contains_key(&("google".into(), model.into(), "rate.input_audio".into())));
    }
    assert_eq!(
        written
            .keys()
            .filter(|(_, _, key)| key == "rate.output_audio")
            .count(),
        10
    );
    for key in ["rate.input_audio", "rate.output_audio"] {
        assert!(written.contains_key(&(
            "google".into(),
            "gemini-3.1-flash-live-preview".into(),
            key.into()
        )));
    }
    assert!(written
        .keys()
        .all(|(provider, model, _)| provider == "google"
            || (provider == "openai"
                && matches!(model.as_str(), "gpt-realtime-2.1" | "gpt-6.3-astra"))));
}
