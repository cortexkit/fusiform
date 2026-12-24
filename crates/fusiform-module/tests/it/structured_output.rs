use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::normalize::normalize_models_dev;
use fusiform_core::{BoundaryKind, ObservationOutcome, SourceId, Timestamp};
use fusiform_module::route::{serve_tool_call, ToolResponse};
use fusiform_store::ingest::plan_ingest;
use fusiform_store::{CatalogStore, NewObservation};

const UPSTREAM: &str = r#"{
  "acme": {
    "id": "acme",
    "name": "Acme",
    "models": {
      "unknown": { "id": "unknown", "type": "chat", "api": {}, "capabilities": {} },
      "supported": { "id": "supported", "type": "chat", "api": {}, "capabilities": {"structured_output": true} },
      "unsupported": { "id": "unsupported", "type": "chat", "api": {}, "capabilities": {"structured_output": false} }
    }
  }
}"#;

fn store() -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".to_string(),
        storage_namespace: "default".to_string(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().to_string(),
        },
    })
    .unwrap();
    store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(1_000),
            outcome: ObservationOutcome::Seeded,
            normalized_hash: Some("normalized".into()),
            raw_hash: Some("raw".into()),
            etag: None,
            duration_ms: Some(10),
            detail: None,
        })
        .unwrap();
    let catalog = normalize_models_dev(UPSTREAM.as_bytes())
        .expect("the upstream document must normalize")
        .catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(1_000), BoundaryKind::Seed, None)
        .expect("the catalog must plan for ingestion");
    store.append_eras(&plan.eras).unwrap();
    (store, dir)
}

fn read(store: &CatalogStore, model_id: &str) -> serde_json::Value {
    let body = format!(
        r#"{{"name":"catalog.get","arguments":{{"provider_id":"acme","model_id":"{model_id}","fact_prefixes":["capability.structured_output"]}}}}"#
    );
    let response = match serve_tool_call(store, body.as_bytes()).expect("must serve") {
        ToolResponse::Catalog(response) => serde_json::to_value(response).unwrap(),
        other => panic!("expected a catalog response, got {other:?}"),
    };
    response["models"][format!("acme/{model_id}")].clone()
}

/// The served fact is the upstream boolean, and an absent key creates no fact.
#[test]
fn published_boolean_is_served_and_absence_stays_unknown() {
    let (store, _dir) = store();

    let unknown = read(&store, "unknown");
    let supported = read(&store, "supported");
    let unsupported = read(&store, "unsupported");

    assert!(
        !unknown
            .as_object()
            .expect("model facts are an object")
            .contains_key("capability.structured_output"),
        "no structured_output fact is written when models.dev omits the key"
    );
    assert_eq!(supported["capability.structured_output"], true);
    assert_eq!(unsupported["capability.structured_output"], false);
}

/// The store keeps a withdrawn claim as null. The served fact is absent then, like
/// one that was never stated, now and at the time of the withdrawal.
#[test]
fn a_withdrawn_boolean_is_served_as_absence() {
    let (store, _dir) = store();
    let withdrawn = UPSTREAM.replace(r#"{"structured_output": true}"#, "{}");
    assert_ne!(withdrawn, UPSTREAM);
    let catalog = normalize_models_dev(withdrawn.as_bytes()).unwrap().catalog;
    let at = Timestamp(2_000);
    let plan = plan_ingest(&store, &catalog, at, BoundaryKind::Observed, None).unwrap();
    let [era] = &plan.eras[..] else {
        panic!("only the withdrawal is new: {}", plan.eras.len());
    };
    assert_eq!(era.fact_key.as_str(), "capability.structured_output");
    assert_eq!(era.value_json, "null");
    store.append_eras(&plan.eras).unwrap();

    assert_eq!(read(&store, "supported"), serde_json::json!({}));
    let dated = |at_ms: i64| {
        let request = serde_json::json!({
            "provider_id": "acme", "at_ms": at_ms, "fact_prefixes": ["capability."],
        });
        super::curated_wire::get(&store, request).models["acme/supported"]
            .get("capability.structured_output")
            .cloned()
    };
    assert_eq!(dated(1_999), Some(true.into()));
    assert_eq!(dated(2_000), None);
}
