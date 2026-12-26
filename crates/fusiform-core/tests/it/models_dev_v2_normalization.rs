use std::collections::BTreeMap;

use fusiform_core::normalize::{v2::FindingKey, NormalizeV2Outcome, RefusedFactScope};
use fusiform_core::upstream_facts::{facts_of, FactKey};
use fusiform_core::{normalize_models_dev_v2_with, ChargeUnitEvidence, NormalizeError};
use serde_json::{json, Value};

fn document() -> Value {
    json!({"provider": {"name": "Provider", "models": {"model": {
        "type": "transcription", "name": "Example",
        "description": "Unserved presentation copy",
        "capabilities": {"tools": {"supported": false}, "reasoning": {"supported": false}},
        "modalities": {"input": ["audio/wav", "audio/mp3"], "output": ["text"]},
        "limit": {"context": 2048, "output": 256},
        "cost": {"text": {"output": {"price": 0.125}}, "audio": {"input": {"price": 0.625, "unit": "minute"}}},
        "api": {"transcriptions": {"base_url": "https://example.com"}}
    }}}})
}

fn normalize(document: &Value) -> NormalizeV2Outcome {
    normalize_models_dev_v2_with(
        &serde_json::to_vec(document).unwrap(),
        &ChargeUnitEvidence::none(),
    )
    .unwrap()
}

fn facts(outcome: &NormalizeV2Outcome) -> BTreeMap<String, Value> {
    let model = outcome.catalog.models().next().unwrap();
    facts_of(model)
        .values
        .into_iter()
        .map(|(key, value)| {
            (
                key.as_str().to_owned(),
                serde_json::from_str(&value).unwrap(),
            )
        })
        .collect()
}

fn assert_unaffected(facts: &BTreeMap<String, Value>) {
    assert_eq!(facts["model.name"], "Example");
    assert_eq!(facts["limit.context"], 2048);
    assert_eq!(facts["limit.output"], 256);
    assert_eq!(facts["capability.input_modalities"], json!(["audio"]));
    assert_eq!(facts["capability.output_modalities"], json!(["text"]));
    assert_eq!(
        facts["rate.output"],
        json!({"state": "priced", "units": 125000000, "exponent": 9, "currency": "USD"})
    );
    assert!(!facts.contains_key("model.kind"));
}

#[test]
fn v2_unreadable_saved_fields_refuse_only_the_affected_fact() {
    let saved = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/models-dev-v2/api-v2-20261125.json.gz");
    let result = std::process::Command::new("gzip")
        .arg("-dc")
        .arg(saved)
        .output()
        .unwrap();
    assert!(result.status.success());
    let snapshot: Value = serde_json::from_slice(&result.stdout).unwrap();
    let row = &snapshot["google"]["models"]["gemini-3.8-flash-tts"];
    let base = json!({"google":{"name":"Google","models":{"gemini-3.8-flash-tts":row}}});
    let baseline = facts(&normalize(&base));
    for (object, key, fact) in [
        ("limit", "context", "limit.context"),
        ("limit", "output", "limit.output"),
        ("capabilities", "temperature", "capability.temperature"),
    ] {
        assert!(baseline.contains_key(fact));
        let mut bad = base.clone();
        bad["google"]["models"]["gemini-3.8-flash-tts"][object][key] = json!("not readable");
        let outcome = normalize(&bad);
        let model = outcome.catalog.models().next().unwrap();
        assert!(
            model
                .refused
                .contains(&RefusedFactScope::Fact(FactKey::from_stored(fact.into()))),
            "{fact} must not look withdrawn"
        );
        let mut expected = baseline.clone();
        expected.remove(fact);
        assert_eq!(facts(&outcome), expected, "readable siblings of {fact}");
        assert!(outcome
            .findings
            .iter()
            .any(|f| format!("{:?}", f.key).contains(&format!("{object}.{key}"))));
    }
}

#[test]
fn v2_unknown_key_is_ignored_and_counted_per_path() {
    // The first model in source order is not first in the sorted catalog.
    let mut first = document()["provider"]["models"]["model"].clone();
    let mut second = first.clone();
    first["future_key"] = json!(true);
    second["future_key"] = json!(false);
    let bytes = [
        r#"{"provider":{"models":{"z-first":"#,
        &first.to_string(),
        r#","a-second":"#,
        &second.to_string(),
        "}}}",
    ]
    .concat();
    let outcome =
        normalize_models_dev_v2_with(bytes.as_bytes(), &ChargeUnitEvidence::none()).unwrap();
    assert_eq!(
        outcome.finding_counts(),
        BTreeMap::from([("unknown_key".to_owned(), 2)])
    );
    assert_eq!(
        outcome.findings.len(),
        1,
        "description is already declared unread"
    );
    let finding = &outcome.findings[0];
    assert!(
        matches!(&finding.key, FindingKey::UnknownKey { object_kind, path } if object_kind == "Model" && path == "model.future_key")
    );
    assert_eq!(finding.occurrences, 2);
    assert_eq!(finding.first_model_id.as_deref(), Some("z-first"));
    let facts = facts(&outcome);
    assert_unaffected(&facts);
    assert_eq!(facts["wire.api"]["value"], "https://example.com");
    assert!(!facts.contains_key("model.future_key"));
}

#[test]
fn v2_unknown_model_type_is_served_verbatim() {
    let mut input = document();
    input["provider"]["models"]["model"]["type"] = json!("future-type");
    let outcome = normalize(&input);
    let facts = facts(&outcome);
    assert_unaffected(&facts);
    assert_eq!(facts["model.type"], "future-type");
    assert_eq!(facts["wire.api"]["value"], "https://example.com");
    assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
    assert_eq!(
        outcome.findings[0].key,
        FindingKey::UnknownModelType {
            value: "future-type".to_owned()
        }
    );
}

#[test]
fn v2_release_date_keeps_the_published_calendar_precision() {
    let unchanged = facts(&normalize(&document()));
    assert!(!unchanged.contains_key("model.release_date"));
    for (published, expected) in [
        (json!("2024-02-29"), Some("2024-02-29")),
        (json!("2025-02"), Some("2025-02")),
        (json!("2025"), None),
        (json!("2025-02-29"), None),
        (json!("2025-13"), None),
        (json!("2025-04-31"), None),
        (json!("2025-4-01"), None),
        (json!("2025-04-01T00:00:00Z"), None),
        (json!(20250401), None),
        (Value::Null, None),
    ] {
        let mut input = document();
        model(&mut input)["release_date"] = published;
        let mut actual = facts(&normalize(&input));
        assert_eq!(
            actual.remove("model.release_date"),
            expected.map(Value::from)
        );
        assert_eq!(actual, unchanged);
    }
}

#[test]
fn v2_unknown_default_api_refuses_only_wire_facts_without_falling_back() {
    let mut input = document();
    input["provider"]["models"]["model"]["api"] = json!({
        "future-protocol": {"base_url": "https://unknown.invalid", "sdk": {"aisdk": "future-sdk"}},
        "transcriptions": {"base_url": "https://example.com"}
    });
    let outcome = normalize(&input);
    let facts = facts(&outcome);
    assert_unaffected(&facts);
    assert_eq!(facts["model.type"], "transcription");
    assert_eq!(facts["rate.input_audio.per_second"]["per"], 60);
    let model = outcome.catalog.models().next().unwrap();
    assert_eq!(
        model.refused,
        ["api", "npm", "shape"]
            .into_iter()
            .map(|field| RefusedFactScope::Fact(FactKey::wire(field)))
            .collect()
    );
    assert!(facts.keys().all(|key| !key.starts_with("wire.")));
    assert_eq!(
        outcome.findings[0].key,
        FindingKey::UnknownApiProtocol {
            value: "future-protocol".to_owned()
        }
    );
}

#[test]
fn v2_unknown_cost_unit_leaves_only_that_price_unserved() {
    let mut input = document();
    input["provider"]["models"]["model"]["cost"]["audio"]["input"]["unit"] = json!("hour");
    let outcome = normalize(&input);
    let facts = facts(&outcome);
    assert_unaffected(&facts);
    assert_eq!(facts["wire.api"]["value"], "https://example.com");
    assert!(facts.keys().all(|key| !key.starts_with("rate.input_audio")));
    assert_eq!(
        outcome.findings[0].key,
        FindingKey::UnknownCostUnit {
            role: "audio.input".to_owned(),
            value: "hour".to_owned()
        }
    );
}

#[test]
fn v2_only_admitted_units_are_served_and_amounts_are_not_converted() {
    for (unit, expected) in [
        ("minute", Some(60)),
        ("second", Some(1)),
        ("image", None),
        ("megapixel", None),
    ] {
        let mut input = document();
        let cost = &mut input["provider"]["models"]["model"]["cost"];
        cost["audio"]["input"]["unit"] = json!(unit);
        cost["text"]["input"] = json!({"price": 0.75, "unit": "character"});
        let outcome = normalize(&input);
        let facts = facts(&outcome);
        assert_unaffected(&facts);
        assert_eq!(
            facts["rate.input.per_character"],
            json!({"state": "priced", "units": 750000000, "exponent": 9, "currency": "USD", "per": 1000000})
        );
        match expected {
            Some(per) => assert_eq!(
                facts["rate.input_audio.per_second"],
                json!({"state": "priced", "units": 625000000, "exponent": 9, "currency": "USD", "per": per})
            ),
            None => {
                assert!(facts.keys().all(|key| !key.starts_with("rate.input_audio")));
                assert_eq!(outcome.finding_counts()["unserved_cost"], 1);
            }
        }
    }
}

#[test]
fn v2_token_audio_and_cached_audio_need_evidence() {
    let mut input = document();
    input["provider"]["models"]["model"]["cost"]["audio"]["input"] =
        json!({"unit": "token", "price": 5, "cache": {"read": 0.5}});
    let outcome = normalize(&input);
    assert_eq!(facts(&outcome)["rate.input_audio"]["state"], "unpriced");
    assert!(!facts(&outcome).contains_key("rate.cached_input_audio"));
    let outcome = normalize_models_dev_v2_with(
        &serde_json::to_vec(&input).unwrap(),
        &ChargeUnitEvidence::input_audio_per_token(["provider"]),
    )
    .unwrap();
    let facts = facts(&outcome);
    assert_eq!(facts["rate.input_audio"]["units"], 5000000000i64);
    assert!(facts["rate.input_audio"].get("per").is_none());
    assert_eq!(facts["rate.cached_input_audio"]["units"], 500000000);
    assert!(!facts.contains_key("rate.cache_read"));
}

#[test]
fn v2_video_input_and_cached_image_video_input_keep_token_prices() {
    let mut input = document();
    let cost = &mut model(&mut input)["cost"];
    cost["image"]["input"] = json!({"price": 1, "cache": {"read": 0.05, "write": 0.25}});
    cost["video"]["input"] = json!({"price": 1, "cache": {"read": 0.05}});
    let actual = facts(&normalize(&input));
    for (key, units) in [
        ("rate.input_video", 1_000_000_000),
        ("rate.cached_input_video", 50_000_000),
        ("rate.cached_input_image", 50_000_000),
        ("rate.input_image", 1_000_000_000),
    ] {
        assert_eq!(
            actual.get(key),
            Some(&json!({"state": "priced", "units": units, "exponent": 9, "currency": "USD"})),
            "{key}"
        );
    }
    assert!(!actual.contains_key("rate.cache_read"));
    assert!(!actual.contains_key("rate.cache_write"));

    let cost = &mut model(&mut input)["cost"];
    cost["image"]["input"]["unit"] = json!("image");
    cost["video"]["input"]["unit"] = json!("second");
    let actual = facts(&normalize(&input));
    for key in [
        "rate.input_video",
        "rate.cached_input_video",
        "rate.cached_input_image",
    ] {
        assert!(!actual.contains_key(key), "non-token price for {key}");
    }
}

#[test]
fn v2_per_minute_video_input_serves_the_video_time_add_on() {
    // Shaped like the realtime rows upstream publishes: audio time and a video
    // add-on, both per minute, beside token prices for thinking text.
    let mut input = document();
    let cost = &mut model(&mut input)["cost"];
    cost["audio"]["input"] = json!({"unit": "minute", "price": 0.09});
    cost["video"]["input"] = json!({"unit": "minute", "price": 0.015});
    let outcome = normalize(&input);
    let actual = facts(&outcome);
    assert_eq!(
        actual.get("rate.input_video.per_second"),
        Some(
            &json!({"state": "priced", "units": 15_000_000, "exponent": 9, "currency": "USD", "per": 60})
        )
    );
    assert_eq!(
        actual.get("rate.input_audio.per_second"),
        Some(
            &json!({"state": "priced", "units": 90_000_000, "exponent": 9, "currency": "USD", "per": 60})
        )
    );
    // Time-billed video is not a token price.
    assert!(!actual.contains_key("rate.input_video"));
    assert!(!outcome.finding_counts().contains_key("unserved_cost"));

    // A per-second video price still has no served key.
    model(&mut input)["cost"]["video"]["input"]["unit"] = json!("second");
    let outcome = normalize(&input);
    let actual = facts(&outcome);
    assert!(actual
        .keys()
        .all(|key| !key.starts_with("rate.input_video")));
    assert_eq!(outcome.finding_counts()["unserved_cost"], 1);
}

#[test]
fn v2_mode_audio_needs_directional_evidence_and_does_not_reprice_unit_audio() {
    let mut input = document();
    let row = model(&mut input);
    row["cost"]["audio"]["output"] = json!({"unit": "token", "price": 2});
    row["experimental"]["modes"]["fast"] = json!({"cost": {"audio": {
        "input": {"unit": "token", "price": 1, "cache": {"read": 0.25}},
        "output": {"unit": "token", "price": 3}
    }}});
    add_refused_mode(&mut input);
    let outcome = normalize(&input);
    assert_mode_base_unchanged_by_refused_condition(&outcome);
    let actual = facts(&outcome);
    assert_unaffected(&actual);
    assert_eq!(actual["rate.input_audio.per_second"]["per"], 60);
    assert_eq!(actual["rate.output_audio"]["state"], "unpriced");
    assert!(actual.keys().all(|key| !key.ends_with(".mode.fast")));

    let evidence = ChargeUnitEvidence::input_audio_per_token(["provider"])
        .with_output_audio_per_token(["provider"]);
    let outcome =
        normalize_models_dev_v2_with(&serde_json::to_vec(&input).unwrap(), &evidence).unwrap();
    let actual = facts(&outcome);
    assert_eq!(actual["rate.input_audio.per_second"]["per"], 60);
    assert_eq!(actual["rate.input_audio.mode.fast"]["units"], 1_000_000_000);
    assert_eq!(
        actual["rate.cached_input_audio.mode.fast"]["units"],
        250_000_000
    );
    assert_eq!(
        actual["rate.output_audio.mode.fast"]["units"],
        3_000_000_000u64
    );
}

#[test]
fn v2_unconditional_price_uses_base_key_beside_a_refused_mode_override() {
    let mut input = document();
    add_refused_mode(&mut input);
    let outcome = normalize(&input);
    assert_mode_base_unchanged_by_refused_condition(&outcome);
    assert_unaffected(&facts(&outcome));
}

#[test]
fn v2_unsupported_multiplier_alone_does_not_hide_base_prices() {
    let mut input = document();
    model(&mut input)["cost"]["multipliers"] = json!([
        {"when": {"region": {"equals": "us"}}, "factor": {"text": 2}}
    ]);
    let outcome = normalize(&input);
    assert_eq!(facts(&outcome), facts(&normalize(&document())));
    assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
    assert_refused_finding(&outcome, "unsupported condition region (equals)");
}

fn saved_v2_catalog() -> Vec<u8> {
    let snapshot = std::process::Command::new("gzip")
        .args([
            "-dc",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/data/models-dev-v2/api-v2-20261125.json.gz"
            ),
        ])
        .output()
        .unwrap();
    assert!(snapshot.status.success());
    snapshot.stdout
}

fn normalize_saved_model(bytes: &[u8], provider: &str, model_id: &str) -> NormalizeV2Outcome {
    type Object<'a> = BTreeMap<String, &'a serde_json::value::RawValue>;
    let providers: Object<'_> = serde_json::from_slice(bytes).unwrap();
    let fields: Object<'_> = serde_json::from_str(providers[provider].get()).unwrap();
    let models: Object<'_> = serde_json::from_str(fields["models"].get()).unwrap();
    // Keep the raw price object so the first cache-write TTL stays first.
    let input = BTreeMap::from([(
        provider,
        BTreeMap::from([("models", BTreeMap::from([(model_id, models[model_id])]))]),
    )]);
    normalize_models_dev_v2_with(
        &serde_json::to_vec(&input).unwrap(),
        &ChargeUnitEvidence::none(),
    )
    .unwrap()
}

#[test]
fn v2_regional_multipliers_leave_saved_base_tier_and_mode_prices_intact() {
    let snapshot = saved_v2_catalog();
    for (provider, model_id, finding, expected) in [
        (
            "openai",
            "gpt-6.1-sol",
            "unsupported condition not (region)",
            &[
                ("cache_read", 100_000_000),
                ("cache_write", 2_500_000_000),
                ("input", 2_000_000_000),
                ("output", 10_000_000_000),
                ("cache_read.above_context.272000", 200_000_000),
                ("cache_write.above_context.272000", 5_000_000_000),
                ("input.above_context.272000", 4_000_000_000),
                ("output.above_context.272000", 15_000_000_000),
                ("cache_read.mode.fast", 200_000_000),
                ("cache_write.mode.fast", 5_000_000_000),
                ("input.mode.fast", 4_000_000_000),
                ("output.mode.fast", 20_000_000_000),
                ("cache_read.mode.flex", 50_000_000),
                ("cache_write.mode.flex", 1_250_000_000),
                ("input.mode.flex", 1_000_000_000),
                ("output.mode.flex", 5_000_000_000),
                ("cache_read.mode.ultrafast", 600_000_000),
                ("cache_write.mode.ultrafast", 15_000_000_000),
                ("input.mode.ultrafast", 12_000_000_000),
                ("output.mode.ultrafast", 60_000_000_000),
                ("cache_read.above_context.272000.mode.fast", 400_000_000),
                ("cache_write.above_context.272000.mode.fast", 10_000_000_000),
                ("input.above_context.272000.mode.fast", 8_000_000_000),
                ("output.above_context.272000.mode.fast", 30_000_000_000),
                ("cache_read.above_context.272000.mode.flex", 100_000_000),
                ("cache_write.above_context.272000.mode.flex", 2_500_000_000),
                ("input.above_context.272000.mode.flex", 2_000_000_000),
                ("output.above_context.272000.mode.flex", 7_500_000_000),
                (
                    "cache_read.above_context.272000.mode.ultrafast",
                    1_200_000_000,
                ),
                (
                    "cache_write.above_context.272000.mode.ultrafast",
                    30_000_000_000,
                ),
                ("input.above_context.272000.mode.ultrafast", 24_000_000_000),
                ("output.above_context.272000.mode.ultrafast", 90_000_000_000),
            ][..],
        ),
        (
            "anthropic",
            "claude-opus-5-5",
            "unsupported condition region (equals)",
            &[
                ("cache_read", 200_000_000),
                ("cache_write", 5_000_000_000),
                ("input", 4_000_000_000),
                ("output", 20_000_000_000),
                ("cache_read.mode.fast", 400_000_000),
                ("cache_write.mode.fast", 10_000_000_000),
                ("input.mode.fast", 8_000_000_000),
                ("output.mode.fast", 40_000_000_000),
            ][..],
        ),
        (
            "google-vertex",
            "gemini-3.8-flash",
            "unsupported condition not (region)",
            &[
                ("cache_read", 75_000_000),
                ("input", 750_000_000),
                ("output", 3_750_000_000),
                ("cache_read.mode.flex", 37_500_000),
                ("input.mode.flex", 375_000_000),
                ("output.mode.flex", 1_875_000_000),
                ("cache_read.mode.priority", 135_000_000),
                ("input.mode.priority", 1_350_000_000),
                ("output.mode.priority", 6_750_000_000),
            ][..],
        ),
    ] {
        let outcome = normalize_saved_model(&snapshot, provider, model_id);
        let actual: BTreeMap<_, _> = facts(&outcome)
            .into_iter()
            .filter_map(|(key, value)| {
                key.strip_prefix("rate.")
                    .filter(|_| value["state"] == "priced")
                    .map(|key| (key.to_owned(), value["units"].as_u64().unwrap()))
            })
            .collect();
        let expected: BTreeMap<_, u64> = expected
            .iter()
            .map(|(key, value)| (key.to_string(), *value))
            .collect();
        assert_eq!(actual, expected, "{provider}/{model_id}");
        assert!(
            outcome.findings.iter().any(|item| {
                item.key
                    == FindingKey::RefusedPrice {
                        role: "multipliers".into(),
                        detail: finding.into(),
                    }
                    && item.first_model_id.as_deref() == Some(model_id)
                    && item.occurrences == 1
            }),
            "{provider}/{model_id}: {:?}",
            outcome.findings
        );
    }
}

#[test]
fn v2_cache_only_context_band_keeps_nodecode_text_tier_prices() {
    let outcome = normalize_saved_model(&saved_v2_catalog(), "nodecode", "nodecode-cyber-v1");
    let actual: BTreeMap<_, _> = facts(&outcome)
        .into_iter()
        .filter(|(key, _)| key.contains(".above_context."))
        .map(|(key, value)| (key, value["units"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        actual,
        BTreeMap::from([
            ("rate.input.above_context.262144".to_owned(), 330_000_000),
            ("rate.output.above_context.262144".to_owned(), 1_320_000_000),
            (
                "rate.cache_read.above_context.262144".to_owned(),
                36_000_000
            ),
        ])
    );
}

#[test]
fn v2_context_gt_and_gte_use_exclusive_selector_keys() {
    let mut input = document();
    model(&mut input)["cost"]["text"]["output"]["overrides"] = json!([
        {"when": {"context": {"gte": 32}}, "price": 1},
        {"when": {"context": {"gt": 32}}, "price": 2}
    ]);
    add_refused_mode(&mut input);
    let outcome = normalize(&input);
    assert_mode_base_unchanged_by_refused_condition(&outcome);
    let actual = facts(&outcome);
    assert_unaffected(&actual);
    assert_eq!(
        actual["rate.output.above_context.31"]["units"],
        1_000_000_000
    );
    assert_eq!(
        actual["rate.output.above_context.32"]["units"],
        2_000_000_000u64
    );
    assert!(!actual.contains_key("rate.output.above_context.33"));
}

#[test]
fn v2_service_tier_override_uses_the_tier_unless_it_has_a_declared_mode() {
    let mut input = document();
    model(&mut input)["cost"]["text"]["output"]["overrides"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "price": 2}
    ]);
    add_refused_mode(&mut input);
    let outcome = normalize(&input);
    assert_mode_base_unchanged_by_refused_condition(&outcome);
    assert_eq!(
        facts(&outcome)["rate.output.mode.priority"]["units"],
        2_000_000_000
    );

    model(&mut input)["experimental"]["modes"]["fast"] = json!({"service_tier": "priority"});
    let outcome = normalize(&input);
    let actual = facts(&outcome);
    assert_unaffected(&actual);
    assert_eq!(actual["rate.output.mode.fast"]["units"], 2_000_000_000);
    assert!(!actual.contains_key("rate.output.mode.priority"));
}

#[test]
fn v2_service_tier_multiplier_is_exact_and_prices_only_named_roles() {
    let mut input = document();
    let cost = &mut model(&mut input)["cost"];
    cost["text"]["input"] = json!({"price": 0.0000000015, "cache": {"read": 1}});
    cost["multipliers"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": {"input": {"price": 2}}}}
    ]);
    add_refused_mode(&mut input);
    let outcome = normalize(&input);
    assert_mode_base_unchanged_by_refused_condition(&outcome);
    let actual = facts(&outcome);
    assert_unaffected(&actual);
    // Rounding the base to two nanodollars before multiplying would give four.
    assert_eq!(actual["rate.input"]["units"], 2);
    assert_eq!(actual["rate.input.mode.priority"]["units"], 3);
    assert!(!actual.contains_key("rate.output.mode.priority"));
    assert!(!actual.contains_key("rate.cache_read.mode.priority"));
}

#[test]
fn v2_declared_multiplier_mode_keeps_v1_base_scaling_without_tier_keys() {
    let mut input = document();
    let row = model(&mut input);
    row["experimental"]["modes"]["fast"] = json!({"service_tier": "priority"});
    row["cost"]["text"]["output"]["overrides"] = json!([
        {"when": {"context": {"gt": 32}}, "price": 1}
    ]);
    row["cost"]["multipliers"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": 2}},
        {"when": {"service_tier": {"equals": "flex"}}, "factor": {"text": 2}}
    ]);
    let outcome = normalize(&input);
    assert_mode_refused(&outcome, "flex", "tiered price");
    let actual = facts(&outcome);
    assert_unaffected(&actual);
    assert_eq!(actual["rate.output.mode.fast"]["units"], 250_000_000);
    assert_eq!(
        actual["rate.output.above_context.32"]["units"],
        1_000_000_000
    );
    assert!(!actual.contains_key("rate.output.mode.priority"));
    assert_eq!(
        actual["rate.output.above_context.32.mode.fast"]["units"],
        2_000_000_000u64
    );
    assert!(!actual.contains_key("rate.output.above_context.32.mode.flex"));
    assert!(actual.keys().all(|key| !key.contains(".mode.fast.")));
}

#[test]
fn v2_declared_mode_applies_each_multiplier_to_its_own_roles_in_any_order() {
    let input_rule =
        json!({"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": {"input": 2}}});
    let output_rule = json!({"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": {"output": 3}}});
    for rules in [[&input_rule, &output_rule], [&output_rule, &input_rule]] {
        let mut input = document();
        let row = model(&mut input);
        row["experimental"]["modes"]["fast"] = json!({"service_tier": "priority"});
        row["cost"]["text"]["input"] = json!({"price": 1, "overrides": [
            {"when": {"context": {"gt": 32}}, "price": 5}
        ]});
        row["cost"]["multipliers"] = json!(rules);
        let outcome = normalize(&input);
        assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);
        assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
        assert_unaffected(&facts(&outcome));
        let mut modes = token_rates(&outcome);
        modes.retain(|key, _| key.contains(".mode."));
        assert_eq!(
            modes,
            rates([
                ("rate.input.mode.fast", 2_000_000_000),
                ("rate.output.mode.fast", 375_000_000),
                ("rate.input.above_context.32.mode.fast", 10_000_000_000),
                ("rate.output.above_context.32.mode.fast", 375_000_000),
            ])
        );
    }
}

#[test]
fn v2_two_multipliers_for_one_role_refuse_the_mode_in_any_order() {
    let rule = |factor: Value| json!({"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": factor}});
    for (modes, name) in [
        (json!({"fast": {"service_tier": "priority"}}), "fast"),
        (json!({}), "priority"),
    ] {
        // The factors of the last pair agree, but nothing says whether to
        // apply them once or twice.
        for factors in [
            [json!(2), json!({"output": 3})],
            [json!({"output": 3}), json!(2)],
            [json!(2), json!(2)],
        ] {
            let mut input = document();
            let row = model(&mut input);
            row["experimental"]["modes"] = modes.clone();
            row["cost"]["multipliers"] = json!(factors.map(rule));
            let outcome = normalize(&input);
            assert_mode_refused(
                &outcome,
                name,
                &format!("conflicting multipliers for text.output.price in mode {name}"),
            );
            assert_eq!(outcome.catalog.models().next().unwrap().refused.len(), 1);
            assert_unaffected(&facts(&outcome));
        }
    }
}

#[test]
fn v2_empty_multiplier_factor_refuses_its_mode() {
    let mut input = document();
    model(&mut input)["cost"]["multipliers"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "factor": {}}
    ]);
    let outcome = normalize(&input);
    assert_mode_refused(&outcome, "priority", "names no priced base roles");
    assert_unaffected(&facts(&outcome));
}

#[test]
fn v2_same_spelling_different_tiers_do_not_chain_multipliers() {
    let mut input = document();
    let row = model(&mut input);
    row["experimental"]["modes"]["fast"] = json!({"service_tier": "priority"});
    row["cost"]["multipliers"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": 2}},
        {"when": {"service_tier": {"equals": "fast"}}, "factor": {"text": 2}}
    ]);
    add_refused_mode(&mut input);
    let outcome = normalize(&input);
    assert_mode_base_unchanged_by_refused_condition(&outcome);
    let actual = facts(&outcome);
    assert_unaffected(&actual);
    assert_eq!(actual["rate.output.mode.fast"]["units"], 250_000_000);
    assert!(!actual.contains_key("rate.output.mode.priority"));

    model(&mut input)["cost"]["multipliers"][1]["factor"]["text"] = json!(3);
    let outcome = normalize(&input);
    assert_mode_refused(&outcome, "fast", "conflicting prices");
    assert_unaffected(&facts(&outcome));
}

#[test]
fn v2_conflicting_named_and_direct_mode_rates_refuse_the_mode() {
    let mut input = document();
    let row = model(&mut input);
    row["experimental"]["modes"]["fast"] = json!({
        "service_tier": "priority", "cost": {"text": {"output": {"price": 1}}}
    });
    row["cost"]["text"]["output"]["overrides"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "price": 2}
    ]);
    let outcome = normalize(&input);
    assert_mode_refused(&outcome, "fast", "conflicting prices");
    let actual = facts(&outcome);
    assert_unaffected(&actual);
    assert!(!actual.contains_key("rate.output.mode.priority"));
}

/// The combined context and service-level rates, in billionths of a dollar.
fn combined_rates(outcome: &NormalizeV2Outcome) -> BTreeMap<String, u64> {
    facts(outcome)
        .into_iter()
        .filter(|(key, _)| key.contains(".above_context.") && key.contains(".mode."))
        .map(|(key, value)| (key, value["units"].as_u64().unwrap()))
        .collect()
}

#[test]
fn v2_override_with_both_context_and_service_tier_is_served_under_the_combined_key() {
    let mut input = document();
    // DigitalOcean's shape: every price is stated and none is a multiple.
    model(&mut input)["cost"]["text"] = json!({
        "input": {"price": 2.5, "cache": {"read": 0.25}, "overrides": [
            {"when": {"context": {"gt": 272000}}, "price": 5, "cache": {"read": 0.5}},
            {"when": {"service_tier": {"equals": "flex"}}, "price": 1.25, "cache": {"read": 0.13}},
            {"when": {"context": {"gt": 272000}, "service_tier": {"equals": "flex"}},
             "price": 2.5, "cache": {"read": 0.25}}
        ]},
        "output": {"price": 0.125, "overrides": [
            {"when": {"service_tier": {"equals": "priority"}, "context": {"gte": 33}}, "price": 2}
        ]}
    });
    let outcome = normalize(&input);
    assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);
    assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
    assert_unaffected(&facts(&outcome));
    assert_eq!(
        combined_rates(&outcome),
        rates([
            ("rate.input.above_context.272000.mode.flex", 2_500_000_000),
            (
                "rate.cache_read.above_context.272000.mode.flex",
                250_000_000
            ),
            ("rate.output.above_context.32.mode.priority", 2_000_000_000),
        ])
    );
    // A combined price says nothing about the band or the level alone.
    let actual = facts(&outcome);
    assert!(!actual.contains_key("rate.output.above_context.32"));
    assert!(!actual.contains_key("rate.output.mode.priority"));

    model(&mut input)["experimental"]["modes"]["fast"] = json!({"service_tier": "priority"});
    let named = combined_rates(&normalize(&input));
    assert_eq!(
        named["rate.output.above_context.32.mode.fast"],
        2_000_000_000
    );
    assert!(!named.contains_key("rate.output.above_context.32.mode.priority"));
}

#[test]
fn v2_stated_combined_price_wins_over_the_derived_one() {
    let mut input = document();
    let row = model(&mut input);
    row["experimental"]["modes"] = json!({"fast": {"service_tier": "priority"}});
    row["cost"]["text"]["output"]["overrides"] = json!([
        {"when": {"context": {"gt": 32}}, "price": 1},
        {"when": {"context": {"gt": 64}}, "price": 3},
        {"when": {"context": {"gt": 32}, "service_tier": {"equals": "priority"}}, "price": 1.5}
    ]);
    row["cost"]["multipliers"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": 2}}
    ]);
    let derived = ("rate.output.above_context.64.mode.fast", 6_000_000_000);
    let outcome = normalize(&input);
    assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);
    assert_eq!(
        combined_rates(&outcome),
        rates([
            ("rate.output.above_context.32.mode.fast", 1_500_000_000),
            derived
        ])
    );
    assert_eq!(
        facts(&outcome)["rate.output.mode.fast"]["units"],
        250_000_000
    );

    // An unreadable stated price is refused, not replaced by the derived one.
    model(&mut input)["cost"]["text"]["output"]["overrides"][2]["price"] = json!(-1);
    let outcome = normalize(&input);
    assert_refused_finding(&outcome, "negative price");
    assert_eq!(
        outcome.catalog.models().next().unwrap().refused,
        [RefusedFactScope::Fact(FactKey::from_stored(
            "rate.output.above_context.32.mode.fast".into()
        ))]
        .into()
    );
    assert_eq!(combined_rates(&outcome), rates([derived]));
}

#[test]
fn v2_combined_override_keeps_the_rules_for_refused_levels_and_conditions() {
    let base = facts(&normalize(&document()));
    let context = json!({"gt": 32});
    let tier = json!({"equals": "priority"});
    for (when, reason) in [
        (
            json!({"context": context, "service_tier": tier, "region": {"equals": "us"}}),
            "combined conditions",
        ),
        (
            json!({"context": context, "region": {"equals": "us"}}),
            "combined conditions",
        ),
        (
            json!({"context": {"lt": 32}, "service_tier": tier}),
            "unsupported context operator lt",
        ),
        (
            json!({"context": context, "service_tier": {"in": ["priority"]}}),
            "unsupported service_tier operator in",
        ),
        (
            json!({"context": context, "service_tier": {"equals": "scale"}}),
            "unsupported mode name",
        ),
    ] {
        let mut input = document();
        model(&mut input)["cost"]["text"]["output"]["overrides"] =
            json!([{"when": when, "price": 2}]);
        let outcome = normalize(&input);
        assert_refused_finding(&outcome, reason);
        assert_eq!(facts(&outcome), base, "{when}");
    }

    // Neither a mode's own cost nor a multiplier can state a combined price.
    let when = json!({"context": context, "service_tier": tier});
    let mut input = document();
    model(&mut input)["experimental"]["modes"]["flex"] = json!({"cost": {"text": {"output": {
        "price": 1, "overrides": [{"when": when, "price": 2}]
    }}}});
    model(&mut input)["cost"]["multipliers"] = json!([{"when": when, "factor": 2}]);
    let outcome = normalize(&input);
    assert_refused_finding(&outcome, "condition inside named mode");
    assert_refused_finding(&outcome, "combined conditions");
    assert_unaffected(&facts(&outcome));
    assert!(combined_rates(&outcome).is_empty());

    // A price per unit has no combined key, and its base price stays.
    let mut input = document();
    model(&mut input)["cost"]["audio"]["input"]["overrides"] = json!([{"when": when, "price": 2}]);
    let outcome = normalize(&input);
    assert_refused_finding(&outcome, "no admitted key for this unit");
    assert_eq!(facts(&outcome), base);
}

#[test]
fn v2_combined_price_of_a_tier_named_like_another_mode_must_agree_with_it() {
    let mut input = document();
    let row = model(&mut input);
    row["experimental"]["modes"]["fast"] = json!({"service_tier": "priority"});
    row["cost"]["text"]["output"]["overrides"] = json!([
        {"when": {"context": {"gt": 32}, "service_tier": {"equals": "priority"}}, "price": 2},
        {"when": {"context": {"gt": 32}, "service_tier": {"equals": "fast"}}, "price": 2}
    ]);
    let key = "rate.output.above_context.32.mode.fast";
    let outcome = normalize(&input);
    assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);
    assert_eq!(combined_rates(&outcome), rates([(key, 2_000_000_000)]));

    model(&mut input)["cost"]["text"]["output"]["overrides"][1]["price"] = json!(3);
    let outcome = normalize(&input);
    assert_refused_finding(&outcome, "conflicting prices");
    assert_eq!(
        outcome.catalog.models().next().unwrap().refused,
        [RefusedFactScope::Fact(FactKey::from_stored(key.into()))].into()
    );
    assert!(combined_rates(&outcome).is_empty());
    assert_unaffected(&facts(&outcome));
}

#[test]
fn v2_mixed_supported_and_unsupported_multiplier_is_not_partially_applied() {
    let mut input = document();
    model(&mut input)["cost"]["multipliers"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": 2}},
        {"when": {"service_tier": {"equals": "priority"}, "region": {"equals": "us"}}, "factor": {"text": 7}},
        {"when": {"date": {"gte": "2027-01-01"}, "region": {"equals": "us"}}, "factor": {"text": 9}},
        {"when": {"date": {"gte": "2027-01-01"}}, "factor": {"text": 3}}
    ]);
    let outcome = fusiform_core::normalize_models_dev_with(
        &serde_json::to_vec(&input).unwrap(),
        &ChargeUnitEvidence::none(),
        fusiform_core::Timestamp(1_798_761_600_000),
    )
    .unwrap();
    assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
    assert_refused_finding(&outcome, "combined conditions");
    assert_eq!(outcome.next_date_boundary_ms, None);
    let actual = facts(&outcome);
    assert_eq!(actual["rate.output"]["units"], 375_000_000);
    assert_eq!(actual["rate.output.mode.priority"]["units"], 750_000_000);
}

fn model(document: &mut Value) -> &mut Value {
    &mut document["provider"]["models"]["model"]
}

fn add_refused_mode(document: &mut Value) {
    model(document)["experimental"]["modes"]["ultrafast"] = json!({"cost": {"text": {"output": {
        "price": 8, "overrides": [{"when": {"region": {"equals": "us"}}, "price": 9}]
    }}}});
}

fn assert_mode_base_unchanged_by_refused_condition(outcome: &NormalizeV2Outcome) {
    let key = FactKey::from_stored("rate.output.mode.ultrafast".into());
    let model = outcome.catalog.models().next().unwrap();
    assert!(!model.refused.iter().any(|scope| scope.covers(&key)));
    assert_eq!(facts(outcome)[key.as_str()]["units"], 8_000_000_000u64);
    assert_refused_finding(outcome, "region");
}

fn assert_mode_refused(outcome: &NormalizeV2Outcome, mode: &str, reason: &str) {
    let model = outcome.catalog.models().next().unwrap();
    let scope = RefusedFactScope::ModeRates(Some(mode.to_owned()));
    assert!(model.refused.contains(&scope), "{:?}", outcome.findings);
    let old_key = FactKey::from_stored(format!("rate.output.mode.{mode}"));
    assert!(scope.covers(&old_key), "held price must not be withdrawn");
    assert!(!facts(outcome).contains_key(old_key.as_str()));
    assert_refused_finding(outcome, reason);
}

fn assert_refused_finding(outcome: &NormalizeV2Outcome, reason: &str) {
    assert!(
        outcome.findings.iter().any(|finding| {
            matches!(&finding.key, FindingKey::RefusedPrice {detail, ..} if detail.contains(reason))
                && finding.first_model_id.as_deref() == Some("model")
        }),
        "{reason} missing from {:?}",
        outcome.findings
    );
}

fn assert_refused_override(when: Value, reason: &str) {
    let mut input = document();
    let row = model(&mut input);
    row["cost"]["text"]["output"]["overrides"] = json!([
        {"when": when, "price": 2},
        {"when": {"context": {"gt": 128}}, "price": 1}
    ]);
    row["experimental"]["modes"]["fast"] = json!({"cost": {"text": {"output": {"price": 3}}}});
    let outcome = normalize(&input);
    let model = outcome.catalog.models().next().unwrap();
    assert!(model.refused.is_empty());
    let actual = facts(&outcome);
    assert_unaffected(&actual);
    assert_eq!(actual["rate.output.mode.fast"]["units"], 3_000_000_000u64);
    assert_eq!(
        actual["rate.output.above_context.128"]["units"],
        1_000_000_000
    );
    assert!(actual.keys().filter(|key| key.starts_with("rate.")).eq([
        "rate.input_audio.per_second",
        "rate.output",
        "rate.output.above_context.128",
        "rate.output.mode.fast"
    ]));
    assert_refused_finding(&outcome, reason);
}

macro_rules! refused_condition {
    ($test:ident, $reason:literal, $when:tt) => {
        #[test]
        fn $test() {
            assert_refused_override(json!($when), $reason);
        }
    };
}

refused_condition!(v2_context_lt_is_refused, "lt", {"context": {"lt": 32}});
refused_condition!(v2_context_lte_is_refused, "lte", {"context": {"lte": 32}});
refused_condition!(v2_context_eq_is_refused, "eq", {"context": {"eq": 32}});
refused_condition!(v2_context_equals_is_refused, "equals", {"context": {"equals": 32}});
refused_condition!(v2_context_band_is_refused, "lte", {"context": {"gt": 32, "lte": 64}});
refused_condition!(v2_unknown_operator_is_named_in_the_refusal, "future_operator", {"context": {"future_operator": 32}});
refused_condition!(v2_unknown_key_is_named_in_the_refusal, "future_key", {"future_key": {"equals": true}});
refused_condition!(v2_region_is_refused, "region", {"region": {"equals": "us"}});
refused_condition!(v2_utc_hours_is_refused, "utc_hours", {"utc_hours": {"gt": "02:00"}});
refused_condition!(v2_utc_days_is_refused, "utc_days", {"utc_days": {"in": ["sun"]}});
refused_condition!(v2_date_lt_is_refused, "date", {"date": {"lt": "2027-01-01"}});
refused_condition!(v2_invalid_calendar_date_is_refused, "invalid date", {"date": {"gte": "2027-02-29"}});
refused_condition!(v2_holiday_is_refused, "holiday", {"holiday": {"equals": "US"}});
refused_condition!(v2_resolution_is_refused, "resolution", {"resolution": {"equals": "720p"}});
refused_condition!(v2_quality_is_refused, "quality", {"quality": {"equals": "high"}});
refused_condition!(v2_duration_is_refused, "duration", {"duration": {"gt": 32}});

#[test]
fn v2_dated_service_tier_multipliers_switch_at_the_observation_boundary() {
    use fusiform_core::{normalize_models_dev_with, Timestamp};

    let mut body = document();
    let row = model(&mut body);
    row["experimental"]["modes"] = json!({
        "fast": {"service_tier": "priority"},
        "ultrafast": {}
    });
    row["cost"]["text"]["output"]["overrides"] = json!([
        {"when": {"context": {"gt": 32}}, "price": 1}
    ]);
    row["cost"]["multipliers"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": 2}},
        {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": "2027-03-01"}}, "factor": {"text": 3}},
        {"when": {"date": {"gte": "2027-03-01"}, "service_tier": {"equals": "ultrafast"}}, "factor": {"text": 6}},
        {"when": {"date": {"gte": "2027-03-02"}, "service_tier": {"equals": "ultrafast"}, "region": {"equals": "us"}}, "factor": {"text": 9}}
    ]);
    let bytes = serde_json::to_vec(&body).unwrap();
    let midnight = 1_803_859_200_000;
    for (at, ultrafast, next) in [
        (midnight - 1, 375_000_000, Some(midnight)),
        (midnight, 750_000_000, None),
        (midnight + 1, 750_000_000, None),
    ] {
        let outcome =
            normalize_models_dev_with(&bytes, &ChargeUnitEvidence::none(), Timestamp(at)).unwrap();
        let actual = facts(&outcome);
        assert_eq!(actual["rate.output.mode.ultrafast"]["units"], ultrafast);
        assert_eq!(actual["rate.output.mode.fast"]["units"], 250_000_000);
        assert_eq!(
            actual["rate.output.above_context.32"]["units"],
            1_000_000_000
        );
        assert!(actual.keys().all(|key| !key.contains(".mode.ultrafast.")));
        assert_unaffected(&actual);
        assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
        assert_refused_finding(&outcome, "region");
        assert_eq!(outcome.next_date_boundary_ms, next);
    }
}

#[test]
fn v2_combined_context_mode_rates_require_both_rates_and_use_the_observed_factor() {
    use fusiform_core::{normalize_models_dev_with, Timestamp};

    let mut body = document();
    let row = model(&mut body);
    row["experimental"]["modes"] = json!({
        "fast": {"service_tier": "priority"},
        "ultrafast": {},
        "flex": {"cost": {"text": {"input": {"price": 1}}}}
    });
    let band = json!([
        {"when": {"context": {"gt": 272000}}, "price": 4, "cache": {"read": 0.2}}
    ]);
    row["cost"]["text"]["input"] = json!({
        "price": 2, "cache": {"read": 0.1, "write": 2.5}, "overrides": band
    });
    row["cost"]["multipliers"] = json!([
        {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": {"input": 2}}},
        {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": "2027-03-01"}}, "factor": {"text": 3}},
        {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"gte": "2027-03-01"}}, "factor": {"text": 6}}
    ]);

    let mut without_band = body.clone();
    model(&mut without_band)["cost"]["text"]["input"]
        .as_object_mut()
        .unwrap()
        .remove("overrides");
    let midnight = 1_803_859_200_000;
    for (at, input, output, cache_read) in [
        (midnight - 1, 12_000_000_000u64, 375_000_000, 600_000_000),
        (midnight, 24_000_000_000, 750_000_000, 1_200_000_000),
    ] {
        let at = Timestamp(at);
        let read = |doc| {
            facts(
                &normalize_models_dev_with(
                    &serde_json::to_vec(doc).unwrap(),
                    &ChargeUnitEvidence::none(),
                    at,
                )
                .unwrap(),
            )
        };
        let priced = |units: u64| json!({"state": "priced", "units": units, "exponent": 9, "currency": "USD"});
        let mut existing = read(&without_band);
        existing.extend([
            (
                "rate.input.above_context.272000".to_owned(),
                priced(4_000_000_000),
            ),
            (
                "rate.output.above_context.272000".to_owned(),
                priced(125_000_000),
            ),
            (
                "rate.cache_read.above_context.272000".to_owned(),
                priced(200_000_000),
            ),
        ]);
        let actual = read(&body);
        let (combined, other): (BTreeMap<_, _>, BTreeMap<_, _>) = actual
            .into_iter()
            .partition(|(key, _)| key.contains(".above_context.") && key.contains(".mode."));
        assert_eq!(other, existing);
        assert_eq!(
            combined,
            BTreeMap::from([
                (
                    "rate.input.above_context.272000.mode.ultrafast".to_owned(),
                    priced(input)
                ),
                (
                    "rate.output.above_context.272000.mode.ultrafast".to_owned(),
                    priced(output)
                ),
                (
                    "rate.cache_read.above_context.272000.mode.ultrafast".to_owned(),
                    priced(cache_read)
                ),
                (
                    "rate.input.above_context.272000.mode.fast".to_owned(),
                    priced(8_000_000_000)
                ),
                (
                    "rate.cache_read.above_context.272000.mode.fast".to_owned(),
                    priced(400_000_000)
                ),
            ]),
            "observed at {at:?}"
        );
    }
}

#[test]
fn v2_tts_date_multipliers_use_the_observation_millisecond() {
    use fusiform_core::{normalize_models_dev_with, Timestamp};

    let evidence = ChargeUnitEvidence::none().with_output_audio_per_token(["provider"]);
    let midnight = 1_798_761_600_000;
    for (op, factor, input, audio) in [("lt", 0.5, 1.0, 18.0), ("gte", 2.0, 0.5, 9.0)] {
        let mut body = document();
        let row = model(&mut body);
        row["experimental"]["modes"] = json!({"flex": {}, "priority": {}});
        row["cost"] = json!({
            "text": {"input": {"price": input}},
            "audio": {"output": {"price": audio}},
            "multipliers": [
                {"when": {"date": {(op): "2027-01-01"}}, "factor": factor},
                {"when": {"service_tier": {"equals": "flex"}}, "factor": 0.5},
                {"when": {"service_tier": {"equals": "priority"}}, "factor": 1.8},
                {"when": {"batch": {"equals": true}}, "factor": {"text": 0.5, "audio": 0.5}}
            ]
        });
        let bytes = serde_json::to_vec(&body).unwrap();
        for (at, input, audio, next) in [
            (
                midnight - 1,
                500_000_000u64,
                9_000_000_000u64,
                Some(midnight),
            ),
            (midnight, 1_000_000_000, 18_000_000_000, None),
            (midnight + 1, 1_000_000_000, 18_000_000_000, None),
        ] {
            let outcome = normalize_models_dev_with(&bytes, &evidence, Timestamp(at)).unwrap();
            let rates = facts(&outcome);
            for (key, units) in [
                ("rate.input", input),
                ("rate.output_audio", audio),
                ("rate.input.mode.flex", input / 2),
                ("rate.output_audio.mode.flex", audio / 2),
                ("rate.input.mode.priority", input * 18 / 10),
                ("rate.output_audio.mode.priority", audio * 18 / 10),
            ] {
                assert_eq!(rates[key]["units"], units, "{op} at {at}: {key}");
            }
            assert_eq!(outcome.next_date_boundary_ms, next);
            assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
            assert_refused_finding(&outcome, "unsupported condition batch");
            assert_eq!(outcome.finding_counts()["refused_price"], 1);
        }
    }
}

/// Check whether a doubling multiplier applies at each instant, and which
/// instant the publisher is told to refresh at.
fn assert_schedule(when: &Value, instants: &[(i64, bool, Option<i64>)]) {
    let mut body = document();
    model(&mut body)["cost"]["multipliers"] = json!([{"when": when, "factor": 2}]);
    let bytes = serde_json::to_vec(&body).unwrap();
    for &(at, active, next) in instants {
        let outcome = fusiform_core::normalize_models_dev_with(
            &bytes,
            &ChargeUnitEvidence::none(),
            fusiform_core::Timestamp(at),
        )
        .unwrap();
        assert!(outcome.findings.is_empty(), "{when}");
        assert_eq!(outcome.next_date_boundary_ms, next, "{when} at {at}");
        let units = if active { 250_000_000 } else { 125_000_000 };
        assert_eq!(
            facts(&outcome)["rate.output"]["units"],
            units,
            "{when} at {at}"
        );
    }
}

const MINUTE: i64 = 60_000;
const DAY: i64 = 86_400_000;
const JAN_1: i64 = 1_798_761_600_000; // 2027-01-01T00:00Z

#[test]
fn v2_date_multiplier_comparisons_cover_whole_utc_days() {
    let end = JAN_1 + DAY;
    for op in ["gt", "gte", "lt", "lte"] {
        let when = json!({"date": {(op): "2027-01-01"}});
        let edge = if matches!(op, "gt" | "lte") {
            end
        } else {
            JAN_1
        };
        let after = op.starts_with('g');
        assert_schedule(
            &when,
            &[(edge - 1, !after, Some(edge)), (edge, after, None)],
        );
    }
    let day = [
        (JAN_1 - 1, false, Some(JAN_1)),
        (JAN_1, true, Some(end)),
        (end - 1, true, Some(end)),
        (end, false, None),
    ];
    assert_schedule(&json!({"date": {"equals": "2027-01-01"}}), &day);
    // Adjacent days are one period: the price does not change between them.
    assert_schedule(
        &json!({"date": {"in": ["2027-01-02", "2027-01-01"]}}),
        &[
            (JAN_1 - 1, false, Some(JAN_1)),
            (JAN_1, true, Some(end + DAY)),
            (end, true, Some(end + DAY)),
            (end + DAY, false, None),
        ],
    );
}

#[test]
fn v2_verda_offers_change_every_text_price_at_the_published_minute() {
    let deepseek = [
        ("rate.input", 300_000_000_u64, 75_000_000_u64),
        ("rate.cache_read", 12_000_000, 3_000_000),
        ("rate.output", 1_200_000_000, 300_000_000),
    ];
    let kimi = [
        ("rate.input", 1_900_000_000, 2_000_000_000),
        ("rate.cache_read", 190_000_000, 200_000_000),
        ("rate.output", 9_500_000_000, 10_000_000_000),
    ];
    for (prices, when, factor, boundary, expected) in [
        (
            [0.3, 0.012, 1.2],
            json!({"any": [
                {"date": {"gt": "2026-12-15"}},
                {"date": {"equals": "2026-12-15"}, "utc_hours": {"gte": "10:00"}}
            ]}),
            0.25,
            1_797_328_800_000, // 2026-12-15T10:00Z
            deepseek,
        ),
        (
            [0.3, 0.012, 1.2],
            json!({"any": [
                {"date": {"gt": "2026-12-02"}},
                {"date": {"equals": "2026-12-02"}, "utc_hours": {"gte": "11:15"}}
            ]}),
            0.25,
            1_796_210_100_000, // 2026-12-02T11:15Z
            deepseek,
        ),
        (
            [2.0, 0.2, 10.0],
            json!({"any": [
                {"date": {"lt": "2027-01-04"}},
                {"date": {"equals": "2027-01-04"}, "utc_hours": {"lt": "21:59"}}
            ]}),
            0.95,
            1_799_099_940_000, // 2027-01-04T21:59Z
            kimi,
        ),
    ] {
        let mut body = document();
        model(&mut body)["cost"] = json!({
            "text": {
                "input": {"price": prices[0], "cache": {"read": prices[1]}},
                "output": {"price": prices[2]}
            },
            "multipliers": [{"when": when, "factor": {"text": factor}}]
        });
        let bytes = serde_json::to_vec(&body).unwrap();
        for (at, after) in [
            // The day before, and both midnights of the boundary's own day.
            (boundary - DAY, false),
            (boundary - boundary % DAY, false),
            (boundary - MINUTE, false),
            (boundary - 1, false),
            (boundary, true),
            (boundary - boundary % DAY + DAY, true),
        ] {
            let outcome = fusiform_core::normalize_models_dev_with(
                &bytes,
                &ChargeUnitEvidence::none(),
                fusiform_core::Timestamp(at),
            )
            .unwrap();
            assert_eq!(
                outcome.next_date_boundary_ms,
                (!after).then_some(boundary),
                "{when} at {at}"
            );
            assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);
            assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
            let rates = facts(&outcome);
            for (key, old, new) in expected {
                let units = if after { new } else { old };
                assert_eq!(rates[key]["units"], units, "{key}: {when} at {at}");
            }
        }
    }
}

#[test]
fn v2_hours_on_a_fixed_day_combine_with_all_any_and_not() {
    let noon = JAN_1 + 12 * 60 * MINUTE;
    let two = JAN_1 + 14 * 60 * MINUTE;
    let end = JAN_1 + DAY;
    let between = [
        (JAN_1, false, Some(noon)),
        (noon, true, Some(two)),
        (two, false, None),
    ];
    for when in [
        json!({"all": [
            {"date": {"equals": "2027-01-01"}},
            {"utc_hours": {"gte": "12:00"}}, {"utc_hours": {"lt": "14:00"}}
        ]}),
        json!({
            "date": {"equals": "2027-01-01"}, "utc_hours": {"gte": "12:00"},
            "not": {"utc_hours": {"gte": "14:00"}}
        }),
    ] {
        assert_schedule(&when, &between);
    }
    assert_schedule(
        &json!({"not": {"date": {"equals": "2027-01-01"}, "utc_hours": {"gte": "12:00"}}}),
        &[
            (JAN_1, true, Some(noon)),
            (noon - 1, true, Some(noon)),
            (noon, false, Some(end)),
            (end, true, None),
        ],
    );
    // A time names a whole minute, as a date names a whole day.
    for (hours, start, stop) in [
        (json!({"gt": "12:00"}), noon + MINUTE, end),
        (json!({"lte": "12:00"}), JAN_1, noon + MINUTE),
        (json!({"equals": "12:00"}), noon, noon + MINUTE),
        (json!({"in": ["12:01", "12:00"]}), noon, noon + 2 * MINUTE),
    ] {
        assert_schedule(
            &json!({"date": {"equals": "2027-01-01"}, "utc_hours": hours}),
            &[
                (start - 1, false, Some(start)),
                (start, true, Some(stop)),
                (stop - 1, true, Some(stop)),
                (stop, false, None),
            ],
        );
    }
    // No minute of the day is after 23:59, so nothing ever changes.
    assert_schedule(
        &json!({"date": {"equals": "2027-01-01"}, "utc_hours": {"gt": "23:59"}}),
        &[(JAN_1, false, None), (end, false, None)],
    );
}

#[test]
fn v2_daily_hour_multipliers_stay_refused_without_withholding_the_base_price() {
    for (when, detail) in [
        (
            json!({"utc_hours": {"gte": "14:00"}}),
            "unsupported condition utc_hours (gte)",
        ),
        (
            json!({"any": [
                {"all": [{"utc_hours": {"gte": "01:00"}}, {"utc_hours": {"lt": "04:00"}}]},
                {"utc_hours": {"gte": "14:00"}}
            ]}),
            "unsupported condition any",
        ),
        (
            json!({"utc_days": {"in": ["mon"]}, "utc_hours": {"gte": "14:00"}}),
            "combined conditions",
        ),
    ] {
        let mut body = document();
        model(&mut body)["cost"]["multipliers"] = json!([{"when": when, "factor": 2}]);
        let outcome = normalize(&body);
        assert_refused_finding(&outcome, detail);
        assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
        assert_eq!(outcome.next_date_boundary_ms, None);
        assert_unaffected(&facts(&outcome));
    }
}

#[test]
fn v2_unevaluable_date_multiplier_refuses_only_prices_its_factor_could_change() {
    for (when, detail) in [
        (
            json!({"date": {"eq": "2027-01-01"}}),
            "unsupported condition date (eq)",
        ),
        (json!({"date": {"lt": "2027-02-29"}}), "invalid date"),
        (
            json!({"date": {"lt": "2027-01-01", "gte": "2026-01-01"}}),
            "date requires one operator",
        ),
        (
            // The hour is not tied to the day beside it, so it recurs daily.
            json!({"any": [
                {"date": {"equals": "2026-12-15"}},
                {"utc_hours": {"gte": "10:00"}}
            ]}),
            "unsupported condition any",
        ),
        (
            json!({"date": {"gt": "2026-12-15"}, "utc_hours": {"gte": "10:00"}}),
            "combined conditions",
        ),
        (
            json!({"not": {"date": {"equals": "2026-12-15"}}, "utc_hours": {"gte": "10:00"}}),
            "combined conditions",
        ),
        (
            json!({"date": {"equals": "2026-12-15"}, "utc_hours": {"gte": "24:00"}}),
            "combined conditions",
        ),
        (
            json!({"date": {"equals": "2026-12-15"}, "utc_hours": {"gte": "9:00"}}),
            "combined conditions",
        ),
        (
            json!({"date": {"equals": "2026-12-15"}, "utc_hours": {"after": "10:00"}}),
            "combined conditions",
        ),
        (
            json!({"date": {"equals": "2026-12-15"}, "utc_days": {"in": ["tue"]}}),
            "combined conditions",
        ),
    ] {
        let mut body = document();
        let row = model(&mut body);
        row["experimental"]["modes"] = json!({
            "fast": {}, "flex": {"cost": {"text": {"output": {"price": 1}}}}
        });
        row["cost"]["text"]["output"]["overrides"] = json!([
            {"when": {"context": {"gt": 32}}, "price": 0.5}
        ]);
        row["cost"]["multipliers"] = json!([
            {"when": {"service_tier": {"equals": "fast"}}, "factor": {"text": 2}},
            {"when": when, "factor": {"text": 0.5}}
        ]);
        let outcome = normalize(&body);
        let actual = facts(&outcome);
        let refused = &outcome.catalog.models().next().unwrap().refused;
        assert_refused_finding(&outcome, detail);
        for key in [
            "rate.output",
            "rate.output.above_context.32",
            "rate.output.mode.fast",
            "rate.output.above_context.32.mode.fast",
        ] {
            assert!(!actual.contains_key(key), "must not quote {key}");
            assert!(refused.contains(&RefusedFactScope::Fact(FactKey::from_stored(key.into()))));
        }
        assert_eq!(actual["rate.input_audio.per_second"]["units"], 625_000_000);
        assert_eq!(actual["rate.output.mode.flex"]["units"], 1_000_000_000);
        assert_eq!(actual["model.name"], "Example");
    }
}

#[test]
fn v2_date_with_unsupported_request_variant_does_not_refuse_base_prices() {
    let mut body = document();
    model(&mut body)["cost"]["multipliers"] = json!([
        {"when": {"date": {"lt": "2027-01-01"}, "not": {"region": {"equals": "us"}}}, "factor": 0.5}
    ]);
    let outcome = normalize(&body);
    assert_refused_finding(&outcome, "combined conditions");
    assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
    assert_unaffected(&facts(&outcome));
}

fn normalize_at(body: &Value, at: i64) -> NormalizeV2Outcome {
    fusiform_core::normalize_models_dev_with(
        &serde_json::to_vec(body).unwrap(),
        &ChargeUnitEvidence::none(),
        fusiform_core::Timestamp(at),
    )
    .unwrap()
}

/// The amounts of every token rate, in billionths of a dollar.
fn token_rates(outcome: &NormalizeV2Outcome) -> BTreeMap<String, u64> {
    facts(outcome)
        .into_iter()
        .filter(|(key, _)| key.starts_with("rate."))
        .map(|(key, value)| (key, value["units"].as_u64().unwrap()))
        .collect()
}

fn rates<const N: usize>(expected: [(&str, u64); N]) -> BTreeMap<String, u64> {
    expected.map(|(key, units)| (key.to_owned(), units)).into()
}

#[test]
fn v2_hy4_discount_excluding_batch_requests_applies_to_served_prices() {
    let mut body = document();
    model(&mut body)["cost"] = json!({
        "text": {
            "input": {"price": 0.834, "cache": {"read": 0.042}}, "output": {"price": 2.501}
        },
        "multipliers": [
            {"when": {"batch": {"equals": true}}, "factor": {"text": 0.5}},
            {"when": {"date": {"lt": "2027-01-01"}, "not": {"batch": {"equals": true}}},
             "factor": {"text": 0.5}}
        ]
    });
    for (at, next, input, cache_read, output) in [
        (
            JAN_1 - 1,
            Some(JAN_1),
            417_000_000,
            21_000_000,
            1_250_500_000,
        ),
        (JAN_1, None, 834_000_000, 42_000_000, 2_501_000_000),
    ] {
        let outcome = normalize_at(&body, at);
        assert_eq!(outcome.next_date_boundary_ms, next);
        assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
        assert_eq!(outcome.finding_counts()["refused_price"], 1);
        assert_refused_finding(&outcome, "unsupported condition batch");
        assert_eq!(
            token_rates(&outcome),
            rates([
                ("rate.input", input),
                ("rate.cache_read", cache_read),
                ("rate.output", output),
            ])
        );
    }
}

#[test]
fn v2_dated_override_excluding_batch_requests_starts_with_its_priority_and_flex_prices() {
    let mut body = document();
    model(&mut body)["cost"] = json!({
        "text": {
            "input": {"price": 3, "cache": {"read": 0.15}, "overrides": [
                {"when": {"date": {"gte": "2027-01-12"}, "not": {"batch": {"equals": true}}},
                 "price": 3, "cache": {"read": 0.15, "write": 3.75}}
            ]},
            "output": {"price": 15}
        },
        "multipliers": [
            {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": 1.8}},
            {"when": {"service_tier": {"equals": "flex"}}, "factor": {"text": 0.5}},
            {"when": {"batch": {"equals": true}}, "factor": {"text": 0.5}}
        ]
    });
    let start = JAN_1 + 11 * DAY;
    let before = rates([
        ("rate.input", 3_000_000_000),
        ("rate.input.mode.flex", 1_500_000_000),
        ("rate.input.mode.priority", 5_400_000_000),
        ("rate.cache_read", 150_000_000),
        ("rate.cache_read.mode.flex", 75_000_000),
        ("rate.cache_read.mode.priority", 270_000_000),
        ("rate.output", 15_000_000_000),
        ("rate.output.mode.flex", 7_500_000_000),
        ("rate.output.mode.priority", 27_000_000_000),
    ]);
    let mut after = before.clone();
    after.extend(rates([
        ("rate.cache_write", 3_750_000_000),
        ("rate.cache_write.mode.flex", 1_875_000_000),
        ("rate.cache_write.mode.priority", 6_750_000_000),
    ]));
    for (at, next, expected) in [(start - 1, Some(start), before), (start, None, after)] {
        let outcome = normalize_at(&body, at);
        assert_eq!(outcome.next_date_boundary_ms, next);
        assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
        assert_eq!(token_rates(&outcome), expected);
    }
}

#[test]
fn v2_batch_only_multiplier_never_touches_the_served_price() {
    for when in [
        json!({"batch": {"equals": true}}),
        json!({"not": {"batch": {"equals": false}}}),
        json!({"batch": {"equals": true}, "date": {"lt": "2027-01-01"}}),
        json!({"batch": {"equals": true}, "date": {"lt": "not a date"}}),
        json!({"batch": {"equals": true}, "service_tier": {"equals": "flex"}}),
    ] {
        let mut body = document();
        model(&mut body)["cost"]["multipliers"] = json!([{"when": when, "factor": {"text": 0.5}}]);
        let outcome = normalize(&body);
        assert_eq!(outcome.finding_counts()["refused_price"], 1, "{when}");
        assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
        assert_eq!(outcome.next_date_boundary_ms, None, "{when}");
        let actual = facts(&outcome);
        assert_unaffected(&actual);
        assert!(!actual.contains_key("rate.output.mode.flex"), "{when}");
    }
}

#[test]
fn v2_excluding_batch_requests_leaves_the_rest_of_the_condition_to_decide() {
    let not_batch = [
        ("not", json!({"batch": {"equals": true}})),
        ("batch", json!({"equals": false})),
    ];
    for (key, member) in not_batch {
        // Alone it always holds, for a multiplier and for an override.
        let mut body = document();
        let cost = &mut model(&mut body)["cost"];
        cost["text"]["output"]["overrides"] = json!([{"when": {key: member}, "price": 2}]);
        cost["multipliers"] = json!([{"when": {key: member}, "factor": {"text": 3}}]);
        let outcome = normalize(&body);
        assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);
        assert_eq!(outcome.next_date_boundary_ms, None);
        assert_eq!(token_rates(&outcome)["rate.output"], 6_000_000_000);

        // Beside another selector, that selector alone decides.
        let mut body = document();
        let cost = &mut model(&mut body)["cost"];
        cost["text"]["output"]["overrides"] = json!([
            {"when": {key: member, "context": {"gt": 32}}, "price": 2},
            {"when": {key: member, "service_tier": {"equals": "priority"}}, "price": 4}
        ]);
        let outcome = normalize(&body);
        assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);
        let actual = token_rates(&outcome);
        assert_eq!(actual["rate.output"], 125_000_000);
        assert_eq!(actual["rate.output.above_context.32"], 2_000_000_000);
        assert_eq!(actual["rate.output.mode.priority"], 4_000_000_000);

        let mut body = document();
        model(&mut body)["cost"]["multipliers"] = json!([
            {"when": {key: member, "service_tier": {"equals": "fast"}}, "factor": {"text": 3}},
            {"when": {key: member, "service_tier": {"equals": "ultrafast"},
                      "date": {"lt": "2027-01-01"}}, "factor": {"text": 3}}
        ]);
        for (at, ultrafast) in [(JAN_1 - 1, Some(&375_000_000)), (JAN_1, None)] {
            let outcome = normalize_at(&body, at);
            assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);
            let actual = token_rates(&outcome);
            assert_eq!(actual["rate.output"], 125_000_000);
            assert_eq!(actual["rate.output.mode.fast"], 375_000_000);
            assert_eq!(actual.get("rate.output.mode.ultrafast"), ultrafast);
        }
    }
    // Inside a group it is dropped, or decides the group, in the same way.
    for when in [
        json!({"all": [{"date": {"gte": "2027-01-01"}}, {"batch": {"equals": false}}]}),
        json!({"any": [{"date": {"gte": "2027-01-01"}}, {"batch": {"equals": true}}]}),
        json!({"any": [
            {"date": {"gte": "2027-01-01"}},
            {"batch": {"equals": true}, "region": {"equals": "us"}}
        ]}),
    ] {
        assert_schedule(
            &when,
            &[(JAN_1 - 1, false, Some(JAN_1)), (JAN_1, true, None)],
        );
    }
    assert_schedule(
        &json!({"any": [{"date": {"gte": "2027-01-01"}}, {"batch": {"equals": false}}]}),
        &[(JAN_1 - 1, true, None)],
    );
}

#[test]
fn v2_unreadable_date_excluding_batch_requests_withholds_the_price() {
    let mut body = document();
    model(&mut body)["cost"]["multipliers"] = json!([
        {"when": {"date": {"lt": "2027-02-29"}, "not": {"batch": {"equals": true}}}, "factor": 0.5}
    ]);
    let outcome = normalize(&body);
    assert_refused_finding(&outcome, "invalid date");
    assert!(!facts(&outcome).contains_key("rate.output"));
    let refused = &outcome.catalog.models().next().unwrap().refused;
    let output = RefusedFactScope::Fact(FactKey::from_stored("rate.output".into()));
    assert!(refused.contains(&output));
}

#[test]
fn v2_gte_date_price_starts_that_day_and_gt_starts_the_next() {
    use fusiform_core::{normalize_models_dev_with, Timestamp};

    let mut body = document();
    body["provider"]["models"]["model"]["cost"]["text"] = json!({
        "input": {"price":1, "overrides":[{"when":{"date":{"gte":"2027-01-01"}}, "price":2}]},
        "output": {"price":3, "overrides":[{"when":{"date":{"gt":"2027-01-01"}}, "price":4}]}
    });
    let bytes = serde_json::to_vec(&body).unwrap();
    let midnight = 1_798_761_600_000;
    for (at, expected, next) in [
        (midnight - 1, [1, 3], Some(midnight)),
        (midnight, [2, 3], Some(midnight + DAY)),
        (midnight + DAY, [2, 4], None),
    ] {
        let outcome =
            normalize_models_dev_with(&bytes, &ChargeUnitEvidence::none(), Timestamp(at)).unwrap();
        assert_eq!(outcome.next_date_boundary_ms, next);
        assert!(outcome.catalog.models().next().unwrap().refused.is_empty());
        let row = facts(&outcome);
        assert_eq!(row["rate.input"]["units"], expected[0] * 1_000_000_000_i64);
        assert_eq!(row["rate.output"]["units"], expected[1] * 1_000_000_000_i64);
    }
}

#[test]
fn v2_malformed_non_object_and_v1_documents_return_no_catalog() {
    let valid = document().to_string();
    let late_error = format!("{},\"zz-broken\":", valid.strip_suffix('}').unwrap());
    for input in [late_error.as_bytes(), b"{", b"{} []", br#"{"p":{"models":{"m":{"type":"chat","tool_call":true,"provider":{"api":"https://example.com"}}}}}"#] {
        assert!(matches!(normalize_models_dev_v2_with(input, &ChargeUnitEvidence::none()), Err(NormalizeError::DocumentParse { .. })));
    }
    assert_eq!(
        normalize_models_dev_v2_with(b"[]", &ChargeUnitEvidence::none()),
        Err(NormalizeError::NotAProviderMap)
    );
}
