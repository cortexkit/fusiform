use fusiform_core::ChargeUnitEvidence;
use fusiform_publish::{FactIndex, IndexDecodeError, PublishRefusal, publish_step};
use fusiform_release::ChangeOp;
use serde_json::json;

fn empty_snapshot_index() -> FactIndex {
    FactIndex::from_snapshot_upstream(&Default::default()).unwrap()
}

fn document(model_count: usize) -> Vec<u8> {
    let models: serde_json::Map<_, _> = (0..model_count)
        .map(|n| {
            (
                format!("model-{n:03}"),
                json!({"name": format!("Model {n:03}"), "type":"chat", "capabilities":{}, "api":{}}),
            )
        })
        .collect();
    serde_json::to_vec(&json!({"p": {"name": "P", "models": models}})).unwrap()
}

#[test]
fn an_identical_observation_has_no_ops_even_after_the_index_round_trips() {
    let evidence = ChargeUnitEvidence::default();
    let json = document(2);
    let first = publish_step(&json, &empty_snapshot_index(), &evidence, 0).unwrap();
    let stored = FactIndex::from_bytes(&first.index.to_bytes()).unwrap();
    assert_eq!(stored, first.index);
    assert_eq!(stored.upstream_hash(), first.upstream_hash);
    let same = publish_step(&json, &stored, &evidence, 0).unwrap();
    assert!(same.ops.is_empty());
    assert_eq!(same.upstream_hash, first.upstream_hash);
}

#[test]
fn a_changed_fact_withdrawal_and_an_arrival_remain_sorted() {
    let initial = br#"{"p":{"models":{"a":{"name":"Remove this","type":"chat","capabilities":{},"api":{}},"c":{"type":"chat","capabilities":{},"api":{}}}}}"#;
    let changed = br#"{"p":{"models":{"a":{"limit":{"context":100},"type":"chat","capabilities":{},"api":{}},"b":{"type":"chat","capabilities":{},"api":{}}}}}"#;
    let evidence = ChargeUnitEvidence::default();
    let previous = publish_step(initial, &empty_snapshot_index(), &evidence, 0).unwrap();
    let next = publish_step(changed, &previous.index, &evidence, 0).unwrap();
    assert!(
        next.ops
            .windows(2)
            .all(|pair| pair[0].key() < pair[1].key())
    );
    assert_eq!(
        next.ops[0],
        ChangeOp::Set {
            provider: "p".into(),
            model: "a".into(),
            fact: "limit.context".into(),
            value: json!(100),
        }
    );
    assert_eq!(
        next.ops[1],
        ChangeOp::Remove {
            provider: "p".into(),
            model: "a".into(),
            fact: "model.name".into(),
        }
    );
    assert!(next.ops.iter().any(
        |op| matches!(op, ChangeOp::Set { model, fact, .. } if model == "b" && fact == "existence")
    ));
    assert!(next.ops.iter().any(|op| matches!(op, ChangeOp::Remove { model, fact, .. } if model == "c" && fact == "existence")));
}

#[test]
fn held_facts_sample_both_merge_paths_in_key_order_without_capping_the_count() {
    let document = |row: serde_json::Value| {
        let models = (0..14)
            .rev()
            .map(|n| format!(r#""model-{n:02}":{row}"#))
            .collect::<Vec<_>>()
            .join(",");
        format!(r#"{{"z":{{"models":{{{models}}}}},"a":{{"models":{{{models}}}}}}}"#).into_bytes()
    };
    let mut row = json!({
        "type": "chat", "api": {}, "capabilities": {}, "name": "Model",
        "limit": {"context": 4096}, "cost": {"text": {"input": {"price": 0.31}}}
    });
    let evidence = ChargeUnitEvidence::default();
    let before = publish_step(
        &document(row.clone()),
        &empty_snapshot_index(),
        &evidence,
        0,
    )
    .unwrap();
    assert_eq!(before.held_fact_count, 0);
    assert!(before.held_facts.is_empty());

    // The limit sorts before the model name; the price sorts after the last projected fact.
    row["limit"]["context"] = json!("refused");
    row["cost"] = json!("refused");
    let next = publish_step(&document(row), &before.index, &evidence, 0).unwrap();
    assert!(next.ops.is_empty());
    assert_eq!(next.index.to_bytes(), before.index.to_bytes());
    assert_eq!(next.held_fact_count, 56);
    let expected: Vec<_> = [("a", 14), ("z", 11)]
        .into_iter()
        .flat_map(|(provider, count)| {
            (0..count).flat_map(move |n| {
                ["limit.context", "rate.input"].map(|fact| {
                    json!({"provider": provider, "model": format!("model-{n:02}"), "fact": fact})
                })
            })
        })
        .collect();
    assert_eq!(
        serde_json::to_value(next.held_facts).unwrap(),
        json!(expected)
    );
}

#[test]
fn refusals_separate_parse_errors_from_a_drop_beyond_the_guard() {
    let evidence = ChargeUnitEvidence::default();
    let first = publish_step(&document(100), &empty_snapshot_index(), &evidence, 0).unwrap();
    let parse = publish_step(b"{", &first.index, &evidence, 0).unwrap_err();
    assert!(matches!(parse, PublishRefusal::Parse(_)));
    assert_eq!(parse.class(), "parse");
    let legacy = br#"{"p":{"models":{"m":{"type":"chat","cost":{"input":1}}}}}"#;
    assert!(matches!(
        publish_step(legacy, &first.index, &evidence, 0),
        Err(PublishRefusal::Parse(_))
    ));

    assert!(publish_step(&document(75), &first.index, &evidence, 0).is_ok());
    let shrink = publish_step(&document(74), &first.index, &evidence, 0).unwrap_err();
    assert!(matches!(shrink, PublishRefusal::Implausible(_)));
    assert_eq!(shrink.class(), "implausible");

    let small = publish_step(&document(99), &empty_snapshot_index(), &evidence, 0).unwrap();
    assert!(publish_step(&document(1), &small.index, &evidence, 0).is_ok());
    assert!(publish_step(&document(101), &first.index, &evidence, 0).is_ok());
}

#[test]
fn refuses_empty_upstream_ids() {
    let previous = empty_snapshot_index();
    let evidence = ChargeUnitEvidence::default();
    for (input, detail) in [
        (
            br#"{"":{"models":{"m":{"type":"chat","capabilities":{},"api":{}}}}}"#.as_slice(),
            "empty provider id",
        ),
        (
            br#"{"p":{"models":{"":{"type":"chat","capabilities":{},"api":{}}}}}"#.as_slice(),
            "empty model id",
        ),
    ] {
        assert!(
            matches!(
                publish_step(input, &previous, &evidence, 0),
                Err(PublishRefusal::Parse(reason)) if reason.contains(detail)
            ),
            "expected a refusal for {detail}"
        );
    }
}

#[test]
fn a_provider_id_with_a_slash_is_left_out_and_named_but_not_a_model_id() {
    let row = json!({"type":"chat", "capabilities":{}, "api":{}});
    // Both would be served as p/a/b.
    let input = json!({"p": {"models": {"a/b": row}}, "p/a": {"models": {"b": row}}});
    let step = publish_step(
        input.to_string().as_bytes(),
        &empty_snapshot_index(),
        &ChargeUnitEvidence::default(),
        0,
    )
    .unwrap();
    assert_eq!(step.model_count, 1);
    assert!(!step.ops.is_empty());
    for op in &step.ops {
        assert!(
            matches!(op, ChangeOp::Set { provider, model, .. } if provider == "p" && model == "a/b"),
            "{op:?}"
        );
    }
    let refused: Vec<_> = step
        .findings
        .iter()
        .filter(|finding| finding.key.kind() == "refused_provider")
        .map(|finding| serde_json::to_value(&finding.key).unwrap())
        .collect();
    assert_eq!(
        refused,
        [json!({"kind":"refused_provider", "provider_id":"p/a"})]
    );
}

#[test]
fn the_index_refuses_corruption_truncation_and_unsupported_versions() {
    let step = publish_step(
        &document(2),
        &empty_snapshot_index(),
        &ChargeUnitEvidence::default(),
        0,
    )
    .unwrap();
    let mut bytes = step.index.to_bytes();
    for cut in [0, 3, bytes.len() / 2, bytes.len() - 1] {
        assert!(
            FactIndex::from_bytes(&bytes[..cut]).is_err(),
            "cut at {cut}"
        );
    }
    *bytes.last_mut().unwrap() ^= 1;
    assert_eq!(
        FactIndex::from_bytes(&bytes),
        Err(IndexDecodeError::HashMismatch)
    );
    bytes[4] = 99;
    assert_eq!(
        FactIndex::from_bytes(&bytes),
        Err(IndexDecodeError::UnsupportedHeader)
    );
}
