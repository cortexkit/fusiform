//! The wire crate's fact table, held against the real producer.
//!
//! `SERVED_FACTS` is the only place a consumer can learn which served fields
//! may change their request bytes. That distinction lived in fusiform's charter
//! and in one conversation with the consumer who named the three byte-affecting
//! fields — neither reachable from the artifact a consumer compiles against,
//! which made it a relationship recorded nowhere a check could see.
//!
//! This test lives in `fusiform-module` rather than beside the other vocabulary
//! tests because it needs both the producer and the wire crate, and
//! `fusiform-protocol` stays a leaf: a consumer compiling against it must not
//! pull in the store.
//!
//! # What this test could NOT have told me, stated because it is not obvious
//!
//! ASTRO's test for a check worth trusting: could this artifact have told me I
//! was wrong? Applied here, the answer differs by claim, and only one of the
//! three is genuinely checked from this side.
//!
//! **The key set: yes.** It comes from the real normalizer over real upstream
//! bytes. A fact appearing or vanishing reddens this, and neither the table nor
//! my belief about it can prevent that.
//!
//! **Rates are money: yes, structurally.** The key prefix determines the class,
//! so a rate classified otherwise is a contradiction the code can find.
//!
//! **The classification of everything else: NO.** Whether
//! `capability.attachment` is advisory or byte-affecting is a fact about a
//! CONSUMER'S RENDERER, and nothing in this repository can contradict me about
//! it. The three byte-affecting entries are marked as such because BROCA read
//! them out of their own source and told me; the advisory entries are advisory
//! because nobody has said otherwise, which is a weaker claim wearing the same
//! typeface.
//!
//! That asymmetry is not fixable from here and pretending otherwise would be
//! the defect this file exists to prevent. It is why the classification carries
//! attribution in `SERVED_FACTS` rather than reading as fusiform's own
//! determination, and why the standing question to consumers is whether the
//! byte-affecting set is still complete rather than whether it looks right.

use fusiform_store::ingest::fact_keys_of;

/// The wire crate's fact table lists exactly the facts fusiform serves.
///
/// `SERVED_FACTS` is the only place a consumer can learn which fields may
/// change their request bytes — the distinction lived in fusiform's charter and
/// in one conversation, neither of which is reachable from the artifact a
/// consumer compiles against. That made it a relationship recorded nowhere a
/// check could see, which is the failure mode this test exists to prevent
/// recurring.
///
/// A table nobody checks drifts, and a drifted table is worse than none: it
/// tells a consumer a fact is advisory while the producer serves it as
/// byte-affecting. So the table is held against the real producer — the
/// normalizer running over real upstream bytes, plus the existence fact that
/// ingest writes from presence logic.
#[test]
fn the_wire_fact_table_matches_what_the_producer_emits() {
    use fusiform_protocol::{FactClass, SERVED_FACTS};

    let catalog = fusiform_module::seed::catalog().expect("the v2 seed must normalize");
    // The pinned seed predates upstream's Gemini Live 1 listing.
    let live = fusiform_core::normalize_models_dev(super::media_catalog::V2_LIVE_MEDIA_PRICES)
        .expect("the Live price excerpt must normalize");

    let mut produced: Vec<String> = Vec::new();
    for model in catalog.models().chain(live.catalog.models()) {
        for key in fact_keys_of(model) {
            produced.push(key.as_str().to_string());
        }
    }
    // Written by plan_ingest from presence logic rather than from a model's
    // fields, so it never appears in fact_keys_of.
    produced.push("existence".to_string());
    produced.sort();
    produced.dedup();

    let tabled: Vec<&str> = SERVED_FACTS.iter().map(|f| f.key).collect();

    // Every produced fact must be in the table. A fact a consumer receives and
    // cannot classify is exactly the gap this closes.
    for key in &produced {
        if key.contains(".above_context.") && key.contains(".mode.") {
            assert!(
                tabled
                    .iter()
                    .any(|fact| fusiform_protocol::served_fact_key_matches(fact, key)),
                "combined rate {key:?} has no registered fact family"
            );
            continue;
        }
        if key.contains(".above_context.") {
            // Tiered keys carry an upstream threshold; the base class is what
            // the table describes, checked below.
            let base = key.split_once(".above_context.").unwrap().0;
            assert!(
                tabled.contains(&base),
                "tiered fact {key:?} has base {base:?}, which the wire table does not list"
            );
            continue;
        }
        if key.contains(".mode.") {
            // Mode rates carry the upstream's mode name; the base class is
            // what the table describes, as for tiers.
            let base = key.split_once(".mode.").unwrap().0;
            assert!(
                tabled.contains(&base),
                "mode fact {key:?} has base {base:?}, which the wire table does not list"
            );
            continue;
        }
        assert!(
            tabled.contains(&key.as_str()),
            "the producer emits {key:?} and the wire table does not list it — a \
             consumer receiving it cannot tell whether it affects their request bytes"
        );
    }

    // And every tabled fact must be produced, or the table promises something
    // that never arrives. A curated-only fact is produced by the curated rows
    // rather than by the normalizer; see `CURATED_ONLY`.
    let mut curated: Vec<String> = fusiform_module::curated_models::models()
        .values()
        .flat_map(|row| row.facts.keys())
        .filter(|key| !is_curated_media_family_instance(key))
        .cloned()
        .collect();
    // These facts must reach the wire, not just load from the curated file.
    for case in super::golden_payload::render_curated_media_engines().values() {
        for facts in case["response"]["models"].as_object().unwrap().values() {
            curated.extend(
                facts
                    .as_object()
                    .unwrap()
                    .keys()
                    .filter(|key| is_curated_media_family_instance(key))
                    .cloned(),
            );
        }
    }
    let (store, _dir) = super::curated_wire::store();
    super::curated_wire::plant_retired_alias_with_successor(&store);
    let response = super::curated_wire::get(&store, serde_json::json!({"include_retired":true}));
    curated.extend(response.models.values().flat_map(|facts| {
        facts
            .keys()
            .filter(|key| {
                CURATED_ONLY.contains(&key.as_str())
                    || LINEAGE_ONLY.contains(&key.as_str())
                    || WIRE_ONLY.contains(&key.as_str())
            })
            .cloned()
    }));
    let (v2, _dir) = super::media_catalog::v2_seed_store(&[("typesafe", "jev-1.13.0")]);
    let decision = super::curated_wire::get(
        &v2,
        serde_json::json!({"provider_id":"typesafe","model_id":"jev-1.13.0","fact_prefixes":["model.kind"]}),
    );
    assert_eq!(
        decision.models["typesafe/jev-1.13.0"]["model.kind"],
        "decision"
    );
    curated.extend(decision.models["typesafe/jev-1.13.0"].keys().cloned());
    // An addition-only fact is produced by a shipped addition row.
    curated.extend(
        fusiform_module::fact_overrides::overrides()
            .values()
            .filter(|row| row.replaces.is_null())
            .map(|row| row.fact_key.clone()),
    );
    // The upstream snapshot does not contain speed pairings or mark which
    // unpaired Fireworks routers must be pinned rather than auto-selected.
    for case in super::golden_payload::render_speed_twins().values() {
        for facts in case["response"]["models"].as_object().unwrap().values() {
            curated.extend(
                facts
                    .as_object()
                    .unwrap()
                    .keys()
                    .filter(|key| {
                        fusiform_module::speed_twins::KEYS.contains(&key.as_str())
                            || key.as_str() == fusiform_module::speed_twins::VARIANT_OF
                    })
                    .cloned(),
            );
        }
    }
    // Quality facts come from recorded operator judgments, not upstream rows.
    // Exercise their actual serving path.
    let quality = super::golden_payload::render_synthetic_quality_scores();
    curated.extend(
        quality["response"]["models"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|facts| {
                facts
                    .as_object()
                    .unwrap()
                    .keys()
                    .inspect(|key| {
                        assert!(
                            QUALITY_ONLY.iter().any(|family| {
                                fusiform_protocol::served_fact_key_matches(family, key)
                            }),
                            "untabled quality fact: {key}"
                        );
                    })
                    .cloned()
            }),
    );
    let media = super::golden_payload::render_media_quality();
    let marks = super::golden_payload::render_quality_tools();
    for case in media.values().chain(marks.values()) {
        if let Some(models) = case["response"]["models"].as_object() {
            curated.extend(models.values().flat_map(|facts| {
                facts
                    .as_object()
                    .unwrap()
                    .keys()
                    .filter(|key| QUALITY_ONLY.contains(&key.as_str()))
                    .cloned()
            }));
        }
    }
    // Collect keys from actual current and dated served vectors rather than
    // exempting curated facts from the vocabulary check.
    for case in super::golden_payload::render_cache_lifetimes().values() {
        for facts in case["response"]["models"].as_object().unwrap().values() {
            for key in
                facts.as_object().unwrap().keys().filter(|key| {
                    key.as_str() == "capability.cache_lifetimes" || key.contains(".ttl.")
                })
            {
                if key.contains(".mode.") {
                    assert!(
                        CACHE_ONLY.iter().any(|family| {
                            tabled.contains(family)
                                && fusiform_protocol::served_fact_key_matches(family, key)
                        }),
                        "untabled mode and lifetime fact: {key}"
                    );
                    curated.push(key.clone());
                    continue;
                }
                if let Some((base, ttl)) = key.split_once(".ttl.") {
                    assert!(
                        ["5m", "1h", "30m", "12h"].contains(&ttl),
                        "invalid TTL selector: {key}"
                    );
                    if let Some((class, threshold)) = base.split_once(".above_context.") {
                        assert_eq!(class, "rate.cache_write");
                        assert!(
                            threshold.parse::<u64>().is_ok(),
                            "invalid context selector: {key}"
                        );
                    } else {
                        assert_eq!(base, "rate.cache_write");
                    }
                }
                let base = key.split(".ttl.").next().unwrap();
                let base = base.split(".above_context.").next().unwrap();
                assert!(
                    tabled.contains(&base),
                    "untabled cache lifetime fact: {key}"
                );
                curated.push(base.to_string());
            }
        }
    }
    let audio = super::input_audio_rates::current_audio_response();
    for (identity, facts) in audio["models"].as_object().unwrap() {
        if facts.get("limit.audio_tokens_per_second").is_some() {
            let expected = match identity.as_str() {
                "google/gemini-3.8-flash"
                | "google/gemini-3.5-transcribe"
                | "google/gemini-3.5-transcribe-live" => 25,
                "google/gemini-4-hydrogen" | "google/antigravity-gemini-4-hydrogen" => 31,
                _ => 32,
            };
            assert_eq!(
                facts["limit.audio_tokens_per_second"], expected,
                "{identity}"
            );
            assert!(facts.get("rate.input_audio").is_some());
            curated.push("limit.audio_tokens_per_second".to_string());
        }
    }
    for case in super::golden_payload::render_attachment_limits().values() {
        for facts in case["response"]["models"].as_object().unwrap().values() {
            for (key, value) in facts.as_object().unwrap() {
                assert!(
                    attachment_fact_is_registered(key, &tabled),
                    "untabled attachment fact: {key}"
                );
                match key.as_str() {
                    "capability.image_formats"
                    | "capability.document_formats"
                    | "limit.images_per_request.counted_kinds" => {
                        let list = value.as_array().unwrap();
                        assert!(!list.is_empty(), "{key}");
                        let strings: Vec<_> =
                            list.iter().map(|item| item.as_str().unwrap()).collect();
                        assert!(
                            strings.windows(2).all(|pair| pair[0] < pair[1]),
                            "{key}: {value}"
                        );
                        assert!(
                            strings.iter().all(|item| match key.as_str() {
                                "capability.image_formats" => item.starts_with("image/"),
                                "capability.document_formats" => item.contains('/'),
                                _ => matches!(*item, "document" | "image"),
                            }),
                            "{key}: {value}"
                        );
                    }
                    _ => assert!(value.as_u64().is_some_and(|n| n > 0), "{key}: {value}"),
                }
                curated.push(key.clone());
            }
        }
    }
    let temperature = super::golden_payload::render_temperature();
    let accepted = &temperature["catalog.get — temperature accepted with range"]["response"]
        ["models"]["openai/gpt-4.1"];
    assert_eq!(accepted["limit.temperature_min"], serde_json::json!(0));
    assert_eq!(accepted["limit.temperature_max"], serde_json::json!(2));
    for key in TEMPERATURE_ONLY {
        assert!(accepted.get(key).is_some());
        curated.push(key.to_string());
    }
    // Collect window rates from the served price-window vectors.
    for case in super::golden_payload::render_time_windows().values() {
        for facts in case["response"]["models"]
            .as_object()
            .into_iter()
            .flat_map(|models| models.values())
        {
            curated.extend(
                facts
                    .as_object()
                    .unwrap()
                    .keys()
                    .filter(|key| fusiform_protocol::time_window_key(key).is_some())
                    .cloned(),
            );
        }
    }
    for case in super::golden_payload::render_own_models().values() {
        for facts in case["response"]["models"].as_object().unwrap().values() {
            for key in facts.as_object().unwrap().keys() {
                assert!(
                    tabled.contains(&key.as_str()),
                    "untabled own-model fact: {key}"
                );
                curated.push(key.clone());
            }
        }
    }
    let unproduced = unproduced_tabled_facts(&produced, &curated, &tabled);
    assert!(unproduced.is_empty(), "{}", unproduced.join("\n"));

    // The fields BROCA enumerated from their own render path, named
    // individually rather than counted: a count would pass if one were swapped
    // for another.
    //
    // `limit.output` is deliberately NOT here. It was byte-affecting on my
    // belief that a consumer rendered it as a request parameter, and BROCA
    // enumerated `resolve_frozen` and found zero reads of it — their output cap
    // comes from the caller's max_tokens. That correction is the reason this
    // list is short: it is what a consumer read out of their source, not what
    // the field names suggest.
    for key in [
        "limit.context",
        "capability.reasoning",
        "wire.family",
        "capability.temperature",
        "limit.temperature_min",
        "limit.temperature_max",
    ] {
        let fact = SERVED_FACTS
            .iter()
            .find(|f| f.key == key)
            .unwrap_or_else(|| panic!("{key} must be in the table"));
        assert_eq!(
            fact.class,
            FactClass::ByteAffecting,
            "{key} is rendered into a provider request by a consumer; \
             classifying it as advisory tells them a wrong value is cosmetic"
        );
    }

    let structured_output = SERVED_FACTS
        .iter()
        .find(|f| f.key == "capability.structured_output")
        .expect("capability.structured_output is served");
    assert_eq!(
        structured_output.class,
        FactClass::Advisory,
        "the upstream model claim does not establish route-specific enforcement"
    );
    for key in ["wire.npm", "wire.api", "wire.shape"] {
        assert_eq!(
            SERVED_FACTS
                .iter()
                .find(|fact| fact.key == key)
                .unwrap()
                .class,
            FactClass::Advisory,
            "connection claims leave transport interpretation to the consumer"
        );
    }
    for key in QUALITY_ONLY
        .iter()
        .chain(LINEAGE_ONLY)
        .chain(AUDIO_ONLY)
        .chain(ATTACHMENT_ONLY)
    {
        assert_eq!(
            SERVED_FACTS
                .iter()
                .find(|fact| fact.key == *key)
                .unwrap()
                .class,
            FactClass::Advisory
        );
    }

    // Every rate is money. A rate classified as advisory would tell a consumer
    // that a wrong value cannot cost anything.
    for fact in SERVED_FACTS.iter().filter(|f| f.key.starts_with("rate.")) {
        assert_eq!(
            fact.class,
            FactClass::Money,
            "{} is a rate and must be classified as money",
            fact.key
        );
    }
}

/// Every price for something other than tokens that a curated row may state is in the
/// table that consumers read.
#[test]
fn every_unit_rate_that_curation_may_state_is_tabled() {
    let keys = fusiform_curate::curated_models::UNIT_BILLED_RATE_KEYS;
    let missing: Vec<_> = keys
        .iter()
        .filter(|key| {
            !fusiform_protocol::SERVED_FACTS
                .iter()
                .any(|fact| fusiform_protocol::served_fact_key_matches(fact.key, key))
        })
        .collect();
    assert!(!keys.is_empty() && missing.is_empty(), "{missing:?}");
}

/// Served facts that only fusiform's curation can supply.
///
/// models.dev publishes no such field, so the normalizer must never produce
/// one. `model.kind` is also derived at serve time from the stored
/// `model.type` when that is `decision` or `extraction`, but it is never part
/// of the stored upstream projection.
pub(crate) const CURATED_ONLY: &[&str] = &[
    "model.kind",
    "route.reasoning_wire_ids",
    "route.reasoning_default",
    "route.mode_wire_ids",
    "route.mode_labels",
    "model.mode_of",
    "model.variant_of",
    "successor",
    "rate.request.per_request",
];

// These media facts must appear in an actual response and in the golden
// fixture, even if the curated rows that serve them are put on hold.
const CURATED_MEDIA_ONLY: &[&str] = &[
    "limit.output_duration_min_ms",
    "limit.input_characters",
    "capability.output_formats",
    "rate.output_image.per_image.resolution.<value>",
    "rate.output_video.per_second.audio.<value>",
    "rate.output_video.per_video.resolution.<value>",
    "rate.output_image.per_image.resolution.<value>.quality.<value>",
    "rate.input_audio.per_second.multilingual.<value>",
    "rate.input_audio.per_second.keyterms.<value>",
    "rate.output_video.per_second.resolution.<value>",
    "rate.input.per_utf8_byte",
    "rate.input.per_utf16_unit",
    "rate.output_audio.per_second",
    "rate.output_image.per_image",
    "rate.output_video.per_second",
];

fn is_curated_media_family_instance(key: &str) -> bool {
    CURATED_MEDIA_ONLY
        .iter()
        .any(|family| fusiform_protocol::served_fact_key_matches(family, key))
}

#[test]
fn curated_media_served_vocabulary_is_exact() {
    use std::collections::BTreeSet;

    let cases = super::golden_payload::render_curated_media_engines();
    // Pin concrete keys independently of the curated data and grammar. A
    // family match alone would miss a dropped variant or an extra base price.
    for (name, identity, input, output, media_keys) in [
        (
            "Flux 3 Image",
            "fal/blackforestlabs/flux-3/text-to-image",
            &["text"][..],
            "image",
            &[
                "capability.aspect_ratios",
                "capability.output_formats",
                "rate.output_image.per_image.resolution.768sq",
                "rate.output_image.per_image.resolution.1k",
                "rate.output_image.per_image.resolution.1_5k",
                "rate.output_image.per_image.resolution.2k",
                "rate.output_image.per_image.resolution.4k",
            ][..],
        ),
        (
            "Kling Video v3 Pro",
            "fal/fal-ai/kling-video/v3/pro/text-to-video",
            &["text"],
            "video",
            &[
                "capability.aspect_ratios",
                "capability.output_audio",
                "capability.output_formats",
                "limit.output_duration_min_ms",
                "limit.output_duration_ms",
                "rate.output_video.per_second.audio.off",
                "rate.output_video.per_second.audio.on",
                "rate.output_video.per_second.audio.voice_control",
            ],
        ),
        (
            "Kling Video v3 Pro from a picture",
            "fal/fal-ai/kling-video/v3/pro/image-to-video",
            &["text", "image"],
            "video",
            &[
                "capability.output_audio",
                "capability.output_formats",
                "limit.output_duration_min_ms",
                "limit.output_duration_ms",
                "rate.output_video.per_second.audio.off",
                "rate.output_video.per_second.audio.on",
            ],
        ),
        (
            "MiniMax Speech-02 HD",
            "fal/fal-ai/minimax/speech-02-hd",
            &["text"],
            "audio",
            &["limit.input_characters", "rate.input.per_character"],
        ),
        (
            "Wan 2.2 t2v fast",
            "replicate/wan-video/wan-2.2-t2v-fast",
            &["text"],
            "video",
            &[
                "capability.aspect_ratios",
                "capability.output_audio",
                "capability.output_formats",
                "limit.output_duration_min_ms",
                "limit.output_duration_ms",
                "rate.output_video.per_video.resolution.480p",
                "rate.output_video.per_video.resolution.720p",
            ],
        ),
        (
            "Deepgram Nova-3",
            "deepgram/nova-3",
            &["audio"],
            "text",
            &[
                "capability.output_formats",
                "rate.input_audio.per_second.multilingual.off",
                "rate.input_audio.per_second.multilingual.on",
            ],
        ),
        (
            "AssemblyAI-STT-3.7",
            "assemblyai/assemblyai-stt-3-7",
            &["audio"],
            "text",
            &[
                "capability.output_formats",
                "rate.input_audio.per_second.keyterms.off",
                "rate.input_audio.per_second.keyterms.on",
            ],
        ),
        (
            "Speechmatics Enhanced",
            "speechmatics/enhanced",
            &["audio"],
            "text",
            &["capability.output_formats", "rate.input_audio.per_second"],
        ),
        (
            "Rev AI Reverb",
            "revai/machine",
            &["audio"],
            "text",
            &["capability.output_formats", "rate.input_audio.per_second"],
        ),
        (
            "Fish Audio S3 Pro",
            "fish-audio/s3-pro",
            &["text"],
            "audio",
            &["capability.output_formats", "rate.input.per_utf8_byte"],
        ),
        (
            "Inworld TTS-2",
            "inworld/inworld-tts-2",
            &["text"],
            "audio",
            &[
                "limit.input_characters",
                "capability.output_formats",
                "rate.input.per_utf16_unit",
            ],
        ),
        (
            "Rime Coda v2",
            "rime/coda",
            &["text"],
            "audio",
            &[
                "limit.input_characters",
                "capability.output_formats",
                "rate.output_audio.per_second",
            ],
        ),
        (
            "Murf Falcon 2.1",
            "murf/falcon-2.1",
            &["text"],
            "audio",
            &[
                "limit.input_characters",
                "capability.output_formats",
                "rate.input.per_character",
            ],
        ),
        (
            "FLUX 3.1 Image",
            "bfl/flux-3.1-image",
            &["text", "image"],
            "image",
            &[
                "capability.aspect_ratios",
                "capability.output_formats",
                "rate.output_image.per_image.resolution.1k.quality.quality",
                "rate.output_image.per_image.resolution.1k.quality.fast",
                "rate.output_image.per_image.resolution.1_5k.quality.quality",
                "rate.output_image.per_image.resolution.1_5k.quality.fast",
                "rate.output_image.per_image.resolution.2k.quality.quality",
                "rate.output_image.per_image.resolution.2k.quality.fast",
                "rate.output_image.per_image.resolution.2_5k.quality.quality",
                "rate.output_image.per_image.resolution.2_5k.quality.fast",
                "rate.output_image.per_image.resolution.3_5k.quality.quality",
                "rate.output_image.per_image.resolution.3_5k.quality.fast",
                "rate.output_image.per_image.resolution.4k.quality.quality",
                "rate.output_image.per_image.resolution.4k.quality.fast",
            ],
        ),
        (
            "Recraft V4.1",
            "recraft/recraftv4_1",
            &["text", "image"],
            "image",
            &[
                "limit.input_characters",
                "capability.aspect_ratios",
                "capability.output_formats",
                "rate.output_image.per_image",
            ],
        ),
        (
            "Ideogram 4.6",
            "ideogram/ideogram-4-6",
            &["text", "image"],
            "image",
            &[
                "limit.input_characters",
                "rate.output_image.per_image.resolution.1k.quality.very_low",
                "rate.output_image.per_image.resolution.1k.quality.low",
                "rate.output_image.per_image.resolution.1k.quality.medium",
                "rate.output_image.per_image.resolution.1k.quality.high",
                "rate.output_image.per_image.resolution.2k.quality.very_low",
                "rate.output_image.per_image.resolution.2k.quality.low",
                "rate.output_image.per_image.resolution.2k.quality.medium",
                "rate.output_image.per_image.resolution.2k.quality.high",
                "rate.output_image.per_image.resolution.4k.quality.low",
                "rate.output_image.per_image.resolution.4k.quality.medium",
                "rate.output_image.per_image.resolution.4k.quality.high",
            ],
        ),
        (
            "Bria Fibo 2",
            "bria/fibo-2",
            &["text", "image"],
            "image",
            &[
                "capability.aspect_ratios",
                "capability.output_formats",
                "rate.output_image.per_image",
            ],
        ),
        (
            "Runway Gen-4.5",
            "runway/gen4.5",
            &["text", "image"],
            "video",
            &[
                "limit.output_duration_min_ms",
                "limit.output_duration_ms",
                "limit.input_characters",
                "capability.aspect_ratios",
                "capability.output_formats",
                "rate.output_video.per_second",
            ],
        ),
        (
            "LTX-2.5 Pro",
            "ltx/ltx-2-5-pro",
            &["text", "image"],
            "video",
            &[
                "limit.output_duration_min_ms",
                "limit.output_duration_ms",
                "capability.aspect_ratios",
                "capability.output_audio",
                "capability.output_formats",
                "rate.output_video.per_second.resolution.1280x720",
                "rate.output_video.per_second.resolution.720x1280",
                "rate.output_video.per_second.resolution.720x720",
                "rate.output_video.per_second.resolution.1080x720",
                "rate.output_video.per_second.resolution.720x1080",
                "rate.output_video.per_second.resolution.1920x1080",
                "rate.output_video.per_second.resolution.1080x1920",
                "rate.output_video.per_second.resolution.1080x1080",
                "rate.output_video.per_second.resolution.1620x1080",
                "rate.output_video.per_second.resolution.1080x1620",
                "rate.output_video.per_second.resolution.2560x1440",
                "rate.output_video.per_second.resolution.1440x2560",
                "rate.output_video.per_second.resolution.1440x1440",
                "rate.output_video.per_second.resolution.2160x1440",
                "rate.output_video.per_second.resolution.1440x2160",
                "rate.output_video.per_second.resolution.3840x2160",
                "rate.output_video.per_second.resolution.2160x3840",
                "rate.output_video.per_second.resolution.2160x2160",
                "rate.output_video.per_second.resolution.3240x2160",
                "rate.output_video.per_second.resolution.2160x3240",
            ],
        ),
    ] {
        let case = format!("catalog.get — curated {name}");
        let response = &cases[case.as_str()]["response"];
        let models = response["models"].as_object().unwrap();
        assert_eq!(models.len(), 1, "{identity}");
        let actual: BTreeSet<_> = models[identity]
            .as_object()
            .unwrap_or_else(|| panic!("expected a served row for {identity}"))
            .keys()
            .map(String::as_str)
            .collect();
        let expected: BTreeSet<_> = [
            "capability.input_modalities",
            "capability.output_modalities",
            "existence",
            "model.name",
            "model.type",
            "wire.api",
        ]
        .into_iter()
        .chain(media_keys.iter().copied())
        .collect();
        assert_eq!(actual, expected, "{identity}");
        assert_eq!(
            models[identity]["capability.input_modalities"],
            serde_json::json!(input),
            "{identity}"
        );
        assert_eq!(
            models[identity]["capability.output_modalities"],
            serde_json::json!([output]),
            "{identity}"
        );
    }
}

/// Served facts that only fusiform's sourced fact-override additions state.
///
/// Like `CURATED_ONLY`, models.dev publishes no such field and the
/// normalizer must never produce one. Unlike it, these are served on upstream
/// rows, so the golden fixture must always carry them.
pub(crate) const ADDITION_ONLY: &[&str] = &[
    "limit.output_video_tokens_per_second.resolution.360p",
    "limit.output_video_tokens_per_second.resolution.720p",
    "limit.output_video_tokens_per_second.resolution.1080p",
    "limit.output_video_tokens_per_second.resolution.4k",
    "limit.output_audio_tokens_per_second",
    "limit.output_duration_ms",
    "capability.aspect_ratios",
    "capability.output_audio",
    "capability.server_side_fallback",
    "capability.mid_conversation_system",
    "capability.allowed_fallback_models",
    "route.refusal_fallback.bio",
    "route.refusal_fallback.cyber",
    "capability.effort_change_cache",
    "capability.adaptive_thinking",
    "capability.preserved_reasoning",
    "capability.persistent_reasoning",
    "capability.reasoning_default",
    "rate.standby.per_second",
];

/// Operator judgments are joined at read time, never inferred from upstream.
const QUALITY_ONLY: &[&str] = &[
    "quality.elo",
    "quality.eq",
    "quality.graded_effort",
    "quality.elo.effort.<effort>",
    "quality.eq.effort.<effort>",
    "workload.reason.effort_default",
    "workload.reason.effort_minimum",
    "workload.code.effort_default",
    "workload.code.effort_minimum",
    "workload.synthesize.effort_default",
    "workload.synthesize.effort_minimum",
    "workload.lookup.effort_default",
    "workload.lookup.effort_minimum",
    "workload.quick.effort_default",
    "workload.quick.effort_minimum",
    "workload.<name>.excluded",
    "quality.grade.transcription",
    "quality.grade.speech",
    "quality.grade.image",
    "quality.grade.video",
    "quality.grade.search",
    "quality.grade.decision",
    "quality.decommissioned",
];

/// `catalog.get` computes `model.lineage` on current reads, never the normalizer.
const LINEAGE_ONLY: &[&str] = &["model.lineage"];

/// Request protocols are verified on current reads, never stored as upstream claims.
const WIRE_ONLY: &[&str] = &["wire.family"];

/// Cache lifetimes and their derived prices come from curated rules, not normalization.
const CACHE_ONLY: &[&str] = &[
    "capability.cache_lifetimes",
    "rate.cache_write.mode.<level>.ttl.<lifetime>",
    "rate.cache_write.above_context.<n>.mode.<level>.ttl.<lifetime>",
];

/// Audio-token conversions come from provider documentation at read time;
/// the normalizer must not infer them from models.dev's catalog.
const AUDIO_ONLY: &[&str] = &["limit.audio_tokens_per_second"];

/// Provider attachment bounds are joined on current reads, never normalized.
const ATTACHMENT_ONLY: &[&str] = fusiform_module::attachment_limits::KEYS;

/// Provider sampling bounds are sourced on current reads, never normalized.
const TEMPERATURE_ONLY: &[&str] = &["limit.temperature_min", "limit.temperature_max"];

/// Price-window rates are derived at serve time from hand-kept definitions;
/// the normalizer refuses the upstream's time-of-day multipliers.
const WINDOW_ONLY: &[&str] = &["rate.<role>.window.<name>"];

const OWN_ONLY: &[&str] = &[
    "limit.output_is_default",
    "billing.costs_nothing",
    "billing.price_from",
];

#[test]
fn workload_exclusion_family_only_matches_supported_workloads() {
    use fusiform_protocol::served_fact_key_matches;

    let family = "workload.<name>.excluded";
    for workload in ["reason", "code", "synthesize", "lookup", "quick"] {
        assert!(served_fact_key_matches(
            family,
            &format!("workload.{workload}.excluded")
        ));
    }
    for key in [
        family,
        "workload.unknown.excluded",
        "workload.code.effort_default",
        "workload.code.excluded.extra",
    ] {
        assert!(!served_fact_key_matches(family, key), "{key}");
    }
}

fn attachment_fact_is_registered(key: &str, tabled: &[&str]) -> bool {
    (ATTACHMENT_ONLY.contains(&key)
        || fusiform_protocol::served_fact_key_matches(
            fusiform_module::attachment_limits::IMAGE_COUNT_FAMILY,
            key,
        ))
        && tabled
            .iter()
            .any(|registered| fusiform_protocol::served_fact_key_matches(registered, key))
}

#[test]
fn image_count_selector_family_is_checked_in_both_vocabulary_directions() {
    let family = fusiform_module::attachment_limits::IMAGE_COUNT_FAMILY;
    for suffix in ["many", "0", "020", "<n>"] {
        let key = format!("limit.image_long_edge_px.above_images.{suffix}");
        assert!(!attachment_fact_is_registered(&key, &[family]), "{key}");
        assert_eq!(unproduced_tabled_facts(&[], &[key], &[family]).len(), 1);
    }
    let key = "limit.image_long_edge_px.above_images.20".to_string();
    assert!(attachment_fact_is_registered(&key, &[family]));
    assert!(!attachment_fact_is_registered(&key, ATTACHMENT_ONLY));
    assert!(unproduced_tabled_facts(&[], std::slice::from_ref(&key), &[family]).is_empty());
    assert_eq!(unproduced_tabled_facts(&[], &[], &[family]).len(), 1);
    assert!(!unproduced_tabled_facts(&[key], &[], &[family]).is_empty());
}

/// Tabled facts nothing emits, and facts the normalizer emits despite belonging
/// to curation or private rows.
///
/// A tabled fact must come from the normalizer, or be declared curated-only,
/// addition-only, quality-only, lineage-only, wire-only, cache-only, audio-only,
/// attachment-only or temperature-only and be carried by at least one
/// curated row, shipped addition row or actual served response (all passed in `curated`).
fn unproduced_tabled_facts(
    normalized: &[String],
    curated: &[String],
    tabled: &[&str],
) -> Vec<String> {
    let mut problems = Vec::new();
    let not_upstream = || {
        CURATED_ONLY
            .iter()
            .chain(CURATED_MEDIA_ONLY)
            .chain(ADDITION_ONLY)
            .chain(QUALITY_ONLY)
            .chain(LINEAGE_ONLY)
            .chain(WIRE_ONLY)
            .chain(CACHE_ONLY)
            .chain(AUDIO_ONLY)
            .chain(ATTACHMENT_ONLY)
            .chain(TEMPERATURE_ONLY)
            .chain(WINDOW_ONLY)
            .chain(OWN_ONLY)
            .chain(std::iter::once(
                &fusiform_module::attachment_limits::IMAGE_COUNT_FAMILY,
            ))
    };
    for key in not_upstream() {
        if normalized
            .iter()
            .any(|p| fusiform_protocol::served_fact_key_matches(key, p))
        {
            problems.push(format!(
                "the normalizer emits {key:?}, which only a non-upstream source may state"
            ));
        }
    }
    for key in tabled {
        let produced = if not_upstream().any(|k| k == key) {
            curated
                .iter()
                .any(|p| fusiform_protocol::served_fact_key_matches(key, p))
        } else {
            normalized
                .iter()
                .any(|p| fusiform_protocol::served_fact_key_matches(key, p))
        };
        if !produced {
            problems.push(format!(
                "the wire table lists {key:?} and the producer never emits it"
            ));
        }
    }
    problems
}

#[test]
fn planted_unproduced_or_inferred_curated_only_fact_is_reported() {
    let strings = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
    assert!(unproduced_tabled_facts(&[], &strings(TEMPERATURE_ONLY), TEMPERATURE_ONLY).is_empty());
    assert_eq!(unproduced_tabled_facts(&[], &[], TEMPERATURE_ONLY).len(), 2);
    assert_eq!(
        unproduced_tabled_facts(
            &strings(TEMPERATURE_ONLY),
            &strings(TEMPERATURE_ONLY),
            TEMPERATURE_ONLY
        )
        .len(),
        2
    );
    assert!(unproduced_tabled_facts(&[], &strings(ATTACHMENT_ONLY), ATTACHMENT_ONLY).is_empty());
    assert_eq!(
        unproduced_tabled_facts(&[], &[], ATTACHMENT_ONLY).len(),
        ATTACHMENT_ONLY.len()
    );
    assert_eq!(
        unproduced_tabled_facts(
            &strings(ATTACHMENT_ONLY),
            &strings(ATTACHMENT_ONLY),
            ATTACHMENT_ONLY
        )
        .len(),
        ATTACHMENT_ONLY.len()
    );
    assert!(unproduced_tabled_facts(&[], &strings(AUDIO_ONLY), AUDIO_ONLY).is_empty());
    assert_eq!(unproduced_tabled_facts(&[], &[], AUDIO_ONLY).len(), 1);
    assert_eq!(
        unproduced_tabled_facts(&strings(AUDIO_ONLY), &strings(AUDIO_ONLY), AUDIO_ONLY).len(),
        1,
        "audio-token conversions must be served from curation, never normalization"
    );
    let cache_examples = strings(&[
        "capability.cache_lifetimes",
        "rate.cache_write.mode.fast.ttl.1h",
        "rate.cache_write.above_context.272000.mode.fast.ttl.12h",
    ]);
    assert!(unproduced_tabled_facts(&[], &cache_examples, CACHE_ONLY).is_empty());
    assert_eq!(
        unproduced_tabled_facts(&[], &[], CACHE_ONLY).len(),
        CACHE_ONLY.len()
    );
    assert_eq!(
        unproduced_tabled_facts(&cache_examples, &cache_examples, CACHE_ONLY).len(),
        CACHE_ONLY.len(),
        "cache lifetimes must be served from curation, never normalization"
    );
    // Control: an upstream fact from the normalizer and the curated-only fact
    // from a curated row are both produced.
    assert!(unproduced_tabled_facts(
        &strings(&["existence"]),
        &strings(&["model.kind"]),
        &["existence", "model.kind"],
    )
    .is_empty());
    // A curated-only fact no curated row carries promises something that
    // never arrives.
    assert_eq!(
        unproduced_tabled_facts(&strings(&["existence"]), &[], &["existence", "model.kind"]),
        ["the wire table lists \"model.kind\" and the producer never emits it"]
    );
    // A curated row cannot stand in for an upstream fact.
    assert_eq!(
        unproduced_tabled_facts(&[], &strings(&["existence"]), &["existence"]),
        ["the wire table lists \"existence\" and the producer never emits it"]
    );
    // The normalizer inferring a curated-only fact is reported.
    assert_eq!(
        unproduced_tabled_facts(
            &strings(&["model.kind"]),
            &strings(&["model.kind"]),
            &["model.kind"]
        ),
        ["the normalizer emits \"model.kind\", which only a non-upstream source may state"]
    );
    assert!(
        unproduced_tabled_facts(&[], &strings(&["model.lineage"]), &["model.lineage"],).is_empty()
    );
    assert_eq!(
        unproduced_tabled_facts(&[], &[], &["model.lineage"]),
        ["the wire table lists \"model.lineage\" and the producer never emits it"]
    );
    assert_eq!(
        unproduced_tabled_facts(
            &strings(&["model.lineage"]),
            &strings(&["model.lineage"]),
            &["model.lineage"],
        ),
        ["the normalizer emits \"model.lineage\", which only a non-upstream source may state"]
    );
}

/// `limit.output` is byte-affecting, because a named consumer renders it.
///
/// Its class follows a consumer's render path, not how the field sounds, and
/// that path has changed once already. Until 2026-09-25 BROCA took the output
/// cap only from the caller's max_tokens and had zero reads of this fact, so it
/// was advisory. BROCA v0.3.125 (placed 2026-09-25) made the catalog maximum
/// the default max_tokens for any send whose caller sets no cap, so a wrong
/// value now changes request bytes.
///
/// Pinned so a move in either direction is deliberate: moving it back needs
/// BROCA to stop rendering it, not a reader deciding it looks advisory.
#[test]
fn limit_output_is_byte_affecting_because_broca_renders_it_as_the_default_cap() {
    use fusiform_protocol::{FactClass, SERVED_FACTS};

    let fact = SERVED_FACTS
        .iter()
        .find(|f| f.key == "limit.output")
        .expect("limit.output is served");

    assert_eq!(
        fact.class,
        FactClass::ByteAffecting,
        "limit.output is BROCA's default max_tokens since v0.3.125, so a wrong \
         value changes request bytes. Reclassifying it advisory needs BROCA to \
         stop rendering it first."
    );
}

/// The module-surface doc's tool list names exactly the tools the module serves.
///
/// Found stale once: the served-tool list in the documentation named three
/// tools for several hours after `catalog.correct` went live. The list was
/// written when the read surface was the whole surface, and adding a tool did
/// not feel like changing the doc — so a reader citing it would have believed
/// the served surface was read-only, which is the most consequential property
/// in that list to be wrong about.
///
/// Checked in both directions: a served tool the doc omits, and a name in the
/// doc's list that the module no longer serves. The tool list is checkable, so
/// a test checks it rather than a human re-reading; the prose around it stays
/// a human's job.
#[test]
fn the_module_surface_doc_lists_exactly_the_served_tools() {
    const DOC: &str = include_str!("../../../../docs/module-surface.md");
    let named = documented_tools(DOC);
    // Both checks below iterate, and an iteration over nothing asserts
    // nothing: an extraction that stopped matching would pass in silence.
    assert!(
        named.len() >= 3,
        "found {} backticked names in the doc's 'Tools, as served:' paragraph, \
         which cannot be right; the extraction has stopped matching",
        named.len()
    );
    let (missing, phantom) = tool_list_drift(DOC, fusiform_protocol::TOOLS);
    assert!(
        missing.is_empty(),
        "served tools absent from docs/module-surface.md: {missing:?}"
    );
    assert!(
        phantom.is_empty(),
        "docs/module-surface.md names tools the module does not serve: {phantom:?}"
    );
}

/// The paragraph that states the served tools, joined onto one line because
/// the doc is hard-wrapped and reading only its first line would drop names.
fn tool_paragraph(doc: &str) -> String {
    doc.split("\n\n")
        .find(|p| p.trim_start().starts_with("Tools, as served:"))
        .expect("docs/module-surface.md states a paragraph beginning 'Tools, as served:'")
        .replace('\n', " ")
}

fn documented_tools(doc: &str) -> Vec<String> {
    tool_paragraph(doc)
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// Served tools the doc omits, and documented names the module does not serve.
fn tool_list_drift<'a>(doc: &str, tools: &'a [&str]) -> (Vec<&'a str>, Vec<String>) {
    let named = documented_tools(doc);
    let missing = tools
        .iter()
        .copied()
        .filter(|tool| !named.iter().any(|n| n == tool))
        .collect();
    let phantom = named
        .into_iter()
        .filter(|name| !tools.contains(&name.as_str()))
        .collect();
    (missing, phantom)
}

#[test]
fn planted_undocumented_tool_is_reported() {
    let (missing, phantom) = tool_list_drift(
        "Tools, as served: `catalog.get`, `catalog.ghost`.",
        &["catalog.get", "catalog.lost"],
    );
    assert_eq!(missing, ["catalog.lost"]);
    assert_eq!(phantom, ["catalog.ghost"]);
}
