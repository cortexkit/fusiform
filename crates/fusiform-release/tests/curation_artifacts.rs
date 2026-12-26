use fusiform_release::{
    ArtifactRefusal, CurationSet, ProviderFacts, Release, ReleaseEnvelope, Upstream, build_release,
    canonical_json, decode_curation, validate_draft, validate_published, validate_received,
};
use serde_json::{Value, json};

#[test]
fn published_curated_rates_accept_only_registered_keys() {
    let shipped: Value = serde_json::from_str(include_str!(
        "../../fusiform-module/data/curated-models.json"
    ))
    .unwrap();
    // One shipped token-rate row and one shipped time-billed row.
    let rows: Vec<_> = shipped["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| {
            matches!(
                (row["provider_id"].as_str(), row["model_id"].as_str()),
                (Some("voyage"), Some("voyage-4")) | (Some("speechmatics"), Some("enhanced"))
            )
        })
        .collect();
    assert_eq!(rows.len(), 2);
    let doc = json!({"schema":"curated-models/v1", "models":rows});
    let docs = |value: Value| std::collections::BTreeMap::from([("curated-models".into(), value)]);
    let upstream = Upstream::new();
    validate_published(&docs(doc.clone()), &upstream).unwrap();
    let received = validate_received(&docs(doc.clone())).unwrap();
    assert_eq!(
        received.documents["curated-models"]["models"],
        doc["models"]
    );

    for (model, valid_key, unknown_key) in [
        ("voyage-4", "rate.input", "rate.input_picture"),
        (
            "enhanced",
            "rate.input_audio.per_second",
            "rate.input_audio.per_second.framerate.2",
        ),
    ] {
        let mut invalid = doc.clone();
        let row = invalid["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["model_id"] == model)
            .unwrap();
        let facts = row["facts"].as_object_mut().unwrap();
        let rate = facts.remove(valid_key).unwrap();
        facts.insert(unknown_key.into(), rate);
        let err = validate_published(&docs(invalid), &upstream).unwrap_err();
        assert!(
            err.contains(&format!("fact key is not in SERVED_FACTS: {unknown_key}")),
            "{err}"
        );
    }
}

#[test]
fn published_scoped_fact_overrides_require_the_declared_billing_plane() {
    let shipped: Value = serde_json::from_str(include_str!(
        "../../fusiform-module/data/fact-overrides.json"
    ))
    .unwrap();
    let row = shipped["overrides"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model_id"] == "gpt-6.3-astra" && row["auth_method"] == "chatgpt")
        .unwrap();
    let overrides = json!({"overrides": [row]});
    let planes: Value = serde_json::from_str(include_str!(
        "../../fusiform-module/data/billing-planes.json"
    ))
    .unwrap();
    let mut docs = std::collections::BTreeMap::from([
        ("billing-planes".into(), planes),
        ("fact-overrides".into(), overrides.clone()),
    ]);
    let upstream = Upstream::new();
    validate_published(&docs, &upstream).unwrap();
    let received = validate_received(&docs).unwrap();
    assert_eq!(received.documents["fact-overrides"], overrides);

    docs.remove("billing-planes");
    assert!(
        validate_published(&docs, &upstream)
            .unwrap_err()
            .contains("no matching billing plane")
    );
    let received = validate_received(&docs).unwrap();
    assert_eq!(received.documents["fact-overrides"]["overrides"], json!([]));
}

#[test]
fn published_attachment_limits_validate_scoped_model_membership_and_new_facts() {
    let rule = |fact: &str, model: &str, kind: &str, value: Value| {
        json!({
            "fact":fact, "models":[model], "rule":{"kind":kind,"value":value},
            "source_ref":"https://developers.openai.com/api/docs/guides/images-vision",
            "quote":"source quote", "notes":"source notes",
        })
    };
    let mut docs = std::collections::BTreeMap::from([(
        "attachment-limits".into(),
        json!({"schema":"attachment-limits/v1", "providers":[{
            "provider_id":"openai", "established_at_ms":1, "review_by_ms":1 + 60 * 86_400_000_i64,
            "notes":"endpoint evidence", "limits":[
                rule("limit.request_bytes", "a", "fixed", json!(123)),
                rule("limit.request_bytes", "b", "fixed", json!(456)),
                rule("limit.images_per_request", "a", "fixed", json!(9)),
                rule("limit.images_per_request.counted_kinds", "a", "list", json!(["image"])),
                rule("capability.image_formats", "a", "list", json!(["image/jpeg", "image/png"])),
                rule("capability.document_formats", "a", "list", json!(["application/pdf"])),
                rule("limit.document_bytes_per_request", "a", "fixed", json!(50000000)),
            ],
        }]}),
    )]);
    let upstream = Upstream::from([
        (
            "openai".into(),
            ProviderFacts {
                models: ["a", "b"]
                    .map(|id| (id.to_owned(), Default::default()))
                    .into(),
                provider: Default::default(),
            },
        ),
        (
            "other".into(),
            ProviderFacts {
                models: [("foreign".into(), Default::default())].into(),
                provider: Default::default(),
            },
        ),
    ]);
    validate_published(&docs, &upstream).unwrap();

    docs.get_mut("attachment-limits").unwrap()["providers"][0]["limits"][1]["models"] =
        json!(["a"]);
    assert!(
        validate_published(&docs, &upstream)
            .unwrap_err()
            .contains("invalid or duplicate attachment limits: openai")
    );

    docs.get_mut("attachment-limits").unwrap()["providers"][0]["limits"][1]["models"] =
        json!(["foreign"]);
    assert!(
        validate_published(&docs, &upstream)
            .unwrap_err()
            .contains("unknown attachment limits model: openai/foreign")
    );
    validate_received(&docs).expect("signed documents remain readable after a model vanishes");
}

#[test]
fn published_login_methods_accept_live_aliases_but_not_retired_unknown_or_curated_ids() {
    let alias = json!({
        "provider_id": "p", "model_id": "alias",
        "target": {"provider_id": "p", "model_id": "target"},
        "basis": "Synthetic route", "source_ref": "https://example.test/route",
        "established_at_ms": 1, "review_by_ms": 1 + 60 * 86_400_000_i64,
    });
    let login = json!({
        "provider_id": "p", "model_id": "alias", "auth_methods": ["antigravity"],
        "source_ref": "https://example.test/route", "quote": "Synthetic login",
        "established_at_ms": 1, "review_by_ms": 1 + 60 * 86_400_000_i64,
    });
    let curated = json!({
        "provider_id": "p", "model_id": "curated", "auth_methods": ["apikey"],
        "facts": {"model.name": "Curated model"}, "source_ref": "https://example.test/models",
        "established_at_ms": 1, "review_by_ms": 1 + 60 * 86_400_000_i64,
    });
    let mut docs = std::collections::BTreeMap::from([
        (
            "model-aliases".into(),
            json!({"aliases": [alias], "retired": [{
                "provider_id": "p", "model_id": "retired", "retired_at_ms": 2, "reason": "Withdrawn",
            }]}),
        ),
        ("login-methods".into(), json!({"models": [login]})),
        ("curated-models".into(), json!({"models": [curated]})),
    ]);

    let upstream = Upstream::new();
    validate_published(&docs, &upstream).unwrap();
    for (model, reason) in [
        ("retired", "neither an upstream model nor a current alias"),
        ("unknown", "neither an upstream model nor a current alias"),
        ("curated", "already curated"),
    ] {
        docs.get_mut("login-methods").unwrap()["models"][0]["model_id"] = json!(model);
        let error = validate_published(&docs, &upstream).unwrap_err();
        assert!(
            error.contains(&format!("login methods p/{model}:")),
            "{error}"
        );
        assert!(error.contains(reason), "{error}");
    }
}

fn check_refusal(edit: impl FnOnce(&mut Value), detail: &str) {
    let first: Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-1.json"
    ))
    .unwrap();
    let parent = &first.envelope;
    let mut curation = serde_json::to_value(first.change.curation_set.unwrap()).unwrap();
    curation["version"] = json!(parent.curation_version + 1);
    edit(&mut curation);
    let result = build_release(
        &canonical_json(&json!({
            "base_upstream_hash": parent.upstream_hash,
            "upstream_hash": parent.upstream_hash,
            "ops": [],
        })),
        &canonical_json(&curation),
        &serde_json::to_vec(parent).unwrap(),
        2,
        parent.published_at_ms + 1,
        parent.upstream_observed_at_ms,
    );
    let failure = result
        .err()
        .unwrap_or_else(|| panic!("builder accepted curation: {detail}"));
    assert_eq!(failure.class, "invalid_curation");
    assert!(failure.detail.contains(detail), "{}", failure.detail);
}

#[test]
fn refuses_unknown_task_grade_kind() {
    check_refusal(
        |set| set["kind_grades"]["p/m"] = json!({"Decision": 83}),
        "invalid task grade for p/m",
    );
}

#[test]
fn refuses_zero_chat_grade() {
    check_refusal(
        |set| set["grades"]["mini"]["elo"] = json!(0),
        "invalid chat grade for mini",
    );
}

#[test]
fn refuses_blank_graded_effort() {
    check_refusal(
        |set| set["grades"]["mini"]["graded_effort"] = json!(" "),
        "invalid chat grade for mini",
    );
}

#[test]
fn refuses_unknown_workload() {
    check_refusal(
        |set| set["workload_efforts"]["p/m"] = json!({"coding": {"default": "high"}}),
        "invalid workload effort for p/m",
    );
}

#[test]
fn refuses_local_key_in_chat_grades() {
    check_refusal(
        |set| set["grades"]["local:p/m"] = json!({"elo": 1, "eq": 1}),
        "invalid published model key \"local:p/m\"",
    );
}

#[test]
fn refuses_unknown_vendor_document() {
    check_refusal(
        |set| set["vendor_facts"]["unknown-document"] = json!({}),
        "unrecognized published vendor document \"unknown-document\"",
    );
}

#[test]
fn received_unknown_document_is_counted_without_applying_it() {
    let docs = [(
        "future-document".into(),
        json!({"schema":"future-document/v1"}),
    )]
    .into();
    assert!(validate_published(&docs, &Upstream::new()).is_err());
    let received = validate_received(&docs).unwrap();
    assert!(received.documents.is_empty());
    let report = received.skips.report(8).unwrap();
    assert_eq!(report.count, 1);
    assert_eq!(report.entries[0].document, "future-document");
}

#[test]
fn received_unknown_field_discards_the_whole_row() {
    let known = json!({"provider_id":"p","model_id":"known", "fact_key":"model.status",
        "value":"deprecated","replaces":null,"reason":"Fixture override",
        "source_ref":"https://example.test/fixture","quote":"Fixture quote",
        "established_by":"fusiform","established_at_ms":1,"review_by_ms":1 + 60 * 86_400_000_i64});
    let mut future = known.clone();
    future["model_id"] = json!("future");
    future["only_during"] = json!("migration");
    let docs = [(
        "fact-overrides".into(),
        json!({"overrides":[known, future]}),
    )]
    .into();
    assert!(
        validate_published(&docs, &Upstream::new())
            .unwrap_err()
            .contains("only_during")
    );
    check_refusal(|set| set["vendor_facts"] = json!(docs), "only_during");
    let received = validate_received(&docs).unwrap();
    assert_eq!(
        received.documents["fact-overrides"]["overrides"],
        json!([known])
    );
    let report = received.skips.report(9).unwrap();
    assert_eq!(report.count, 1);
    assert_eq!(report.entries[0].entry, "p/future model.status");
    assert!(report.entries[0].reason.contains("only_during"));
}

#[test]
fn received_unknown_enum_does_not_keep_the_rest_of_a_plan_cell() {
    let mut doc = plan_with_model_speed_tier();
    doc["cells"][0]["model_service_tiers"][0]["mode"] = json!("future-speed");
    let docs = [("plan-prices".into(), doc)].into();
    assert!(
        validate_published(&docs, &Upstream::new())
            .unwrap_err()
            .contains("unknown variant")
    );
    let received = validate_received(&docs).unwrap();
    assert_eq!(received.documents["plan-prices"]["cells"], json!([]));
    assert_eq!(received.skips.report(9).unwrap().count, 1);
}

#[test]
fn received_unknown_fact_key_does_not_apply() {
    let doc = json!({"overrides":[{
        "provider_id":"p","model_id":"m","fact_key":"capability.future_reasoning",
        "value":true,"replaces":null,"reason":"Fixture override",
        "source_ref":"https://example.test/fixture","quote":"Fixture quote",
        "established_by":"fusiform","established_at_ms":1,"review_by_ms":1 + 60 * 86_400_000_i64
    }]});
    let docs = [("fact-overrides".into(), doc)].into();
    assert!(validate_published(&docs, &Upstream::new()).is_err());
    let received = validate_received(&docs).unwrap();
    assert_eq!(received.documents["fact-overrides"]["overrides"], json!([]));
    assert_eq!(
        received.skips.report(9).unwrap().entries[0].entry,
        "p/m capability.future_reasoning"
    );
}

#[test]
fn received_bad_known_document_envelope_is_not_skipped() {
    for raw in [
        json!({"overrides":[], "schema":"fact-overrides/v2"}),
        json!({}),
        json!({"overrides":null}),
    ] {
        let docs = [("fact-overrides".into(), raw)].into();
        assert!(
            validate_received(&docs)
                .unwrap_err()
                .starts_with("fact-overrides:")
        );
    }
}

/// A reader stops for good at a release whose document has a bad envelope.
#[test]
fn a_new_document_needs_the_envelope_that_a_reader_accepts() {
    let (parent, _) = legacy_carbon_curation();
    for (name, collection) in [
        ("login-methods", "models"),
        ("canonical-links", "links"),
        ("model-aliases", "aliases"),
    ] {
        let docs = |doc: Value| std::collections::BTreeMap::from([(name.to_owned(), doc)]);
        let next = |docs: &std::collections::BTreeMap<String, Value>| {
            let (_, mut curation) = legacy_carbon_curation();
            curation.version += 1;
            curation.vendor_facts = docs.clone();
            build_next_with_curation(&parent, &curation)
        };
        let mut wrong = json!({"schema": format!("{name}/v2")});
        wrong[collection] = json!([]);
        let wrong = docs(wrong);
        let expected = format!("{name}: expected schema {name}/v1");
        assert_eq!(validate_received(&wrong).unwrap_err(), expected);
        assert_eq!(
            validate_published(&wrong, &Upstream::new()).unwrap_err(),
            expected
        );
        assert_eq!(next(&wrong).unwrap_err().detail, expected);

        // Documents written before the field existed don't have a schema.
        for schema in [None, Some(format!("{name}/v1"))] {
            let mut doc = json!({});
            if let Some(schema) = schema {
                doc["schema"] = json!(schema);
            }
            doc[collection] = json!([]);
            let docs = docs(doc);
            validate_published(&docs, &Upstream::new()).unwrap();
            next(&docs).unwrap();
            assert_eq!(validate_received(&docs).unwrap().documents, docs);
        }
    }
}

fn curated_model(facts: Value) -> std::collections::BTreeMap<String, Value> {
    let doc = json!({"schema":"curated-models/v1", "models":[{
        "provider_id":"p", "model_id":"m", "auth_methods":["apikey"], "facts":facts,
        "source_ref":"https://example.test/m", "established_at_ms":1,
        "review_by_ms":1 + 60 * 86_400_000_i64,
    }]});
    std::collections::BTreeMap::from([("curated-models".into(), doc)])
}

/// The drafting tool refuses the document. A signed one stays readable, and
/// doesn't stop a release that changes something else: the builder can't tell which
/// document of a set is new.
fn check_refused_only_in_a_draft(docs: &std::collections::BTreeMap<String, Value>, detail: &str) {
    let error = validate_published(docs, &Upstream::new()).unwrap_err();
    assert!(error.contains(detail), "{error}");
    let (parent, mut curation) = legacy_carbon_curation();
    curation.vendor_facts = docs.clone();
    decode_curation(&serde_json::to_vec(&curation).unwrap()).unwrap();
    curation.version += 1;
    build_next_with_curation(&parent, &curation).unwrap();
    let received = validate_received(docs).unwrap();
    assert_eq!(&received.documents, docs);
    assert!(received.skips.report(1).is_none());
}

#[test]
fn a_new_announced_model_cannot_carry_an_address() {
    for (key, value) in [
        (
            "wire.api",
            json!({"value":"https://api.example.test/v1", "from":"curated"}),
        ),
        ("wire.family", json!("openai.responses")),
    ] {
        let open = curated_model(json!({key: value}));
        validate_published(&open, &Upstream::new()).unwrap();
        let announced = curated_model(json!({"model.status":"announced", key: value}));
        check_refused_only_in_a_draft(
            &announced,
            &format!("curated p/m: an announced model has no API yet, so it must not carry {key}"),
        );
    }
}

#[test]
fn a_new_curated_row_cannot_state_a_judgment() {
    let judgments: Vec<_> = fusiform_protocol::SERVED_FACTS
        .iter()
        .map(|fact| fact.key)
        .filter(|key| key.starts_with("quality.") || key.starts_with("workload."))
        .collect();
    assert!(judgments.contains(&"quality.decommissioned"));
    assert!(judgments.contains(&"workload.code.effort_minimum"));
    for key in judgments {
        check_refused_only_in_a_draft(
            &curated_model(json!({key: true})),
            &format!("curated p/m: {key} is a judgment"),
        );
    }
}

#[test]
fn a_new_row_cannot_name_a_provider_with_a_slash() {
    let renamed = |provider: &str, model: &str| {
        let mut docs = curated_model(json!({"model.name":"M"}));
        let row = &mut docs.get_mut("curated-models").unwrap()["models"][0];
        row["provider_id"] = json!(provider);
        row["model_id"] = json!(model);
        docs
    };
    // Both would be served as p/a/b.
    validate_published(&renamed("p", "a/b"), &Upstream::new()).unwrap();
    check_refused_only_in_a_draft(
        &renamed("p/a", "b"),
        r#"curated-models: provider_id "p/a" contains a slash"#,
    );
    let corrections = std::collections::BTreeMap::from([(
        "wire-corrections".into(),
        json!({"corrections":[{
            "provider":"p/a", "model":"b", "field":"wire.api",
            "value":"https://api.example.test/v1", "withheld":false,
            "source_ref":{"repo":"R", "commit":"C", "file":"F"},
            "established_by":"fusiform", "established_at_ms":1,
            "review_by_ms":1 + 60 * 86_400_000_i64,
        }]}),
    )]);
    check_refused_only_in_a_draft(
        &corrections,
        r#"wire-corrections: provider "p/a" contains a slash"#,
    );
}

#[test]
fn a_release_cannot_add_a_provider_with_a_slash_but_can_drop_one() {
    let first: Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-1.json"
    ))
    .unwrap();
    let build = |op: Value| {
        let mut curation = first.change.curation_set.clone().unwrap();
        curation.version += 1;
        build_release(
            &canonical_json(&json!({
                "base_upstream_hash": first.envelope.upstream_hash,
                "upstream_hash": first.envelope.upstream_hash,
                "ops": [op],
            })),
            &serde_json::to_vec(&curation).unwrap(),
            &serde_json::to_vec(&first.envelope).unwrap(),
            2,
            first.envelope.published_at_ms + 1,
            first.envelope.upstream_observed_at_ms + 1,
        )
    };
    let set = |provider: &str, model: &str| json!({"op":"set", "provider":provider, "model":model, "fact":"model.name", "value":"M"});
    build(set("p", "a/b")).unwrap();
    let error = build(set("p/a", "b")).unwrap_err();
    assert_eq!(error.class, "invalid_summary");
    assert_eq!(error.detail, r#"provider id "p/a" contains a slash"#);
    build(json!({"op":"remove", "provider":"p/a", "model":"b", "fact":"model.name"})).unwrap();
}

/// A named read would serve the alias, a read of the provider the curated model.
#[test]
fn one_id_cannot_be_an_alias_and_a_curated_model_in_a_new_document() {
    let mut docs = curated_model(json!({"model.name":"M"}));
    docs.insert(
        "model-aliases".into(),
        json!({"aliases":[{
            "provider_id":"p", "model_id":"m",
            "target":{"provider_id":"p", "model_id":"target"},
            "basis":"Synthetic route", "source_ref":"https://example.test/route",
            "established_at_ms":1, "review_by_ms":1 + 60 * 86_400_000_i64,
        }]}),
    );
    docs.insert("canonical-links".into(), json!({"links":[]}));
    let upstream = Upstream::from([(
        "p".into(),
        ProviderFacts {
            provider: Default::default(),
            models: [("target".into(), Default::default())].into(),
        },
    )]);
    const BOTH: &str = "p/m is both an alias in model-aliases and a model in curated-models";
    for changed in ["model-aliases", "curated-models"] {
        assert_eq!(validate_draft(&docs, changed, &upstream).unwrap_err(), BOTH);
    }
    assert_eq!(
        validate_draft(&docs, "canonical-links", &upstream).unwrap(),
        [BOTH]
    );
    check_refused_only_in_a_draft(&docs, BOTH);

    // A held model isn't served, so the id can be an alias.
    docs.get_mut("curated-models").unwrap()["held"] = json!([{
        "provider_id":"p", "model_id":"m", "held_since_ms":1, "reason":"held by a test",
    }]);
    for changed in docs.keys() {
        let warnings = validate_draft(&docs, changed, &upstream).unwrap();
        assert!(warnings.is_empty(), "{changed}: {warnings:?}");
    }
}

/// A withdrawn model can stand in several documents, and a draft repairs one.
#[test]
fn a_draft_is_refused_for_outdated_names_in_its_own_document_only() {
    const REVIEW: i64 = 1 + 60 * 86_400_000;
    let mut plan = plan_with_model_speed_tier();
    plan["cells"][0]["provider_id"] = json!("openai");
    plan["cells"][0]["model_service_tiers"][0]["models"] = json!(["openai/gone"]);
    let docs = std::collections::BTreeMap::from([
        (
            "attachment-limits".to_owned(),
            json!({"schema":"attachment-limits/v1", "providers":[{
                "provider_id":"openai", "established_at_ms":1, "review_by_ms":REVIEW,
                "notes":"endpoint evidence", "limits":[{
                    "fact":"limit.request_bytes", "models":["gone"],
                    "rule":{"kind":"fixed", "value":123},
                    "source_ref":"https://developers.openai.com/api/docs/guides/images-vision",
                    "quote":"source quote", "notes":"source notes",
                }],
            }]}),
        ),
        (
            "charge-basis".into(),
            json!({"schema":"charge-basis/v1", "entries":[{
                "provider_id":"closed", "auth_method":"apikey", "basis":"metered_api",
                "established_at_ms":1, "review_by_ms":REVIEW,
                "source":{"ref":"https://example.test/api", "quote":"Synthetic metered API."},
            }]}),
        ),
        (
            "login-methods".into(),
            json!({"models":[{
                "provider_id":"openai", "model_id":"gone", "auth_methods":["apikey"],
                "source_ref":"https://example.test/login", "quote":"Synthetic login",
                "established_at_ms":1, "review_by_ms":REVIEW,
            }]}),
        ),
        (
            "model-aliases".into(),
            json!({"aliases":[{
                "provider_id":"openai", "model_id":"alias",
                "target":{"provider_id":"openai", "model_id":"gone"},
                "basis":"Synthetic route", "source_ref":"https://example.test/route",
                "established_at_ms":1, "review_by_ms":REVIEW,
            }]}),
        ),
        ("plan-prices".into(), plan),
        (
            "quota-pools".into(),
            json!({"schema":"quota-pools/v1", "entries":[{
                "provider_id":"openai", "pool_id":"Weekly",
                "models":["openai/gone", "openai/live", "openai/lost"],
                "source_ref":"https://example.test/quota", "quote":"Synthetic pool membership",
                "established_at_ms":1, "review_by_ms":REVIEW,
            }]}),
        ),
        (
            "time-windows".into(),
            json!({"schema":"time-windows/v1", "entries":[{
                "provider":"openai", "window":"peak", "models":["gone"],
                "multiplier":{"numerator":2, "denominator":1}, "timezone":"UTC",
                "spans":[{"weekdays":[1], "start_minute":0, "end_minute":60}], "exceptions":[],
                "established_at_ms":1, "review_by_ms":REVIEW,
                "source_ref":"https://example.test/peak", "quote":"Synthetic peak",
            }]}),
        ),
    ]);
    let upstream = Upstream::from([(
        "openai".into(),
        ProviderFacts {
            provider: Default::default(),
            models: [("live".into(), Default::default())].into(),
        },
    )]);
    let warning =
        |(name, id): (&str, &str)| format!("{name} names {id}, which the catalog no longer has");
    let outdated = [
        ("attachment-limits", "openai/gone"),
        ("charge-basis", "closed"),
        ("login-methods", "openai/gone"),
        ("model-aliases", "openai/gone"),
        ("plan-prices", "openai/gone"),
        ("quota-pools", "openai/gone"),
        ("quota-pools", "openai/lost"),
        ("time-windows", "openai/gone"),
    ];
    let mut other = docs.clone();
    other.insert("canonical-links".into(), json!({"links":[]}));
    assert_eq!(
        validate_draft(&other, "canonical-links", &upstream).unwrap(),
        outdated.map(warning)
    );
    for name in docs.keys() {
        let error = validate_draft(&docs, name, &upstream).unwrap_err();
        assert!(error.starts_with(&format!("{name}: ")), "{error}");
        for entry in outdated {
            if entry.0 == name {
                assert!(!error.contains(&warning(entry)), "{error}");
                let id = entry.1.trim_start_matches("openai/");
                assert!(error.contains(id), "{name}: {error}");
            } else {
                assert!(error.contains(&warning(entry)), "{name}: {error}");
            }
        }
    }

    // The builder doesn't refuse such a name either.
    let (parent, mut curation) = legacy_carbon_curation();
    curation.version += 1;
    curation.vendor_facts = docs;
    build_next_with_curation(&parent, &curation).unwrap();
}

#[test]
fn received_judgments_keep_known_siblings_and_skip_unreadable_values() {
    let first: Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-1.json"
    ))
    .unwrap();
    let mut set = serde_json::to_value(first.change.curation_set.unwrap()).unwrap();
    set["kind_grades"]["p/m"] = json!({"speech":73, "future":11});
    set["workload_efforts"]["p/m"] =
        json!({"reason":{"default":"high"}, "future":{"default":"low"}});
    set["grades"]["future"] = json!({"elo":"unranked", "eq":44});
    assert!(decode_curation(&canonical_json(&set)).is_err());
    let received = fusiform_release::project_received_curation(&set, |_| true).unwrap();
    assert_eq!(received.set.kind_grades["p/m"].len(), 1);
    assert_eq!(received.set.kind_grades["p/m"]["speech"].as_u64(), Some(73));
    assert_eq!(received.set.workload_efforts["p/m"].len(), 1);
    assert!(received.set.grades.contains_key("mini"));
    assert!(!received.set.grades.contains_key("future"));
    assert_eq!(received.skips.report(9).unwrap().count, 3);
}

#[test]
fn refuses_malformed_curated_providers() {
    check_refusal(
        |set| {
            set["vendor_facts"]["curated-providers"] =
                json!({"schema": "curated-providers/v2", "providers": []});
        },
        "curated-providers: expected curated-providers/v1 and a providers array",
    );
}

#[test]
fn refuses_rejected_plan_price_row() {
    check_refusal(
        |set| set["vendor_facts"]["plan-prices"] = json!({"cells": [{}]}),
        "plan-prices: cell 0: missing provider_id or tier",
    );
}

#[test]
fn plan_price_exponents_outside_the_served_range_are_refused() {
    let docs = |exponent: i64| {
        let mut doc = plan_with_model_speed_tier();
        let cell = doc["cells"][0].as_object_mut().unwrap();
        cell.remove("model_service_tiers");
        cell["price"]["exponent"] = json!(exponent);
        std::collections::BTreeMap::from([("plan-prices".into(), doc)])
    };
    for exponent in [i32::MIN, 2, i32::MAX].map(i64::from) {
        let docs = docs(exponent);
        validate_published(&docs, &Upstream::new()).unwrap();
        assert_eq!(validate_received(&docs).unwrap().documents, docs);
    }
    for exponent in [
        i64::from(i32::MIN) - 1,
        i64::from(i32::MAX) + 1,
        4_294_967_298,
    ] {
        let docs = docs(exponent);
        let reason = format!("cell 0: price exponent {exponent} is outside the supported range");
        let error = validate_published(&docs, &Upstream::new()).unwrap_err();
        assert!(error.contains(&reason), "{error}");
        check_refusal(|set| set["vendor_facts"] = json!(docs), &reason);
        let received = validate_received(&docs).unwrap();
        assert_eq!(received.documents["plan-prices"]["cells"], json!([]));
        assert_eq!(received.skips.report(9).unwrap().count, 1);
    }
}

fn plan_with_model_speed_tier() -> Value {
    json!({"cells": [{
        "provider_id": "p", "tier": "pro", "name": "Pro", "boundary_at_ms": 1000,
        "price": {"minor_units": 2000, "exponent": 2, "currency": "USD", "period": "month"},
        "source_ref": "https://example.test/prices", "established_by": "fixture",
        "established_at_ms": 1000, "review_by_ms": 2000,
        "model_service_tiers": [{
            "mode": "fast", "models": ["p/m"], "included_usage_rate": {"units": 2, "exponent": 0},
            "source_ref": "https://example.test/prices", "quote": "Synthetic model rate",
            "established_at_ms": 1000, "review_by_ms": 2000,
        }]
    }]})
}

#[test]
fn plan_model_speed_tiers_reject_bad_entries_in_drafts_and_signed_curation() {
    let upstream = Upstream::from([(
        "p".into(),
        ProviderFacts {
            provider: Default::default(),
            models: std::collections::BTreeMap::from([("m".into(), Default::default())]),
        },
    )]);
    let original = plan_with_model_speed_tier();
    let docs = |doc| std::collections::BTreeMap::from([("plan-prices".into(), doc)]);
    validate_published(&docs(original.clone()), &upstream).unwrap();
    for (key, value, reason) in [
        ("models", json!([]), "at least one model"),
        ("models", json!(["m"]), "qualified"),
        ("models", json!(["q/m"]), "qualified"),
        ("models", json!(["p/m", "p/m"]), "more than once"),
        ("mode", json!("standard"), "unknown variant"),
        (
            "included_usage_rate",
            json!({"units": 2.5, "exponent": 0}),
            "invalid number",
        ),
        (
            "credit_rate",
            json!({"units": 0, "exponent": 0}),
            "positive exact decimals",
        ),
        ("quote", json!(" "), "must not be empty"),
        ("review_by_ms", json!(null), "invalid type"),
    ] {
        let mut invalid = original.clone();
        invalid["cells"][0]["model_service_tiers"][0][key] = value;
        let docs = docs(invalid);
        let error = validate_published(&docs, &upstream).unwrap_err();
        assert!(error.contains(reason), "{key}: {error}");
        check_refusal(|set| set["vendor_facts"] = json!(docs), reason);
        let received = validate_received(&docs).unwrap();
        assert_eq!(received.documents["plan-prices"]["cells"], json!([]));
        assert_eq!(received.skips.report(9).unwrap().count, 1);
    }

    let mut duplicate = original.clone();
    let entries = duplicate["cells"][0]["model_service_tiers"]
        .as_array_mut()
        .unwrap();
    entries.push(entries[0].clone());
    check_refusal(
        |set| set["vendor_facts"] = json!(docs(duplicate)),
        "more than once",
    );

    let mut refusal = original.clone();
    let cell = refusal["cells"][0].as_object_mut().unwrap();
    cell.remove("price");
    cell.insert("refusal_reason".into(), json!("Not a plan key"));
    check_refusal(
        |set| set["vendor_facts"] = json!(docs(refusal)),
        "known, priced plan",
    );

    let mut unknown = original;
    unknown["cells"][0]["model_service_tiers"][0]["models"] = json!(["p/unknown"]);
    let unknown = docs(unknown);
    assert!(
        validate_published(&unknown, &upstream)
            .unwrap_err()
            .contains("unknown catalog model")
    );
}

#[test]
fn authoring_and_replay_agree_on_a_plan_member_that_is_on_hold() {
    let first: Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-1.json"
    ))
    .unwrap();
    let mut set = serde_json::to_value(first.change.curation_set.unwrap()).unwrap();
    set["vendor_facts"] = json!({
        "plan-prices": plan_with_model_speed_tier(),
        "curated-models": {"models":[{
            "provider_id":"p", "model_id":"m", "auth_methods":["apikey"],
            "facts":{"model.name":"M"}, "source_ref":"https://example.test/m",
            "established_at_ms":1, "review_by_ms":1 + 60 * 86_400_000_i64,
        }]},
    });
    for held in [false, true] {
        if held {
            set["vendor_facts"]["curated-models"]["held"] = json!([{
                "provider_id":"p", "model_id":"m", "held_since_ms":1, "reason":"held by a test",
            }]);
        }
        let mut received = fusiform_release::project_received_curation(&set, |_| true).unwrap();
        let docs = received.set.vendor_facts.clone();
        let authored = fusiform_release::validate_plan_model_membership(&docs, |_, _| false);
        received.resolve_plan_members(None, |_, _| false);
        let kept = received.set.vendor_facts["plan-prices"]["cells"][0]
            .get("model_service_tiers")
            .is_some();
        assert_eq!((authored.is_ok(), kept), (!held, !held));
    }
}

#[test]
fn received_plan_resolves_members_only_when_its_signed_document_changes() {
    let first: Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-1.json"
    ))
    .unwrap();
    let mut set = serde_json::to_value(first.change.curation_set.unwrap()).unwrap();
    let mut pricing = plan_with_model_speed_tier();
    pricing["cells"][0]["model_service_tiers"][0]["models"] = json!(["p/m", "p/unknown"]);
    set["vendor_facts"]["plan-prices"] = pricing.clone();
    let mut before = fusiform_release::project_received_curation(&set, |_| true).unwrap();
    before.resolve_plan_members(None, |_, model| model == "m");
    let cell = &before.set.vendor_facts["plan-prices"]["cells"][0];
    assert_eq!(cell["price"], pricing["cells"][0]["price"]);
    assert_eq!(cell["model_service_tiers"][0]["models"], json!(["p/m"]));
    let report = before.skip_report(1).unwrap();
    assert_eq!(report.count, 1);
    assert_eq!(report.entries[0].reason, "model not known to this build");

    let mut after = fusiform_release::project_received_curation(&set, |_| true).unwrap();
    after.resolve_plan_members(Some(&before), |_, _| panic!("unchanged plan rechecked"));
    assert_eq!(after.set.vendor_facts, before.set.vendor_facts);
    assert_eq!(after.skip_report(2).unwrap().entries, report.entries);
}

#[test]
fn plan_model_speed_tiers_remain_optional_for_production_chain_documents() {
    // These are the distinct plan-price documents from releases 1 through 305.
    // Only the evidence texts of the measured plan values are shortened.
    let archived: Value =
        serde_json::from_str(include_str!("../fixtures/production-plan-prices.json")).unwrap();
    assert_eq!(archived["through_release"], 305);
    let documents = archived["documents"].as_array().unwrap();
    assert_eq!(documents.len(), 4);
    for (item, first_release) in documents.iter().zip([1, 58, 100, 114]) {
        assert_eq!(item["first_release"], first_release);
        let document = &item["document"];
        let cells = document["cells"].as_array().unwrap();
        assert!(!cells.is_empty());
        assert!(
            cells
                .iter()
                .all(|cell| cell.get("model_service_tiers").is_none())
        );
        let docs = std::collections::BTreeMap::from([("plan-prices".into(), document.clone())]);
        let received = validate_received(&docs)
            .unwrap_or_else(|e| panic!("production release {first_release}: {e}"));
        assert_eq!(received.documents, docs);
        assert!(received.skips.report(first_release).is_none());
        assert!(
            validate_published(&docs, &Upstream::default())
                .unwrap_err()
                .contains("a priced cell requires name")
        );
    }
}

#[test]
fn charge_basis_is_published_and_projects_without_rewriting_history() {
    let first = json!({
        "provider_id": "p", "auth_method": "apikey", "basis": "metered_api",
        "established_at_ms": 1000, "review_by_ms": 5_184_001_000_i64,
        "source": {"ref": "https://example.test/api", "quote": "Synthetic metered API."}
    });
    let mut second = first.clone();
    second["established_at_ms"] = json!(2000);
    second["review_by_ms"] = Value::Null;
    second["basis"] = json!("subscription_included");
    second["source"]["quote"] = json!("Synthetic included usage.");

    let document = |row| {
        std::collections::BTreeMap::from([(
            "charge-basis".into(),
            json!({"schema":"charge-basis/v1", "entries":[first, row]}),
        )])
    };
    let upstream = Upstream::from([(
        "p".into(),
        ProviderFacts {
            provider: Default::default(),
            models: Default::default(),
        },
    )]);
    let docs = document(second.clone());
    validate_published(&docs, &upstream).unwrap();
    assert_eq!(validate_received(&docs).unwrap().documents, docs);

    let (_, mut curation) = legacy_carbon_curation();
    curation.vendor_facts = docs;
    let raw = serde_json::to_vec(&curation).unwrap();
    let (decoded, hash) = decode_curation(&raw).unwrap();
    assert_eq!(decoded, curation);
    assert_eq!(hash, curation.curation_hash());

    for (field, invalid, reason) in [
        ("auth_method", json!("future_login"), "unknown auth_method"),
        ("basis", json!("future_basis"), "unknown basis"),
        (
            "provider_id",
            json!("not-in-catalog"),
            "unknown catalog provider",
        ),
        (
            "established_at_ms",
            json!(1000),
            "duplicate provider, auth method and date",
        ),
        (
            "source",
            json!({"ref":"https://example.test/api", "quote":" "}),
            "source quote",
        ),
        (
            "source",
            json!({"ref":"https://example.test/api"}),
            "missing field `quote`",
        ),
    ] {
        let mut row = second.clone();
        row[field] = invalid;
        let docs = document(row);
        let error = validate_published(&docs, &upstream).unwrap_err();
        assert!(error.starts_with("charge-basis: entry 1"), "{error}");
        assert!(error.contains(reason), "{field}: {error}");
        if field != "provider_id" {
            let received = validate_received(&docs).unwrap();
            assert_eq!(
                received.documents["charge-basis"]["entries"],
                json!([first])
            );
            assert_eq!(received.skips.report(1).unwrap().count, 1);
        }
    }
}

#[test]
fn charge_basis_plan_rows_are_validated_and_projected() {
    let first = json!({
        "provider_id":"p", "tier":"plus", "basis":"subscription_included",
        "established_at_ms":1000, "source":{"ref":"https://example.test/plan", "quote":"Synthetic included usage."}
    });
    let mut second = first.clone();
    second["established_at_ms"] = json!(2000);
    second["basis"] = json!("metered_api");
    let docs = |row| {
        std::collections::BTreeMap::from([
            (
                "charge-basis".into(),
                json!({"schema":"charge-basis/v1", "entries":[], "plans":[first, row]}),
            ),
            (
                "plan-prices".into(),
                json!({"schema":"plan-prices/v1", "cells":[{
                    "provider_id":"p", "tier":"plus", "name":"Plus", "price":null, "refusal_reason":"Synthetic plan without a price.",
                    "boundary_at_ms":500, "established_at_ms":500, "established_by":"fixture", "review_by_ms":10000,
                    "source_ref":"https://example.test/plan"
                }]}),
            ),
        ])
    };
    let upstream = Upstream::from([(
        "p".into(),
        ProviderFacts {
            provider: Default::default(),
            models: Default::default(),
        },
    )]);
    let valid = docs(second.clone());
    validate_published(&valid, &upstream).unwrap();
    assert_eq!(validate_received(&valid).unwrap().documents, valid);

    for (field, invalid, reason) in [
        ("tier", json!("not-a-plan"), "unknown plan tier"),
        ("provider_id", json!("other-provider"), "unknown plan tier"),
        ("basis", json!("future_basis"), "unknown basis"),
        (
            "established_at_ms",
            json!(1000),
            "duplicate provider, tier and date",
        ),
        (
            "source",
            json!({"ref":"https://example.test/plan"}),
            "missing field `quote`",
        ),
        (
            "source",
            json!({"ref":"https://example.test/plan", "quote":" "}),
            "source quote",
        ),
    ] {
        let mut row = second.clone();
        row[field] = invalid;
        let invalid = docs(row);
        let error = validate_published(&invalid, &upstream).expect_err(reason);
        assert!(error.starts_with("charge-basis: plan 1"), "{error}");
        assert!(error.contains(reason), "{field}: {error}");
        let received = validate_received(&invalid).unwrap();
        assert_eq!(received.documents["charge-basis"]["plans"], json!([first]));
        assert_eq!(received.skips.report(1).unwrap().count, 1);
    }
}

#[test]
fn quota_pools_validate_against_the_draft_catalog_but_not_when_decoding_history() {
    let pool = json!({
        "provider_id":"p", "pool_id":"Weekly", "models":["p/active", "p/alias"],
        "source_ref":"https://example.test/quota", "quote":"Synthetic pool membership",
        "established_at_ms":1000, "review_by_ms":5_184_001_000_i64,
    });
    let mut docs = std::collections::BTreeMap::from([
        (
            "quota-pools".into(),
            json!({"schema":"quota-pools/v1", "entries":[pool]}),
        ),
        (
            "model-aliases".into(),
            json!({"aliases":[{
                "provider_id":"p", "model_id":"alias", "target":{"provider_id":"p", "model_id":"active"},
                "basis":"Synthetic route", "source_ref":"https://example.test/route",
                "established_at_ms":1000, "review_by_ms":5_184_001_000_i64,
            }], "retired":[{
                "provider_id":"p", "model_id":"retired", "retired_at_ms":2, "reason":"Withdrawn",
            }]}),
        ),
    ]);
    let mut upstream = Upstream::new();
    upstream.insert(
        "p".into(),
        fusiform_release::ProviderFacts {
            provider: Default::default(),
            models: [("active".into(), Default::default())].into(),
        },
    );
    validate_published(&docs, &upstream).unwrap();
    for models in [
        json!([]),
        json!(["p/active", "p/unknown"]),
        json!(["p/retired"]),
    ] {
        docs.get_mut("quota-pools").unwrap()["entries"][0]["models"] = models;
        let error = validate_published(&docs, &upstream).unwrap_err();
        assert!(
            error.starts_with("quota-pools: entry 0 p/Weekly:"),
            "{error}"
        );
    }
    docs.get_mut("quota-pools").unwrap()["entries"][0] = pool;

    // An older snapshot must decode unchanged after an upstream withdrawal.
    let (_, mut curation) = legacy_carbon_curation();
    curation.vendor_facts = docs;
    assert!(validate_published(&curation.vendor_facts, &Upstream::new()).is_err());
    let raw = serde_json::to_vec(&curation).unwrap();
    let (decoded, hash) = decode_curation(&raw).unwrap();
    assert_eq!(decoded, curation);
    assert_eq!(hash, curation.curation_hash());
}

fn legacy_carbon_aliases() -> Value {
    json!({"schema": "model-aliases/v1", "aliases": [{
        "provider_id": "google",
        "model_id": "antigravity-gemini-4-carbon",
        "model_name": "Gemini 4 Carbon (Antigravity)",
        "wire_family": "google.code_assist",
        "target": {"provider_id": "google", "model_id": "gemini-4-carbon"},
        "basis": "The resolver recognises the id as Carbon (isGeminiCarbonModel) and resolves every tier through getGeminiCarbonAntigravityModel: low, medium and high go to gemini-4-carbon-low, -medium and -high, and a missing or unknown tier defaults to gemini-4-carbon-medium. RESOLVER_ALIASES maps each of those back to gemini-4-carbon, so the suffix spells a reasoning level and every request reaches Google's gemini-4-carbon.",
        "source_ref": "https://github.com/cortexkit/antigravity-auth/blob/cb40633d96e87ad2ad958e4940c71fa2a685df94/packages/core/src/model-registry.ts (ALL_MODEL_DEFINITIONS antigravity-gemini-4-carbon, RESOLVER_ALIASES, isGeminiCarbonModel, getGeminiCarbonAntigravityModel), pinned by packages/core/src/carbon-model.test.ts at the same commit; protocol: https://github.com/cortexkit/antigravity-auth/blob/44eb8fa0ddd93e236942b9b36f9bb10fa2abde6d/packages/opencode/src/plugin/request.ts#L1387-L1390 constructs /v1internal:${rawAction}?alt=sse; #L2373-L2393 serializes the Antigravity project/request/model envelope",
        "established_at_ms": 1794355200000_i64,
        "review_by_ms": 1799539200000_i64,
        "limit_output": {
            "value": 262144,
            "source_ref": "https://github.com/cortexkit/antigravity-auth/blob/cb40633d96e87ad2ad958e4940c71fa2a685df94/test-fixtures/agy-cli-1.5.5/native-carbon-low.json (requests[].native_generation_config); https://github.com/cortexkit/antigravity-auth/blob/cb40633d96e87ad2ad958e4940c71fa2a685df94/packages/core/src/model-registry.ts (ALL_MODEL_DEFINITIONS antigravity-gemini-4-carbon)",
            "quote": "The captured agy 1.5.5 request for \"model\": \"gemini-4-carbon-low\" sends \"maxOutputTokens\": 262144; the registry declares limit: { context: 1048576, output: 262144 }."
        },
        "reasoning_wire_ids": {
            "low": "gemini-4-carbon-low",
            "medium": "gemini-4-carbon-medium",
            "high": "gemini-4-carbon-high"
        },
        "reasoning_default": "medium"
    }]})
}

fn legacy_carbon_curation() -> (ReleaseEnvelope, CurationSet) {
    let first: Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-1.json"
    ))
    .unwrap();
    let mut curation = first.change.curation_set.unwrap();
    curation
        .vendor_facts
        .insert("model-aliases".into(), legacy_carbon_aliases());
    let mut parent = first.envelope;
    parent.curation_hash = curation.curation_hash();
    (parent, curation)
}

#[test]
fn decodes_stored_alias_with_retired_output_override() {
    let (_, curation) = legacy_carbon_curation();
    let raw = serde_json::to_vec(&curation).unwrap();

    let (decoded, hash) = decode_curation(&raw).unwrap();
    assert_eq!(decoded, curation);
    assert_eq!(hash, curation.curation_hash());
}

#[test]
fn draft_validation_refuses_alias_with_retired_output_override() {
    let (_, curation) = legacy_carbon_curation();
    let error = validate_published(&curation.vendor_facts, &Upstream::new()).unwrap_err();
    assert!(error.starts_with("model-aliases:"), "{error}");
    assert!(error.contains("unknown field `limit_output`"), "{error}");
}

#[test]
fn alias_context_limit_passes_draft_validation_and_release_build() {
    let (parent, mut curation) = legacy_carbon_curation();
    curation.version += 1;
    let doc = curation.vendor_facts.get_mut("model-aliases").unwrap();
    let alias = doc["aliases"][0].as_object_mut().unwrap();
    alias.remove("limit_output");
    let limit = json!({"value":524288, "source_ref":"source", "quote":"quote"});
    alias.insert("limit_context".into(), limit.clone());

    validate_published(&curation.vendor_facts, &Upstream::new()).unwrap();
    let release: Value =
        serde_json::from_slice(&build_next_with_curation(&parent, &curation).unwrap()).unwrap();
    let signed_curation = &release["change"]["curation_set"];
    let (decoded, _) = decode_curation(&serde_json::to_vec(signed_curation).unwrap()).unwrap();
    let received = validate_received(&decoded.vendor_facts).unwrap();
    assert_eq!(
        received.documents["model-aliases"]["aliases"][0]["limit_context"],
        limit
    );
    assert!(received.retired_aliases.is_empty());

    for (field, invalid) in [
        ("value", json!(0)),
        ("source_ref", json!(" ")),
        ("quote", json!(" ")),
    ] {
        let mut bad = limit.clone();
        bad[field] = invalid;
        curation.vendor_facts.get_mut("model-aliases").unwrap()["aliases"][0]["limit_context"] =
            bad;
        let error = validate_published(&curation.vendor_facts, &Upstream::new()).unwrap_err();
        assert!(error.contains("invalid limit_context"), "{field}: {error}");
    }
}

fn build_next_with_curation(
    parent: &ReleaseEnvelope,
    curation: &CurationSet,
) -> Result<Vec<u8>, ArtifactRefusal> {
    let next: Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-2.json"
    ))
    .unwrap();
    build_release(
        &canonical_json(&json!({
            "base_upstream_hash": parent.upstream_hash,
            "upstream_hash": next.envelope.upstream_hash,
            "ops": next.change.upstream,
        })),
        &serde_json::to_vec(curation).unwrap(),
        &serde_json::to_vec(parent).unwrap(),
        next.envelope.release,
        next.envelope.published_at_ms,
        next.envelope.upstream_observed_at_ms,
    )
}

#[test]
fn builder_reuses_parent_curation_with_retired_alias_output_override() {
    let (parent, curation) = legacy_carbon_curation();
    let release = build_next_with_curation(&parent, &curation).unwrap();
    let release: Value = serde_json::from_slice(&release).unwrap();
    assert_eq!(release["change"].get("curation_set"), Some(&Value::Null));
    assert_eq!(
        release["envelope"]["curation_hash"],
        json!(parent.curation_hash)
    );
}

#[test]
fn builder_refuses_changed_curation_with_retired_alias_output_override() {
    let (parent, mut curation) = legacy_carbon_curation();
    curation.version += 1;
    let error = build_next_with_curation(&parent, &curation).unwrap_err();
    assert_eq!(error.class, "invalid_curation");
    assert!(error.detail.starts_with("model-aliases:"), "{error}");
    assert!(
        error.detail.contains("unknown field `limit_output`"),
        "{error}"
    );
}

fn legacy_wire_curation() -> (ReleaseEnvelope, CurationSet) {
    let first: Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-1.json"
    ))
    .unwrap();
    let mut curation = first.change.curation_set.unwrap();
    curation.vendor_facts.insert(
        "wire-corrections".into(),
        serde_json::from_str(include_str!("../fixtures/legacy-wire-corrections.json")).unwrap(),
    );
    let mut parent = first.envelope;
    parent.curation_hash = curation.curation_hash();
    (parent, curation)
}

#[test]
fn stored_wire_curation_preserves_retired_completeness_in_the_hash() {
    let (parent, curation) = legacy_wire_curation();
    let raw = serde_json::to_vec(&curation).unwrap();
    let (decoded, hash) = decode_curation(&raw).unwrap();
    assert_eq!(decoded, curation);
    assert_eq!(hash, parent.curation_hash);
    let release: Value =
        serde_json::from_slice(&build_next_with_curation(&parent, &curation).unwrap()).unwrap();
    assert_eq!(release["change"].get("curation_set"), Some(&Value::Null));
    assert_eq!(release["envelope"]["curation_hash"], json!(hash));
}

#[test]
fn authored_wire_curation_refuses_retired_completeness() {
    let (parent, mut curation) = legacy_wire_curation();
    const DETAIL: &str = "wire-corrections: unknown field `complete_providers`";
    let error = validate_published(&curation.vendor_facts, &Upstream::new()).unwrap_err();
    assert_eq!(error, DETAIL);
    curation.version += 1;
    let error = build_next_with_curation(&parent, &curation).unwrap_err();
    assert_eq!(error.class, "invalid_curation");
    assert_eq!(error.detail, DETAIL);
}
