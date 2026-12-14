use fusiform_protocol::PlanPricesResponse;
use serde_json::json;

#[test]
fn plan_prices_preserves_future_charge_basis_strings() {
    let response = json!({
        "prices": [],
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
        }]
    });
    let decoded: PlanPricesResponse = serde_json::from_value(response.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), response);
}

#[test]
fn plan_prices_serializes_empty_charge_basis_even_for_older_replies() {
    let response = json!({
        "prices": [],
        "resolved_at_ms": 4,
        "tier_vocabulary": "vendor",
        "unit_policy": "monthly"
    });
    let decoded: PlanPricesResponse = serde_json::from_value(response).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap()["charge_basis"],
        json!([])
    );
}
