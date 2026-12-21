use std::{fs, path::Path};

use fusiform_protocol::{
    read_catalog_trust, CatalogGetResponse, CatalogWithdrawnDetail, PlanPricesResponse,
    QualityGradeRequest, QualityGradesResponse, StatusResponse, CODE_CATALOG_WITHDRAWN,
};
use serde_json::Value;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

#[test]
fn protocol_wire_fixtures_decode_catalog_get_plan_prices_and_status() {
    let path = Path::new(ROOT).join("crates/fusiform-module/fixtures/served-payloads.json");
    let served: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let (mut gets, mut prices, mut statuses) = (0, 0, 0);
    for (name, case) in served.as_object().unwrap() {
        let Some(reply) = case.get("response") else {
            continue; // Refusals have no data reply to decode.
        };
        let decoded = match case["request"]["name"].as_str() {
            Some("catalog.get") => {
                gets += 1;
                serde_json::from_value::<CatalogGetResponse>(reply.clone()).map(drop)
            }
            Some("plan.prices") => {
                prices += 1;
                serde_json::from_value::<PlanPricesResponse>(reply.clone()).map(drop)
            }
            Some("catalog.status") => {
                statuses += 1;
                serde_json::from_value::<StatusResponse>(reply.clone()).map(drop)
            }
            _ => continue,
        };
        decoded.unwrap_or_else(|error| panic!("{name} must decode: {error}"));
    }
    assert!(gets > 0 && prices > 0 && statuses > 0);
    println!("decoded {gets} catalog.get, {prices} plan.prices and {statuses} catalog.status golden replies");
}

#[test]
fn protocol_wire_fixtures_decode_all_catalog_trust_samples() {
    let dir = Path::new(ROOT).join("test-vectors/catalog-trust-v1");
    let mut decoded = 0;
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let file = path.file_name().unwrap().to_str().unwrap();
        if !file.ends_with(".json") {
            continue;
        }
        if file.ends_with("-status.json") {
            let reply: StatusResponse = serde_json::from_slice(&fs::read(&path).unwrap())
                .unwrap_or_else(|error| panic!("{file} must decode: {error}"));
            assert!(reply.trust.is_some(), "{file} must carry trust");
        } else if file == "withdrawn-catalog-get.json" {
            let refusal: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(refusal["code"], CODE_CATALOG_WITHDRAWN);
            serde_json::from_value::<CatalogWithdrawnDetail>(refusal["detail"].clone())
                .unwrap_or_else(|error| panic!("{file} must decode: {error}"));
        } else if file == "catalog-get.json" {
            let reply: CatalogGetResponse = serde_json::from_slice(&fs::read(&path).unwrap())
                .unwrap_or_else(|error| panic!("{file} must decode: {error}"));
            assert!(reply.trust_id.is_some(), "{file} must carry a trust id");
        } else {
            read_catalog_trust(&path).unwrap_or_else(|error| panic!("{file} must decode: {error}"));
        }
        decoded += 1;
    }
    assert_eq!(decoded, 16, "check every catalog trust sample");
}

#[test]
fn protocol_wire_fixtures_decode_grade_numbers() {
    let request: QualityGradeRequest =
        serde_json::from_str(r#"{"model":"fixture/example","elo":1234.500,"reason":"test"}"#)
            .unwrap();
    let reply: QualityGradesResponse = serde_json::from_str(
        r#"{"grades":[{"model":"fixture/example","elo":1234.500,"withdrawn":false,
                       "graded_by":"fixture","reason":"test","recorded_at_ms":1}]}"#,
    )
    .unwrap();
    for elo in [request.elo.unwrap(), reply.grades[0].elo.clone().unwrap()] {
        assert_eq!(elo.as_f64(), Some(1234.5));
        #[cfg(feature = "exact-numbers")]
        assert_eq!(elo.to_string(), "1234.500");
    }
}
