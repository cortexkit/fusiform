use fusiform_protocol::PlanPricesResponse;
use serde_json::json;

fn plan_row() -> serde_json::Value {
    json!({
        "provider_id": "example", "tier": "plus", "refusal_reason": "No price is published.",
        "boundary_at_ms": 1, "established_by": "fixture", "established_at_ms": 1,
        "review_by_ms": 5, "source_ref": "https://example.com"
    })
}

#[test]
fn plan_prices_preserves_future_charge_basis_strings() {
    let mut plan = plan_row();
    plan["charge_basis"] = json!("future_basis");
    let response = json!({
        "prices": [plan],
        "resolved_at_ms": 4,
        "tier_vocabulary": "vendor",
        "unit_policy": "monthly",
        "charge_basis": [{
            "provider_id": "example",
            "auth_method": "future_sign_in",
            "basis": "future_basis",
            "established_at_ms": 1,
            "until_ms": 3,
            "review_by_ms": 5,
            "source": {"ref": "https://example.com", "quote": "An example quote."}
        }],
        "plan_charge_basis": [{
            "provider_id": "example",
            "tier": "future_tier",
            "basis": "future_basis",
            "established_at_ms": 1,
            "until_ms": 3,
            "review_by_ms": 5,
            "source": {"ref": "https://example.com", "quote": "An example quote."}
        }]
    });
    let decoded: PlanPricesResponse = serde_json::from_value(response.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), response);
}

#[test]
fn plan_prices_serializes_empty_charge_basis_even_for_older_replies() {
    let plan = plan_row();
    let response = json!({
        "prices": [plan],
        "resolved_at_ms": 4,
        "tier_vocabulary": "vendor",
        "unit_policy": "monthly"
    });
    let decoded: PlanPricesResponse = serde_json::from_value(response).unwrap();
    let encoded = serde_json::to_value(decoded).unwrap();
    assert_eq!(encoded["charge_basis"], json!([]));
    assert_eq!(encoded["plan_charge_basis"], json!([]));
    assert_eq!(encoded["prices"][0], plan);
}
