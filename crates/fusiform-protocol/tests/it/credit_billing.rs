//! The rule for the price of bought credit, where the module's own examples don't reach.

use fusiform_protocol::{CreditBillingWire, CreditUsage};
use serde_json::{json, Value};

const START: i64 = 1_000;

fn entry(changes: Value) -> CreditBillingWire {
    let mut entry = json!({
        "provider_id":"p", "auth_method":"oauth", "basis":"list_price",
        "established_at_ms":START, "source":{"ref":"https://example.test", "quote":"Quote"},
    });
    entry
        .as_object_mut()
        .unwrap()
        .extend(changes.as_object().unwrap().clone());
    serde_json::from_value(entry).unwrap()
}

fn key(entry: &CreditBillingWire, prompt_tokens: u64, row: &[&str]) -> (String, bool) {
    let usage = CreditUsage {
        class: "rate.cache_write",
        lifetime: Some("1h"),
        level: Some("fast"),
        prompt_tokens,
    };
    let rate = entry.rate_key(usage, row.iter().copied());
    (rate.key, rate.is_estimate)
}

#[test]
fn an_entry_counts_from_its_start_to_the_next_and_unknown_rules_dont() {
    let entries = [
        entry(json!({"until_ms":2_000})),
        entry(json!({"established_at_ms":2_000, "until_ms":3_000, "basis":"daily"})),
        entry(json!({"established_at_ms":3_000, "above_context":"surcharge"})),
    ];
    let at = |method: &str, at_ms| CreditBillingWire::in_force(&entries, "p", method, at_ms);
    assert!(at("oauth", START - 1).is_none());
    assert_eq!(at("oauth", START), Some(&entries[0]));
    assert_eq!(at("oauth", 1_999), Some(&entries[0]));
    // A rule that isn't known must not fall back to the entry before it.
    assert!(at("oauth", 2_000).is_none());
    assert!(at("oauth", 3_000).is_none());
    assert!(at("apikey", START).is_none());
}

#[test]
fn bands_levels_and_lifetimes_come_in_the_order_of_the_catalog() {
    let row = [
        "rate.cache_write",
        "rate.cache_write.above_context.200000.mode.fast.ttl.5m",
        "rate.cache_write.above_context.500000",
        "rate.input.above_context.100000",
    ];
    let plain = entry(json!({}));
    let expected = |band: &str| (format!("rate.cache_write{band}.mode.fast.ttl.1h"), false);
    assert_eq!(key(&plain, 200_000, &row), expected(""));
    assert_eq!(
        key(&plain, 200_001, &row),
        expected(".above_context.200000")
    );
    assert_eq!(
        key(&plain, 900_000, &row),
        expected(".above_context.500000")
    );

    // The replacement brings its own band, and no lifetime.
    let as_input = entry(json!({"billed_as":{"rate.cache_write":"rate.input"}}));
    assert_eq!(
        key(&as_input, 150_000, &row),
        ("rate.input.above_context.100000.mode.fast".into(), false)
    );
}

#[test]
fn only_an_amount_that_needs_an_unstated_rule_is_an_estimate() {
    let row = ["rate.cache_write.above_context.200000"];
    let base = entry(json!({"above_context":"base", "unstated":["above_context"]}));
    let unbanded = "rate.cache_write.mode.fast.ttl.1h".to_owned();
    assert_eq!(key(&base, 200_000, &row), (unbanded.clone(), false));
    assert_eq!(key(&base, 200_001, &row), (unbanded.clone(), true));
    assert_eq!(key(&base, 200_001, &[]), (unbanded.clone(), false));
    let newer = entry(json!({"unstated":["region"]}));
    assert_eq!(key(&newer, 1, &row), (unbanded, true));
}
