use super::*;
use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{BoundaryKind, ObservationOutcome};
use fusiform_store::{ingest::plan_ingest, plant_own_provider_id, NewEra, NewObservation};
use serde_json::{json, Value};

const LOCAL: &str = "own-aaaaaaaa";
const GATEWAY: &str = "own-bbbbbbbb";
const MAKER: &str = "zai/glm-fixture";

fn clock(at: i64) {
    TEST_CLOCK.set(Some(Timestamp(at)));
}

fn open_store(dir: &tempfile::TempDir) -> CatalogStore {
    let descriptor = StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("own.db").to_string_lossy().into(),
        },
    };
    CatalogStore::open(&descriptor).unwrap()
}

fn empty_store() -> (CatalogStore, tempfile::TempDir) {
    let dir = crate::test_tempdir();
    (open_store(&dir), dir)
}

fn call(store: &CatalogStore, name: &str, arguments: Value) -> Result<Value, RouteError> {
    let body = serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap();
    serve_tool_call(store, &body).map(|reply| serde_json::to_value(reply).unwrap())
}

fn get(store: &CatalogStore, arguments: Value) -> Value {
    call(store, "catalog.get", arguments).unwrap()
}

fn typed(input: Value) -> Value {
    json!({"id":"typed","context":32000,"output":4096,"tool_call":true,
        "price":{"mode":"typed","input":input,"output":8,"cached_input":0.125}})
}

fn own_save(models: Vec<Value>) -> Value {
    json!({"name":"Example Gateway","wire_family":"openai.chat_completions",
        "models":models,"dry_run":false})
}

fn gateway(store: &CatalogStore, at: i64, initial: bool, input: Value) {
    clock(at);
    let mut models = vec![
        json!({"id":MAKER,"context":128000,"output":12000,"tool_call":true,"input":["text","image"],"canonical_id":MAKER,"price":{"mode":"maker"}}),
        typed(input),
        json!({"id":"unknown","context":64000,"tool_call":false}),
    ];
    if initial {
        models.push(json!({"id":"old","context":16000,"tool_call":false}));
    }
    if initial {
        plant_own_provider_id([1; 8]);
    }
    let mut arguments = own_save(models);
    if !initial {
        arguments["provider_id"] = json!(GATEWAY);
    }
    let result = call(store, "catalog.own_save", arguments).unwrap();
    assert_eq!(result, json!({"provider_id":GATEWAY,"dry_run":false}));
}

fn fixture() -> (CatalogStore, tempfile::TempDir) {
    let (store, dir) = empty_store();
    let data = json!({"zai":{"id":"zai","name":"Maker","models":{"glm-fixture":{
        "id":"glm-fixture","name":"GLM Fixture","family":"glm","type":"chat","canonical_id":MAKER,
        "capabilities":{"tool_call":true},"api":{},"limit":{"context":128000,"output":16000},
        "cost":{"text":{"input":{"price":1},"output":{"price":3}}}
    }}}});
    let catalog =
        fusiform_core::normalize::normalize_models_dev(&serde_json::to_vec(&data).unwrap())
            .unwrap()
            .catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    // The maker charges more for long contexts; a linked row takes the base price only.
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "zai".into(),
            model_id: "glm-fixture".into(),
            fact_key: FactKey::from_stored("rate.input.above_context.64000".into()),
            value_json: r#"{"state":"priced","units":2000000000,"exponent":9,"currency":"USD"}"#
                .into(),
            boundary_at: Timestamp(1000),
            boundary_kind: BoundaryKind::Seed,
            observation_id: None,
        }])
        .unwrap();
    clock(2000);
    plant_own_provider_id([0; 8]);
    let local = call(&store, "catalog.own_save", json!({"name":"Local Workstation","wire_family":"openai.chat_completions",
        "costs_nothing":true,"models":[{"id":"llama3.3:70b","context":32000,"output":4096,"tool_call":false,"input":["text"]}],"dry_run":false})).unwrap();
    assert_eq!(local["provider_id"], LOCAL);
    gateway(&store, 2100, true, json!(2.25));
    gateway(&store, 2500, false, json!(4.25));
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "zai".into(),
            model_id: "glm-fixture".into(),
            fact_key: FactKey::from_stored("rate.input".into()),
            value_json: r#"{"state":"priced","units":1750000000,"exponent":9,"currency":"USD"}"#
                .into(),
            boundary_at: Timestamp(3000),
            boundary_kind: BoundaryKind::Asserted,
            observation_id: None,
        }])
        .unwrap();
    clock(3500);
    (store, dir)
}

#[test]
fn own_models_vectors() {
    let (store, _dir) = fixture();
    let mut pages = Vec::new();
    let mut cursor = None;
    loop {
        let request = json!({"paged":true,"page_token":cursor,"include_retired":true});
        let bytes = serde_json::to_vec(&request).unwrap();
        let reply = serve_catalog_get_with_budget(&store, &bytes, 1300).unwrap();
        cursor.clone_from(&reply.next_page_token);
        pages.push(json!({"request":request,"response":reply}));
        if cursor.is_none() {
            break;
        }
        assert!(pages.len() < 5);
    }
    let request = json!({"provider_id":GATEWAY,"include_retired":true});
    let provider = json!({"request":request,"response":get(&store, request.clone())});
    let history: Vec<_> = [(LOCAL, "llama3.3:70b"), (GATEWAY, MAKER), (GATEWAY, "typed")].into_iter()
        .map(|(provider, model)| {
            let request = json!({"provider_id":provider,"model_id":model,"fact_key":"rate.input","served":true});
            json!({"request":request,"response":call(&store, "catalog.history", request.clone()).unwrap()})
        }).collect();
    let rates = json!({"provider_id":GATEWAY,"model_id":MAKER,"fact_prefix":"rate.","served":true});
    let mut history = history;
    history.push(
        json!({"request":rates,"response":call(&store, "catalog.history", rates.clone()).unwrap()}),
    );
    // A day after the entry, and one before the provider was first saved.
    let dated: Vec<_> = [2600, 1500]
        .into_iter()
        .map(|at| {
            let request = json!({"provider_id":GATEWAY,"at_ms":at,"fact_prefixes":["rate."]});
            match call(&store, "catalog.get", request.clone()) {
                Ok(response) => json!({"request":request,"response":response}),
                Err(refused) => json!({"request":request,"refused":{
                    "code":refused.code,"message":refused.message}}),
            }
        })
        .collect();
    assert_eq!(dated[1]["refused"]["code"], "no_coverage");
    for found in pages.iter().map(|page| &page["response"]) {
        if let Some(row) = found["models"].get(format!("{GATEWAY}/{MAKER}")) {
            assert_eq!(row["model.type"], "chat");
            assert!(row.get("rate.input.above_context.64000").is_none(), "{row}");
        }
    }
    let (writes, refusals, recognize) = own_write_vectors(&store);
    for (name, value) in [
        ("dated.json", json!(dated)),
        ("paged.json", json!(pages)),
        ("provider.json", provider),
        ("history.json", json!(history)),
        ("writes.json", writes),
        ("refusals.json", refusals),
        ("recognize.json", recognize),
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-vectors/own-models-v1")
            .join(name);
        let bytes = serde_json::to_string_pretty(&value).unwrap() + "\n";
        if std::env::var_os("UPDATE_OWN_MODELS_VECTORS").is_some() {
            std::fs::write(&path, &bytes).unwrap();
        } else {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes, "{name}");
        }
    }
}

fn record_call(store: &CatalogStore, name: &str, arguments: Value) -> Value {
    let outcome = call(store, name, arguments.clone());
    let request = json!({"name":name,"arguments":arguments});
    match outcome {
        Ok(response) => json!({"request":request,"response":response}),
        Err(refusal) => json!({"request":request,
            "refused":{"code":refusal.code,"message":refusal.message}}),
    }
}

fn own_write_vectors(store: &CatalogStore) -> (Value, Value, Value) {
    let mut named = typed(json!(2.5));
    named["name"] = json!("Custom Model");
    plant_own_provider_id([2; 8]);
    let mut create = own_save(vec![
        named.clone(),
        json!({"id":"old","context":16000,"tool_call":false}),
    ]);
    create["request_id"] = json!("add-gateway-1");
    let created = record_call(store, "catalog.own_save", create);
    let provider = &created["response"]["provider_id"];
    assert_eq!(provider, "own-cccccccc");
    let mut edit = own_save(vec![named]);
    edit["provider_id"] = provider.clone();
    clock(3600);
    let edited = record_call(store, "catalog.own_save", edit.clone());
    assert_eq!(edited["response"]["provider_id"], *provider);
    clock(3700);
    let removed = record_call(
        store,
        "catalog.own_remove",
        json!({"provider_id":provider,"dry_run":false}),
    );
    assert_eq!(removed["response"]["provider_id"], *provider);
    let writes = json!([created, edited, removed]);

    let precise = serde_json::from_str("0.0000000001").unwrap();
    let duplicate = typed(json!(1));
    let refusals = [
        own_save(vec![typed(precise)]),
        own_save(vec![typed(json!(-1))]),
        own_save(vec![duplicate.clone(), duplicate]),
        edit,
    ]
    .map(|request| record_call(store, "catalog.own_save", request));
    assert_eq!(refusals[3]["refused"]["code"], "provider_removed");
    let recognize = record_call(
        store,
        "catalog.recognize",
        json!({"ids":[MAKER,"gateway/GLM.fixture","llama3.3:70b"],"own_server":false}),
    );
    assert_eq!(recognize["response"]["matches"][1]["kind"], "similar");
    (writes, json!(refusals), recognize)
}

#[test]
fn own_models_reads_follow_saved_and_maker_eras() {
    let (store, _dir) = fixture();
    let local = format!("{LOCAL}/llama3.3:70b");
    let maker = format!("{GATEWAY}/{MAKER}");
    let typed = format!("{GATEWAY}/typed");
    let unknown = format!("{GATEWAY}/unknown");
    let retired = format!("{GATEWAY}/old");
    let bulk = get(&store, json!({}));
    let current = &bulk["models"];
    let zero = json!({"state":"priced","units":0,"exponent":9,"currency":"USD","unit_provenance":{"kind":"stated"}});
    assert_eq!(current[&local]["rate.input"], zero);
    assert_eq!(current[&local]["rate.output"], zero);
    for role in ["rate.cache_read", "rate.cache_write", "rate.reasoning"] {
        assert_eq!(current[&local][role], zero);
    }
    assert_eq!(current[&maker]["rate.input"]["units"], 1_750_000_000);
    assert!(current[&maker]["rate.input"]
        .get("inherited_from")
        .is_none());
    assert_eq!(current[&maker]["rate.input"], current[MAKER]["rate.input"]);
    assert_eq!(
        current[&maker]["rate.cache_read"],
        current[&maker]["rate.input"]
    );
    assert_eq!(
        current[&maker]["rate.cache_write"],
        json!({"state":"billed_as","key":"rate.input"})
    );
    assert_eq!(
        current[&maker]["rate.reasoning"],
        json!({"state":"billed_as","key":"rate.output"})
    );
    assert_eq!(
        current[&maker]["billing.price_from"],
        json!({"provider":"zai","model":"glm-fixture","confirmed":true})
    );
    assert_eq!(current[&typed]["rate.input"]["units"], 4_250_000_000_u64);
    assert_eq!(current[&typed]["model.name"], "typed");
    assert_eq!(current[&typed]["rate.cache_read"]["units"], 125_000_000);
    assert_eq!(current[&unknown]["limit.output"], 8192);
    assert_eq!(current[&unknown]["limit.output_is_default"], true);
    assert!(current[&unknown].get("rate.input").is_none());
    assert!(current[&unknown].get("model.canonical_id").is_none());
    assert!(current.get(&retired).is_none());
    assert!(bulk.get("login_methods").is_none());
    assert!(current[&maker].get("wire.api").is_none());

    let provider = get(&store, json!({"provider_id":GATEWAY}));
    assert_eq!(provider["models"].as_object().unwrap().len(), 3);
    assert_eq!(provider["models"][&maker], current[&maker]);
    for method in ["apikey", "gateway", "oauth", "some-future-method"] {
        assert_eq!(
            get(&store, json!({"provider_id":GATEWAY,"auth_method":method})),
            provider
        );
        let dated = get(
            &store,
            json!({"provider_id":GATEWAY,"model_id":MAKER,"auth_method":method,"at_ms":2999}),
        );
        assert_eq!(
            dated["models"][&maker]["rate.input"]["units"],
            1_000_000_000
        );
    }
    assert_eq!(
        get(&store, json!({"provider_id":GATEWAY,"model_id":MAKER}))["models"][&maker],
        current[&maker]
    );
    assert_eq!(
        get(&store, json!({"provider_id":GATEWAY,"model_id":"old"}))["retired"],
        json!([{"model":retired,"retired_at_ms":2500}])
    );
    assert_eq!(
        get(
            &store,
            json!({"provider_id":GATEWAY,"include_retired":true})
        )["models"][&retired],
        json!({"existence":"absent"})
    );
    for (at, units) in [(2100, 2_250_000_000_u64), (2500, 4_250_000_000)] {
        let named = get(
            &store,
            json!({"provider_id":GATEWAY,"model_id":"typed","at_ms":at}),
        );
        let all = get(&store, json!({"at_ms":at}));
        assert_eq!(named["models"][&typed]["rate.input"]["units"], units);
        assert_eq!(all["models"][&typed], named["models"][&typed]);
    }
    let err = call(
        &store,
        "catalog.get",
        json!({"provider_id":LOCAL,"model_id":"llama3.3:70b","at_ms":1999}),
    )
    .unwrap_err();
    assert_eq!(err.code, fusiform_protocol::CODE_NO_COVERAGE);
    let history = call(
        &store,
        "catalog.history",
        json!({"provider_id":GATEWAY,"model_id":MAKER,"fact_prefix":"rate.","served":true}),
    )
    .unwrap();
    let intervals = history["served_by_key"]["rate.input"].as_array().unwrap();
    assert_eq!(intervals.len(), 2);
    assert_eq!(
        (
            intervals[0]["from_ms"].as_i64(),
            intervals[0]["until_ms"].as_i64()
        ),
        (Some(2100), Some(3000))
    );
    assert_eq!(intervals[1]["value"]["units"], 1_750_000_000);
    let history = call(
        &store,
        "catalog.history",
        json!({"provider_id":LOCAL,"model_id":"llama3.3:70b","fact_key":"rate.input"}),
    )
    .unwrap();
    assert_eq!(
        history["eras"],
        json!([{"value":zero,"boundary_at_ms":2000,"boundary_kind":"asserted"}])
    );
}

#[test]
fn own_models_preview_remove_versions_and_exact_input() {
    let (store, _dir) = fixture();
    let request = json!({"provider_id":GATEWAY});
    let version = store.catalog_version().unwrap();
    let rates = store.rates_version();
    assert_eq!(
        call(&store, "catalog.own_remove", request.clone()).unwrap()["dry_run"],
        true
    );
    assert_eq!(store.catalog_version().unwrap(), version);
    assert_eq!(store.rates_version(), rates);
    let base = r#"{"name":"Exact","wire_family":"openai.chat_completions","models":[{"id":"m","context":8,"tool_call":false,"price":{"mode":"typed","input":PRICE,"output":0,"cache_write":0.25,"reasoning":0.75}}],"dry_run":false}"#;
    for invalid in ["0.0000000001", "-1", "9223372036.854775808"] {
        let request: Value = serde_json::from_str(&base.replace("PRICE", invalid)).unwrap();
        assert_eq!(
            call(&store, "catalog.own_save", request).unwrap_err().code,
            "bad_request"
        );
    }
    let exact: Value =
        serde_json::from_str(&base.replace("PRICE", "9223372036.854775807")).unwrap();
    let id = call(&store, "catalog.own_save", exact).unwrap()["provider_id"]
        .as_str()
        .unwrap()
        .to_string();
    let card = &get(&store, json!({"provider_id":id,"model_id":"m"}))["models"][format!("{id}/m")];
    assert_eq!(card["rate.input"]["units"], i64::MAX);
    assert_eq!(card["rate.cache_read"]["units"], i64::MAX);
    assert_eq!(card["rate.cache_write"]["units"], 250_000_000);
    assert_eq!(card["rate.reasoning"]["units"], 750_000_000);
    let rates = store.rates_version();
    let version = store.catalog_version().unwrap();
    let rename = json!({"provider_id":LOCAL,"name":"Renamed","wire_family":"openai.chat_completions",
        "costs_nothing":true,"models":[{"id":"llama3.3:70b","context":32000,"output":4096,"tool_call":false,"input":["text"]}],"dry_run":false});
    call(&store, "catalog.own_save", rename).unwrap();
    assert_eq!(store.rates_version(), rates);
    assert!(store.catalog_version().unwrap() > version);
    let renamed = get(&store, json!({"provider_id":LOCAL}));
    assert_eq!(
        renamed["models"][format!("{LOCAL}/llama3.3:70b")]["provider.name"],
        "Renamed"
    );
    clock(4000);
    call(
        &store,
        "catalog.own_remove",
        json!({"provider_id":GATEWAY,"dry_run":false}),
    )
    .unwrap();
    assert!(store.rates_version() > rates);
    assert_eq!(get(&store, request)["models"], json!({}));
    let save_empty = |provider| {
        json!({"provider_id":provider,"name":"Empty","wire_family":"openai.chat_completions",
        "models":[],"dry_run":false})
    };
    let removed = call(&store, "catalog.own_save", save_empty(GATEWAY)).unwrap_err();
    assert!(removed.message.contains("save without provider_id"));
    call(&store, "catalog.own_save", save_empty(LOCAL)).unwrap();
    assert_eq!(
        get(&store, json!({"provider_id":LOCAL}))["models"],
        json!({})
    );
    let back = json!({"provider_id":LOCAL,"name":"Back","wire_family":"openai.chat_completions",
        "models":[{"id":"llama3.3:70b","context":8,"tool_call":false}],"dry_run":false});
    call(&store, "catalog.own_save", back).unwrap();
    assert_eq!(
        get(&store, json!({"provider_id":LOCAL}))["models"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        call(
            &store,
            "catalog.own_remove",
            json!({"provider_id":"own-missing0","dry_run":false})
        )
        .unwrap_err()
        .code,
        "no_coverage"
    );
    plant_own_provider_id([1; 8]);
    let new = call(
        &store,
        "catalog.own_save",
        json!({"name":"New","wire_family":"openai.chat_completions",
        "models":[{"id":"m","context":8,"tool_call":false}],"dry_run":false}),
    )
    .unwrap();
    assert_ne!(new["provider_id"], GATEWAY);
}

#[test]
fn own_models_removed_provider_refuses_both_writes() {
    let (store, _dir) = empty_store();
    clock(1000);
    let mut save = json!({"name":"Gateway","wire_family":"openai.chat_completions",
        "models":[],"dry_run":false});
    let reply = call(&store, "catalog.own_save", save.clone()).unwrap();
    save["provider_id"] = reply["provider_id"].clone();
    let remove = json!({"provider_id":reply["provider_id"],"dry_run":false});
    call(&store, "catalog.own_remove", remove.clone()).unwrap();

    for (tool, request) in [("catalog.own_save", save), ("catalog.own_remove", remove)] {
        assert_eq!(
            call(&store, tool, request).unwrap_err().code,
            "provider_removed",
            "{tool}"
        );
    }
}

#[test]
fn own_models_request_id_replays_without_writing_after_reopen() {
    let (store, dir) = empty_store();
    clock(1000);
    let mut request = own_save(vec![typed(json!(2))]);
    request["request_id"] = json!("create-gateway");
    for bad_id in [String::new(), "x".repeat(129)] {
        let mut invalid = request.clone();
        invalid["request_id"] = json!(bad_id);
        assert_eq!(
            call(&store, "catalog.own_save", invalid).unwrap_err().code,
            "bad_request"
        );
    }
    let mut preview = request.clone();
    preview["dry_run"] = json!(true);
    plant_own_provider_id([0; 8]);
    assert_eq!(
        call(&store, "catalog.own_save", preview).unwrap(),
        json!({"provider_id":LOCAL,"dry_run":true})
    );
    plant_own_provider_id([1; 8]);
    let created = call(&store, "catalog.own_save", request.clone()).unwrap();
    assert_eq!(created, json!({"provider_id":GATEWAY,"dry_run":false}));

    let mut edited = request.clone();
    edited["provider_id"] = json!(GATEWAY);
    edited["models"][0]["name"] = json!("Gateway model");
    clock(1100);
    assert_eq!(call(&store, "catalog.own_save", edited).unwrap(), created);

    drop(store);
    let store = open_store(&dir);
    clock(1200);
    let version = store.catalog_version().unwrap();
    assert_eq!(
        call(&store, "catalog.own_save", request.clone()).unwrap(),
        created
    );
    request["models"] = json!([typed(json!(9))]);
    assert_eq!(
        call(&store, "catalog.own_save", request.clone()).unwrap(),
        created
    );
    assert_eq!(store.catalog_version().unwrap(), version);
    assert_eq!(store.own_models_at(None, None, 1200).unwrap().len(), 1);
    let catalog = get(&store, json!({"provider_id":GATEWAY}));
    let models = catalog["models"].as_object().unwrap();
    assert_eq!(models.len(), 1, "{models:?}");
    let original = &models[&format!("{GATEWAY}/typed")];
    assert_eq!(original["model.name"], "Gateway model");
    assert_eq!(original["rate.input"]["units"], 2_000_000_000);

    call(
        &store,
        "catalog.own_remove",
        json!({"provider_id":GATEWAY,"dry_run":false}),
    )
    .unwrap();
    assert_eq!(call(&store, "catalog.own_save", request).unwrap(), created);
    assert_eq!(
        get(&store, json!({"provider_id":GATEWAY}))["models"],
        json!({})
    );
}

#[test]
fn own_models_priced_changes_advance_catalog_status_rates_version() {
    let (store, _dir) = fixture();
    let version = || {
        call(&store, "catalog.status", json!({})).unwrap()["rates_version"]
            .as_u64()
            .unwrap()
    };
    let before = version();
    let mut save = own_save(vec![typed(json!(2))]);
    let created = call(&store, "catalog.own_save", save.clone()).unwrap();
    let added = version();
    assert!(added > before);

    save["provider_id"] = created["provider_id"].clone();
    save["models"][0] = typed(json!(4));
    clock(3600);
    call(&store, "catalog.own_save", save.clone()).unwrap();
    let repriced = version();
    assert!(repriced > added);

    save["name"] = json!("Renamed Gateway");
    save["models"][0]["name"] = json!("Renamed Model");
    save["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"unpriced","context":8,"tool_call":false}));
    clock(3700);
    call(&store, "catalog.own_save", save.clone()).unwrap();
    assert_eq!(version(), repriced);

    save["models"].as_array_mut().unwrap().remove(0);
    clock(3800);
    call(&store, "catalog.own_save", save).unwrap();
    let removed = version();
    assert!(removed > repriced);

    let at = Timestamp(3900);
    let observation = store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: at,
            outcome: ObservationOutcome::Changed { snapshot_seq: 1 },
            normalized_hash: None,
            raw_hash: None,
            etag: None,
            duration_ms: None,
            detail: None,
        })
        .unwrap();
    store
        .append_poll_eras(
            &[NewEra {
                source: SourceId::ModelsDev,
                provider_id: "zai".into(),
                model_id: "glm-fixture".into(),
                fact_key: FactKey::from_stored("rate.input".into()),
                value_json:
                    r#"{"state":"priced","units":3000000000,"exponent":9,"currency":"USD"}"#.into(),
                boundary_at: at,
                boundary_kind: BoundaryKind::Asserted,
                observation_id: Some(observation),
            }],
            observation,
            at,
        )
        .unwrap();
    clock(at.0);
    assert!(version() > removed);
    let linked = get(&store, json!({"provider_id":GATEWAY, "model_id":MAKER}));
    assert_eq!(
        linked["models"][format!("{GATEWAY}/{MAKER}")]["rate.input"]["units"],
        3_000_000_000_u64
    );
}

#[test]
fn own_models_copy_only_linked_model_capabilities_at_the_instant() {
    let (store, _dir) = fixture();
    let rate = |units| json!({"state":"priced","units":units,"exponent":9,"currency":"USD"});
    for (at, key, value) in [
        (1000, "capability.reasoning", json!(true)),
        (1000, "capability.reasoning_options", json!(["low", "high"])),
        (1000, "capability.reasoning_default", json!("high")),
        (1000, "capability.adaptive_thinking", json!(true)),
        (1000, "capability.preserved_reasoning", json!(true)),
        (1000, "capability.temperature", json!(true)),
        (1000, "limit.temperature_max", json!(2)),
        (1000, "capability.image_formats", json!(["image/png"])),
        (1000, "limit.image_bytes", json!(512_000)),
        (1000, "capability.server_side_fallback", json!(true)),
        (1000, "capability.cache_lifetimes", json!(["short"])),
        (1000, "route.mode_wire_ids", json!({"fast":"faster"})),
        (1000, "rate.cache_read", rate(20)),
        (1000, "rate.cache_write", rate(30)),
        (1000, "rate.reasoning", rate(40)),
        (1000, "rate.output.mode.fast", rate(50)),
        (3000, "capability.reasoning_default", json!("low")),
    ] {
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: "zai".into(),
                model_id: "glm-fixture".into(),
                fact_key: FactKey::from_stored(key.into()),
                value_json: value.to_string(),
                boundary_at: Timestamp(at + 1),
                boundary_kind: BoundaryKind::Asserted,
                observation_id: None,
            }])
            .unwrap();
    }
    let key = format!("{GATEWAY}/{MAKER}");
    let earlier = get(&store, json!({"provider_id":GATEWAY,"at_ms":2999}));
    let earlier = &earlier["models"][&key];
    assert_eq!(earlier["capability.reasoning_default"], "high");
    let now = get(&store, json!({"provider_id":GATEWAY}));
    let card = &now["models"][&key];
    assert_eq!(card["capability.reasoning_default"], "low");
    assert_eq!(card["capability.reasoning_options"], json!(["low", "high"]));
    for flag in [
        "capability.reasoning",
        "capability.adaptive_thinking",
        "capability.preserved_reasoning",
        "capability.temperature",
    ] {
        assert_eq!(card[flag], true);
    }
    assert_eq!(card["limit.temperature_max"], 2);
    assert_eq!(card["capability.image_formats"], json!(["image/png"]));
    assert_eq!(card["limit.image_bytes"], 512_000);
    assert_eq!(card["limit.output"], 12000);
    assert_eq!(card["rate.cache_read"]["units"], 20);
    assert_eq!(card["rate.cache_write"]["units"], 30);
    assert_eq!(card["rate.reasoning"]["units"], 40);
    for omitted in [
        "wire.api",
        "capability.server_side_fallback",
        "capability.cache_lifetimes",
        "route.mode_wire_ids",
        "rate.output.mode.fast",
    ] {
        assert!(card.get(omitted).is_none(), "{omitted}");
    }
    assert!(now["models"][format!("{GATEWAY}/unknown")]
        .get("capability.reasoning")
        .is_none());
    clock(4000);
    call(&store, "catalog.own_save", json!({"provider_id":GATEWAY,"name":"Text only","wire_family":"openai.chat_completions",
        "models":[{"id":MAKER,"context":8,"tool_call":false,"input":["text"],"canonical_id":MAKER}],"dry_run":false})).unwrap();
    let text = get(&store, json!({"provider_id":GATEWAY}));
    assert_eq!(text["models"][&key]["capability.reasoning_default"], "low");
    assert!(text["models"][&key]
        .get("capability.image_formats")
        .is_none());
    assert!(text["models"][&key].get("rate.input").is_none());
}

#[test]
fn own_models_link_maker_grade_and_lineage() {
    let (store, _dir) = fixture();
    let lineage = json!({
        "models":{"purpose":"model classifications","entries":{}},
        "families":{"purpose":"family classifications","entries":{"glm":"glm"}},
        "labs":{"purpose":"lab classifications","entries":{}},
        "providers":{"purpose":"provider classifications","entries":{}}
    });
    let document = json!({"document":"model-lineage","document_json":lineage.to_string(),"recorded_at_ms":1000});
    store
        .append_snapshot_documents(&BTreeMap::from([(
            "store_document_era".into(),
            vec![document.as_object().unwrap().clone()],
        )]))
        .unwrap();
    store
        .append_override_grade(
            MAKER,
            None,
            Some(&fusiform_store::QualityGrade::Chat {
                elo: 1234.into(),
                eq: 1010.into(),
            }),
            "test routing grade",
            2000,
            None,
        )
        .unwrap();
    let request =
        json!({"provider_id":GATEWAY,"fact_prefixes":["quality.","model.lineage"],"at_ms":2500});
    let read = get(&store, request);
    assert_eq!(
        read["models"][format!("{GATEWAY}/{MAKER}")],
        json!({"model.lineage":"glm","quality.elo":1234,"quality.eq":1010})
    );
    assert_eq!(read["models"].as_object().unwrap().len(), 1);
    assert_eq!(read["quality_scores"]["graded_at_ms"], 2000);
}

#[test]
fn own_models_use_only_their_own_decommission_marks() {
    let (store, _dir) = fixture();
    store
        .append_override_mark(MAKER, Some(true), "retire maker endpoint", 3001)
        .unwrap();
    let linked = format!("{GATEWAY}/{MAKER}");
    let unlinked = format!("{GATEWAY}/unknown");
    let before = get(&store, json!({}));
    assert_eq!(before["models"][MAKER]["quality.decommissioned"], true);
    assert!(before["models"][&linked]
        .get("quality.decommissioned")
        .is_none());
    let maker_preview = call(
        &store,
        "quality.decommission",
        json!({"model":MAKER,"reason":"test"}),
    )
    .unwrap();
    assert_eq!(maker_preview["affected_ids"], json!([MAKER]));
    let mut at = 0;
    for own in [&linked, &unlinked] {
        let written = call(
            &store,
            "quality.decommission",
            json!({"model":own,"reason":"stop routing here","dry_run":false}),
        )
        .unwrap();
        assert_eq!(written["affected_ids"], json!([own]));
        at = at.max(written["new"]["recorded_at_ms"].as_i64().unwrap());
    }
    clock(at);
    let after = get(
        &store,
        json!({"provider_id":GATEWAY,"fact_prefixes":["quality."]}),
    );
    assert_eq!(after["models"][&linked]["quality.decommissioned"], true);
    assert_eq!(after["models"][&unlinked]["quality.decommissioned"], true);
}

#[test]
fn own_models_recognize_only_makers_and_never_own_servers() {
    let (store, _dir) = fixture();
    let ids = [MAKER, "glm-fixture", "gateway/GLM.fixture", "llama3.3:70b"];
    let recognized = call(
        &store,
        "catalog.recognize",
        json!({"ids":ids,"own_server":false}),
    )
    .unwrap();
    let matches = recognized["matches"].as_array().unwrap();
    let published = get(
        &store,
        json!({"provider_id":"zai","model_id":"glm-fixture"}),
    );
    assert_eq!(
        matches
            .iter()
            .map(|m| m["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["exact", "exact", "similar", "none"]
    );
    for found in &matches[..3] {
        assert_eq!(found["candidate"]["canonical_id"], MAKER);
        assert_eq!(found["candidate"]["name"], "GLM Fixture");
        assert_eq!(found["candidate"]["context"], 128000);
        assert_eq!(found["candidate"]["price"]["input"]["units"], 1_750_000_000);
        assert_eq!(
            found["candidate"]["price"]["input"],
            published["models"][MAKER]["rate.input"]
        );
    }
    let own_server = call(
        &store,
        "catalog.recognize",
        json!({"ids":ids,"own_server":true}),
    )
    .unwrap();
    assert!(own_server["matches"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["kind"] == "none" && m.get("candidate").is_none()));
}

/// What is offered for a recognized model must be what the catalog serves for it,
/// not the upstream value a correction replaces.
#[test]
fn own_models_recognition_offers_the_corrected_maker_facts() {
    let (store, _dir) = empty_store();
    let data = json!({"google":{"id":"google","name":"Google","models":{"gemini-4-argon":{
        "id":"gemini-4-argon","name":"Argon","family":"gemini","type":"chat",
        "canonical_id":"google/gemini-4-argon","capabilities":{"tool_call":true},"api":{},
        "limit":{"context":1000000,"output":32768}
    }}}});
    let catalog =
        fusiform_core::normalize::normalize_models_dev(&serde_json::to_vec(&data).unwrap())
            .unwrap()
            .catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    let tables = crate::curation::embedded();
    crate::fact_overrides::apply_to_store(&store, tables.fact_overrides, 1500).unwrap();
    clock(2000);
    let recognized = call(
        &store,
        "catalog.recognize",
        json!({"ids":["google/gemini-4-argon"],"own_server":false}),
    )
    .unwrap();
    assert_eq!(recognized["matches"][0]["candidate"]["output"], 65536);
}

#[test]
fn own_models_page_boundaries_order_private_and_published_providers() {
    let (store, _dir) = fixture();
    for at in [None, Some(2300)] {
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let args = json!({"paged":true,"at_ms":at,"page_token":token});
            let page =
                serve_catalog_get_with_budget(&store, &serde_json::to_vec(&args).unwrap(), 650)
                    .unwrap();
            assert!(!page.models.is_empty());
            keys.extend(page.models.into_keys());
            token = page.next_page_token;
            if token.is_none() {
                break;
            }
            assert!(keys.len() < 7);
        }
        let bulk = get(&store, json!({"at_ms":at}));
        let expected: Vec<_> = bulk["models"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys, expected);
        assert_eq!(model_provider(&keys[0]), LOCAL);
        assert_eq!(model_provider(keys.last().unwrap()), "zai");
    }
}
