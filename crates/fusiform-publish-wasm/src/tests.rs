use super::*;
use fusiform_release::{Snapshot, upstream_state_hash};
use serde_json::Value;

#[path = "../../fusiform-publish/tests/support/consumer.rs"]
mod consumer;

const SNAPSHOT: &[u8] =
    include_bytes!("../../fusiform-release/fixtures/release-format-v1/snapshot.json");
const EVIDENCE: &[u8] = include_bytes!("../fixtures/evidence.json");
const MODELS: &[u8] = include_bytes!("../fixtures/models-dev.json");

#[test]
fn evidence_fixture_is_canonical_and_comes_from_both_embedded_documents() {
    let doc = |bytes| serde_json::from_slice::<Value>(bytes).unwrap();
    let expected = json!({
        "input-audio-per-token": doc(include_bytes!("../../fusiform-module/data/input-audio-per-token.json")),
        "output-audio-per-token": doc(include_bytes!("../../fusiform-module/data/output-audio-per-token.json")),
    });
    assert_eq!(EVIDENCE, canonical_json(&expected));
}

#[test]
fn both_evidence_documents_authorize_audio_token_prices() {
    let index = index_from_snapshot(SNAPSHOT).unwrap();
    let audio = br#"{"google":{"models":{"gemini-3.1-flash-live-preview":{
        "type":"chat", "capabilities":{}, "api":{},
        "cost":{"audio":{"input":{"price":3},"output":{"price":12}}}
    }}}}"#;
    let (summary, _) = publish_step(audio, &index, EVIDENCE, 0).unwrap();
    let summary: Value = serde_json::from_slice(&summary).unwrap();
    let ops = &summary["ops"];
    for fact in ["rate.input_audio", "rate.output_audio"] {
        assert!(
            ops.as_array()
                .unwrap()
                .iter()
                .any(|op| op["op"] == "set" && op["fact"] == fact)
        );
    }
}

#[test]
fn google_duplex_output_does_not_inherit_audio_token_evidence() {
    let index = index_from_snapshot(SNAPSHOT).unwrap();
    // Duplex is billed by session time, even if an upstream feed puts a
    // number in the output-audio token price field.
    let audio = br#"{"google":{"models":{"gemini-live-duplex-1":{
        "type":"chat", "capabilities":{}, "api":{},
        "cost":{"text":{"input":{"price":1}},"audio":{"output":{"price":12}}}
    }}}}"#;
    let (summary, _) = publish_step(audio, &index, EVIDENCE, 0).unwrap();
    let summary: Value = serde_json::from_slice(&summary).unwrap();
    let ops = summary["ops"].as_array().unwrap();
    assert!(
        ops.iter()
            .any(|op| op["op"] == "set" && op["fact"] == "rate.input")
    );
    let output_audio = ops
        .iter()
        .find(|op| op["op"] == "set" && op["fact"] == "rate.output_audio")
        .expect("an audio cost with no established unit should be unpriced");
    assert_eq!(
        output_audio["value"],
        json!({"state": "unpriced", "reason": "unknown_charge_basis"})
    );
}

#[test]
fn publish_index_and_replayed_index_agree_by_hash() {
    let snapshot: Snapshot = serde_json::from_slice(SNAPSHOT).unwrap();
    let prior = index_from_snapshot(SNAPSHOT).unwrap();
    assert_eq!(
        upstream_hash(&prior).unwrap(),
        upstream_state_hash(&snapshot.state.upstream).to_string()
    );
    let (summary, next) = publish_step(MODELS, &prior, EVIDENCE, 0).unwrap();
    let summary: Value = serde_json::from_slice(&summary).unwrap();
    assert_eq!(summary["model_count"], 2);
    assert_eq!(summary.get("next_date_boundary_ms"), Some(&Value::Null));
    assert_eq!(
        summary["base_upstream_hash"],
        upstream_hash(&prior).unwrap()
    );
    assert!(summary.get("refusal").is_none());
    let next = next.unwrap();
    let change = canonical_json(&json!({"upstream": summary["ops"], "curation_set": null}));
    let replay = index_apply_change(&prior, &change).unwrap();
    assert_eq!(
        upstream_hash(&replay).unwrap(),
        upstream_hash(&next).unwrap()
    );
    assert_eq!(summary["upstream_hash"], upstream_hash(&next).unwrap());
}

#[test]
fn release_builder_accepts_attachment_request_formats_and_counted_kinds() {
    let curation = |formats: Value| {
        let mut curation: Value =
            serde_json::from_slice(include_bytes!("../fixtures/curation.json")).unwrap();
        let entry = |key: &str, kind: &str, value: Value| {
            json!({
                "fact":key, "models":["test-model"], "rule":{"kind":kind,"value":value},
                "source_ref":"https://developers.openai.com/api/docs/guides/images-vision",
                "quote":"source quote", "notes":"source notes",
            })
        };
        curation["vendor_facts"]["attachment-limits"] = json!({
            "schema":"attachment-limits/v1", "providers":[{
                "provider_id":"openai", "established_at_ms":1, "review_by_ms":1 + 60 * 86_400_000_i64,
                "notes":"endpoint evidence", "limits":[
                    entry("limit.request_bytes", "fixed", json!(123)),
                    entry("limit.images_per_request", "fixed", json!(9)),
                    entry("limit.images_per_request.counted_kinds", "list", json!(["image"])),
                    entry("capability.image_formats", "list", formats),
                    entry("capability.document_formats", "list", json!(["application/pdf"])),
                ],
            }],
        });
        canonical_json(&curation)
    };
    let empty = FactIndex::from_snapshot_upstream(&Default::default())
        .unwrap()
        .to_bytes();
    let (summary, _) = publish_step(MODELS, &empty, EVIDENCE, 0).unwrap();
    fusiform_release::build_release(
        &summary,
        &curation(json!(["image/jpeg", "image/png"])),
        &[],
        1,
        1,
        0,
    )
    .unwrap();
    let error = fusiform_release::build_release(
        &summary,
        &curation(json!(["image/png", "image/jpeg"])),
        &[],
        1,
        1,
        0,
    )
    .unwrap_err();
    assert_eq!(error.class, "invalid_curation");
    assert!(error.detail.contains("attachment-limits"));
}

#[test]
fn release_builder_validates_and_preserves_charge_basis_plans() {
    let mut curation: Value =
        serde_json::from_slice(include_bytes!("../fixtures/curation.json")).unwrap();
    let document = json!({"schema":"charge-basis/v1", "entries":[{
        "provider_id":"openai", "auth_method":"apikey", "basis":"metered_api",
        "established_at_ms":1, "review_by_ms":1 + 60 * 86_400_000_i64,
        "source":{"ref":"https://example.test/pricing", "quote":"Synthetic API billing."},
    }], "plans":[{
        "provider_id":"openai", "tier":"plus", "basis":"subscription_included",
        "established_at_ms":1,
        "source":{"ref":"https://example.test/plan", "quote":"Synthetic included usage."},
    }]});
    curation["vendor_facts"]["charge-basis"] = document.clone();
    curation["vendor_facts"]["plan-prices"] = json!({"schema":"plan-prices/v1", "cells":[{
        "provider_id":"openai", "tier":"plus", "name":"Plus", "price":null, "refusal_reason":"Synthetic plan without a price.",
        "boundary_at_ms":1, "established_at_ms":1, "established_by":"fixture", "review_by_ms":10000,
        "source_ref":"https://example.test/plan"
    }]});
    let empty = FactIndex::from_snapshot_upstream(&Default::default())
        .unwrap()
        .to_bytes();
    let (summary, _) = publish_step(MODELS, &empty, EVIDENCE, 0).unwrap();
    let bytes = fusiform_release::build_release(&summary, &canonical_json(&curation), &[], 1, 1, 0)
        .unwrap();
    let unsigned: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        unsigned["change"]["curation_set"]["vendor_facts"]["charge-basis"],
        document
    );
    curation["vendor_facts"]["charge-basis"]["plans"][0]["tier"] = json!("not-a-plan");
    let error = fusiform_release::build_release(&summary, &canonical_json(&curation), &[], 1, 1, 0)
        .unwrap_err();
    assert_eq!(error.class, "invalid_curation");
    assert!(error.detail.contains("unknown plan tier"), "{error:?}");
}

#[test]
fn release_builder_rejects_bad_credit_billing_but_keeps_future_starts() {
    let curation: Value =
        serde_json::from_slice(include_bytes!("../fixtures/curation.json")).unwrap();
    let document: Value = serde_json::from_str(include_str!(
        "../../fusiform-module/data/credit-billing.json"
    ))
    .unwrap();
    let empty = FactIndex::from_snapshot_upstream(&Default::default())
        .unwrap()
        .to_bytes();
    let (summary, _) = publish_step(MODELS, &empty, EVIDENCE, 0).unwrap();
    let build = |document: Value| {
        let mut curation = curation.clone();
        curation["vendor_facts"]["credit-billing"] = document;
        fusiform_release::build_release(&summary, &canonical_json(&curation), &[], 1, 1, 0)
    };
    let unsigned: Value = serde_json::from_slice(&build(document.clone()).unwrap()).unwrap();
    assert_eq!(
        unsigned["change"]["curation_set"]["vendor_facts"]["credit-billing"],
        document
    );

    for (field, invalid, reason) in [
        ("auth_method", json!("passkey"), "unknown auth_method"),
        ("basis", json!("daily"), "unknown basis"),
        ("above_context", json!("surcharge"), "unknown above_context"),
        ("unstated", json!(["region"]), "unknown unstated"),
        (
            "billed_as",
            json!({"rate.input":"rate.new_class"}),
            "known rate.<class>",
        ),
        (
            "billed_as",
            json!({"rate.input.mode.fast":"rate.input"}),
            "known rate.<class>",
        ),
        (
            "billed_as",
            json!({"rate.input":"rate.input"}),
            "itself or another replacement",
        ),
        (
            "billed_as",
            json!({"rate.cache_write":"rate.input", "rate.input":"rate.output"}),
            "itself or another replacement",
        ),
    ] {
        let mut bad = document.clone();
        bad["entries"][1][field] = invalid;
        let error = build(bad).unwrap_err();
        assert_eq!(error.class, "invalid_curation");
        assert!(error.detail.contains(reason), "{error}");
    }
    let mut bad = document.clone();
    bad["entries"]
        .as_array_mut()
        .unwrap()
        .push(document["entries"][1].clone());
    assert!(
        build(bad)
            .unwrap_err()
            .detail
            .contains("duplicate provider, auth method and date")
    );
}

#[test]
fn release_builder_validates_and_preserves_fireworks_service_levels() {
    let mut curation: Value =
        serde_json::from_slice(include_bytes!("../fixtures/curation.json")).unwrap();
    let document: Value =
        serde_json::from_str(include_str!("../../fusiform-module/data/speed-twins.json")).unwrap();
    curation["vendor_facts"]["speed-twins"] = document.clone();
    let empty = FactIndex::from_snapshot_upstream(&Default::default())
        .unwrap()
        .to_bytes();
    let (summary, _) = publish_step(MODELS, &empty, EVIDENCE, 0).unwrap();
    let build = |curation: &Value| {
        fusiform_release::build_release(&summary, &canonical_json(curation), &[], 1, 1, 0)
    };
    let unsigned: Value = serde_json::from_slice(&build(&curation).unwrap()).unwrap();
    assert_eq!(
        unsigned["change"]["curation_set"]["vendor_facts"]["speed-twins"],
        document
    );

    for (field, invalid) in [
        ("levels", json!({"spot":"Spot","unknown":"Unknown"})),
        ("provider_id", json!("other-provider")),
        ("quote", json!("")),
    ] {
        let mut malformed = curation.clone();
        malformed["vendor_facts"]["speed-twins"]["fireworks_rule"][field] = invalid;
        let error = build(&malformed).unwrap_err();
        assert_eq!(error.class, "invalid_curation");
        assert!(error.detail.contains("fireworks_rule"), "{error:?}");
    }
}

#[test]
fn release_builder_refuses_a_diff_from_a_stale_index() {
    use fusiform_release::{ReleaseEnvelope, build_release};

    let empty = FactIndex::from_snapshot_upstream(&Default::default())
        .unwrap()
        .to_bytes();
    let curation = include_bytes!("../fixtures/curation.json");
    let (genesis, after1) = publish_step(MODELS, &empty, EVIDENCE, 0).unwrap();
    let after1 = after1.unwrap();
    let release = |summary: &[u8], parent: &[u8], number, time| {
        build_release(summary, curation, parent, number, time, time - 1)
    };
    let envelope = |wire: &[u8]| {
        let unsigned: Value = serde_json::from_slice(wire).unwrap();
        let envelope: ReleaseEnvelope =
            serde_json::from_value(unsigned["envelope"].clone()).unwrap();
        serde_json::to_vec(&envelope).unwrap()
    };
    let r1 = envelope(&release(&genesis, &[], 1, 1).unwrap());

    let mut catalog: Value = serde_json::from_slice(MODELS).unwrap();
    catalog["alpha"]["models"]["-"]["cost"] = json!({});
    let (with_removal, after2) =
        publish_step(&canonical_json(&catalog), &after1, EVIDENCE, 1).unwrap();
    let r2 = envelope(&release(&with_removal, &r1, 2, 2).unwrap());
    let mut stale = catalog;
    stale["zeta"]["models"]["mini"]["name"] = json!("Mini 2");
    let catalog = canonical_json(&stale);
    let (stale, _) = publish_step(&catalog, &after1, EVIDENCE, 2).unwrap();
    let summary: Value = serde_json::from_slice(&stale).unwrap();
    assert!(summary["ops"].as_array().unwrap().contains(&json!({
        "op": "remove", "provider": "alpha", "model": "-", "fact": "rate.input"
    })));
    assert_eq!(
        release(&stale, &r2, 3, 3).err().map(|err| err.class),
        Some("invalid_summary"),
        "builder accepted a repeated removal diffed from release 1 against parent release 2"
    );
    let (fresh, _) = publish_step(&catalog, &after2.unwrap(), EVIDENCE, 2).unwrap();
    assert!(release(&fresh, &r2, 3, 3).is_ok());
    assert_eq!(
        release(&stale, &[], 1, 3).unwrap_err().class,
        "invalid_summary"
    );
}

#[test]
fn release_reader_skips_an_unknown_grade_kind_that_the_publisher_refuses() {
    use fusiform_release::{Release, SigningKey, build_release, sign_envelope, state_hash};

    let first: Release = decode_json(
        include_bytes!("../../fusiform-release/fixtures/release-format-v1/chain/release-1.json"),
        "fixture",
    )
    .unwrap();
    let key = SigningKey::from_bytes(&[42; 32]);
    let kid = "release-format-v1-test-key";
    let keys = std::collections::BTreeMap::from([(kid.to_string(), key.verifying_key())]);
    let mut index = FactIndex::from_snapshot_upstream(&Default::default()).unwrap();
    index.apply_change(&first.change).unwrap();
    let mut catalog: Value = serde_json::from_slice(MODELS).unwrap();
    catalog["zeta"]["models"]["mini"]["name"] = json!("Mini 2");
    let time = first.envelope.published_at_ms + 1;
    let (summary, next) =
        publish_step(&canonical_json(&catalog), &index.to_bytes(), EVIDENCE, time).unwrap();
    let mut curation = first.change.curation_set.clone().unwrap();
    curation.version += 1;
    curation
        .kind_grades
        .insert("zeta/mini".into(), [("decision".into(), 83.into())].into());
    let unsigned = build_release(
        &summary,
        &serde_json::to_vec(&curation).unwrap(),
        &serde_json::to_vec(&first.envelope).unwrap(),
        2,
        time,
        time,
    )
    .unwrap();
    let mut unsigned: Value = serde_json::from_slice(&unsigned).unwrap();
    let envelope = serde_json::from_value(unsigned["envelope"].clone()).unwrap();
    unsigned["signatures"] = json!(sign_envelope(&envelope, kid, &key).unwrap());
    let second: Release = serde_json::from_value(unsigned).unwrap();
    assert!(!second.change.upstream.is_empty());
    assert_eq!(
        consumer::check_chain(&[first.clone(), second.clone()], &keys)
            .unwrap()
            .to_bytes(),
        next.unwrap()
    );

    let mut invalid = second;
    curation
        .kind_grades
        .insert("zeta/mini".into(), [("bogus".into(), 83.into())].into());
    let failure = build_release(
        &summary,
        &serde_json::to_vec(&curation).unwrap(),
        &serde_json::to_vec(&first.envelope).unwrap(),
        2,
        time,
        time,
    )
    .unwrap_err();
    assert!(
        failure.detail.contains("invalid task grade for zeta/mini"),
        "{failure}"
    );

    // A newer publisher may sign a kind this consumer does not recognize.
    let envelope = &mut invalid.envelope;
    envelope.curation_hash = curation.curation_hash();
    envelope.state_hash = state_hash(envelope.curation_hash, envelope.upstream_hash);
    invalid.change.curation_set = Some(curation);
    envelope.change_hash = invalid.change.change_hash();
    invalid.signatures = sign_envelope(envelope, kid, &key).unwrap();
    let state =
        fusiform_module::store_poll::verify_chain_for_tests(&[first, invalid], &keys).unwrap();
    assert!(!state.curation_set.kind_grades.contains_key("zeta/mini"));
}

#[test]
fn zero_length_index_is_not_bootstrap() {
    let (summary, index) = publish_step(MODELS, &[], EVIDENCE, 0).unwrap();
    assert!(index.is_none());
    let summary: Value = serde_json::from_slice(&summary).unwrap();
    assert_eq!(summary["refusal"]["class"], "empty_index");
    assert_eq!(summary["ops"], json!([]));
    assert_eq!(summary["conflicts"], json!([]));
    assert!(summary.get("upstream_hash").is_none());
    assert!(summary.get("model_count").is_none());
    assert!(summary.get("next_date_boundary_ms").is_none());
}

#[test]
fn signing_bytes_are_canonical_bodies_not_transport_wrappers() {
    let snapshot: Value = serde_json::from_slice(SNAPSHOT).unwrap();
    let head: Value = serde_json::from_slice(include_bytes!(
        "../../fusiform-release/fixtures/release-format-v1/head.json"
    ))
    .unwrap();
    let envelope = &snapshot["envelope"];
    let head = &head["head"];
    assert_eq!(
        envelope_signing_bytes(&serde_json::to_vec_pretty(envelope).unwrap()).unwrap(),
        canonical_json(envelope)
    );
    assert_eq!(
        head_signing_bytes(&serde_json::to_vec_pretty(head).unwrap()).unwrap(),
        canonical_json(head)
    );
    assert_eq!(
        envelope_signing_bytes(SNAPSHOT).unwrap_err().class,
        "invalid_envelope"
    );
}
