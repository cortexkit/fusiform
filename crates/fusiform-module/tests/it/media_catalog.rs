use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{BoundaryKind, ChargeBasis, Timestamp, TokenClass};
use fusiform_store::{ingest::plan_ingest, CatalogStore};
use serde_json::{json, Value};

/// Pin the endpoints and request families declared in the curated model file.
pub(crate) fn expected_curated_wire(model: &str) -> std::collections::BTreeMap<String, Value> {
    // These transcription and realtime rows have sourced endpoints but no
    // verified request-format token, so each declares an endpoint and no family.
    let endpoint_only = match model {
        "openai/gpt-transcribe" | "openai/gpt-live-transcribe" | "openai/gpt-realtime-2.1" => {
            Some("https://api.openai.com/v1")
        }
        "google/gemini-3.5-transcribe"
        | "google/gemini-3.5-transcribe-live"
        | "google/gemini-live-1"
        | "google/gemini-live-duplex-1" => Some("https://generativelanguage.googleapis.com/v1beta"),
        _ => None,
    };
    if let Some(api) = endpoint_only {
        return std::collections::BTreeMap::from([(
            "wire.api".into(),
            json!({"value":api,"from":"curated"}),
        )]);
    }
    let (api, family) = match model {
        "google/gemini-3.8-flash-tts" => (
            "https://generativelanguage.googleapis.com/v1beta",
            "google.generate_content",
        ),
        "elevenlabs/eleven_flash_v2_5" => {
            ("https://api.elevenlabs.io/v1", "elevenlabs.text_to_speech")
        }
        "openai/gpt-image-2.6-flare" => ("https://api.openai.com/v1", "openai.images"),
        "google/gemini-omni-1.2-flash" => (
            "https://generativelanguage.googleapis.com/v1beta",
            "google.interactions",
        ),
        _ => return std::collections::BTreeMap::new(),
    };
    std::collections::BTreeMap::from([
        ("wire.api".into(), json!({"value":api,"from":"curated"})),
        ("wire.family".into(), json!(family)),
    ])
}

pub(super) fn expected_curated_provider_api(model: &str) -> Option<&'static str> {
    Some(match model {
        "assemblyai/assemblyai-stt-3-7" => "https://api.assemblyai.com/v2",
        "bfl/flux-3.1-image" => "https://api.bfl.ai/v1",
        "bria/fibo-2" => "https://engine.prod.bria-api.com/v2",
        "deepgram/nova-3" => "https://api.deepgram.com/v1",
        "fal/blackforestlabs/flux-3/text-to-image"
        | "fal/fal-ai/kling-video/v3/pro/text-to-video"
        | "fal/fal-ai/minimax/speech-02-hd" => "https://queue.fal.run",
        "fish-audio/s3-pro" => "https://api.fish.audio/v1",
        "ideogram/ideogram-4-6" => "https://api.ideogram.ai/v2",
        "inworld/inworld-tts-2" => "https://api.inworld.ai/tts/v1",
        "ltx/ltx-2-5-pro" => "https://api.ltx.io/v2",
        "murf/falcon-2.1" => "https://api.murf.ai/v1",
        "openai/gpt-6-luna-decisions" => "https://api.openai.com/v1",
        "recraft/recraftv4_1" => "https://external.api.recraft.ai/v1",
        "replicate/wan-video/wan-2.2-t2v-fast" => "https://api.replicate.com/v1",
        "revai/machine" => "https://api.rev.ai/speechtotext/v1",
        "rime/coda" => "https://coda.api.rime.ai",
        "runway/gen4.5" => "https://api.dev.runwayml.com/v1",
        "speechmatics/enhanced" => "https://eu1.asr.api.speechmatics.com/v2",
        _ => return None,
    })
}

pub(super) fn expected_current_curated_wire(
    model: &str,
) -> std::collections::BTreeMap<String, Value> {
    let mut wire = expected_curated_wire(model);
    if let Some(api) = expected_curated_provider_api(model) {
        assert!(wire
            .insert("wire.api".into(), json!({"value":api,"from":"curated"}))
            .is_none());
    }
    wire
}

fn empty_store() -> (CatalogStore, tempfile::TempDir) {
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
    (store, dir)
}

pub(super) fn v2_seed_store(ids: &[(&str, &str)]) -> (CatalogStore, tempfile::TempDir) {
    let (store, dir) = empty_store();
    let mut catalog = fusiform_module::seed::catalog().unwrap();
    catalog.providers.retain_mut(|provider| {
        provider
            .models
            .retain(|row| ids.contains(&(row.key.provider_id.as_str(), row.key.model_id.as_str())));
        !provider.models.is_empty()
    });
    assert_eq!(catalog.model_count(), ids.len());
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    (store, dir)
}

fn price(units: i64, exponent: u32) -> Value {
    json!({"state":"priced", "units":units * 10_i64.pow(9 - exponent), "exponent":9,
        "currency":"USD", "unit_provenance":{"kind":"assumed_by_policy", "policy":"models-dev-usd-v1"}})
}

fn assert_v2_media(provider: &str, model: &str, expected: Value) {
    let (store, _dir) = v2_seed_store(&[(provider, model)]);
    let response =
        super::curated_wire::get(&store, json!({"provider_id":provider,"model_id":model}));
    let row = &response.models[&format!("{provider}/{model}")];
    for (key, expected) in expected.as_object().unwrap() {
        assert_eq!(row.get(key), Some(expected), "{provider}/{model}: {key}");
    }
    assert!(response.curated.is_empty());
}

#[test]
fn gemini_flash_tts_keeps_its_speech_rates_and_conversion_on_v2() {
    assert_v2_media(
        "google",
        "gemini-3.8-flash-tts",
        json!({
        "existence":"present", "model.name":"Gemini 3.8 Flash TTS", "model.type":"speech",
        "model.lineage":"gemini",
            "capability.input_modalities":["text"], "capability.output_modalities":["audio"],
            "limit.context":8192, "limit.output":16384, "limit.output_audio_tokens_per_second":25,
            "limit.temperature_min":0.0, "limit.temperature_max":2.0,
            "rate.input":price(50,2), "rate.output_audio":price(9,0),
            "wire.api":{"value":"https://generativelanguage.googleapis.com/v1beta","from":"model"},
            "wire.family":"google.generate_content"
        }),
    );
}

#[test]
fn eleven_flash_serves_only_documented_character_billing() {
    let mut rate = price(40, 0);
    rate["per"] = json!(1_000_000);
    assert_v2_media(
        "elevenlabs",
        "eleven_flash_v2_5",
        json!({
            "existence":"present", "provider.name":"ElevenLabs",
            "model.name":"Eleven Flash v2.5", "model.type":"speech",
            "capability.input_modalities":["text"], "capability.output_modalities":["audio"],
            "rate.input.per_character":rate,
            "wire.api":{"value":"https://api.elevenlabs.io/v1","from":"curated"},
            "wire.family":"elevenlabs.text_to_speech"
        }),
    );
    assert!(fusiform_module::wire_families::is_known(
        "elevenlabs.text_to_speech"
    ));
}

#[test]
fn realtime_audio_is_priced_on_a_fresh_v2_store() {
    let (store, _dir) = empty_store();
    fusiform_module::seed::seed_if_empty(&store).unwrap();
    let response = super::curated_wire::get(
        &store,
        json!({"provider_id":"openai","model_id":"gpt-realtime-2.1"}),
    );
    assert!(response
        .fact_overrides
        .iter()
        .all(|row| row.fact_key == "rate.reasoning"));
    assert!(response.curated.is_empty());
    let expected = json!({
        "existence":"present", "provider.name":"OpenAI", "model.name":"GPT-Realtime-2.1",
        "model.type":"realtime", "model.canonical_id":"openai/gpt-realtime-2.1",
        "model.lineage":"gpt", "capability.input_modalities":["audio","image","text"],
        "capability.output_modalities":["audio","text"], "capability.attachment":true,
        "capability.reasoning":true, "capability.tool_call":true,
        "capability.structured_output":false, "capability.temperature":false,
        "capability.reasoning_options":[{"type":"effort","values":["minimal","low","medium","high","xhigh"]}],
        "limit.context":128000, "limit.output":32000,
        "rate.input":price(4_000_000_000,9), "rate.cache_read":price(400_000_000,9),
        "rate.output":price(24_000_000_000,9), "rate.input_audio":price(32_000_000_000,9),
        "rate.cached_input_audio":price(400_000_000,9), "rate.output_audio":price(64_000_000_000,9),
        "wire.api":{"value":"https://api.openai.com/v1","from":"model"}
    });
    for (key, expected) in expected.as_object().unwrap() {
        assert_eq!(
            response.models["openai/gpt-realtime-2.1"].get(key),
            Some(expected),
            "{key}"
        );
    }
    assert!(!response.models["openai/gpt-realtime-2.1"].contains_key("limit.images_per_request"));
}

pub(super) const V2_LIVE_MEDIA_PRICES: &[u8] = br#"{
    "google": {"name": "Google", "models": {"gemini-live-1": {
        "type": "realtime", "name": "Gemini Live 1", "capabilities": {},
        "api": {"bidi-generate-content": {
            "base_url": "https://generativelanguage.googleapis.com/v1beta",
            "sdk": {"aisdk": "@ai-sdk/google"}
        }},
        "cost": {
            "image": {"input": {"price": 1, "cache": {"read": 0.05}}},
            "video": {"input": {"price": 1, "cache": {"read": 0.05}}}
        }
    }}}
}"#;

#[test]
fn gemini_live_upstream_serves_media_prices_when_curated_row_yields() {
    let (store, _dir) = empty_store();
    let catalog = fusiform_core::normalize_models_dev(V2_LIVE_MEDIA_PRICES)
        .unwrap()
        .catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    let response = super::curated_wire::get(
        &store,
        json!({"provider_id":"google","model_id":"gemini-live-1","fact_prefixes":["rate."]}),
    );
    assert!(response.curated.is_empty());
    let row = &response.models["google/gemini-live-1"];
    for (key, units, exponent) in [
        ("rate.input_video", 1, 0),
        ("rate.cached_input_image", 5, 2),
        ("rate.cached_input_video", 5, 2),
    ] {
        assert_eq!(row.get(key), Some(&price(units, exponent)), "{key}");
    }
}

/// The time-billed realtime rows as upstream publishes them: audio time and a
/// video add-on, both per minute.
const V2_LIVE_TIME_PRICES: &[u8] = br#"{
    "google": {"name": "Google", "models": {"gemini-live-duplex-1": {
        "type": "realtime", "name": "Gemini Live Duplex 1", "capabilities": {}, "api": {},
        "cost": {
            "text": {"input": {"price": 1.5, "cache": {"read": 0.075}}, "output": {"price": 7.5}},
            "audio": {"input": {"unit": "minute", "price": 0.09}},
            "video": {"input": {"unit": "minute", "price": 0.015}}
        }
    }}},
    "openai": {"name": "OpenAI", "models": {"gpt-live-1.2": {
        "type": "realtime", "name": "GPT-Live-1.2", "capabilities": {}, "api": {},
        "cost": {
            "audio": {"input": {"unit": "minute", "price": 0.05}},
            "video": {"input": {"unit": "minute", "price": 0.02}}
        }
    }}}
}"#;

fn upstream_time_rates(provider: &str, model: &str) -> std::collections::BTreeMap<String, Value> {
    let (store, _dir) = empty_store();
    let catalog = fusiform_core::normalize_models_dev(V2_LIVE_TIME_PRICES)
        .unwrap()
        .catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    let response = super::curated_wire::get(
        &store,
        json!({"provider_id":provider,"model_id":model,"fact_prefixes":["rate."]}),
    );
    // The hand-kept Duplex row yields once upstream lists the model.
    assert!(response.curated.is_empty());
    response.models[&format!("{provider}/{model}")].clone()
}

#[test]
fn realtime_upstream_rows_serve_the_per_minute_video_add_on() {
    let per_minute = |units: i64, exponent: u32| {
        let mut rate = price(units, exponent);
        rate["per"] = json!(60);
        rate
    };
    for (provider, model, audio, video) in [
        (
            "google",
            "gemini-live-duplex-1",
            per_minute(9, 2),
            per_minute(15, 3),
        ),
        ("openai", "gpt-live-1.2", per_minute(5, 2), per_minute(2, 2)),
    ] {
        let row = upstream_time_rates(provider, model);
        assert_eq!(
            row.get("rate.input_audio.per_second"),
            Some(&audio),
            "{model}"
        );
        assert_eq!(
            row.get("rate.input_video.per_second"),
            Some(&video),
            "{model}"
        );
        // A minute price for video time is not a video token price.
        assert!(!row.contains_key("rate.input_video"), "{model}");
    }
}

#[test]
fn duplex_curated_and_upstream_time_rates_charge_the_same_per_second() {
    // The hand-kept row still serves dated reads before upstream listed the
    // model, so its rates must mean what the upstream rates mean: an audio
    // rate for every second and a video add-on on top of it.
    let upstream = upstream_time_rates("google", "gemini-live-duplex-1");
    let (store, _dir) = super::curated_wire::store();
    let response = super::curated_wire::get(
        &store,
        json!({"provider_id":"google", "model_id":"gemini-live-duplex-1"}),
    );
    assert!(!response.curated.is_empty());
    let curated = &response.models["google/gemini-live-duplex-1"];
    // Compare the amount per one second: units / per at the same exponent.
    let per_second = |rate: &Value| {
        assert_eq!(rate["exponent"], 9, "{rate}");
        assert_eq!(rate["currency"], "USD", "{rate}");
        let (units, per) = (
            rate["units"].as_i64().unwrap(),
            rate["per"].as_i64().unwrap(),
        );
        assert_eq!(units % per, 0, "{rate}");
        units / per
    };
    for (key, expected) in [
        ("rate.input_audio.per_second", 1_500_000),
        ("rate.input_video.per_second", 250_000),
    ] {
        assert_eq!(per_second(&curated[key]), expected, "curated {key}");
        assert_eq!(per_second(&upstream[key]), expected, "upstream {key}");
    }
}

#[test]
fn gemini_live_curated_current_reads_serve_exact_paid_rates() {
    let (store, _dir) = super::curated_wire::store();
    let token_rate = |units: i64| {
        json!({"state":"priced", "units":units, "exponent":9, "currency":"USD",
            "unit_provenance":{"kind":"stated"}})
    };
    let second_rate = |units: i64| {
        let mut rate = token_rate(units);
        rate["per"] = json!(1);
        rate["increment"] = json!({"kind":"none"});
        rate["minimum_quantity"] = json!({"kind":"unknown"});
        rate
    };
    let reasoning = json!({"state":"billed_as", "key":"rate.output"});
    for (model, name, input, rates) in [
        (
            "gemini-live-1",
            "Gemini Live 1",
            json!(["audio", "image", "text", "video"]),
            json!({
                "rate.input":token_rate(750_000_000),
                "rate.input_audio":token_rate(3_000_000_000),
                "rate.input_image":token_rate(1_000_000_000),
                "rate.input_video":token_rate(1_000_000_000),
                "rate.output":token_rate(4_500_000_000),
                "rate.output_audio":token_rate(12_000_000_000),
                "rate.cache_read":token_rate(37_500_000),
                "rate.cached_input_audio":token_rate(150_000_000),
                "rate.cached_input_image":token_rate(50_000_000),
                "rate.cached_input_video":token_rate(50_000_000),
                "rate.reasoning":reasoning,
            }),
        ),
        (
            "gemini-live-duplex-1",
            "Gemini Live Duplex 1",
            json!(["audio", "video"]),
            json!({
                "rate.input_audio.per_second":second_rate(1_500_000),
                "rate.input_video.per_second":second_rate(250_000),
                "rate.input":token_rate(1_500_000_000),
                "rate.output":token_rate(7_500_000_000),
                "rate.cache_read":token_rate(75_000_000),
                "rate.reasoning":reasoning,
            }),
        ),
    ] {
        let id = format!("google/{model}");
        let response =
            super::curated_wire::get(&store, json!({"provider_id":"google", "model_id":model}));
        let row = &response.models[&id];
        let curated = response.curated.iter().find(|row| row.model == id).unwrap();
        assert_eq!(curated.auth_methods, ["apikey"]);
        assert_eq!(curated.review_by_ms, 1_802_563_200_000);
        assert_eq!(row["model.name"], name);
        assert_eq!(row["model.type"], "realtime");
        assert_eq!(row["capability.input_modalities"], input);
        assert_eq!(
            row["capability.output_modalities"],
            json!(["audio", "text"])
        );
        assert_eq!(row["capability.reasoning"], true);
        if model == "gemini-live-1" {
            assert_eq!(row["limit.context"], 131_072);
            assert_eq!(row["limit.output"], 65_536);
        } else {
            assert!(!row.contains_key("limit.context"));
            assert!(!row.contains_key("limit.output"));
        }
        assert_eq!(
            row["wire.api"],
            json!({"value":"https://generativelanguage.googleapis.com/v1beta", "from":"curated"})
        );
        assert!(!row.contains_key("wire.family"));
        assert!(!row.contains_key("wire.npm"));
        let actual: serde_json::Map<_, _> = row
            .iter()
            .filter(|(key, _)| key.starts_with("rate."))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(Value::Object(actual), rates, "{id}");
        let filtered = super::curated_wire::get(
            &store,
            json!({"provider_id":"google", "model_id":model, "fact_prefixes":["rate.reasoning"]}),
        );
        assert_eq!(filtered.models[&id].len(), 1);
        assert_eq!(filtered.models[&id]["rate.reasoning"], reasoning);
        assert!(filtered.fact_overrides.iter().any(|claim| claim.model == id
            && claim.fact_key == "rate.reasoning"
            && claim.model_id == "*"));
    }
}

#[test]
fn gemini_live_curated_rows_do_not_borrow_unsourced_limits() {
    let (store, _dir) = super::curated_wire::store();
    for model in ["gemini-live-1", "gemini-live-duplex-1"] {
        let response =
            super::curated_wire::get(&store, json!({"provider_id":"google", "model_id":model}));
        let row = &response.models[&format!("google/{model}")];
        for key in [
            "limit.temperature_min",
            "limit.temperature_max",
            "limit.audio_tokens_per_second",
        ] {
            assert!(!row.contains_key(key), "{model} inherited {key}");
        }
    }
}

#[test]
fn gemini_live_curated_dated_reads_start_at_establishment() {
    const ESTABLISHED: i64 = 1_797_379_200_000;
    let (store, _dir) = super::curated_wire::store();
    let before = super::curated_wire::get(
        &store,
        json!({"provider_id":"google", "at_ms":ESTABLISHED - 1}),
    );
    for model in ["gemini-live-1", "gemini-live-duplex-1"] {
        let id = format!("google/{model}");
        assert!(!before.models.contains_key(&id));
        assert!(!before.curated.iter().any(|row| row.model == id));
        let at = super::curated_wire::get(
            &store,
            json!({"provider_id":"google", "model_id":model, "at_ms":ESTABLISHED}),
        );
        assert_eq!(at.models[&id]["existence"], "present");
        assert_eq!(
            at.models[&id]["rate.reasoning"],
            json!({"state":"billed_as", "key":"rate.output"})
        );
    }
}

#[test]
fn output_audio_is_sourced_and_seeded() {
    let catalog = fusiform_module::seed::catalog().unwrap();
    let (store, _dir) = empty_store();
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    for (provider, model, units) in [
        ("google", "gemini-3.1-flash-live-preview", 12),
        ("google", "gemini-3.5-live-translate-preview", 21),
    ] {
        let response = super::curated_wire::get(
            &store,
            json!({"provider_id":provider,"model_id":model,"fact_prefixes":["rate.output_audio"]}),
        );
        let rate = &response.models[&format!("{provider}/{model}")]["rate.output_audio"];
        let decoded: fusiform_protocol::RateValue = serde_json::from_value(rate.clone()).unwrap();
        let fusiform_protocol::RateValue::Priced { amount, per, .. } = decoded else {
            panic!("output audio must be priced: {rate}");
        };
        assert_eq!(amount.units, units * 1_000_000_000);
        assert_eq!(amount.exponent, 9);
        assert_eq!(amount.currency.as_str(), "USD");
        assert!(per.is_none());
    }
    for model in catalog.models().filter(|model| {
        model.key.provider_id != "google"
            && !(model.key.provider_id == "openai" && model.key.model_id == "gpt-realtime-2.1")
    }) {
        assert!(!model.rates.iter().any(|rate| matches!(
            rate.value,
            fusiform_core::RateValue::Priced { .. }
        ) && rate.basis
            == ChargeBasis::PerMillionTokens {
                class: TokenClass::OutputAudio
            }));
    }
}

#[test]
fn image_and_video_roles_are_explicitly_admitted() {
    for role in ["rate.input_image", "rate.output_image", "rate.output_video"] {
        assert!(fusiform_protocol::SERVED_FACTS
            .iter()
            .any(|fact| fact.key == role));
        assert!(fusiform_module::seed::catalog()
            .unwrap()
            .models()
            .any(|model| {
                fusiform_store::ingest::fact_keys_of(model)
                    .into_iter()
                    .any(|key| key.as_str() == role)
            }));
    }
}

#[test]
fn flare_keeps_its_images_protocol_and_rates_on_v2() {
    assert_v2_media(
        "openai",
        "gpt-image-2.6-flare",
        json!({
            "existence":"present", "model.name":"GPT Image 2.6 Flare", "model.type":"image",
            "model.lineage":"gpt",
            "capability.input_modalities":["image","text"], "capability.output_modalities":["image"],
            "capability.temperature":false,
            "rate.input":price(5,0), "rate.cache_read":price(125,2),
            "rate.input_image":price(8,0), "rate.output_image":price(30,0),
            "wire.api":{"value":"https://api.openai.com/v1","from":"model"},
            "wire.family":"openai.images"
        }),
    );
    assert!(fusiform_module::wire_families::is_known("openai.images"));
}

#[test]
fn omni_keeps_its_interactions_protocol_and_media_facts_on_v2() {
    assert_v2_media(
        "google",
        "gemini-omni-1.2-flash",
        json!({
            "existence":"present", "model.name":"Gemini Omni 1.2 Flash", "model.type":"video",
            "model.lineage":"gemini",
            "capability.input_modalities":["image","text","video"], "capability.output_modalities":["text","video"],
            "capability.aspect_ratios":["9:16","16:9"], "capability.output_audio":true,
            "limit.output_duration_ms":15000,
            "limit.temperature_min":0.0, "limit.temperature_max":2.0,
            "rate.input":price(150,2), "rate.output":price(9,0), "rate.output_video":price(12,0),
            "limit.output_video_tokens_per_second.resolution.360p":1931,
            "limit.output_video_tokens_per_second.resolution.720p":5792,
            "limit.output_video_tokens_per_second.resolution.1080p":8688,
            "limit.output_video_tokens_per_second.resolution.4k":17376,
            "wire.api":{"value":"https://generativelanguage.googleapis.com/v1beta","from":"model"},
            "wire.family":"google.interactions"
        }),
    );
    assert!(fusiform_module::wire_families::is_known(
        "google.interactions"
    ));
}

#[test]
fn omni_video_facts_survive_prefix_filters_and_stay_on_documented_models() {
    use std::collections::BTreeSet;

    let (store, _dir) = v2_seed_store(&[
        ("google", "gemini-omni-1.2-flash"),
        ("google", "gemini-omni-1.1-flash"),
    ]);
    let id = "google/gemini-omni-1.2-flash";
    let kling = "fal/fal-ai/kling-video/v3/pro/text-to-video";
    let wan = "replicate/wan-video/wan-2.2-t2v-fast";
    let flux = "fal/blackforestlabs/flux-3/text-to-image";
    let bfl = "bfl/flux-3.1-image";
    let bria = "bria/fibo-2";
    let ltx = "ltx/ltx-2-5-pro";
    let runway = "runway/gen4.5";
    let recraft = "recraft/recraftv4_1";
    let expected = [
        (
            "limit.output_duration_ms",
            json!(15000),
            &[id, kling, wan, ltx, runway][..],
        ),
        (
            "capability.aspect_ratios",
            json!(["9:16", "16:9"]),
            &[id, kling, wan, flux, bfl, bria, ltx, runway, recraft],
        ),
        (
            "capability.output_audio",
            json!(true),
            &[id, kling, wan, ltx],
        ),
    ];
    for prefix in ["limit.", "capability."] {
        for named in [false, true] {
            let mut args = json!({"fact_prefixes":[prefix]});
            if named {
                args["provider_id"] = json!("google");
                args["model_id"] = json!("gemini-omni-1.2-flash");
            }
            let response = super::curated_wire::get(&store, args.clone());
            for (key, value, owners) in &expected {
                if key.starts_with(prefix) {
                    assert_eq!(response.models[id].get(*key), Some(value), "{args}: {key}");
                    let actual: BTreeSet<_> = response
                        .models
                        .iter()
                        .filter(|(_, facts)| facts.contains_key(*key))
                        .map(|(model, _)| model.as_str())
                        .collect();
                    let expected: BTreeSet<_> = if named {
                        BTreeSet::from([id])
                    } else {
                        owners.iter().copied().collect()
                    };
                    assert_eq!(actual, expected, "{args}: {key}");
                }
            }
            for (model, facts) in &response.models {
                assert!(
                    facts.keys().all(|key| key.starts_with(prefix)),
                    "{args}: {model}"
                );
            }
        }
    }
}

fn image_store(output: i64) -> (CatalogStore, tempfile::TempDir) {
    let seed: Value =
        serde_json::from_str(include_str!("../../data/models-dev-seed.json")).unwrap();
    let mut doc = json!({});
    for provider in ["google", "google-vertex"] {
        let mut row = seed[provider]["models"]["gemini-3.1-flash-image"].clone();
        assert!(row.is_object());
        // Seed the earlier price card before either provider listed the image rate.
        assert!(row["cost"]
            .as_object_mut()
            .unwrap()
            .remove("image")
            .is_some());
        if provider == "google" {
            row["cost"]["text"]["output"]["price"] = json!(output);
        }
        doc[provider] = seed[provider].clone();
        doc[provider]["models"] = json!({"gemini-3.1-flash-image":row});
    }
    let catalog = fusiform_core::normalize_models_dev(&serde_json::to_vec(&doc).unwrap())
        .unwrap()
        .catalog;
    let (store, dir) = empty_store();
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    store
        .append_eras(&[fusiform_store::NewEra {
            source: fusiform_core::SourceId::ModelsDev,
            provider_id: "google".into(),
            model_id: "gemini-3.1-flash-image".into(),
            fact_key: fusiform_store::FactKey::from_stored("rate.output_image".into()),
            value_json: r#"{"state":"priced","units":60000000000,"exponent":9,"currency":"USD"}"#
                .into(),
            boundary_at: Timestamp(2000),
            boundary_kind: BoundaryKind::Asserted,
            observation_id: None,
        }])
        .unwrap();
    (store, dir)
}

#[test]
fn flash_image_split_is_guarded_inherited_and_current_only() {
    const TARGET_ID: &str = "gemini-3.1-flash-image";
    const ALIAS_ID: &str = "fixture-flash-image-alias";
    let (store, _dir) = image_store(3);
    let direct =
        super::curated_wire::get(&store, json!({"provider_id":"google","model_id":TARGET_ID}));

    // No live alias targets this split price card. Project the served target
    // through a fixture alias to check that both rates and the disclosure survive.
    let doc = json!({"aliases":[{
        "provider_id":"google", "model_id":ALIAS_ID,
        "target":{"provider_id":"google", "model_id":TARGET_ID},
        "basis":"Fixture for projecting split rates", "source_ref":"fixture",
        "established_at_ms":1000, "review_by_ms":2000
    }]});
    let (aliases, rejects) = fusiform_curate::aliases::load_reporting_rejects(&doc.to_string());
    assert!(rejects.is_empty(), "{rejects:?}");
    let projected = fusiform_curate::project_alias(
        direct.clone(),
        "google",
        ALIAS_ID,
        &aliases[&("google".into(), ALIAS_ID.into())],
        None,
        None,
    )
    .unwrap();

    for (model, response) in [(TARGET_ID, direct), (ALIAS_ID, projected)] {
        let identity = format!("google/{model}");
        let facts = &response.models[&identity];
        assert_eq!(facts["rate.output"]["units"], 3_000_000_000i64);
        assert_eq!(facts["rate.output_image"]["units"], 60_000_000_000i64);
        for rate in ["rate.output", "rate.output_image"] {
            if model == ALIAS_ID {
                let borrowed = &facts[rate]["inherited_from"];
                assert_eq!(borrowed["basis"], "alias");
                assert_eq!(borrowed["provider_id"], "google");
                assert_eq!(borrowed["model_id"], TARGET_ID);
            } else {
                assert!(facts[rate].get("inherited_from").is_none());
            }
        }
        let output_disclosures: Vec<_> = response
            .fact_overrides
            .iter()
            .filter(|row| row.fact_key.starts_with("rate.output"))
            .collect();
        assert!(
            output_disclosures.is_empty(),
            "{model}: both output rates are upstream"
        );

        let reasoning = response
            .fact_overrides
            .iter()
            .find(|row| row.fact_key == "rate.reasoning")
            .expect("the sourced reasoning rule has its own disclosure");
        assert_eq!(reasoning.model, identity);
        assert_eq!(reasoning.provider_id, "google");
        assert_eq!(reasoning.model_id, "*");
        assert_eq!(
            reasoning.value,
            json!({"state":"billed_as", "key":"rate.output"})
        );
        assert_eq!(reasoning.value, facts["rate.reasoning"]);
        assert!(reasoning.replaces.is_null());
    }
    let historical = super::curated_wire::get(
        &store,
        json!({"provider_id":"google","model_id":"gemini-3.1-flash-image","at_ms":1000}),
    );
    let old = &historical.models["google/gemini-3.1-flash-image"];
    assert_eq!(old["rate.output"]["units"], 3_000_000_000i64);
    assert!(!old.contains_key("rate.output_image"));
    assert!(historical.fact_overrides.is_empty());
    let vertex = super::curated_wire::get(
        &store,
        json!({"provider_id":"google-vertex","model_id":"gemini-3.1-flash-image"}),
    );
    assert_eq!(
        vertex.models["google-vertex/gemini-3.1-flash-image"]["rate.output"]["units"],
        3_000_000_000i64
    );
    assert!(
        !vertex.models["google-vertex/gemini-3.1-flash-image"].contains_key("rate.output_image")
    );
    assert!(vertex.fact_overrides.is_empty());

    let (changed, _dir) = image_store(7);
    let response = super::curated_wire::get(
        &changed,
        json!({"provider_id":"google","model_id":"gemini-3.1-flash-image"}),
    );
    assert_eq!(
        response.models["google/gemini-3.1-flash-image"]["rate.output"]["units"],
        7_000_000_000i64
    );
    assert!(response
        .fact_overrides
        .iter()
        .all(|row| row.fact_key != "rate.output"));
}
