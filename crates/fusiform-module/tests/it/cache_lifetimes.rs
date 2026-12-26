//! Cache lifetimes through current, historical and billing-plane reads.

use std::collections::BTreeMap;

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::normalize::{normalize_models_dev, NormalizedCatalog};
use fusiform_core::{BoundaryKind, ObservationOutcome, SourceId, Timestamp};
use fusiform_module::route::{serve_catalog_get, serve_history};
use fusiform_store::ingest::plan_ingest;
use fusiform_store::{CatalogStore, NewObservation};
use serde_json::{json, value::to_raw_value, value::RawValue, Value};

const SEED: &str = include_str!("../../data/models-dev-seed.json");

type Object = BTreeMap<String, Box<RawValue>>;

fn edit_object(value: &mut Box<RawValue>, path: &[&str], edit: impl FnOnce(&mut Object)) {
    let mut object: Object = serde_json::from_str(value.get()).unwrap();
    if let Some((first, rest)) = path.split_first() {
        edit_object(object.get_mut(*first).unwrap(), rest, edit);
    } else {
        edit(&mut object);
    }
    *value = to_raw_value(&object).unwrap();
}

fn price_catalog(adjustment: Option<(&str, &str, Option<u64>, f64)>) -> NormalizedCatalog {
    // Keep the API entries and the cache TTLs in their published order:
    // the first value in each is the default.
    let mut doc: Object = serde_json::from_str(SEED).unwrap();
    doc.retain(|id, _| matches!(id.as_str(), "openai" | "anthropic"));
    if let Some((provider, model, input, write)) = adjustment {
        edit_object(
            doc.get_mut(provider).unwrap(),
            &["models", model, "cost", "text", "input"],
            |entry| {
                if let Some(price) = input {
                    entry.insert("price".into(), to_raw_value(&price).unwrap());
                }
                edit_object(entry.get_mut("cache").unwrap(), &[], |cache| {
                    cache.insert("write".into(), to_raw_value(&write).unwrap());
                });
            },
        );
    }
    normalize_models_dev(&serde_json::to_vec(&doc).unwrap())
        .unwrap()
        .catalog
}

pub(super) fn store(mismatch: Option<(&str, &str)>) -> (CatalogStore, tempfile::TempDir) {
    fixture(mismatch, true)
}

pub(super) fn fixture(
    mismatch: Option<(&str, &str)>,
    load_curation: bool,
) -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into(),
        },
    })
    .unwrap();
    if load_curation {
        fusiform_module::curation::load_snapshot_curation(&store, i64::MAX).unwrap();
        // The dated vectors isolate cache rules, not later fact overrides.
        rusqlite::Connection::open(store.path())
            .unwrap()
            .execute(
                "UPDATE fact_override_era SET boundary_at_ms = ?1",
                [i64::MAX],
            )
            .unwrap();
    }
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
    let catalog = price_catalog(mismatch.map(|(provider, model)| (provider, model, None, 99.0)));
    let plan = plan_ingest(&store, &catalog, Timestamp(1000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    (store, dir)
}

fn get(store: &CatalogStore, args: Value) -> Value {
    serde_json::to_value(serve_catalog_get(store, &serde_json::to_vec(&args).unwrap()).unwrap())
        .unwrap()
}

fn price(facts: &Value, key: &str, units: i64) {
    assert_eq!(facts[key]["state"], "priced", "{key}: {}", facts[key]);
    assert_eq!(facts[key]["units"], units, "{key}");
    assert_eq!(facts[key]["exponent"], 9, "{key}");
    assert_eq!(
        facts[key]["unit_provenance"],
        facts["rate.cache_write"]["unit_provenance"]
    );
    assert!(facts[key].get("inherited_from").is_none());
}

#[test]
fn claude_5_6_serves_documented_capabilities_and_cache_prices() {
    let (store, _dir) = store(None);
    for (model, short, long) in [
        ("claude-opus-5-6", 5_000_000_000, 8_000_000_000),
        ("claude-sonnet-5-6", 2_500_000_000, 4_000_000_000),
    ] {
        let response = get(&store, json!({"provider_id":"anthropic","model_id":model}));
        let facts = &response["models"][format!("anthropic/{model}")];
        assert_eq!(facts["capability.cache_lifetimes"], json!(["5m", "1h"]));
        price(facts, "rate.cache_write.ttl.5m", short);
        price(facts, "rate.cache_write.ttl.1h", long);
        for key in [
            "capability.effort_change_cache",
            "capability.mid_conversation_system",
            "capability.preserved_reasoning",
        ] {
            assert_eq!(facts[key], true, "{model}: {key}");
        }
        assert_eq!(
            facts["capability.reasoning_default"],
            json!({"type":"effort","value":"medium"}),
            "{model}"
        );
        assert_eq!(facts["limit.images_per_request"], 600, "{model}");
        assert_eq!(facts["limit.document_pages"], 600, "{model}");
    }
}

#[test]
fn exact_cache_lifetime_prices_and_context_tiers() {
    let (store, _dir) = store(None);
    let before = (
        store.era_count(SourceId::ModelsDev).unwrap(),
        store.catalog_version().unwrap(),
    );
    let response = get(&store, json!({}));
    let opus = &response["models"]["anthropic/claude-opus-5-5"];
    assert_eq!(opus["capability.cache_lifetimes"], json!(["5m", "1h"]));
    price(opus, "rate.cache_write.ttl.5m", 5_000_000_000);
    price(opus, "rate.cache_write.ttl.1h", 8_000_000_000);
    let sol = &response["models"]["openai/gpt-6.1-sol"];
    assert_eq!(sol["capability.cache_lifetimes"], json!(["30m", "12h"]));
    for (key, units) in [
        ("rate.cache_write.ttl.30m", 2_500_000_000),
        ("rate.cache_write.ttl.12h", 5_000_000_000),
        (
            "rate.cache_write.above_context.272000.ttl.30m",
            5_000_000_000,
        ),
        (
            "rate.cache_write.above_context.272000.ttl.12h",
            10_000_000_000,
        ),
    ] {
        price(sol, key, units);
    }
    let haiku = &response["models"]["anthropic/claude-haiku-5-5"];
    for (model, short, long) in [
        ("gpt-6.2-sol", 2_500_000_000, 5_000_000_000),
        ("gpt-6.2-astra", 10_000_000_000, 20_000_000_000),
        ("gpt-6.3-astra", 10_000_000_000, 20_000_000_000),
    ] {
        let facts = &response["models"][format!("openai/{model}")];
        assert_eq!(facts["capability.cache_lifetimes"], json!(["30m", "12h"]));
        price(facts, "rate.cache_write.ttl.30m", short);
        price(facts, "rate.cache_write.ttl.12h", long);
    }
    let astra = &response["models"]["openai/gpt-6.3-astra"];
    price(
        astra,
        "rate.cache_write.above_context.272000.ttl.30m",
        20_000_000_000,
    );
    price(
        astra,
        "rate.cache_write.above_context.272000.ttl.12h",
        40_000_000_000,
    );
    price(
        haiku,
        "rate.cache_write.above_context.100000.ttl.5m",
        625_000_000,
    );
    price(
        haiku,
        "rate.cache_write.above_context.100000.ttl.1h",
        1_000_000_000,
    );
    assert_eq!(
        before,
        (
            store.era_count(SourceId::ModelsDev).unwrap(),
            store.catalog_version().unwrap()
        )
    );
    for (model, lifetimes) in [
        ("gpt-5.4", json!(["in_memory", "24h"])),
        ("gpt-5.5", json!(["24h"])),
    ] {
        let facts = &response["models"][format!("openai/{model}")];
        assert_eq!(facts["capability.cache_lifetimes"], lifetimes);
        assert!(!facts
            .as_object()
            .unwrap()
            .keys()
            .any(|key| key.contains(".ttl.")));
    }
    let mismatches: Vec<_> = response["models"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, facts)| {
            facts["capability.cache_lifetimes"]
                .as_array()
                .is_some_and(|ttls| {
                    ttls == &vec![json!("5m"), json!("1h")]
                        || ttls == &vec![json!("30m"), json!("12h")]
                })
                && !facts
                    .as_object()
                    .unwrap()
                    .keys()
                    .any(|key| key.contains(".ttl."))
        })
        .map(|(id, _)| id)
        .collect();
    assert!(
        mismatches.is_empty(),
        "short-write guard mismatches: {mismatches:?}"
    );
}

#[test]
fn openai_service_level_cache_lifetime_prices_match_the_published_tables() {
    let (store, _dir) = store(None);
    let response = get(&store, json!({"provider_id":"openai"}));
    // https://developers.openai.com/api/docs/pricing.md (read 2026-12-26):
    // "Fast pricing data", "Ultrafast pricing data", and "Flex". The write
    // columns are 30m and 12h at short context, then 30m and 12h at long context.
    let published = [
        ("gpt-6.3-astra", "fast", [20.0, 40.0, 40.0, 80.0]),
        ("gpt-6.2-sol", "fast", [5.0, 10.0, 10.0, 20.0]),
        ("gpt-6.1-terra", "fast", [2.50, 5.0, 5.0, 10.0]),
        ("gpt-6-luna", "fast", [0.25, 0.50, 0.50, 1.0]),
        ("gpt-6.2-astra", "fast", [20.0, 40.0, 40.0, 80.0]),
        ("gpt-6-astra", "fast", [25.0, 50.0, 50.0, 100.0]),
        ("gpt-6.1-sol", "fast", [5.0, 10.0, 10.0, 20.0]),
        ("gpt-6-sol", "fast", [5.0, 10.0, 10.0, 20.0]),
        ("gpt-5.6-sol", "fast", [12.50, 25.0, 25.0, 50.0]),
        ("gpt-5.6-terra", "fast", [5.0, 10.0, 10.0, 20.0]),
        ("gpt-5.6-luna", "fast", [0.50, 1.0, 1.0, 2.0]),
        ("gpt-6.2-astra", "ultrafast", [30.0, 60.0, 60.0, 120.0]),
        ("gpt-6.2-sol", "ultrafast", [7.50, 15.0, 15.0, 30.0]),
        ("gpt-6-astra", "ultrafast", [75.0, 150.0, 150.0, 300.0]),
        ("gpt-6.1-sol", "ultrafast", [15.0, 30.0, 30.0, 60.0]),
        ("gpt-6-astra", "flex", [6.25, 12.50, 12.50, 25.0]),
        ("gpt-6.1-sol", "flex", [1.25, 2.50, 2.50, 5.0]),
        ("gpt-6.1-terra", "flex", [0.625, 1.25, 1.25, 2.50]),
        ("gpt-6-luna", "flex", [0.0625, 0.125, 0.125, 0.25]),
        ("gpt-6-sol", "flex", [1.25, 2.50, 2.50, 5.0]),
        ("gpt-5.6-sol", "flex", [3.125, 6.25, 6.25, 12.50]),
        ("gpt-5.6-terra", "flex", [1.25, 2.50, 2.50, 5.0]),
        ("gpt-5.6-luna", "flex", [0.125, 0.25, 0.25, 0.50]),
    ];
    // The tables list only gpt-5.6-sol. The embedded catalog prices gpt-5.6
    // Fast at Sol's rates but has no declared Flex mode on gpt-5.6.
    let seed_only = [("gpt-5.6", "fast", [12.50, 25.0, 25.0, 50.0])];
    for (model, level, amounts) in published.into_iter().chain(seed_only) {
        let facts = &response["models"][format!("openai/{model}")];
        for ((band, ttl), amount) in [
            ("", "30m"),
            ("", "12h"),
            (".above_context.272000", "30m"),
            (".above_context.272000", "12h"),
        ]
        .into_iter()
        .zip(amounts)
        {
            let key = format!("rate.cache_write{band}.mode.{level}.ttl.{ttl}");
            assert!(facts.get(&key).is_some(), "{model}: missing {key}");
            price(facts, &key, (amount * 1_000_000_000.0) as i64);
        }
    }
    let derived = response["models"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|facts| facts.as_object().unwrap().keys())
        .filter(|key| key.contains(".mode.") && key.contains(".ttl."))
        .count();
    assert_eq!(derived, 4 * (published.len() + seed_only.len()));
    let gpt_5_6 = response["models"]["openai/gpt-5.6"].as_object().unwrap();
    assert!(!gpt_5_6.keys().any(|key| key.contains(".mode.flex.ttl.")));
}

#[test]
fn fable_fast_cache_lifetime_prices_start_with_the_lifetime_rule() {
    let (store, _dir) = store(None);
    let identity = "anthropic/claude-fable-5-2";
    // https://platform.claude.com/docs/en/about-claude/pricing#fast-mode-pricing
    // (read 2026-12-26): Fable Fast input is $16 per million tokens, with
    // "Prompt caching multipliers ... apply on top of fast mode prices."
    for (ttl, units) in [("5m", 20_000_000_000), ("1h", 32_000_000_000)] {
        let key = format!("rate.cache_write.mode.fast.ttl.{ttl}");
        for at in [None, Some(FABLE_FIRST_SERVED - 1), Some(FABLE_FIRST_SERVED)] {
            let mut args = json!({"provider_id":"anthropic","model_id":"claude-fable-5-2"});
            if let Some(at) = at {
                args["at_ms"] = json!(at);
            }
            let response = get(&store, args);
            let facts = &response["models"][identity];
            if at == Some(FABLE_FIRST_SERVED - 1) {
                assert!(facts.get(&key).is_none());
            } else {
                price(facts, &key, units);
            }
        }
        let history = serve_history(
            &store,
            &serde_json::to_vec(
                &json!({"provider_id":"anthropic", "model_id":"claude-fable-5-2",
                "fact_key":key, "served":true}),
            )
            .unwrap(),
        )
        .unwrap();
        let segments = history.served.unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].state, fusiform_protocol::HistoryState::Absent);
        assert_eq!(segments[1].from_ms, FABLE_FIRST_SERVED);
        assert_eq!(
            segments[1].source,
            Some(fusiform_protocol::HistorySource::CacheLifetime)
        );
        assert_eq!(segments[1].value.as_ref().unwrap()["units"], units);
    }
}

#[test]
fn cache_lifetime_guard_withholds_all_prices_but_keeps_lifetimes() {
    let (store, _dir) = store(Some(("openai", "gpt-6.1-sol")));
    let response = get(
        &store,
        json!({"provider_id":"openai", "model_id":"gpt-6.1-sol"}),
    );
    let facts = &response["models"]["openai/gpt-6.1-sol"];
    assert_eq!(facts["capability.cache_lifetimes"], json!(["30m", "12h"]));
    assert_eq!(facts["rate.cache_write"]["units"], 99_000_000_000_i64);
    assert_eq!(
        facts["rate.cache_write.mode.fast"]["units"],
        198_000_000_000_i64
    );
    assert!(
        !facts
            .as_object()
            .unwrap()
            .keys()
            .any(|key| key.contains(".ttl.")),
        "mismatched row served TTL prices: {facts}"
    );
}

#[test]
fn cache_lifetimes_before_first_serving_are_absent_and_filters_retain_price_inputs() {
    let (store, _dir) = store(None);
    let historical = get(
        &store,
        json!({"provider_id":"openai", "model_id":"gpt-6.1-sol", "at_ms":1000}),
    );
    assert!(!historical["models"]["openai/gpt-6.1-sol"]
        .as_object()
        .unwrap()
        .keys()
        .any(|key| key.contains(".ttl.") || key == "capability.cache_lifetimes"));
    for prefix in [
        "capability.cache_lifetimes",
        "rate.cache_write.ttl.12h",
        "rate.cache_write.above_context.272000.ttl.12h",
        "rate.cache_write.mode.fast.ttl.12h",
        "rate.cache_write.above_context.272000.mode.ultrafast.ttl.12h",
    ] {
        for named in [false, true] {
            let mut args = json!({"provider_id":"openai", "fact_prefixes":[prefix]});
            if named {
                args["model_id"] = json!("gpt-6.1-sol");
            }
            let response = get(&store, args);
            let facts = response["models"]["openai/gpt-6.1-sol"]
                .as_object()
                .unwrap();
            assert_eq!(facts.len(), 1, "{prefix}: {facts:?}");
            assert!(facts.contains_key(prefix));
        }
    }
}

const FIRST_SERVED: i64 = 1_794_089_713_000;
const FABLE_FIRST_SERVED: i64 = 1_794_341_726_000;
const DATED_READ: i64 = 1_794_490_800_000; // 2026-11-12T13:40:00Z

#[test]
fn dated_cache_lifetime_prices_start_at_first_serving() {
    let (store, _dir) = store(None);
    for (model, boundary, short, long) in [
        (
            "claude-opus-5-5",
            FIRST_SERVED,
            5_000_000_000_i64,
            8_000_000_000_i64,
        ),
        (
            "claude-fable-5-2",
            FABLE_FIRST_SERVED,
            10_000_000_000,
            16_000_000_000,
        ),
    ] {
        for (at, present) in [(boundary - 1, false), (boundary, true), (DATED_READ, true)] {
            let response = get(
                &store,
                json!({"provider_id":"anthropic", "model_id":model, "at_ms":at}),
            );
            let facts = &response["models"][format!("anthropic/{model}")];
            if present {
                assert_eq!(facts["capability.cache_lifetimes"], json!(["5m", "1h"]));
                price(facts, "rate.cache_write.ttl.5m", short);
                price(facts, "rate.cache_write.ttl.1h", long);
            } else {
                assert!(!facts
                    .as_object()
                    .unwrap()
                    .keys()
                    .any(|key| key.contains(".ttl.") || key == "capability.cache_lifetimes"));
            }
        }
    }
}

#[test]
fn dated_cache_lifetimes_use_the_upstream_prices_at_the_requested_instant() {
    let (store, _dir) = store(None);
    let catalog = price_catalog(Some(("anthropic", "claude-opus-5-5", Some(6), 7.5)));
    let change = DATED_READ - 100;
    let plan = plan_ingest(
        &store,
        &catalog,
        Timestamp(change),
        BoundaryKind::Asserted,
        None,
    )
    .unwrap();
    store.append_eras(&plan.eras).unwrap();
    for (at, short, long) in [
        (change - 1, 5_000_000_000_i64, 8_000_000_000_i64),
        (change, 7_500_000_000, 12_000_000_000),
    ] {
        let response = get(
            &store,
            json!({"provider_id":"anthropic", "model_id":"claude-opus-5-5", "at_ms":at}),
        );
        let facts = &response["models"]["anthropic/claude-opus-5-5"];
        price(facts, "rate.cache_write.ttl.5m", short);
        price(facts, "rate.cache_write.ttl.1h", long);
    }
}

#[test]
fn cache_lifetime_boot_diff_keeps_the_first_provenance_for_the_same_claim() {
    use fusiform_module::cache_lifetimes::{rules, stored_rules};

    let (store, _dir) = fixture(None, false);
    let mut rows = stored_rules(rules());
    let index = rows
        .iter()
        .position(|row| row.model_id == "gpt-6.2-sol")
        .unwrap();
    // Three GPT, two Claude 5.6 and four Moonshot additions, and tombstones for
    // the two withdrawn Sonnet rows and for GPT-5, which upstream withdrew
    // after the schema v12 backfill.
    assert_eq!(store.append_cache_lifetimes(&rows, DATED_READ).unwrap(), 12);
    let (provider, model) = (
        rows[index].provider_id.clone(),
        rows[index].model_id.clone(),
    );
    let before = store.model_cache_lifetime_eras(&provider, &model).unwrap();
    assert_eq!(before.len(), 1);

    for (i, (field, value)) in [
        ("quote", json!("Same prices and lifetimes, updated wording")),
        ("source_ref", json!("https://example.com/same-prices")),
        ("established_at_ms", json!(DATED_READ + 100)),
        ("review_by_ms", json!(DATED_READ + 200)),
    ]
    .into_iter()
    .enumerate()
    {
        assert_ne!(rows[index].rule[field], value);
        rows[index].rule[field] = value;
        assert_eq!(
            store
                .append_cache_lifetimes(&rows, DATED_READ + 1 + i as i64)
                .unwrap(),
            0,
            "editing {field} must not open a new era for the same served claim"
        );
    }
    let after = store.model_cache_lifetime_eras(&provider, &model).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].rule, before[0].rule);
}

#[test]
fn cache_lifetime_boot_diff_records_changes_removals_and_new_rules_once() {
    use fusiform_module::cache_lifetimes::{rules, stored_rules};
    let (store, dir) = fixture(None, false);
    let original = stored_rules(rules());
    // Schema v12 backfilled 34 rules. The first boot adds the two Astra, two
    // Claude 5.6 and four Moonshot rules and withdraws two older Sonnet rules and GPT-5.
    // The second boot adds only the Sol rule; neither boot restates a
    // backfilled claim just because its stored model_ids list is stale.
    let history = || {
        fusiform_module::route::serve_history(
            &store,
            br#"{"provider_id":"openai","model_id":"gpt-6.1-sol","fact_key":"rate.cache_write.ttl.30m","served":true}"#,
        )
        .unwrap()
    };
    let before_boot = history();
    let mut first: Vec<_> = original
        .iter()
        .filter(|row| row.model_id != "gpt-6.2-sol")
        .cloned()
        .collect();
    for row in &mut first {
        row.rule["model_ids"]
            .as_array_mut()
            .unwrap()
            .retain(|model| model != "gpt-6.2-sol");
    }
    assert_eq!(
        store.append_cache_lifetimes(&first, DATED_READ).unwrap(),
        11
    );
    for model in ["claude-sonnet-4-5", "claude-sonnet-4-5-20250929"] {
        let eras = store.model_cache_lifetime_eras("anthropic", model).unwrap();
        assert_eq!(eras.len(), 2, "{model}");
        assert!(eras[0].rule.is_some(), "{model}");
        assert!(eras[1].rule.is_none(), "{model}");
    }
    assert_eq!(
        store.append_cache_lifetimes(&original, DATED_READ).unwrap(),
        1
    );
    let after_boot = history();
    let timeline = before_boot.served.as_ref().unwrap();
    assert_eq!(
        timeline.last().unwrap().value.as_ref().unwrap()["units"],
        2_500_000_000_i64
    );
    assert_eq!(after_boot.served, before_boot.served);
    assert_eq!(
        after_boot.last_changed_at_ms,
        before_boot.last_changed_at_ms
    );
    assert_eq!(
        store
            .append_cache_lifetimes(&original, DATED_READ + 1)
            .unwrap(),
        0
    );
    for model in ["gpt-6.2-astra", "gpt-6.2-sol", "gpt-6.3-astra"] {
        let eras = store.model_cache_lifetime_eras("openai", model).unwrap();
        assert_eq!(eras.len(), 1);
        assert_eq!(eras[0].rule.as_ref().unwrap()["model_ids"], json!([model]));
        for (at, present) in [(DATED_READ - 1, false), (DATED_READ, true)] {
            assert_eq!(
                store
                    .cache_lifetimes_at(at, Some("openai"))
                    .unwrap()
                    .iter()
                    .any(|row| row.model_id == model),
                present,
                "{model} at {at}"
            );
            let response = get(
                &store,
                json!({"provider_id":"openai", "model_id":model, "at_ms":at}),
            );
            assert_eq!(
                response["models"][format!("openai/{model}")]
                    .get("capability.cache_lifetimes")
                    .is_some(),
                present,
                "{model} at {at}"
            );
        }
    }
    let mut rows = original.clone();
    let opus = rows
        .iter_mut()
        .find(|row| row.model_id == "claude-opus-5-5")
        .unwrap();
    opus.rule["multipliers"]["1h"]["numerator"] = json!(3);
    assert_eq!(store.append_cache_lifetimes(&rows, DATED_READ).unwrap(), 1);
    assert_eq!(
        store.append_cache_lifetimes(&rows, DATED_READ + 1).unwrap(),
        0
    );
    let mut added = rows[0].clone();
    added.model_id = "new-model".into();
    rows.push(added);
    assert_eq!(
        store
            .append_cache_lifetimes(&rows, DATED_READ + 10)
            .unwrap(),
        1
    );
    assert!(!store
        .cache_lifetimes_at(DATED_READ + 9, None)
        .unwrap()
        .iter()
        .any(|r| r.model_id == "new-model"));
    assert!(store
        .cache_lifetimes_at(DATED_READ + 10, None)
        .unwrap()
        .iter()
        .any(|r| r.model_id == "new-model"));
    rows.retain(|row| row.model_id != "claude-opus-5-5");
    assert_eq!(
        store
            .append_cache_lifetimes(&rows, DATED_READ + 20)
            .unwrap(),
        1
    );
    for (at, expected) in [
        (DATED_READ - 1, Some(8_000_000_000_i64)),
        (DATED_READ, Some(12_000_000_000)),
        (DATED_READ + 19, Some(12_000_000_000)),
        (DATED_READ + 20, None),
    ] {
        let response = get(
            &store,
            json!({"provider_id":"anthropic", "model_id":"claude-opus-5-5", "at_ms":at}),
        );
        let facts = &response["models"]["anthropic/claude-opus-5-5"];
        if let Some(units) = expected {
            price(facts, "rate.cache_write.ttl.1h", units);
        } else {
            assert!(!facts
                .as_object()
                .unwrap()
                .keys()
                .any(|key| key.contains(".ttl.") || key == "capability.cache_lifetimes"));
        }
    }
    drop(store);
    let store = CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into(),
        },
    })
    .unwrap();
    // A real reopen must neither repeat the backfill nor append an unchanged rule.
    assert_eq!(
        store
            .append_cache_lifetimes(&rows, DATED_READ + 30)
            .unwrap(),
        0
    );
    let conn = rusqlite::Connection::open(dir.path().join("store.db")).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM cache_lifetime_era", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 49);
    // With no newer claim, the latest stored withdrawal applies to current reads too.
    let current = get(
        &store,
        json!({"provider_id":"anthropic", "model_id":"claude-opus-5-5"}),
    );
    assert!(current["models"]["anthropic/claude-opus-5-5"]
        .get("rate.cache_write.ttl.1h")
        .is_none());
}

#[test]
fn dated_cache_lifetimes_cover_bulk_named_and_filtered_reads() {
    let (store, _dir) = store(None);
    for named in [false, true] {
        for prefix in [
            "capability.cache_lifetimes",
            "rate.cache_write.ttl.12h",
            "rate.cache_write.above_context.272000.ttl.12h",
            "rate.cache_write.mode.fast.ttl.12h",
            "rate.cache_write.above_context.272000.mode.ultrafast.ttl.12h",
        ] {
            let mut args =
                json!({"provider_id":"openai", "at_ms":DATED_READ, "fact_prefixes":[prefix]});
            if named {
                args["model_id"] = json!("gpt-6.1-sol");
            }
            let response = get(&store, args);
            let facts = response["models"]["openai/gpt-6.1-sol"]
                .as_object()
                .unwrap();
            assert_eq!(facts.len(), 1, "{prefix}: {facts:?}");
            assert!(facts.contains_key(prefix));
        }
    }
    assert!(serve_catalog_get(&store, &serde_json::to_vec(&json!({"provider_id":"anthropic", "model_id":"claude-opus-5-5", "auth_method":"apikey", "at_ms":DATED_READ})).unwrap()).is_err());
}

#[test]
fn cache_lifetime_billing_planes_strip_chatgpt_and_carry_oauth_and_apikey() {
    let (store, _dir) = store(None);
    for (provider, model, auth, ttl) in [
        ("openai", "gpt-6.1-sol", "apikey", "12h"),
        ("anthropic", "claude-fable-5-2", "apikey", "1h"),
        ("anthropic", "claude-fable-5-2", "oauth", "1h"),
    ] {
        let response = get(
            &store,
            json!({"provider_id":provider, "model_id":model, "auth_method":auth}),
        );
        let facts = &response["models"][format!("{provider}/{model}")];
        let rate = &facts[format!("rate.cache_write.ttl.{ttl}")];
        assert_eq!(rate["state"], "priced", "{response}");
        assert!(facts.get("capability.cache_lifetimes").is_some());
        if auth == "oauth" {
            assert!(facts.get("rate.cache_write.mode.fast.ttl.1h").is_none());
            assert_eq!(response["plane"]["kind"], "quota_proxy");
            assert_eq!(rate["inherited_from"]["basis"], "quota_proxy");
            assert_eq!(
                rate["inherited_from"],
                facts["rate.cache_write"]["inherited_from"]
            );
        } else {
            assert!(rate.get("inherited_from").is_none());
            assert_eq!(
                facts[format!("rate.cache_write.mode.fast.ttl.{ttl}")]["state"],
                "priced"
            );
        }
    }
    let response = get(
        &store,
        json!({"provider_id":"openai", "model_id":"gpt-6.1-sol", "auth_method":"chatgpt"}),
    );
    let facts = response["models"]["openai/gpt-6.1-sol"]
        .as_object()
        .unwrap();
    assert!(!facts
        .keys()
        .any(|key| key.contains(".ttl.") || key == "capability.cache_lifetimes"));
    assert_eq!(facts["rate.cache_write"]["state"], "billed_as");
    assert_eq!(facts["rate.cache_write"]["key"], "rate.input");
}

/// The day on which Moonshot's pages were read with both write prices.
const MOONSHOT_START: i64 = 1_797_897_600_000;

#[test]
fn moonshot_serves_both_write_prices_on_its_rows_and_through_the_kimi_plan() {
    let (store, _dir) = super::media_catalog::v2_seed_store(&[
        ("moonshotai", "kimi-k3"),
        ("moonshotai", "kimi-k3.1-pro"),
        ("moonshotai", "kimi-k3.1-pro-highspeed"),
        ("moonshotai", "kimi-k2.7-code"),
        ("kimi-code-plan-global", "k3"),
        ("kimi-code-plan-global", "k3.1-pro"),
        ("kimi-code-plan-global", "k3.1-pro-highspeed"),
    ]);
    store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(1000),
            outcome: ObservationOutcome::Seeded,
            normalized_hash: None,
            raw_hash: None,
            etag: None,
            duration_ms: None,
            detail: None,
        })
        .unwrap();
    let own = get(&store, json!({"provider_id":"moonshotai"}));
    let plan = get(
        &store,
        json!({"provider_id":"kimi-code-plan-global", "auth_method":"apikey"}),
    );
    for (model, plan_model, short, long) in [
        ("kimi-k3", Some("k3"), 3_000_000_000, 6_000_000_000),
        (
            "kimi-k3.1-pro",
            Some("k3.1-pro"),
            2_000_000_000,
            4_000_000_000,
        ),
        (
            "kimi-k3.1-pro-highspeed",
            Some("k3.1-pro-highspeed"),
            4_000_000_000,
            8_000_000_000,
        ),
        ("kimi-k3.2-flash", None, 300_000_000, 600_000_000),
    ] {
        let facts = &own["models"][format!("moonshotai/{model}")];
        assert_eq!(
            facts["capability.cache_lifetimes"],
            json!(["5m", "1h"]),
            "{model}"
        );
        price(facts, "rate.cache_write.ttl.5m", short);
        price(facts, "rate.cache_write.ttl.1h", long);

        let Some(plan_model) = plan_model else {
            continue;
        };
        let facts = &plan["models"][format!("kimi-code-plan-global/{plan_model}")];
        for (key, units) in [
            ("rate.cache_write.ttl.5m", short),
            ("rate.cache_write.ttl.1h", long),
        ] {
            assert_eq!(facts[key]["units"], units, "{plan_model} {key}");
            assert_eq!(
                facts[key]["inherited_from"]["basis"], "quota_proxy",
                "{plan_model} {key}"
            );
            assert_eq!(facts[key]["inherited_from"]["model_id"], model);
        }
        // Kimi's plan documents no choice of lifetime on its own endpoint.
        assert!(facts.get("capability.cache_lifetimes").is_none());
    }
    // The K2 price table has no write price, so no lifetime is stated.
    let k2 = own["models"]["moonshotai/kimi-k2.7-code"]
        .as_object()
        .unwrap();
    // The quota proxy does not sell an API service level on the base row.
    for facts in plan["models"].as_object().unwrap().values() {
        assert!(!facts
            .as_object()
            .unwrap()
            .keys()
            .any(|key| key.contains(".mode.") && key.contains(".ttl.")));
    }
    assert!(!k2
        .keys()
        .any(|key| key.contains(".ttl.") || key == "capability.cache_lifetimes"));

    let base = "kimi-k3.1-pro";
    let twin = "kimi-k3.1-pro-highspeed";
    for (ttl, units) in [("5m", 4_000_000_000_i64), ("1h", 8_000_000_000)] {
        let level_key = format!("rate.cache_write.mode.fast.ttl.{ttl}");
        let twin_key = format!("rate.cache_write.ttl.{ttl}");
        let base_facts = &own["models"][format!("moonshotai/{base}")];
        let twin_facts = &own["models"][format!("moonshotai/{twin}")];
        assert_eq!(base_facts[&level_key], twin_facts[&twin_key]);
        price(base_facts, &level_key, units);
        for at in [None, Some(MOONSHOT_START - 1), Some(MOONSHOT_START)] {
            let read = |model: &str, key: &str| {
                let mut args = json!({"provider_id":"moonshotai", "model_id":model,
                    "fact_prefixes":[key]});
                if let Some(at) = at {
                    args["at_ms"] = json!(at);
                }
                get(&store, args)["models"][format!("moonshotai/{model}")][key].clone()
            };
            let level_price = read(base, &level_key);
            assert_eq!(level_price, read(twin, &twin_key), "{at:?} {ttl}");
            if at == Some(MOONSHOT_START - 1) {
                assert!(level_price.is_null());
            } else {
                assert_eq!(level_price["units"], units);
            }
        }
        let history = serve_history(
            &store,
            &serde_json::to_vec(&json!({"provider_id":"moonshotai", "model_id":base,
                "fact_key":level_key, "served":true}))
            .unwrap(),
        )
        .unwrap();
        let segments = history.served.unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].state, fusiform_protocol::HistoryState::Absent);
        assert_eq!(segments[1].from_ms, MOONSHOT_START);
        assert_eq!(
            segments[1].source,
            Some(fusiform_protocol::HistorySource::SpeedTwin)
        );
        assert_eq!(segments[1].value.as_ref().unwrap(), &twin_facts[&twin_key]);
    }

    for (at, present) in [(MOONSHOT_START - 1, false), (MOONSHOT_START, true)] {
        let dated = get(
            &store,
            json!({"provider_id":"moonshotai", "model_id":"kimi-k3.1-pro", "at_ms":at}),
        );
        let facts = &dated["models"]["moonshotai/kimi-k3.1-pro"];
        assert_eq!(facts.get("capability.cache_lifetimes").is_some(), present);
        if present {
            price(facts, "rate.cache_write.ttl.1h", 4_000_000_000);
        } else {
            assert!(facts.get("rate.cache_write.ttl.1h").is_none());
        }
    }
    let filtered = get(
        &store,
        json!({"provider_id":"kimi-code-plan-global", "model_id":"k3.1-pro",
            "auth_method":"apikey", "fact_prefixes":["rate.cache_write.ttl.1h"]}),
    );
    assert_eq!(
        filtered["models"]["kimi-code-plan-global/k3.1-pro"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["rate.cache_write.ttl.1h"]
    );
}
