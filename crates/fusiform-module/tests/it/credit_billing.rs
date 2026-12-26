use std::collections::{BTreeMap, BTreeSet};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_protocol::{CreditBillingWire, CreditUsage, PlanPricesResponse};
use fusiform_store::CatalogStore;
use serde::Deserialize;
use serde_json::{json, Value};

const JANUARY_2: i64 = 1_798_891_200_000;
macro_rules! sample {
    ($name:literal) => {
        include_str!(concat!(
            "../../../../test-vectors/credit-billing-v1/",
            $name
        ))
    };
}

fn embedded_store() -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let descriptor = StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_str().unwrap().into(),
        },
    };
    // Record cache lifetime rules at the seed's capture, before the example calls.
    let capture = fusiform_module::seed::meta().unwrap().fetched_at_ms;
    let store = super::store_fixture::open_with_curation_at(&descriptor, capture).unwrap();
    fusiform_module::seed::seed_if_empty(&store).unwrap();
    (store, dir)
}

fn tool(store: &CatalogStore, name: &str, arguments: Value) -> Value {
    let request = json!({"name": name, "arguments": arguments});
    let response =
        fusiform_module::route::serve_tool_call(store, &serde_json::to_vec(&request).unwrap())
            .unwrap_or_else(|error| panic!("{request}: {error:?}"));
    serde_json::to_value(response).unwrap()
}

fn read_rates(store: &CatalogStore, model: &str, at_ms: i64) -> Value {
    let (provider_id, model_id) = model.split_once('/').unwrap();
    let mut reply = tool(
        store,
        "catalog.get",
        json!({
            "provider_id": provider_id, "model_id": model_id, "at_ms": at_ms, "fact_prefixes": ["rate."],
        }),
    );
    let row = reply["models"][model].take();
    assert!(
        row.is_object(),
        "no embedded catalog row for {model} at {at_ms}"
    );
    row
}

#[derive(Deserialize)]
struct Case {
    name: String,
    call: Call,
    expected: Value,
}

#[derive(Deserialize)]
struct Call {
    model: String,
    auth_method: String,
    at_ms: i64,
    level: String,
    prompt_tokens: u64,
    tokens: BTreeMap<String, u64>,
}

fn price_nanos(rate: &Value) -> Option<i128> {
    match rate["state"].as_str()? {
        "priced" => {
            assert_eq!(rate["currency"], "USD");
            let exponent: u32 = rate["exponent"].as_u64()?.try_into().ok()?;
            Some(i128::from(rate["units"].as_u64()?) * 10_i128.pow(9_u32.checked_sub(exponent)?))
        }
        "stated_zero" => Some(0),
        _ => None,
    }
}

/// The class that the row's own `billed_as` leads to, such as output for reasoning.
fn own_class(rates: &Value, class: &str) -> String {
    let key = format!("rate.{class}");
    match (rates[&key]["state"].as_str(), rates[&key]["key"].as_str()) {
        (Some("billed_as"), Some(target)) => target.to_owned(),
        _ => key,
    }
}

fn unpriced(reason: impl Into<String>) -> Value {
    json!({"state":"unpriced", "reason":reason.into()})
}

// Compute the examples as a consumer would. The module supplies rules and
// rates; it does not calculate the amount paid for an individual call.
fn calculate(call: &Call, rules: &[CreditBillingWire], rates: &Value) -> Value {
    let (provider, _) = call.model.split_once('/').unwrap();
    let Some(rule) = rules.iter().find(|row| {
        row.provider_id == provider
            && row.auth_method.0 == call.auth_method
            && row.established_at_ms <= call.at_ms
            && row.until_ms.is_none_or(|end| call.at_ms < end)
    }) else {
        return unpriced("no credit_billing entry for this sign-in at that time");
    };
    if rule.basis != "list_price"
        || rule
            .above_context
            .as_deref()
            .is_some_and(|rule| rule != "base")
    {
        return unpriced("unknown credit_billing rule");
    }

    let mut estimated = rule.unstated.iter().any(|rule| rule != "above_context");
    let mut total = 0;
    let mut lines = Vec::new();
    for (class, tokens) in &call.tokens {
        let (stem, lifetime) = class
            .split_once(".ttl.")
            .map_or((class.as_str(), None), |(stem, ttl)| (stem, Some(ttl)));
        let base = own_class(rates, stem);
        let replacement = rule.billed_as.get(&base);
        let base = replacement.unwrap_or(&base);
        let context_prefix = format!("{base}.above_context.");
        let context_band = rates
            .as_object()
            .unwrap()
            .keys()
            .filter_map(|key| {
                let candidate = key.strip_prefix(&context_prefix)?.split('.').next()?;
                candidate
                    .parse::<u64>()
                    .ok()
                    .filter(|n| call.prompt_tokens > *n)
            })
            .max();
        let mut key = base.to_owned();
        if let Some(band) = context_band {
            estimated |= rule.unstated.iter().any(|rule| rule == "above_context");
            if rule.above_context.is_none() {
                key.push_str(&format!(".above_context.{band}"));
            }
        }
        if call.level != "standard" {
            key.push_str(&format!(".mode.{}", call.level));
        }
        if let Some(ttl) = lifetime.filter(|_| replacement.is_none()) {
            key.push_str(&format!(".ttl.{ttl}"));
        }
        let Some(nanos_per_million) = price_nanos(&rates[&key]) else {
            return unpriced(format!("no list price {key}"));
        };
        let nanos = nanos_per_million * i128::from(*tokens) / 1_000_000;
        total += nanos;
        lines.push(json!({"class": class, "tokens": tokens, "key": key,
            "nanos_per_million": nanos_per_million.to_string(), "nanos": nanos.to_string()}));
    }
    json!({"state":"priced", "total_nanos":total.to_string(), "price_is_estimated":estimated, "lines":lines})
}

fn sort_lines(result: &mut Value) {
    if let Some(lines) = result.get_mut("lines").and_then(Value::as_array_mut) {
        lines.sort_by(|a, b| a["class"].as_str().cmp(&b["class"].as_str()));
    }
}

/// `calculate` is written apart from the protocol crate's rule, so the two check
/// each other.
fn check_shared_rule(
    name: &str,
    call: &Call,
    rules: &[CreditBillingWire],
    rates: &Value,
    expected: &Value,
) {
    let (provider, _) = call.model.split_once('/').unwrap();
    let entry = CreditBillingWire::in_force(rules, provider, &call.auth_method, call.at_ms);
    let Some(entry) = entry else {
        assert_eq!(expected["state"], "unpriced", "{name}");
        return;
    };
    let mut is_estimate = false;
    let mut keys = BTreeMap::new();
    for class in call.tokens.keys() {
        let (stem, lifetime) = class
            .split_once(".ttl.")
            .map_or((class.as_str(), None), |(stem, ttl)| (stem, Some(ttl)));
        let usage = CreditUsage {
            class: &own_class(rates, stem),
            lifetime,
            level: Some(&call.level),
            prompt_tokens: call.prompt_tokens,
        };
        let rate = entry.rate_key(usage, rates.as_object().unwrap().keys().map(String::as_str));
        is_estimate |= rate.is_estimate;
        keys.insert(class.as_str(), rate.key);
    }
    if expected["state"] == "unpriced" {
        assert!(
            keys.values().any(|key| price_nanos(&rates[key]).is_none()),
            "{name}"
        );
        return;
    }
    assert_eq!(expected["price_is_estimated"], is_estimate, "{name}");
    for line in expected["lines"].as_array().unwrap() {
        assert_eq!(line["key"], keys[line["class"].as_str().unwrap()], "{name}");
    }
}

#[test]
fn credit_billing_examples_price_calls_from_the_served_rules() {
    let (store, _dir) = embedded_store();
    let sample_reply: Value =
        serde_json::from_str(sample!("plan-prices-credit-billing.json")).unwrap();
    let reply = tool(
        &store,
        "plan.prices",
        json!({"provider_id":"openai", "at_ms":JANUARY_2}),
    );
    assert_eq!(reply["resolved_at_ms"], sample_reply["resolved_at_ms"]);
    assert_eq!(reply["credit_billing"], sample_reply["credit_billing"]);
    assert_eq!(
        tool(&store, "plan.prices", json!({}))["credit_billing"],
        sample_reply["credit_billing"]
    );
    let list_prices: Value = serde_json::from_str(sample!("list-prices.json")).unwrap();
    let cases: Vec<Case> = serde_json::from_str(sample!("cases.json")).unwrap();
    assert_eq!(cases.len(), 15);
    for Case {
        name,
        call,
        mut expected,
    } in cases
    {
        let reply: PlanPricesResponse =
            serde_json::from_value(tool(&store, "plan.prices", json!({"at_ms":call.at_ms})))
                .unwrap();
        let rates = read_rates(&store, &call.model, call.at_ms);
        let mut actual = calculate(&call, &reply.credit_billing, &rates);
        let mut from_sample = calculate(
            &call,
            &reply.credit_billing,
            &list_prices["models"][&call.model],
        );
        check_shared_rule(&name, &call, &reply.credit_billing, &rates, &actual);
        sort_lines(&mut actual);
        sort_lines(&mut from_sample);
        sort_lines(&mut expected);
        assert_eq!(actual, expected, "{name}: served rates");
        assert_eq!(from_sample, expected, "{name}: published example rates");
    }
}

#[test]
fn credit_billing_chatgpt_list_prices_match_the_vendor_credit_table() {
    // Hundredths of a credit per million tokens, in input, cached input and
    // output order; read 26 December 2026 at learn.chatgpt.com/docs/pricing#token-rates.
    let table = BTreeMap::from([
        ("openai/gpt-6.3-astra", [20_000, 1_000, 100_000]),
        ("openai/gpt-6.2-astra", [20_000, 1_000, 100_000]),
        ("openai/gpt-6-astra", [25_000, 2_500, 125_000]),
        ("openai/gpt-6.2-sol", [5_000, 250, 25_000]),
        ("openai/gpt-6.1-sol", [5_000, 250, 25_000]),
        ("openai/gpt-6.1-terra", [2_500, 125, 12_500]),
        ("openai/gpt-6-sol", [5_000, 500, 25_000]),
        ("openai/gpt-6-luna", [250, 25, 1_250]),
        ("openai/gpt-5.6-sol", [12_500, 1_250, 75_000]),
        ("openai/gpt-5.6-terra", [5_000, 500, 30_000]),
        ("openai/gpt-5.6-luna", [500, 50, 3_000]),
    ]);
    let logins: Value =
        serde_json::from_str(include_str!("../../data/login-methods.json")).unwrap();
    for row in logins["models"].as_array().unwrap().iter().filter(|row| {
        row["auth_methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|method| method == "chatgpt")
    }) {
        let id = format!(
            "{}/{}",
            row["provider_id"].as_str().unwrap(),
            row["model_id"].as_str().unwrap()
        );
        assert!(
            table.contains_key(id.as_str()),
            "{id} allows ChatGPT sign-in but has no checked credit price"
        );
    }

    let (store, _dir) = embedded_store();
    let classes = ["rate.input", "rate.cache_read", "rate.output"];
    let rates: BTreeMap<_, _> = table
        .iter()
        .map(|(&id, credits)| {
            let row = read_rates(&store, id, JANUARY_2);
            for (class, credits) in classes.into_iter().zip(credits) {
                let nanos = price_nanos(&row[class])
                    .unwrap_or_else(|| panic!("no embedded catalog price for {id} {class}"));
                assert_eq!(
                    nanos * 100 * 25,
                    i128::from(*credits) * 1_000_000_000,
                    "{id} {class}"
                );
            }
            (id, row)
        })
        .collect();

    let reply = tool(&store, "plan.prices", json!({"at_ms":JANUARY_2}));
    let plans: Value = serde_json::from_str(include_str!("../../data/plan-prices.json")).unwrap();
    let mut checked = BTreeSet::new();
    for plan in plans["cells"].as_array().unwrap().iter().filter(|row| {
        row["boundary_at_ms"]
            .as_i64()
            .is_some_and(|date| date <= JANUARY_2)
    }) {
        for tier in plan["model_service_tiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tier| tier["established_at_ms"].as_i64().unwrap() <= JANUARY_2)
        {
            let mode = tier["mode"].as_str().unwrap();
            let credit_rate = &tier["credit_rate"];
            let units = i128::from(
                credit_rate["units"]
                    .as_u64()
                    .expect("model tier needs a credit rate"),
            );
            let scale = 10_i128.pow(
                credit_rate["exponent"]
                    .as_u64()
                    .unwrap()
                    .try_into()
                    .unwrap(),
            );
            assert!(
                reply["service_tier_models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| {
                        row["provider_id"] == plan["provider_id"]
                            && row["tier"] == plan["tier"]
                            && row["mode"] == tier["mode"]
                            && row["models"] == tier["models"]
                            && row["credit_rate"] == *credit_rate
                    }),
                "unserved model tier: {} {} {mode}",
                plan["provider_id"],
                plan["tier"]
            );
            for id in tier["models"].as_array().unwrap() {
                let id = id.as_str().unwrap();
                let row = rates.get(id).unwrap_or_else(|| {
                    panic!("model tier {id}/{mode} has no checked catalog price")
                });
                for class in classes.into_iter().chain(["rate.cache_write"]) {
                    let key = format!("{class}.mode.{mode}");
                    let base = price_nanos(&row[class])
                        .unwrap_or_else(|| panic!("no embedded catalog price for {id} {class}"));
                    let mode_price = price_nanos(&row[&key])
                        .unwrap_or_else(|| panic!("no embedded catalog price for {id} {key}"));
                    assert_eq!(mode_price * scale, base * units, "{id} {key}");
                }
                checked.insert((id, mode));
            }
        }
    }
    assert_eq!(
        checked.len(),
        12,
        "recheck the vendor table if its modes change: {checked:?}"
    );
}
