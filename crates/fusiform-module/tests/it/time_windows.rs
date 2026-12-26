//! Price-window rates (`rate.<role>.window.<name>`) and their definitions on
//! catalog.get and catalog.history, read from the hand-kept time-windows
//! document through the signed-curation path.

use fusiform_module::route::{serve_history, serve_tool_call};
use fusiform_store::CatalogStore;
use serde_json::{json, Value};

/// 2026-08-16T16:00:00Z, when DeepSeek's first peak schedule took effect.
pub(super) const DEEPSEEK_FIRST: i64 = 1_786_896_000_000;
/// 2026-09-10T04:00:00Z, when DeepSeek's weekday-only schedule took effect.
pub(super) const DEEPSEEK_WEEKDAYS: i64 = 1_789_012_800_000;
/// 2026-09-05T02:00:00Z, a Saturday inside a peak span of the first schedule.
pub(super) const SATURDAY_BEFORE: i64 = 1_788_573_600_000;
/// 2026-09-12T02:00:00Z, the same Saturday hour under the weekday schedule.
pub(super) const SATURDAY_AFTER: i64 = 1_789_178_400_000;

pub(super) const ROWS: &[(&str, &str)] = &[
    ("deepseek", "deepseek-flash"),
    ("ollama-cloud", "deepseek-v4.1-flash"),
    ("ollama-cloud", "kimi-k3"),
];

pub(super) fn store() -> (CatalogStore, tempfile::TempDir) {
    let (store, dir) = super::media_catalog::v2_seed_store(ROWS);
    // Served history starts where the record begins: at the seed's observation.
    store
        .record_observation(&fusiform_store::NewObservation {
            source: fusiform_core::SourceId::ModelsDev,
            observed_at: fusiform_core::Timestamp(1000),
            outcome: fusiform_core::ObservationOutcome::Seeded,
            normalized_hash: Some("h".into()),
            raw_hash: Some("r".into()),
            etag: None,
            duration_ms: Some(1),
            detail: None,
        })
        .unwrap();
    (store, dir)
}

pub(super) fn get(store: &CatalogStore, arguments: Value) -> Value {
    let body = serde_json::to_vec(&json!({"name":"catalog.get", "arguments":arguments})).unwrap();
    serde_json::to_value(serve_tool_call(store, &body).unwrap()).unwrap()
}

/// Replace the signed time-windows document with a later one.
fn plant(store: &CatalogStore, entries: Value) {
    let docs = std::collections::BTreeMap::from([(
        "time-windows".to_string(),
        json!({"schema":"time-windows/v1", "entries":entries}),
    )]);
    fusiform_module::curation::append_snapshot_documents(store, &docs, i64::MAX - 1).unwrap();
}

fn synthetic(provider: &str) -> Value {
    json!({
        "provider":provider, "window":"peak",
        "multiplier":{"numerator":2, "denominator":1}, "timezone":"UTC",
        "spans":[{"weekdays":[1,2,3,4,5], "start_minute":60, "end_minute":240}],
        "established_at_ms":1000, "review_by_ms":2000,
        "source_ref":"https://example.test/pricing", "quote":"Synthetic peak hours",
    })
}

fn is_base(key: &str) -> bool {
    fusiform_protocol::is_time_window_base(key)
}

/// Every priced base rate has a window rate of exactly twice its units, with
/// the rest of the value unchanged; no other base has one. Returns how many
/// window rates were checked.
fn assert_doubled(row: &Value) -> usize {
    let facts = row.as_object().unwrap();
    let mut checked = 0;
    for (key, value) in facts {
        if let Some((base, name)) = fusiform_protocol::time_window_key(key) {
            assert_eq!(name, "peak");
            assert!(facts.contains_key(base), "{key} without its base");
            continue;
        }
        if !is_base(key) {
            continue;
        }
        let window = facts.get(&format!("{key}.window.peak"));
        if value["state"] == "priced" {
            let mut expected = value.clone();
            expected["units"] = json!(value["units"].as_i64().unwrap() * 2);
            assert_eq!(window, Some(&expected), "{key}");
            checked += 1;
        } else {
            assert_eq!(
                window, None,
                "{key} is {} and has no window rate",
                value["state"]
            );
        }
    }
    checked
}

#[test]
fn deepseek_window_rates_are_twice_every_priced_role() {
    let (store, _dir) = store();
    let response = get(
        &store,
        json!({"provider_id":"deepseek", "model_id":"deepseek-flash"}),
    );
    let row = &response["models"]["deepseek/deepseek-flash"];
    for role in ["input", "output", "cache_read", "reasoning"] {
        assert_eq!(row[format!("rate.{role}")]["state"], "priced", "{role}");
    }
    assert_eq!(assert_doubled(row), 4);
    assert_eq!(row["rate.input.window.peak"]["units"], 300_000_000);

    let windows = response["time_windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["established_at_ms"], DEEPSEEK_FIRST);
    assert_eq!(windows[0]["until_ms"], DEEPSEEK_WEEKDAYS);
    assert_eq!(windows[0]["exceptions"], json!([]));
    assert_eq!(windows[1]["established_at_ms"], DEEPSEEK_WEEKDAYS);
    assert!(windows[1].get("until_ms").is_none());
    assert_eq!(windows[1]["spans"][0]["weekdays"], json!([1, 2, 3, 4, 5]));
    assert_eq!(
        windows[1]["exceptions"][0]["from_ms"], 1_790_265_600_000_i64,
        "Mid-Autumn Festival 2026 starts at midnight China time"
    );
}

#[test]
fn a_billed_as_pointer_gets_no_window_rate_and_the_api_plane_follows_the_bases() {
    let (store, _dir) = store();
    let response = get(
        &store,
        json!({"provider_id":"deepseek", "model_id":"deepseek-flash", "auth_method":"apikey"}),
    );
    let row = &response["models"]["deepseek/deepseek-flash"];
    assert_eq!(row["rate.cache_write"]["state"], "billed_as");
    assert!(row.get("rate.cache_write.window.peak").is_none());
    assert_eq!(assert_doubled(row), 4);
    assert_eq!(response["time_windows"].as_array().unwrap().len(), 2);
}

#[test]
fn a_stated_zero_gets_no_window_rate() {
    // The seed states this row's output price as zero.
    let (store, _dir) = super::media_catalog::v2_seed_store(&[("ollama-cloud", "clef:27b")]);
    plant(&store, json!([synthetic("ollama-cloud")]));
    let response = get(
        &store,
        json!({"provider_id":"ollama-cloud", "model_id":"clef:27b"}),
    );
    let row = &response["models"]["ollama-cloud/clef:27b"];
    assert_eq!(row["rate.output"]["state"], "stated_zero");
    assert!(row.get("rate.output.window.peak").is_none());
    assert_eq!(assert_doubled(row), 1, "only the priced input rate");
}

#[test]
fn combined_context_and_mode_keys_take_the_window_last_at_exact_multiples() {
    let (store, _dir) = super::media_catalog::v2_seed_store(&[("openai", "gpt-6.2-sol")]);
    let mut definition = synthetic("openai");
    definition["models"] = json!(["gpt-6.2-sol"]);
    plant(&store, json!([definition]));
    let response = get(
        &store,
        json!({"provider_id":"openai", "model_id":"gpt-6.2-sol", "fact_prefixes":["rate."]}),
    );
    let row = &response["models"]["openai/gpt-6.2-sol"];
    let combined: Vec<&String> = row
        .as_object()
        .unwrap()
        .keys()
        .filter(|key| {
            key.contains(".above_context.")
                && key.contains(".mode.")
                && key.ends_with(".window.peak")
        })
        .collect();
    assert!(!combined.is_empty(), "no combined window rate: {row}");
    for key in &combined {
        let base = key.strip_suffix(".window.peak").unwrap();
        assert!(
            base.find(".above_context.") < base.find(".mode."),
            "{key}: context band, then mode, then window"
        );
        assert_eq!(
            row[*key]["units"].as_i64().unwrap(),
            row[base]["units"].as_i64().unwrap() * 2,
            "{key}"
        );
    }
    assert!(assert_doubled(row) > combined.len());

    // A filter naming only the window rate still derives it from its base on
    // current and dated reads, and serves the base only when asked for.
    let key = combined[0].clone();
    for at in [None, Some(5000)] {
        let mut arguments =
            json!({"provider_id":"openai", "model_id":"gpt-6.2-sol", "fact_prefixes":[key]});
        if let Some(at) = at {
            arguments["at_ms"] = json!(at);
        }
        let narrow = get(&store, arguments);
        let facts = narrow["models"]["openai/gpt-6.2-sol"].as_object().unwrap();
        assert_eq!(facts.keys().collect::<Vec<_>>(), [&key], "{at:?}");
        assert_eq!(facts[&key], row[&key]);
    }
}

#[test]
fn a_quota_proxy_plane_serves_no_window_rates_or_definitions() {
    // OpenCode Go's API key reads a quota_proxy plane.
    let id = "glm-5.4";
    let (store, _dir) = super::media_catalog::v2_seed_store(&[("opencode-go", id)]);
    plant(&store, json!([synthetic("opencode-go")]));
    let identity = format!("opencode-go/{id}");
    let plain = get(&store, json!({"provider_id":"opencode-go", "model_id":id}));
    assert!(assert_doubled(&plain["models"][&identity]) > 0);
    assert_eq!(plain["time_windows"].as_array().unwrap().len(), 1);

    let proxy = get(
        &store,
        json!({"provider_id":"opencode-go", "model_id":id, "auth_method":"apikey"}),
    );
    assert_eq!(proxy["plane"]["kind"], "quota_proxy");
    let facts = proxy["models"][&identity].as_object().unwrap();
    assert!(facts.contains_key("rate.input"));
    assert!(
        facts.keys().all(|key| !key.contains(".window.")),
        "{facts:?}"
    );
    assert!(proxy.get("time_windows").is_none());
}

#[test]
fn dated_reads_see_each_definition_from_its_start_and_never_before() {
    let (store, _dir) = store();
    let read = |at: i64| {
        get(
            &store,
            json!({"provider_id":"deepseek", "model_id":"deepseek-flash", "at_ms":at, "fact_prefixes":["rate."]}),
        )
    };
    let before = read(DEEPSEEK_FIRST - 1);
    let row = before["models"]["deepseek/deepseek-flash"]
        .as_object()
        .unwrap();
    assert!(row.contains_key("rate.input"));
    assert!(row.keys().all(|key| !key.contains(".window.")));
    assert!(before.get("time_windows").is_none());

    let first = read(SATURDAY_BEFORE);
    assert_eq!(
        assert_doubled(&first["models"]["deepseek/deepseek-flash"]),
        4
    );
    let windows = first["time_windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1, "the later schedule is not visible yet");
    assert_eq!(windows[0]["established_at_ms"], DEEPSEEK_FIRST);
    assert!(windows[0].get("until_ms").is_none());
    assert_eq!(
        windows[0]["spans"][0]["weekdays"],
        json!([1, 2, 3, 4, 5, 6, 7])
    );

    let second = read(SATURDAY_AFTER);
    assert_eq!(
        assert_doubled(&second["models"]["deepseek/deepseek-flash"]),
        4
    );
    let windows = second["time_windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["until_ms"], DEEPSEEK_WEEKDAYS);
    assert_eq!(windows[1]["spans"][0]["weekdays"], json!([1, 2, 3, 4, 5]));
    assert_eq!(windows[1]["exceptions"].as_array().unwrap().len(), 9);
}

#[test]
fn served_history_starts_the_window_rate_with_its_definition() {
    let (store, _dir) = store();
    let body = serde_json::to_vec(&json!({
        "provider_id":"deepseek", "model_id":"deepseek-flash",
        "fact_key":"rate.input.window.peak", "served":true
    }))
    .unwrap();
    let history = serde_json::to_value(serve_history(&store, &body).unwrap()).unwrap();
    let served = history["served"].as_array().unwrap();
    assert_eq!(served.len(), 2, "{served:?}");
    assert_eq!(served[0]["state"], "absent");
    assert_eq!(served[0]["until_ms"], DEEPSEEK_FIRST);
    assert_eq!(served[1]["from_ms"], DEEPSEEK_FIRST);
    assert_eq!(served[1]["source"], "time_window");
    assert_eq!(served[1]["value"]["units"], 300_000_000);
    let windows = history["time_windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["until_ms"], DEEPSEEK_WEEKDAYS);

    // A base-rate history carries no definitions.
    let body = serde_json::to_vec(&json!({
        "provider_id":"deepseek", "model_id":"deepseek-flash",
        "fact_key":"rate.input", "served":true
    }))
    .unwrap();
    let base = serde_json::to_value(serve_history(&store, &body).unwrap()).unwrap();
    assert!(base.get("time_windows").is_none());
}

#[test]
fn served_history_closes_a_definition_whose_successor_leaves_the_model_out() {
    let (store, _dir) = store();
    let mut covering = synthetic("ollama-cloud");
    covering["established_at_ms"] = json!(2000);
    covering["review_by_ms"] = json!(9000);
    let mut successor = covering.clone();
    successor["established_at_ms"] = json!(3000);
    successor["models"] = json!(["deepseek-v4.1-flash"]);
    plant(&store, json!([covering, successor]));
    let body = serde_json::to_vec(&json!({
        "provider_id":"ollama-cloud", "model_id":"kimi-k3",
        "fact_key":"rate.input.window.peak", "served":true
    }))
    .unwrap();
    let history = serde_json::to_value(serve_history(&store, &body).unwrap()).unwrap();
    let served = history["served"].as_array().unwrap();
    assert_eq!(served[1]["source"], "time_window");
    assert_eq!(served[1]["until_ms"], 3000);
    let windows = history["time_windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1, "{windows:?}");
    assert_eq!(windows[0]["established_at_ms"], 2000);
    assert_eq!(windows[0]["until_ms"], 3000);
}

#[test]
fn a_model_scope_prices_only_the_listed_rows() {
    let (store, _dir) = store();
    let response = get(&store, json!({"provider_id":"ollama-cloud"}));
    let flash = &response["models"]["ollama-cloud/deepseek-v4.1-flash"];
    assert_eq!(assert_doubled(flash), 3);
    assert_eq!(flash["rate.output.window.peak"]["units"], 1_200_000_000);
    let kimi = response["models"]["ollama-cloud/kimi-k3"]
        .as_object()
        .unwrap();
    assert!(kimi.keys().all(|key| !key.contains(".window.")));
    let windows = response["time_windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["provider"], "ollama-cloud");
    assert!(windows[0]["models"]
        .as_array()
        .unwrap()
        .contains(&json!("deepseek-v4.1-flash")));

    // An unscoped row's reply does not mention the window.
    let alone = get(
        &store,
        json!({"provider_id":"ollama-cloud", "model_id":"kimi-k3"}),
    );
    assert!(alone.get("time_windows").is_none());
}

#[test]
fn an_unbanded_row_is_byte_identical_without_the_document() {
    let (store, _dir) = store();
    let read = |store: &CatalogStore| {
        let body = serde_json::to_vec(&json!({"name":"catalog.get", "arguments":{
            "provider_id":"ollama-cloud", "model_id":"kimi-k3", "at_ms":SATURDAY_AFTER
        }}))
        .unwrap();
        serde_json::to_vec(&serve_tool_call(store, &body).unwrap()).unwrap()
    };
    let with = read(&store);
    plant(&store, json!([]));
    assert_eq!(with, read(&store));
}
