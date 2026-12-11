//! Attachment bounds are current provider evidence, not stored model claims.

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::normalize::normalize_models_dev;
use fusiform_core::{BoundaryKind, ObservationOutcome, SourceId, Timestamp};
use fusiform_module::route::serve_catalog_get;
use fusiform_store::ingest::plan_ingest;
use fusiform_store::{CatalogStore, NewObservation};
use serde_json::{json, Value};

const KEYS: &[&str] = &[
    "limit.images_per_request",
    "limit.images_per_request.counted_kinds",
    "limit.documents_per_request",
    "limit.image_bytes",
    "limit.image_long_edge_px",
    "limit.image_long_edge_px.above_images.20",
    "limit.image_long_edge_px.above_images.14",
    "limit.document_pages",
    "limit.document_bytes",
    "limit.document_bytes_per_request",
    "limit.request_bytes",
    "capability.image_formats",
    "capability.document_formats",
];
const PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "xai",
    "meta",
    "moonshotai",
    "deepseek",
    "google-vertex",
    "amazon-bedrock",
    "openrouter",
    "vercel",
    "opencode",
];

fn store() -> (CatalogStore, tempfile::TempDir) {
    let mut doc = json!({});
    for provider in PROVIDERS {
        doc[provider] = json!({"id": provider, "name": provider, "models": {}});
        for (model, modalities, context) in [
            ("both", json!(["text", "image", "pdf"]), json!(200000)),
            ("text", json!(["text"]), json!(200000)),
            ("image", json!(["text", "image"]), json!(200000)),
            ("pdf", json!(["text", "pdf"]), json!(200000)),
            ("million", json!(["image", "pdf"]), json!(1000000)),
            ("other", json!(["image", "pdf"]), json!(300000)),
            ("unknown", json!(["image", "pdf"]), Value::Null),
        ] {
            doc[provider]["models"][model] = json!({
                "id": model, "name": model, "type": "chat", "api": {}, "capabilities": {},
                "limit": {"context": context, "output": 4096},
                "modalities": {"input": modalities, "output": ["text"]}
            });
        }
    }
    doc["google"]["models"]["gemini-3.8-flash"] = doc["google"]["models"]["both"].clone();
    doc["google"]["models"]["gemini-3.8-flash"]["id"] = json!("gemini-3.8-flash");
    doc["google"]["models"]["gemini-4-carbon"] = doc["google"]["models"]["both"].clone();
    doc["google"]["models"]["gemini-4-carbon"]["id"] = json!("gemini-4-carbon");
    doc["anthropic"]["models"]["claude-sonnet-5-5"] = doc["anthropic"]["models"]["million"].clone();
    doc["anthropic"]["models"]["claude-sonnet-5-5"]["id"] = json!("claude-sonnet-5-5");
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
            observed_at: Timestamp(1000),
            outcome: ObservationOutcome::Seeded,
            normalized_hash: Some("h".into()),
            raw_hash: Some("r".into()),
            etag: None,
            duration_ms: Some(1),
            detail: None,
        })
        .unwrap();
    let catalog = normalize_models_dev(doc.to_string().as_bytes())
        .unwrap()
        .catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    (store, dir)
}

fn get(store: &CatalogStore, args: Value) -> Value {
    serde_json::to_value(serve_catalog_get(store, &serde_json::to_vec(&args).unwrap()).unwrap())
        .unwrap()
}

fn limits(facts: &Value) -> Value {
    let facts = facts.as_object().expect("model must be served");
    Value::Object(
        facts
            .iter()
            .filter(|(key, _)| KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

#[test]
fn attachment_limits_request_size_and_formats_are_independently_prefix_selectable() {
    let (store, _dir) = store();
    for (model, expected) in [
        (
            "both",
            json!({
                "limit.request_bytes": 128000000,
                "capability.image_formats": ["image/gif", "image/jpeg", "image/png", "image/webp"],
                "capability.document_formats": ["application/pdf", "text/plain"]
            }),
        ),
        ("text", json!({"limit.request_bytes": 128000000})),
    ] {
        let response = get(
            &store,
            json!({"provider_id":"anthropic","model_id":model,"fact_prefixes":["limit.request_bytes","capability.image_formats","capability.document_formats"]}),
        );
        assert_eq!(response["models"][format!("anthropic/{model}")], expected);
    }
}

#[test]
fn attachment_limits_match_each_first_party_provider_exactly() {
    let (store, _dir) = store();
    let response = get(&store, json!({}));
    for (provider, expected) in [
        (
            "anthropic",
            json!({"limit.images_per_request":100,"limit.image_bytes":7500000,"limit.image_long_edge_px":8000,"limit.image_long_edge_px.above_images.20":3000,"limit.document_pages":100,"limit.request_bytes":128000000,"capability.image_formats":["image/gif","image/jpeg","image/png","image/webp"],"capability.document_formats":["application/pdf","text/plain"]}),
        ),
        ("openai", json!({"limit.document_bytes":50000000})),
        (
            "google",
            json!({"limit.document_pages":1000,"limit.document_bytes":50000000}),
        ),
        (
            "xai",
            json!({"limit.image_bytes":26214400,"capability.image_formats":["image/jpeg","image/png","image/vnd.microsoft.icon","image/webp"]}),
        ),
        (
            "meta",
            json!({"limit.images_per_request":50,"limit.images_per_request.counted_kinds":["document","image"],"limit.image_bytes":50000000,"limit.document_bytes":50000000,"capability.image_formats":["image/gif","image/jpeg","image/jpg","image/png","image/webp","image/x-icon"],"capability.document_formats":["application/pdf"]}),
        ),
        ("moonshotai", json!({})),
        (
            "deepseek",
            json!({"limit.images_per_request":600,"limit.image_bytes":33554432,"limit.image_long_edge_px":8192,"limit.image_long_edge_px.above_images.14":4096}),
        ),
    ] {
        assert_eq!(
            limits(&response["models"][format!("{provider}/both")]),
            expected,
            "{provider}"
        );
        for model in ["image", "pdf", "text"] {
            let mut expected = expected.as_object().unwrap().clone();
            expected.retain(|key, _| {
                key == "limit.request_bytes"
                    || (model == "image"
                        && (key.starts_with("limit.image") || key == "capability.image_formats"))
                    || (model == "pdf"
                        && (key.starts_with("limit.document")
                            || key == "capability.document_formats"))
            });
            assert_eq!(
                limits(&response["models"][format!("{provider}/{model}")]),
                Value::Object(expected),
                "{provider}/{model}"
            );
        }
    }
}

#[test]
fn attachment_limits_openai_document_budget_stays_on_first_party_file_routes() {
    let rows = [
        ("openai", "gpt-6.2-sol"),
        ("openai", "gpt-realtime-2.1"),
        ("openrouter", "openai/gpt-6.2-sol"),
    ];
    let (store, _dir) = super::media_catalog::v2_seed_store(&rows);
    let reply = get(
        &store,
        json!({"fact_prefixes":["existence","limit.document_bytes_per_request"]}),
    );
    assert_eq!(
        reply["models"]["openai/gpt-6.2-sol"],
        json!({"existence":"present", "limit.document_bytes_per_request":50000000})
    );
    for (provider, id) in &rows[1..] {
        assert_eq!(
            reply["models"][format!("{provider}/{id}")],
            json!({"existence":"present"}),
            "{provider}/{id}"
        );
    }
}

#[test]
fn attachment_limits_gpt_6_3_astra_lists_the_documented_formats_and_bounds() {
    let (store, _dir) = super::media_catalog::v2_seed_store(&[("openai", "gpt-6.3-astra")]);
    let reply = get(
        &store,
        json!({"provider_id":"openai", "model_id":"gpt-6.3-astra"}),
    );
    let facts = &reply["models"]["openai/gpt-6.3-astra"];
    assert_eq!(facts["limit.images_per_request"], 1_500);
    assert_eq!(facts["limit.request_bytes"], 512_000_000);
    assert_eq!(facts["limit.document_bytes_per_request"], 50_000_000);
    assert_eq!(
        facts["capability.image_formats"],
        json!(["image/gif", "image/jpeg", "image/png", "image/webp"])
    );
    let formats = facts["capability.document_formats"].as_array().unwrap();
    assert_eq!(formats.len(), 126);
    for mime in ["application/pdf", "application/msword", "text/csv"] {
        assert!(formats.contains(&json!(mime)), "missing {mime}");
    }
}

#[test]
fn attachment_limits_openai_vision_count_does_not_cover_other_endpoints() {
    let rows = [
        ("openai", "gpt-5.4"),
        ("openai", "gpt-image-2.6-flare"),
        ("openai", "gpt-realtime-2.1"),
        ("google", "gemini-omni-1.2-flash"),
    ];
    let (store, _dir) = super::media_catalog::v2_seed_store(&rows);
    let reply = get(
        &store,
        json!({"fact_prefixes":["existence","limit.images_per_request"]}),
    );
    assert_eq!(
        reply["models"]["openai/gpt-5.4"],
        json!({
            "existence":"present", "limit.images_per_request":1500
        })
    );
    for (provider, id) in rows[1..]
        .iter()
        .copied()
        .chain([("openai", "gpt-6-luna-decisions")])
    {
        assert_eq!(
            reply["models"][format!("{provider}/{id}")],
            json!({"existence":"present"}),
            "{provider}/{id}"
        );
    }
}

#[test]
fn attachment_limits_serve_conditional_image_dimensions() {
    let (store, _dir) = store();
    for (provider, expected) in [
        (
            "anthropic",
            json!({"limit.image_long_edge_px":8000,"limit.image_long_edge_px.above_images.20":3000}),
        ),
        (
            "deepseek",
            json!({"limit.image_long_edge_px":8192,"limit.image_long_edge_px.above_images.14":4096}),
        ),
    ] {
        for args in [
            json!({"provider_id":provider,"model_id":"image","fact_prefixes":["limit.image_long_edge_px"]}),
            json!({"provider_id":provider,"model_id":"image","auth_method":"apikey","fact_prefixes":["limit.image_long_edge_px"]}),
            json!({"provider_id":provider,"fact_prefixes":["limit.image_long_edge_px"]}),
            json!({"paged":true,"fact_prefixes":["limit.image_long_edge_px"]}),
        ] {
            let response = get(&store, args.clone());
            assert_eq!(
                response["models"][format!("{provider}/image")],
                expected,
                "{args}"
            );
        }
        let conditional = expected
            .as_object()
            .unwrap()
            .iter()
            .find(|(key, _)| key.contains(".above_images."))
            .unwrap();
        for prefix in [
            "limit.image_long_edge_px.above_images.",
            conditional.0.as_str(),
        ] {
            let response = get(
                &store,
                json!({"provider_id":provider,"model_id":"image","fact_prefixes":[prefix]}),
            );
            assert_eq!(
                response["models"][format!("{provider}/image")],
                json!({(conditional.0):conditional.1})
            );
        }
    }
}

#[test]
fn attachment_limits_derive_anthropic_counts_only_from_known_context() {
    let (store, _dir) = store();
    let response = get(&store, json!({"provider_id":"anthropic"}));
    for (model, images, pages) in [
        ("both", 100, 100),
        ("million", 600, 600),
        ("other", 600, 100),
    ] {
        let facts = &response["models"][format!("anthropic/{model}")];
        assert_eq!(facts["limit.images_per_request"], images, "{model}");
        // Documents count toward Anthropic's cap too, and its page doesn't
        // say so, so no counted kinds are served: a reader counts both.
        assert!(
            facts
                .get("limit.images_per_request.counted_kinds")
                .is_none(),
            "{model}"
        );
        assert_eq!(facts["limit.document_pages"], pages, "{model}");
    }
    assert_eq!(
        limits(&response["models"]["anthropic/unknown"]),
        json!({"limit.image_bytes":7500000,"limit.image_long_edge_px":8000,"limit.image_long_edge_px.above_images.20":3000,"limit.request_bytes":128000000,"capability.image_formats":["image/gif","image/jpeg","image/png","image/webp"],"capability.document_formats":["application/pdf","text/plain"]})
    );
}

#[test]
fn attachment_limits_exclude_gateways_and_historical_reads_and_never_write() {
    let (store, _dir) = store();
    let before = (
        store.era_count(SourceId::ModelsDev).unwrap(),
        store.catalog_version().unwrap(),
    );
    let current = get(&store, json!({}));
    for provider in [
        "google-vertex",
        "amazon-bedrock",
        "openrouter",
        "vercel",
        "opencode",
    ] {
        assert_eq!(
            limits(&current["models"][format!("{provider}/both")]),
            json!({}),
            "{provider}"
        );
    }
    for provider in PROVIDERS {
        let past = get(
            &store,
            json!({"provider_id":provider,"model_id":"both","at_ms":1000}),
        );
        assert_eq!(
            limits(&past["models"][format!("{provider}/both")]),
            json!({}),
            "{provider}"
        );
        let stored = store
            .read_model(SourceId::ModelsDev, provider, "both", None)
            .unwrap()
            .0
            .unwrap();
        assert!(stored.facts.keys().all(|key| !KEYS.contains(&key.as_str())));
    }
    assert_eq!(
        before,
        (
            store.era_count(SourceId::ModelsDev).unwrap(),
            store.catalog_version().unwrap()
        )
    );
}

#[test]
fn attachment_limits_survive_prefix_plane_paged_and_alias_reads() {
    let (store, _dir) = store();
    let counted = "limit.request_bytes";
    for args in [
        json!({"provider_id":"anthropic","model_id":"claude-sonnet-5-5","fact_prefixes":[counted]}),
        json!({"provider_id":"anthropic","model_id":"claude-sonnet-5-5","auth_method":"apikey","fact_prefixes":[counted]}),
        json!({"provider_id":"anthropic","fact_prefixes":[counted]}),
        json!({"paged":true,"fact_prefixes":[counted]}),
    ] {
        let response = get(&store, args.clone());
        assert_eq!(
            response["models"]["anthropic/claude-sonnet-5-5"],
            json!({(counted):128000000}),
            "{args}"
        );
        for facts in response["models"].as_object().unwrap().values() {
            assert!(facts.as_object().unwrap().keys().all(|key| key == counted));
        }
    }
    let response = get(
        &store,
        json!({"provider_id":"anthropic","model_id":"million","fact_prefixes":["limit.document_pages"]}),
    );
    assert_eq!(
        response["models"]["anthropic/million"],
        json!({"limit.document_pages":600})
    );
    // An alias is served by another backend (Code Assist), whose attachment
    // limits no source states, so it carries none of its target's limits.
    for model in [
        "antigravity-claude-sonnet-5-5",
        "antigravity-gemini-4-carbon",
    ] {
        let response = get(
            &store,
            json!({"provider_id":"google","model_id":model,"fact_prefixes":KEYS}),
        );
        let facts = response["models"][format!("google/{model}")]
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert!(
            facts.keys().all(|key| !KEYS.contains(&key.as_str())),
            "{model}: {facts:?}"
        );
        assert!(
            response["aliased"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "{model} must still be read as an alias"
        );
    }
}
