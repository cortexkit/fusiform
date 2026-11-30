use fusiform_protocol::{QuotaDecimal, ServiceTier, ServiceTierWire, ServiceTiersWire};
use serde_json::json;

#[test]
fn service_tier_entries_and_both_states_tolerate_new_fields() {
    let entry = json!({
        "tier": "fast",
        "included_usage_rate": {"units": 25, "exponent": 1},
        "future_entry_member": ["new"]
    });
    let tier: ServiceTierWire = serde_json::from_value(entry.clone()).unwrap();
    assert_eq!(tier.tier, ServiceTier::Fast);
    assert_eq!(
        tier.included_usage_rate,
        QuotaDecimal {
            units: 25,
            exponent: 1
        }
    );
    assert_eq!(tier.credit_rate, None);

    let established: ServiceTiersWire = serde_json::from_value(json!({
        "state": "established", "tiers": [entry],
        "source_ref": "https://example.test/prices", "established_by": "fixture",
        "established_at_ms": 100, "review_by_ms": 200, "future_state_member": true,
    }))
    .unwrap();
    assert!(
        matches!(established, ServiceTiersWire::Established { tiers, .. } if tiers == vec![tier])
    );
    let refusal: ServiceTiersWire = serde_json::from_value(json!({
        "state": "not_established", "refusal_reason": "No source", "review_by_ms": 200,
        "future_state_member": true,
    }))
    .unwrap();
    assert_eq!(
        refusal,
        ServiceTiersWire::NotEstablished {
            refusal_reason: "No source".into(),
            review_by_ms: 200,
        }
    );
}
