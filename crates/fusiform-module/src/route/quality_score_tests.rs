use super::*;
use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::BoundaryKind;
use fusiform_store::NewEra;
use serde_json::{json, Value};

thread_local! {
    pub(super) static PUBLISHED_OVERRIDE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn local_override_comparison_only_derives_matching_catalog_rows() {
    let (store, _dir) = fixture_in_mode(true, true);
    store
        .append_quality_grade(
            "local:fixture/stt",
            Some("transcription"),
            Some(&fusiform_store::QualityGrade::NonChat { grade: 11.into() }),
            "local engine",
            2000,
        )
        .unwrap();
    let count = || PUBLISHED_OVERRIDE_ROWS.with(std::cell::Cell::get);
    let unrelated = get(&store, json!({}));
    assert!(unrelated.models.len() >= 3);
    assert!(unrelated.overrides.is_empty());
    assert_eq!(
        count(),
        0,
        "unrelated local engine grade caused a second catalog derivation"
    );

    store
        .append_quality_grade(
            "lab/shared",
            None,
            Some(&fusiform_store::QualityGrade::Chat {
                elo: 123.into(),
                eq: 456.into(),
            }),
            "catalog grade",
            2001,
        )
        .unwrap();
    let matched = get(&store, json!({}));
    assert_eq!(
        count(),
        2,
        "published comparison should only derive the two matching rows"
    );
    assert_eq!(matched.overrides.len(), 2);
    assert!(matched.overrides.iter().all(|row| row.key == "lab/shared"));
}

#[test]
fn store_mode_effort_write_reports_the_recorded_grader() {
    let (store, dir) = fixture_in_mode(false, true);
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "reseller".into(),
            model_id: "own".into(),
            fact_key: FactKey::from_stored("capability.reasoning_options".into()),
            value_json: r#"[{"type":"effort","values":["high"]}]"#.into(),
            boundary_at: Timestamp(1000),
            boundary_kind: BoundaryKind::Seed,
            observation_id: None,
        }])
        .unwrap();
    let ToolResponse::QualityWrite(write) = serve_tool_call(
        &store,
        br#"{
        "name":"quality.grade","arguments":{"model":"reseller/own","effort_grade":"high",
        "elo":1200,"eq":1000,"reason":"measured","dry_run":false}
    }"#,
    )
    .unwrap() else {
        panic!("expected grade response")
    };
    let db = rusqlite::Connection::open(dir.path().join("quality.db")).unwrap();
    let grader: String = db
        .query_row(
            "SELECT graded_by FROM override_effort_grade_era WHERE model='reseller/own'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        write.new.graded_by, grader,
        "effort write misreports the stored grader"
    );
}

#[test]
fn a_models_history_has_its_effort_grades_and_workload_settings() {
    let (store, dir) = fixture_in_mode(false, true);
    let model = "reseller/own";
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "reseller".into(),
            model_id: "own".into(),
            fact_key: FactKey::from_stored("capability.reasoning_options".into()),
            value_json: r#"[{"type":"effort","values":["low","high"]}]"#.into(),
            boundary_at: Timestamp(1000),
            boundary_kind: BoundaryKind::Seed,
            observation_id: None,
        }])
        .unwrap();
    let call = |name: &str, arguments: Value| {
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap(),
        )
        .map(|response| serde_json::to_value(response).unwrap())
    };
    let history = || call("quality.grades", json!({"model":model}));
    let refresh = || {
        [json!({}), json!({"prefix":"reseller/"})]
            .map(|arguments| call("quality.grades", arguments).unwrap())
    };
    assert_eq!(history().unwrap_err().code, "no_coverage");
    let empty = refresh();
    assert_eq!(empty[0], json!({"grades":[]}));

    let write = |name: &str, mut arguments: Value| {
        arguments["model"] = json!(model);
        arguments["dry_run"] = json!(false);
        call(name, arguments).unwrap()["new"].clone()
    };
    let graded = write(
        "quality.grade",
        json!({"elo":1200,"eq":1000,"effort_grade":"high","reason":"measured"}),
    );
    // Without an ordinary grade, the effort grade alone answers for the key.
    assert_eq!(
        history().unwrap(),
        json!({"grades":[], "effort_grades":[graded]})
    );
    let withdrawn = write(
        "quality.withdraw",
        json!({"effort_grade":"high","reason":"retracted"}),
    );
    let excluded = write(
        "quality.workload",
        json!({"workload":"code","exclude":true,"reason":"too slow"}),
    );
    let readmitted = write(
        "quality.workload",
        json!({"workload":"code","withdraw":true,"reason":"faster now"}),
    );

    let db = rusqlite::Connection::open(dir.path().join("quality.db")).unwrap();
    db.execute(
        "INSERT INTO effort_grade_era (model,effort,elo,eq,withdrawn,graded_by,reason,recorded_at_ms) \
         VALUES (?1,'low','1100','900',0,'operator','published',1000)",
        [model],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workload_effort_era \
         (model,workload,effort_default,effort_minimum,excluded,withdrawn,set_by,reason,recorded_at_ms) \
         VALUES (?1,'code','high','low',0,0,'operator','published',1000)",
        [model],
    )
    .unwrap();

    let read = history().unwrap();
    assert_eq!(read["grades"], json!([]));
    let efforts = read["effort_grades"].as_array().unwrap();
    assert_eq!(efforts.len(), 3);
    assert_eq!(efforts[..2], [withdrawn, graded]);
    assert_eq!(efforts[2]["effort_grade"], "low");
    assert_eq!(efforts[2]["graded_by"], "operator");
    let local = |mut row: Value| {
        row["set_by"] = json!("user");
        row
    };
    let workloads = read["workloads"].as_array().unwrap();
    assert_eq!(workloads.len(), 3);
    assert_eq!(workloads[..2], [local(readmitted), local(excluded)]);
    assert_eq!(workloads[2]["effort_default"], "high");
    assert_eq!(workloads[2]["set_by"], "operator");

    // Programs refresh from these lists by model and kind alone.
    assert_eq!(refresh(), empty);
}

#[test]
fn operator_preview_keeps_key_resolution_without_loading_judgments() {
    let (store, _dir) = fixture(true);
    let checks = [
        (
            "quality.decommission",
            json!({"model":"lab/shared","reason":"fixture"}),
            json!([
                "google/antigravity-gemini-4-carbon",
                "google/gemini-4-carbon",
                "reseller/shared"
            ]),
        ),
        (
            "quality.restore",
            json!({"model":"reseller/own","reason":"fixture"}),
            json!(["reseller/own"]),
        ),
        (
            "quality.grade",
            json!({"model":"reseller/own","elo":1200,"eq":900,"reason":"fixture"}),
            json!(["reseller/own"]),
        ),
        (
            "quality.grade",
            json!({"model":"local:fixture/stt","kind":"transcription","grade":42,"reason":"fixture"}),
            json!([]),
        ),
    ];
    let mut actual = Vec::new();
    for (name, arguments, affected) in checks {
        let local = arguments["model"].as_str().unwrap().starts_with("local:");
        let body = serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap();
        paging_tests::PUBLISHED_QUALITY_READS.with(|count| count.set(0));
        SIZE_COUNT.with(|count| count.set(0));
        let preview = serde_json::to_value(serve_tool_call(&store, &body).unwrap()).unwrap();
        assert_eq!(preview["dry_run"], true);
        assert_eq!(preview["affected_ids"], affected, "{name} {arguments}");
        assert_eq!(
            preview["affected_count"],
            affected.as_array().unwrap().len()
        );
        actual.push((
            (classify_request(&body).0 != CatalogWork::OffReader) != local,
            paging_tests::PUBLISHED_QUALITY_READS.with(std::cell::Cell::get),
            SIZE_COUNT.with(std::cell::Cell::get),
        ));
    }
    assert_eq!(
        actual,
        [(true, 0, 0); 4],
        "previews rendered unrelated judgments, took the catalog permit for a local key, or \
         measured a catalog that is never sent"
    );
}

#[test]
fn effort_curation_is_row_gated_and_dated() {
    let (store, _dir) = fixture(true);
    for (provider, model, efforts) in [
        ("reseller", "shared", json!(["low", "high"])),
        ("google", "gemini-4-carbon", json!(["high"])),
    ] {
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: provider.into(),
                model_id: model.into(),
                fact_key: FactKey::from_stored("capability.reasoning_options".into()),
                value_json: json!([{"type":"effort", "values":efforts}]).to_string(),
                boundary_at: Timestamp(1000),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            }])
            .unwrap();
    }
    let grade = fusiform_store::QualityGrade::Chat {
        elo: 1200.into(),
        eq: 900.into(),
    };
    store
        .append_override_grade("lab/shared", None, Some(&grade), "test", 2000, Some("high"))
        .unwrap();
    for effort in ["low", "high"] {
        store
            .append_override_effort(&fusiform_store::EffortGradeEra {
                model: "lab/shared".into(),
                effort: effort.into(),
                elo: Some(1000.into()),
                eq: Some(850.into()),
                recorded_at_ms: 2100,
                reason: "test".into(),
            })
            .unwrap();
    }
    store
        .append_override_workload(&fusiform_store::WorkloadEffortEra {
            model: "lab/shared".into(),
            workload: "code".into(),
            effort_default: Some("high".into()),
            effort_minimum: Some("low".into()),
            excluded: false,
            recorded_at_ms: 2200,
            reason: "test".into(),
        })
        .unwrap();

    let prefixes = json!([
        "quality.graded_effort",
        "quality.elo.effort.",
        "workload.code."
    ]);
    for at in [None, Some(2200)] {
        let mut query = json!({"fact_prefixes":prefixes});
        if let Some(at) = at {
            query["at_ms"] = json!(at);
        }
        let reply = get(&store, query);
        let reseller = &reply.models["reseller/shared"];
        assert_eq!(reseller.get("quality.graded_effort"), Some(&json!("high")));
        assert_eq!(reseller["quality.elo.effort.low"], 1000);
        assert!(!reseller.contains_key("quality.elo.effort.high"));
        assert_eq!(reseller["workload.code.effort_default"], "high");
        assert_eq!(reseller["workload.code.effort_minimum"], "low");
        assert!(!reseller.contains_key("capability.reasoning_options"));
        let google = &reply.models["google/gemini-4-carbon"];
        assert_eq!(google["quality.graded_effort"], "high");
        assert!(!google.contains_key("quality.elo.effort.low"));
        assert_eq!(google["workload.code.effort_default"], "high");
        assert_eq!(google["workload.code.effort_minimum"], "low");
        assert_eq!(reply.quality_scores.unwrap().graded_at_ms, 2200);
    }
    let before = get(&store, json!({"at_ms":1999}));
    assert!(!before.models["reseller/shared"].contains_key("quality.graded_effort"));
    assert!(before.quality_scores.is_none());
}

#[test]
fn effort_scores_need_a_chat_row_like_ordinary_grades() {
    let (store, _dir) = fixture_in_mode(false, true);
    let append = |at, facts: &[(&str, Value)]| {
        let eras: Vec<_> = facts
            .iter()
            .map(|(key, value)| NewEra {
                source: SourceId::ModelsDev,
                provider_id: "reseller".into(),
                model_id: "judge".into(),
                fact_key: FactKey::from_stored((*key).into()),
                value_json: value.to_string(),
                boundary_at: Timestamp(at),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            })
            .collect();
        store.append_eras(&eras).unwrap();
    };
    append(
        1000,
        &[
            ("existence", json!("present")),
            (
                "capability.reasoning_options",
                json!([{"type":"effort","values":["low","high"]}]),
            ),
        ],
    );
    let call = |name: &str, mut arguments: Value| {
        arguments["model"] = json!("reseller/judge");
        arguments["reason"] = json!("measured");
        arguments["dry_run"] = json!(false);
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap(),
        )
    };
    let effort_grade = json!({"elo":1200,"eq":1000,"effort_grade":"high"});
    call("quality.grade", effort_grade.clone()).unwrap();
    call(
        "quality.grade",
        json!({"elo":1300,"eq":1100,"graded_effort":"low"}),
    )
    .unwrap();
    call(
        "quality.workload",
        json!({"workload":"code","effort_default":"high"}),
    )
    .unwrap();
    let scores = [
        "quality.graded_effort",
        "quality.elo.effort.high",
        "quality.eq.effort.high",
    ];
    let served = |chat: bool| {
        for prefixes in [
            Value::Null,
            json!(["quality.elo.effort.", "workload.code."]),
            json!([
                "quality.eq.effort.high",
                "quality.graded_effort",
                "workload."
            ]),
        ] {
            let read = get(
                &store,
                json!({"provider_id":"reseller","fact_prefixes":prefixes}),
            );
            let facts = &read.models["reseller/judge"];
            assert_eq!(facts["workload.code.effort_default"], "high", "{prefixes}");
            assert_eq!(
                scores.iter().any(|key| facts.contains_key(*key)),
                chat,
                "{prefixes}: {facts:?}"
            );
        }
    };
    served(true);
    append(2000, &[("model.type", json!("decision"))]);
    served(false);
    let error = call("quality.grade", effort_grade).unwrap_err();
    assert_eq!(error.code, "bad_request");
    assert!(error.message.contains("requires chat rows"), "{error:?}");
    // The judgment is still there to take back.
    call("quality.withdraw", json!({"effort_grade":"high"})).unwrap();
}

#[test]
fn chat_scores_reach_the_chat_rows_of_a_key_with_other_rows() {
    let (store, _dir) = fixture_in_mode(true, true);
    let efforts = |effort: &str| json!([{"type":"effort","values":[effort]}]);
    for (provider, model, key, value) in [
        (
            "reseller",
            "shared",
            "capability.reasoning_options",
            efforts("high"),
        ),
        (
            "google",
            "gemini-4-carbon",
            "capability.reasoning_options",
            efforts("low"),
        ),
        ("google", "gemini-4-carbon", "model.type", json!("decision")),
        ("reseller", "own", "model.type", json!("decision")),
    ] {
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: provider.into(),
                model_id: model.into(),
                fact_key: FactKey::from_stored(key.into()),
                value_json: value.to_string(),
                boundary_at: Timestamp(1000),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            }])
            .unwrap();
    }
    let grade = |model: &str, mut arguments: Value| {
        arguments["model"] = json!(model);
        arguments["reason"] = json!("my own test");
        arguments["dry_run"] = json!(false);
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":"quality.grade","arguments":arguments})).unwrap(),
        )
        .map(|response| serde_json::to_value(response).unwrap())
    };
    for scores in [
        json!({"elo":1200,"eq":900}),
        json!({"elo":1300,"eq":1000,"effort_grade":"high"}),
    ] {
        let saved = grade("lab/shared", scores.clone()).unwrap();
        assert_eq!(saved["affected_count"], 1, "{saved}");
        assert_eq!(saved["affected_ids"], json!(["reseller/shared"]));
        // A key without any chat row still can't have these scores.
        let error = grade("reseller/own", scores).unwrap_err();
        assert_eq!(error.code, "bad_request");
        assert!(error.message.contains("requires chat rows"), "{error:?}");
    }
    let models = get(&store, json!({})).models;
    assert_eq!(models["reseller/shared"]["quality.elo"], 1200);
    assert_eq!(models["reseller/shared"]["quality.elo.effort.high"], 1300);
    assert!(!models["google/gemini-4-carbon"]
        .keys()
        .any(|key| key.starts_with("quality.")));

    // Only the decision row offers this effort, so no row would show the score.
    for field in ["graded_effort", "effort_grade"] {
        let error = grade("lab/shared", json!({"elo":1,"eq":1,field:"low"})).unwrap_err();
        assert_eq!(error.code, "bad_request");
        assert!(error.message.contains("is not listed"), "{error:?}");
    }
}

#[test]
fn an_effort_grade_for_the_measured_effort_is_refused_with_the_way_that_works() {
    let (store, dir) = fixture_in_mode(true, true);
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "reseller".into(),
            model_id: "shared".into(),
            fact_key: FactKey::from_stored("capability.reasoning_options".into()),
            value_json: json!([{"type":"effort","values":["low","high"]}]).to_string(),
            boundary_at: Timestamp(1000),
            boundary_kind: BoundaryKind::Seed,
            observation_id: None,
        }])
        .unwrap();
    rusqlite::Connection::open(dir.path().join("quality.db"))
        .unwrap()
        .execute(
            "INSERT INTO quality_grade_era (model,elo,eq,withdrawn,graded_by,reason,recorded_at_ms,graded_effort) \
             VALUES ('lab/shared','1200','900',0,'operator','published',1000,'high')",
            [],
        )
        .unwrap();
    let call = |name: &str, mut arguments: Value| {
        arguments["model"] = json!("lab/shared");
        arguments["reason"] = json!("my own test");
        arguments["dry_run"] = json!(false);
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap(),
        )
    };
    let grade_at = |effort: &str| {
        call(
            "quality.grade",
            json!({"elo":1600,"eq":1500,"effort_grade":effort}),
        )
    };
    let assert_refused = |effort: &str| {
        let error = grade_at(effort).unwrap_err();
        assert_eq!(error.code, "bad_request");
        let command = format!("ck models grade lab/shared --effort {effort} --elo N --eq N");
        assert!(error.message.contains(&command), "{error:?}");
    };
    let served = |fact: &str| {
        get(&store, json!({})).models["reseller/shared"]
            .get(fact)
            .cloned()
    };

    assert_refused("high");
    grade_at("low").unwrap();
    assert_eq!(served("quality.elo.effort.low"), Some(json!(1600)));

    // The person's own grade stands in for the published one, with its effort.
    call(
        "quality.grade",
        json!({"elo":1400,"eq":1300,"graded_effort":"low"}),
    )
    .unwrap();
    assert_refused("low");
    grade_at("high").unwrap();
    assert_eq!(served("quality.elo.effort.high"), Some(json!(1600)));

    // The grade that is out of sight now can still be taken back.
    call("quality.withdraw", json!({"effort_grade":"low"})).unwrap();
}

#[test]
fn workload_minimum_is_served_without_an_offered_effort() {
    let (store, _dir) = fixture_in_mode(true, true);
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "reseller".into(),
            model_id: "shared".into(),
            fact_key: FactKey::from_stored("capability.reasoning_options".into()),
            value_json: json!([{"type":"effort","values":["low","medium"]}]).to_string(),
            boundary_at: Timestamp(1000),
            boundary_kind: BoundaryKind::Seed,
            observation_id: None,
        }])
        .unwrap();
    store
        .append_override_workload(&fusiform_store::WorkloadEffortEra {
            model: "lab/shared".into(),
            workload: "code".into(),
            effort_default: Some("high".into()),
            effort_minimum: Some("high".into()),
            excluded: false,
            recorded_at_ms: 2200,
            reason: "test".into(),
        })
        .unwrap();

    let minimum = "workload.code.effort_minimum";
    for args in [
        json!({}),
        json!({"at_ms": 2200}),
        json!({"at_ms": 2200, "paged": true, "fact_prefixes": ["existence", minimum]}),
    ] {
        let reply = get(&store, args);
        let reseller = &reply.models["reseller/shared"];
        let google = &reply.models["google/gemini-4-carbon"];
        assert!(!google.contains_key("capability.reasoning_options"));
        assert!(!reseller.contains_key("workload.code.effort_default"));
        assert!(!google.contains_key("workload.code.effort_default"));
        assert_eq!(
            [reseller.get(minimum), google.get(minimum)],
            [Some(&json!("high")), Some(&json!("high"))],
        );
        assert!(!reply.models["reseller/own"].contains_key(minimum));
        assert_eq!(reply.quality_scores.unwrap().graded_at_ms, 2200);
        assert!(reply.overrides.iter().any(|entry| entry.fact == minimum
            && entry.local == Some(json!("high"))
            && entry.published.is_none()));
    }
}

#[test]
fn effort_curation_tools_preview_commit_and_withdraw() {
    let (store, _dir) = fixture(true);
    for (model_id, efforts) in [
        ("shared", json!(["high", "low"])),
        ("own", json!(["xhigh"])),
    ] {
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: "reseller".into(),
                model_id: model_id.into(),
                fact_key: FactKey::from_stored("capability.reasoning_options".into()),
                value_json: json!([{"type":"effort","values":efforts}]).to_string(),
                boundary_at: Timestamp(1000),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            }])
            .unwrap();
    }
    let call = |name: &str, arguments: Value| {
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap(),
        )
        .map(|response| serde_json::to_value(response).unwrap())
    };
    let mut version = store.catalog_version().unwrap();
    for (tool, mut input, served) in [
        (
            "quality.grade",
            json!({"elo":1000,"eq":900,"graded_effort":"high"}),
            "quality.graded_effort",
        ),
        (
            "quality.grade",
            json!({"elo":950,"eq":850,"effort_grade":"low"}),
            "quality.elo.effort.low",
        ),
        (
            "quality.workload",
            json!({"workload":"code","effort_default":"high","effort_minimum":"xhigh"}),
            "workload.code.effort_default",
        ),
    ] {
        input["model"] = json!("lab/shared");
        input["reason"] = json!("evaluation");
        assert_eq!(call(tool, input.clone()).unwrap()["dry_run"], true);
        assert_eq!(store.catalog_version().unwrap(), version);
        input["dry_run"] = json!(false);
        assert_eq!(call(tool, input).unwrap()["dry_run"], false);
        let next = store.catalog_version().unwrap();
        assert!(next > version);
        version = next;
        assert!(get(&store, json!({})).models["reseller/shared"].contains_key(served));
    }
    assert_eq!(
        get(&store, json!({})).models["reseller/shared"]["workload.code.effort_minimum"],
        "xhigh",
    );
    for minimum in ["", "XHIGH", "not-an-effort"] {
        let error = call(
            "quality.workload",
            json!({"model":"lab/shared","workload":"code","effort_default":"high","effort_minimum":minimum,"reason":"invalid"}),
        )
        .unwrap_err();
        assert_eq!(error.code, "bad_request");
        assert!(error.message.contains("minimum effort"));
    }
    assert!(call(
        "quality.workload",
        json!({"model":"lab/shared","workload":"code","effort_default":"xhigh","reason":"invalid"})
    )
    .is_err());
    let withdrawn = call("quality.workload", json!({"model":"lab/shared","workload":"code","withdraw":true,"dry_run":false,"reason":"retract"})).unwrap();
    assert_eq!(withdrawn["new"]["withdrawn"], true);
    assert!(!get(&store, json!({})).models["reseller/shared"]
        .contains_key("workload.code.effort_default"));
}

#[test]
fn workload_exclusion_reaches_shared_rows_without_reasoning_options_and_is_dated() {
    let (store, _dir) = fixture(true);
    let call = |action: Value| {
        let mut args = json!({"model":"lab/shared", "workload":"code", "reason":"evaluation"});
        args.as_object_mut()
            .unwrap()
            .extend(action.as_object().unwrap().clone());
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":"quality.workload","arguments":args})).unwrap(),
        )
        .map(|reply| serde_json::to_value(reply).unwrap())
    };
    let key = "workload.code.excluded";
    let query = json!({"fact_prefixes":[key,"existence"]});
    let version = store.catalog_version().unwrap();
    for action in [
        json!({"exclude":true,"effort_default":"high"}),
        json!({"exclude":true,"effort_minimum":"low"}),
        json!({"exclude":true,"withdraw":true}),
    ] {
        assert_eq!(call(action).unwrap_err().code, "bad_request");
    }
    let preview = call(json!({"exclude":true})).unwrap();
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["new"]["excluded"], true);
    assert_eq!(preview["new"]["withdrawn"], false);
    assert_eq!(store.catalog_version().unwrap(), version);
    assert!(get(&store, query.clone()).quality_scores.is_none());

    let committed = call(json!({"exclude":true,"dry_run":false})).unwrap();
    let at = committed["new"]["recorded_at_ms"].as_i64().unwrap();
    for args in [query.clone(), json!({"at_ms":at,"fact_prefixes":[key]})] {
        let reply = get(&store, args);
        for model in ["google/gemini-4-carbon", "reseller/shared"] {
            assert_eq!(reply.models[model][key], true);
        }
        assert_eq!(reply.quality_scores.unwrap().graded_at_ms, at);
    }
    assert!(!get(&store, query.clone()).models["reseller/own"].contains_key(key));
    let before = get(
        &store,
        json!({"at_ms":at-1,"fact_prefixes":[key,"existence"]}),
    );
    assert!(!before.models["reseller/shared"].contains_key(key));
    assert!(before.quality_scores.is_none());

    let withdrawal = call(json!({"withdraw":true,"dry_run":false})).unwrap();
    assert_eq!(withdrawal["current"]["excluded"], true);
    assert_eq!(withdrawal["new"]["withdrawn"], true);
    assert!(withdrawal["new"].get("excluded").is_none());
    assert!(!get(&store, query).models["reseller/shared"].contains_key(key));
}

#[test]
fn decommission_embedded_seed_served_row_count() {
    let dir = crate::test_tempdir();
    let store = super::open_with_curation(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("seed.db").to_string_lossy().into(),
        },
    })
    .unwrap();
    crate::seed::seed_if_empty(&store).unwrap();
    let response = serve_catalog_get_with_limits(&store, b"{}", usize::MAX, usize::MAX).unwrap();
    let marked: Vec<_> = response
        .models
        .iter()
        .filter(|(_, facts)| facts.get("quality.decommissioned") == Some(&json!(true)))
        .collect();
    assert!(marked.len() >= 107);
    assert_eq!(
        response.models["openai/gpt-4.1"]["quality.decommissioned"],
        true
    );
    assert!(marked
        .iter()
        .any(|(id, facts)| id.as_str() != "openai/gpt-4.1"
            && facts.get("model.canonical_id") == Some(&json!("openai/gpt-4.1"))));
    println!(
        "embedded seed: {} served rows carry quality.decommissioned out of {} rows",
        marked.len(),
        response.models.len()
    );
}

#[test]
fn decommission_import_serves_canonical_and_reseller_but_not_unmarked() {
    let (store, _dir) = fixture(true);
    assert_eq!(store.model_marks().unwrap().len(), 107);
    for provider in ["openai", "reseller"] {
        store
            .append_eras(&[
                NewEra {
                    source: SourceId::ModelsDev,
                    provider_id: provider.into(),
                    model_id: "gpt-4.1".into(),
                    fact_key: FactKey::existence(),
                    value_json: json!("present").to_string(),
                    boundary_at: Timestamp(1000),
                    boundary_kind: BoundaryKind::Seed,
                    observation_id: None,
                },
                NewEra {
                    source: SourceId::ModelsDev,
                    provider_id: provider.into(),
                    model_id: "gpt-4.1".into(),
                    fact_key: FactKey::from_stored("model.canonical_id".into()),
                    value_json: json!("openai/gpt-4.1").to_string(),
                    boundary_at: Timestamp(1000),
                    boundary_kind: BoundaryKind::Seed,
                    observation_id: None,
                },
            ])
            .unwrap();
    }
    for query in [
        json!({}),
        json!({"provider_id":"reseller"}),
        json!({"paged":true}),
    ] {
        let response = get(&store, query);
        assert_eq!(
            response.models["reseller/gpt-4.1"]["quality.decommissioned"],
            true
        );
        assert!(!response.models["reseller/shared"].contains_key("quality.decommissioned"));
        assert_eq!(response.quality_scores.unwrap().graded_at_ms, 1794564000000);
    }
    assert_eq!(
        get(&store, json!({})).models["openai/gpt-4.1"]["quality.decommissioned"],
        true
    );
    let past = get(&store, json!({"at_ms":1000}));
    assert!(!past.models["reseller/gpt-4.1"].contains_key("quality.decommissioned"));
    assert!(past.quality_scores.is_none());
    store
        .append_quality_grade(
            "openai/gpt-4.1",
            None,
            Some(&fusiform_store::QualityGrade::Chat {
                elo: serde_json::from_str("1200").unwrap(),
                eq: serde_json::from_str("1300").unwrap(),
            }),
            "evaluation",
            123,
        )
        .unwrap();
    let filtered = get(
        &store,
        json!({"provider_id":"reseller", "model_id":"gpt-4.1", "fact_prefixes":["quality.elo"]}),
    );
    assert!(!filtered.models["reseller/gpt-4.1"].contains_key("quality.decommissioned"));
    assert_eq!(filtered.quality_scores.unwrap().graded_at_ms, 123);
}

#[test]
fn decommission_preview_commit_restore_and_cached_pages() {
    let (store, _dir) = fixture(true);
    let call = |name: &str, arguments: Value| {
        serde_json::to_value(
            serve_tool_call(
                &store,
                &serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap(),
            )
            .unwrap(),
        )
        .unwrap()
    };
    let version = store.catalog_version().unwrap();
    assert_eq!(
        call("quality.marks", json!({}))["marks"]
            .as_array()
            .unwrap()
            .len(),
        107
    );
    let before = WholeCatalogKey::new(
        &store,
        &CatalogGetRequest::default(),
        SourceId::ModelsDev,
        REPLY_FRAME_LIMIT_BYTES,
        read_clock(),
    )
    .unwrap();
    assert!(
        !get(&store, json!({"paged":true})).models["reseller/shared"]
            .contains_key("quality.decommissioned")
    );
    let preview = call(
        "quality.decommission",
        json!({"model":"lab/shared","reason":"retired"}),
    );
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["affected_count"], 3);
    assert_eq!(store.catalog_version().unwrap(), version);
    assert!(store.model_mark_history("lab/shared").unwrap().is_empty());
    assert!(
        !get(&store, json!({})).models["reseller/shared"].contains_key("quality.decommissioned")
    );
    call(
        "quality.decommission",
        json!({"model":"lab/shared","reason":"retired","dry_run":false}),
    );
    assert!(store.catalog_version().unwrap() > version);
    let after = WholeCatalogKey::new(
        &store,
        &CatalogGetRequest::default(),
        SourceId::ModelsDev,
        REPLY_FRAME_LIMIT_BYTES,
        read_clock(),
    )
    .unwrap();
    assert!(before != after);
    for query in [
        json!({}),
        json!({"provider_id":"reseller"}),
        json!({"provider_id":"reseller","model_id":"shared"}),
        json!({"paged":true}),
    ] {
        let response = get(&store, query);
        assert_eq!(
            response.models["reseller/shared"]["quality.decommissioned"],
            true
        );
        assert!(response.quality_scores.is_some());
    }
    assert!(
        !get(&store, json!({"at_ms":1000})).models["reseller/shared"]
            .contains_key("quality.decommissioned")
    );
    assert!(get(&store, json!({"fact_prefixes":["model."]}))
        .quality_scores
        .is_none());
    let marked_version = store.catalog_version().unwrap();
    call(
        "quality.restore",
        json!({"model":"lab/shared","reason":"reinstated"}),
    );
    assert_eq!(store.catalog_version().unwrap(), marked_version);
    assert_eq!(
        get(&store, json!({})).models["reseller/shared"]["quality.decommissioned"],
        true
    );
    call(
        "quality.restore",
        json!({"model":"lab/shared","reason":"reinstated","dry_run":false}),
    );
    assert!(store.catalog_version().unwrap() > marked_version);
    assert!(
        !get(&store, json!({"paged":true})).models["reseller/shared"]
            .contains_key("quality.decommissioned")
    );
    let history = call("quality.marks", json!({"model":"lab/shared"}));
    assert_eq!(history["marks"].as_array().unwrap().len(), 2);
    assert_eq!(history["marks"][0]["decommissioned"], false);
    assert_eq!(history["marks"][1]["decommissioned"], true);
    assert!(!call("quality.marks", json!({}))["marks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["model"] == "lab/shared"));
    call(
        "quality.decommission",
        json!({"model":"reseller/own","reason":"row key","dry_run":false}),
    );
    assert_eq!(
        get(&store, json!({})).models["reseller/own"]["quality.decommissioned"],
        true
    );
    for tool in ["quality.decommission", "quality.restore"] {
        let error = serve_tool_call(&store, &serde_json::to_vec(&json!({"name":tool,"arguments":{"model":"missing/model","reason":"unknown","dry_run":false}})).unwrap()).unwrap_err();
        assert_eq!(error.code, "bad_request");
        let error = serve_tool_call(
            &store,
            &serde_json::to_vec(
                &json!({"name":tool,"arguments":{"model":"lab/shared","reason":"  "}}),
            )
            .unwrap(),
        )
        .unwrap_err();
        assert_eq!(error.code, "bad_request");
    }
}

#[test]
fn quality_grade_commit_refreshes_named_provider_and_cached_pages() {
    let (store, _dir) = fixture(true);
    let status_version = || serve_status(&store, b"{}").unwrap().catalog_version;
    let version_before = status_version();
    let args: Value = serde_json::from_str(
        r#"{"model":"lab/shared","elo":1234.500,"eq":1789,"reason":"new evaluation"}"#,
    )
    .unwrap();
    let call = |name: &str, arguments: Value| {
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap(),
        )
    };
    let preview =
        serde_json::to_value(call("quality.grade", args.clone()).expect("quality.grade previews"))
            .unwrap();
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["affected_count"], 3);
    assert_eq!(
        preview["affected_ids"],
        json!([
            "google/antigravity-gemini-4-carbon",
            "google/gemini-4-carbon",
            "reseller/shared"
        ])
    );
    assert!(preview["current"].is_null());
    assert!(store
        .quality_grade_history("lab/shared")
        .unwrap()
        .is_empty());
    assert_eq!(status_version(), version_before);
    assert!(
        !get(&store, json!({"paged":true})).models["reseller/shared"].contains_key("quality.elo")
    );
    let key_before = WholeCatalogKey::new(
        &store,
        &CatalogGetRequest::default(),
        SourceId::ModelsDev,
        REPLY_FRAME_LIMIT_BYTES,
        read_clock(),
    )
    .unwrap();
    let mut commit = args;
    commit["dry_run"] = json!(false);
    assert_eq!(
        serde_json::to_value(call("quality.grade", commit).unwrap()).unwrap()["dry_run"],
        false
    );
    assert_eq!(
        store
            .local_quality_grade_history("lab/shared")
            .unwrap()
            .len(),
        1
    );
    let version_after_grade = status_version();
    assert!(version_after_grade > version_before);
    let key_after = WholeCatalogKey::new(
        &store,
        &CatalogGetRequest::default(),
        SourceId::ModelsDev,
        REPLY_FRAME_LIMIT_BYTES,
        read_clock(),
    )
    .unwrap();
    assert!(
        key_before != key_after,
        "grade writes must invalidate page-plan and oversized-response caches"
    );
    for query in [
        json!({"provider_id":"reseller","model_id":"shared"}),
        json!({"provider_id":"reseller"}),
        json!({"paged":true}),
    ] {
        let response = get(&store, query);
        assert_eq!(
            response.models["reseller/shared"]["quality.elo"].to_string(),
            "1234.500"
        );
        assert!(response.quality_scores.is_some());
    }
    let withdrawal = json!({"model":"lab/shared","reason":"retracted"});
    assert_eq!(
        serde_json::to_value(call("quality.withdraw", withdrawal).unwrap()).unwrap()["dry_run"],
        true
    );
    assert_eq!(
        store
            .local_quality_grade_history("lab/shared")
            .unwrap()
            .len(),
        1
    );
    assert_eq!(status_version(), version_after_grade);
    call(
        "quality.withdraw",
        json!({"model":"lab/shared","reason":"retracted","dry_run":false}),
    )
    .unwrap();
    assert_eq!(
        store
            .local_quality_grade_history("lab/shared")
            .unwrap()
            .len(),
        2
    );
    assert!(status_version() > version_after_grade);
    assert!(
        !get(&store, json!({"paged":true})).models["reseller/shared"].contains_key("quality.elo")
    );
}

#[test]
fn quality_grade_refuses_unknown_invalid_and_missing_coverage() {
    let (store, _dir) = fixture(true);
    let call = |name: &str, arguments: Value| {
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap(),
        )
    };
    let unknown = call(
        "quality.grade",
        json!({"model":"missing/model","elo":1,"eq":2,"reason":"evaluation","dry_run":false}),
    )
    .unwrap_err();
    assert_eq!(unknown.code, "bad_request");
    assert!(
        unknown.message.contains("missing/model")
            && unknown.message.contains("ck models get --provider missing"),
        "{unknown:?}"
    );
    for token in ["-1", "0", "1e9999", "null", "\"NaN\"", "\"Infinity\""] {
        for field in ["elo", "eq"] {
            let mut arguments =
                json!({"model":"lab/shared","elo":1,"eq":2,"reason":"evaluation","dry_run":false});
            arguments[field] = serde_json::from_str(token).unwrap();
            assert_eq!(
                call("quality.grade", arguments).unwrap_err().code,
                "bad_request",
                "{field}={token}"
            );
        }
    }
    let malformed = br#"{"name":"quality.grade","arguments":{"model":"lab/shared","elo":NaN,"eq":2,"reason":"invalid"}}"#;
    assert_eq!(
        serve_tool_call(&store, malformed).unwrap_err().code,
        "bad_request"
    );
    assert_eq!(
        call(
            "quality.withdraw",
            json!({"model":"lab/shared","reason":"withdraw"})
        )
        .unwrap_err()
        .code,
        "no_coverage"
    );
    assert_eq!(
        call("quality.grades", json!({"model":"lab/shared"}))
            .unwrap_err()
            .code,
        "no_coverage"
    );
    assert!(store
        .quality_grade_history("lab/shared")
        .unwrap()
        .is_empty());
    assert!(store
        .quality_grade_history("missing/model")
        .unwrap()
        .is_empty());
}

#[test]
fn quality_grades_lists_current_or_newest_first_history_and_response_dates() {
    let (store, _dir) = fixture(true);
    seed_grades(&store);
    let grade = fusiform_store::QualityGrade::Chat {
        elo: serde_json::from_str("1400.000").unwrap(),
        eq: serde_json::from_str("1600").unwrap(),
    };
    store
        .append_quality_grade("reseller/own", None, Some(&grade), "re-evaluation", 456)
        .unwrap();
    assert_eq!(
        get(&store, json!({"provider_id":"reseller"}))
            .quality_scores
            .unwrap()
            .graded_at_ms,
        456
    );
    assert_eq!(
        get(
            &store,
            json!({"provider_id":"reseller","model_id":"shared"})
        )
        .quality_scores
        .unwrap()
        .graded_at_ms,
        123
    );
    let response = quality::grades(&store, b"{}").unwrap();
    assert_eq!(response.grades.len(), 4);
    let history = quality::grades(&store, br#"{"model":"reseller/own"}"#).unwrap();
    assert_eq!(history.grades.len(), 2);
    assert_eq!(history.grades[0].reason, "re-evaluation");
    assert_eq!(
        history.grades[0].elo.as_ref().unwrap().to_string(),
        "1400.000"
    );
    store
        .append_quality_grade("reseller/own", None, None, "withdrawn", 789)
        .unwrap();
    let history = quality::grades(&store, br#"{"model":"reseller/own"}"#).unwrap();
    assert!(history.grades[0].withdrawn);
    assert!(history.grades[0].elo.is_none() && history.grades[0].eq.is_none());
    assert_eq!(quality::grades(&store, b"{}").unwrap().grades.len(), 3);
    assert_eq!(
        get(&store, json!({"provider_id":"reseller"}))
            .quality_scores
            .unwrap()
            .graded_at_ms,
        123
    );
}

#[test]
fn store_mode_marks_list_and_history_follow_local_decommission() {
    let (store, dir) = fixture_in_mode(false, true);
    let db = rusqlite::Connection::open(dir.path().join("quality.db")).unwrap();
    db.execute(
        "INSERT INTO model_mark_era (model, decommissioned, marked_by, reason, recorded_at_ms)
         VALUES ('reseller/shared', 1, 'operator', 'published fixture', 1000)",
        [],
    )
    .unwrap();
    let call = |name, arguments| {
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name": name, "arguments": arguments})).unwrap(),
        )
        .unwrap()
    };
    let list = |arguments| {
        let ToolResponse::QualityMarks(response) = call("quality.marks", arguments) else {
            panic!("expected marks response");
        };
        response.marks
    };
    let model = "reseller/own";
    call(
        "quality.decommission",
        json!({"model": model, "reason": "retired", "dry_run": false}),
    );
    assert_eq!(
        get(&store, json!({})).models[model]["quality.decommissioned"],
        true
    );
    let listed = list(json!({}));
    let local = listed
        .iter()
        .find(|row| row.model == model)
        .expect("committed local decommission missing from quality.marks");
    assert_eq!(local.marked_by, "user");
    assert_eq!(list(json!({"model": model})), vec![local.clone()]);

    for key in [model, "reseller/shared"] {
        call(
            "quality.restore",
            json!({"model": key, "reason": "restored", "dry_run": false}),
        );
        assert!(!get(&store, json!({})).models[key].contains_key("quality.decommissioned"));
        assert!(!list(json!({})).iter().any(|row| row.model == key));
        let history = list(json!({"model": key}));
        assert_eq!(history.len(), 2);
        assert!(!history[0].decommissioned);
        assert_eq!(history[0].marked_by, "user");
        assert!(history[1].decommissioned);
    }
}

#[test]
fn a_local_mark_can_be_withdrawn_after_its_last_row_is_gone() {
    let (store, _dir) = fixture_in_mode(false, true);
    let model = "reseller/own";
    let call = |withdraw: bool| {
        let arguments =
            json!({"model":model,"reason":"fixture","withdraw":withdraw,"dry_run":false});
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":"quality.decommission","arguments":arguments}))
                .unwrap(),
        )
        .map(|response| serde_json::to_value(response).unwrap())
    };
    call(false).unwrap();
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "reseller".into(),
            model_id: "own".into(),
            fact_key: FactKey::existence(),
            value_json: json!("absent").to_string(),
            boundary_at: Timestamp(2000),
            boundary_kind: BoundaryKind::Seed,
            observation_id: None,
        }])
        .unwrap();
    assert!(!get(&store, json!({})).models.contains_key(model));
    assert_eq!(call(false).unwrap_err().code, "bad_request");

    let withdrawn = call(true).unwrap();
    assert_eq!(withdrawn["affected_count"], 0);
    assert_eq!(withdrawn["new"]["decommissioned"], false);
    assert!(store.local_overrides_at(None).unwrap().marks.is_empty());
    assert_eq!(call(true).unwrap_err().code, "no_coverage");
}

#[test]
fn quality_grade_prefix_is_binary_in_both_inputs() {
    let (store, dir) = fixture_in_mode(false, true);
    let db = rusqlite::Connection::open(dir.path().join("quality.db")).unwrap();
    let insert = |table: &str, model: &str, elo: &str| {
        db.execute(
            &format!("INSERT INTO {table} (model, elo, eq, withdrawn, graded_by, reason, recorded_at_ms) \
                      VALUES (?1, ?2, '42', 0, 'operator', 'fixture', 1000)"),
            [model, elo],
        ).unwrap();
    };
    let tables = [
        ("quality_grade_era", "published"),
        ("override_grade_era", "local"),
    ];
    let stems = [
        "Case/%_[",
        "case/%_[",
        "Case/xx[",
        "nul\0x",
        "nul\0y",
        "\u{d7ff}",
        "\u{e000}",
        "\u{10ffff}",
    ];
    let mut keys = Vec::new();
    for (table, suffix) in tables {
        for stem in stems {
            let key = format!("{stem}/{suffix}");
            insert(table, &key, "21");
            keys.push(key);
        }
    }
    keys.sort();
    let read = |prefix| {
        let body = serde_json::to_vec(&json!({"prefix":prefix})).unwrap();
        super::quality::grades(&store, &body)
            .unwrap()
            .grades
            .into_iter()
            .map(|row| row.model)
            .collect::<Vec<_>>()
    };
    for prefix in ["", "Case/%_[", "nul\0x", "\u{d7ff}", "\u{10ffff}"] {
        assert_eq!(
            read(prefix),
            keys.iter()
                .filter(|key| key.starts_with(prefix))
                .cloned()
                .collect::<Vec<_>>()
        );
    }

    // The SQL restriction must run before either table's rows are decoded.
    for (table, _) in tables {
        insert(table, "unrelated/bad-number", "not a number");
    }
    assert_eq!(read("Case/%_["), ["Case/%_[/local", "Case/%_[/published"]);
}

#[test]
fn store_mode_grade_refresh_and_history_follow_local_writes() {
    let (store, dir) = fixture_in_mode(false, true);
    let db = rusqlite::Connection::open(dir.path().join("quality.db")).unwrap();
    let model = "local:fixture/stt";
    let call = |name, arguments| {
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name": name, "arguments": arguments})).unwrap(),
        )
        .unwrap()
    };
    let list = |args| {
        let ToolResponse::QualityGrades(response) = call("quality.grades", args) else {
            panic!("expected grades response");
        };
        response.grades
    };
    let refresh = || list(json!({"prefix": "local:"}));
    let history = || list(json!({"model": model}));
    let ToolResponse::QualityWrite(write) = call(
        "quality.grade",
        json!({"model": model, "kind": "transcription", "grade": 42,
               "reason": "local fixture", "dry_run": false}),
    ) else {
        panic!("expected write response");
    };
    assert!(!write.dry_run);
    assert_eq!(store.local_overrides_at(None).unwrap().grades.len(), 1);
    let rows = refresh();
    assert_eq!(rows.len(), 1, "committed active grade missing from refresh");
    assert_eq!(rows[0], write.new);
    assert_eq!(history(), vec![write.new.clone()]);

    // Add published grades for the same key and for a different kind. Only
    // the matching kind should be shadowed by the local grade.
    for (kind, grade) in [("transcription", "21"), ("speech", "23")] {
        db.execute(
            "INSERT INTO quality_grade_era (model, kind, grade, withdrawn, graded_by, reason, recorded_at_ms) \
             VALUES (?1, ?2, ?3, 0, 'operator', 'published fixture', 1000)",
            rusqlite::params![model, kind, grade],
        )
        .unwrap();
    }
    let rows = refresh();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].grade, Some(23.into()));
    assert_eq!(rows[1], write.new);
    assert!(list(json!({"prefix": "local:other/"})).is_empty());
    let ToolResponse::QualityWrite(withdraw) = call(
        "quality.withdraw",
        json!({"model": model, "kind": "transcription", "reason": "withdraw fixture",
               "dry_run": false}),
    ) else {
        panic!("expected withdrawal response");
    };
    assert!(withdraw.new.withdrawn);
    let rows = refresh();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].grade, Some(21.into()));
    let rows = history();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[..2], [withdraw.new, write.new]);
    assert!(rows[2..].iter().all(|row| row.graded_by == "operator"));
}

const GRADES: &str = r#"{"graded_by":"operator","graded_at_ms":123,"purpose":"routing","rows":[
    {"model":"lab/shared","elo":1284,"eq":1599.8},
    {"model":"reseller/own","elo":1000.00,"eq":900.00},
    {"model":"reseller/shared","elo":99,"eq":99},
    {"model":"google/antigravity-gemini-4-carbon","elo":99,"eq":99}
]}"#;

#[test]
fn quality_grade_media_roundtrip_history_and_dimension_refusals() {
    let (store, _dir) = fixture(true);
    for (model, canonical) in [("transcribe", Some("lab/transcribe")), ("own-audio", None)] {
        let mut facts = vec![
            ("existence", json!("present")),
            ("model.type", json!("transcription")),
            ("capability.input_modalities", json!(["audio"])),
        ];
        if let Some(canonical) = canonical {
            facts.push(("model.canonical_id", json!(canonical)));
        }
        store
            .append_eras(
                &facts
                    .into_iter()
                    .map(|(key, value)| NewEra {
                        source: SourceId::ModelsDev,
                        provider_id: "reseller".into(),
                        model_id: model.into(),
                        fact_key: FactKey::from_stored(key.into()),
                        value_json: value.to_string(),
                        boundary_at: Timestamp(1000),
                        boundary_kind: BoundaryKind::Seed,
                        observation_id: None,
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap();
    }
    let call = |name: &str, arguments: Value| {
        serve_tool_call(
            &store,
            &serde_json::to_vec(&json!({"name":name,"arguments":arguments})).unwrap(),
        )
    };
    let args: Value = serde_json::from_str(
        r#"{"model":"lab/transcribe","kind":"transcription","grade":87.500,"reason":"evaluation"}"#,
    )
    .unwrap();
    let before = store.catalog_version().unwrap();
    let preview = serde_json::to_value(call("quality.grade", args.clone()).unwrap()).unwrap();
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["new"]["grade"].to_string(), "87.500");
    assert_eq!(preview["affected_ids"], json!(["reseller/transcribe"]));
    assert_eq!(store.catalog_version().unwrap(), before);
    assert!(store
        .quality_grade_history("lab/transcribe")
        .unwrap()
        .is_empty());
    let mut commit = args;
    commit["dry_run"] = json!(false);
    call("quality.grade", commit.clone()).unwrap();
    assert!(store.catalog_version().unwrap() > before);
    for query in [
        json!({}),
        json!({"provider_id":"reseller"}),
        json!({"provider_id":"reseller","model_id":"transcribe"}),
        json!({"paged":true}),
    ] {
        let response = get(&store, query);
        let facts = &response.models["reseller/transcribe"];
        assert_eq!(facts["quality.grade.transcription"].to_string(), "87.500");
        assert!(!facts.contains_key("quality.elo") && !facts.contains_key("quality.eq"));
        assert!(response.quality_scores.is_some());
    }
    let past = get(&store, json!({"at_ms":1000}));
    assert!(!past.models["reseller/transcribe"].contains_key("quality.grade.transcription"));
    assert!(past.quality_scores.is_none());
    let recorded = store.local_quality_grade_history("lab/transcribe").unwrap()[0].recorded_at_ms;
    let dated = get(&store, json!({"at_ms":recorded}));
    assert_eq!(
        dated.models["reseller/transcribe"]["quality.grade.transcription"].to_string(),
        "87.500"
    );
    assert_eq!(dated.quality_scores.unwrap().graded_at_ms, recorded);
    let filtered = get(&store, json!({"fact_prefixes":["model."]}));
    assert!(filtered.quality_scores.is_none());
    call(
        "quality.grade",
        json!({"model":"reseller/own-audio","kind":"transcription","grade":12,"reason":"own key","dry_run":false}),
    )
    .unwrap();
    assert_eq!(
        get(&store, json!({})).models["reseller/own-audio"]["quality.grade.transcription"],
        12
    );
    for arguments in [
        json!({"model":"lab/shared","grade":1,"reason":"wrong kind"}),
        json!({"model":"lab/transcribe","elo":1,"eq":2,"reason":"wrong kind"}),
        json!({"model":"lab/transcribe","elo":1,"reason":"wrong kind"}),
        json!({"model":"lab/transcribe","grade":1,"elo":2,"eq":3,"reason":"mixed"}),
    ] {
        let error = call("quality.grade", arguments).unwrap_err();
        assert_eq!(error.code, "bad_request");
        assert!(error.message.contains("kind"), "{}", error.message);
    }
    let unknown = call(
        "quality.grade",
        json!({"model":"missing/media","kind":"transcription","grade":1,"reason":"unknown"}),
    )
    .unwrap_err();
    assert_eq!(unknown.code, "bad_request");
    assert!(
        unknown.message.contains("Model Catalog doesn't know model")
            && unknown.message.contains("missing/media"),
        "{unknown:?}"
    );
    for token in ["0", "-1", "1e9999", "null", "\"NaN\""] {
        commit["grade"] = serde_json::from_str(token).unwrap();
        assert_eq!(
            call("quality.grade", commit.clone()).unwrap_err().code,
            "bad_request"
        );
    }
    call(
        "quality.withdraw",
        json!({"model":"lab/transcribe","kind":"transcription","reason":"withdrawn","dry_run":false}),
    )
    .unwrap();
    assert!(!get(&store, json!({})).models["reseller/transcribe"]
        .contains_key("quality.grade.transcription"));
    call(
        "quality.grade",
        json!({"model":"lab/transcribe","kind":"transcription","grade":99,"reason":"regraded","dry_run":false}),
    )
    .unwrap();
    let history =
        serde_json::to_value(call("quality.grades", json!({"model":"lab/transcribe"})).unwrap())
            .unwrap();
    assert_eq!(history["grades"].as_array().unwrap().len(), 3);
    assert_eq!(history["grades"][0]["grade"], 99);
    assert_eq!(history["grades"][1]["withdrawn"], true);
    assert_eq!(history["grades"][2]["grade"].to_string(), "87.500");
}

fn fixture(canonical: bool) -> (CatalogStore, tempfile::TempDir) {
    fixture_in_mode(canonical, false)
}

fn fixture_in_mode(canonical: bool, store_mode: bool) -> (CatalogStore, tempfile::TempDir) {
    let dir = crate::test_tempdir();
    let descriptor = StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("quality.db").to_string_lossy().into(),
        },
    };
    let store = if store_mode {
        CatalogStore::open_for_store(&descriptor)
    } else {
        super::open_with_curation(&descriptor)
    }
    .unwrap();
    // Remove the bundled published grades; these tests supply their own judgments.
    if !store_mode {
        rusqlite::Connection::open(store.path())
            .unwrap()
            .execute("DELETE FROM quality_grade_era", [])
            .unwrap();
    }
    for (provider, model, has_canonical) in [
        ("reseller", "shared", canonical),
        ("reseller", "own", false),
        ("google", "gemini-4-carbon", canonical),
    ] {
        let mut facts = vec![
            ("existence", json!("present")),
            ("rate.input", json!({"state":"stated_zero"})),
        ];
        if has_canonical {
            facts.push(("model.canonical_id", json!("lab/shared")));
        }
        let eras: Vec<_> = facts
            .into_iter()
            .map(|(key, value)| NewEra {
                source: SourceId::ModelsDev,
                provider_id: provider.into(),
                model_id: model.into(),
                fact_key: FactKey::from_stored(key.into()),
                value_json: value.to_string(),
                boundary_at: Timestamp(1000),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            })
            .collect();
        store.append_eras(&eras).unwrap();
    }
    (store, dir)
}

fn get(store: &CatalogStore, args: Value) -> CatalogGetResponse {
    serve_catalog_get(store, &serde_json::to_vec(&args).unwrap()).unwrap()
}

fn seed_grades(store: &CatalogStore) {
    let doc: Value = serde_json::from_str(GRADES).unwrap();
    for row in doc["rows"].as_array().unwrap() {
        let grade = fusiform_store::QualityGrade::Chat {
            elo: row["elo"].as_number().unwrap().clone(),
            eq: row["eq"].as_number().unwrap().clone(),
        };
        store
            .append_quality_grade(
                row["model"].as_str().unwrap(),
                None,
                Some(&grade),
                "fixture",
                123,
            )
            .unwrap();
    }
}

#[test]
fn quality_scores_join_served_identity_without_upstream_eras() {
    let (store, _dir) = fixture(true);
    seed_grades(&store);
    let eras = store.era_count(SourceId::ModelsDev).unwrap();
    let version = store.catalog_version().unwrap();
    for args in [
        json!({}),
        json!({"provider_id":"reseller"}),
        json!({"provider_id":"reseller","model_id":"shared"}),
        json!({"paged":true}),
    ] {
        let response = get(&store, args);
        let facts = &response.models["reseller/shared"];
        assert_eq!(facts["quality.elo"].to_string(), "1284");
        assert_eq!(facts["quality.eq"].to_string(), "1599.8");
        let disclosure = response.quality_scores.unwrap();
        assert_eq!(disclosure.graded_by, "operator");
        assert_eq!(disclosure.graded_at_ms, 123);
    }
    let response = get(&store, json!({"provider_id":"reseller","model_id":"own"}));
    assert_eq!(
        response.models["reseller/own"]["quality.elo"].to_string(),
        "1000.00"
    );
    assert_eq!(
        response.models["reseller/own"]["quality.eq"].to_string(),
        "900.00"
    );
    assert_eq!(store.era_count(SourceId::ModelsDev).unwrap(), eras);
    assert_eq!(store.catalog_version().unwrap(), version);
    let (stored, _) = store
        .read_model(SourceId::ModelsDev, "reseller", "shared", None)
        .unwrap();
    assert!(!stored
        .unwrap()
        .facts
        .keys()
        .any(|key| key.as_str().starts_with("quality.")));
}

#[test]
fn models_dev_dated_reads_apply_grades_and_marks_as_of_the_instant() {
    let (store, _dir) = fixture(true);
    let at = 2_000;
    let grade = fusiform_store::QualityGrade::Chat {
        elo: 1200.into(),
        eq: 1300.into(),
    };
    store
        .append_quality_grade("reseller/own", None, Some(&grade), "fixture", at)
        .unwrap();
    store
        .append_override_mark("reseller/own", Some(true), "fixture", at)
        .unwrap();

    for query in [
        json!({}),
        json!({"provider_id":"reseller","model_id":"own"}),
        json!({"paged":true}),
    ] {
        let mut args = query;
        args["at_ms"] = json!(at - 1);
        let before = get(&store, args.clone());
        assert!(before.quality_scores.is_none());
        assert!(!before.models["reseller/own"].contains_key("quality.elo"));
        assert!(!before.models["reseller/own"].contains_key("quality.decommissioned"));

        args["at_ms"] = json!(at);
        let after = get(&store, args);
        assert_eq!(after.models["reseller/own"]["quality.elo"], 1200);
        assert_eq!(after.models["reseller/own"]["quality.eq"], 1300);
        assert_eq!(after.models["reseller/own"]["quality.decommissioned"], true);
        assert_eq!(after.quality_scores.unwrap().graded_at_ms, at);
    }
}

#[test]
fn quality_scores_obey_fact_filters() {
    let (store, _dir) = fixture(true);
    seed_grades(&store);
    for args in [
        json!({"fact_prefixes":["rate."]}),
        json!({"fact_prefixes":[]}),
        json!({"at_ms":1000,"fact_prefixes":["rate."]}),
    ] {
        let response = get(&store, args);
        assert!(response.quality_scores.is_none());
        assert!(response
            .models
            .values()
            .all(|facts| !facts.keys().any(|key| key.starts_with("quality."))));
    }
    for prefixes in [json!(["quality."]), json!(["quality.elo"])] {
        let response = get(&store, json!({"fact_prefixes":prefixes}));
        assert_eq!(
            response.models["reseller/own"]["quality.elo"].to_string(),
            "1000.00"
        );
        assert_eq!(
            response.models["reseller/shared"]["quality.elo"].to_string(),
            "1284"
        );
        assert!(response
            .models
            .values()
            .all(|facts| facts.keys().all(|key| key.starts_with("quality."))));
        assert!(response.quality_scores.is_some());
    }
}

#[test]
fn quality_scores_empty_table_serves_no_facts_or_disclosure() {
    let (store, _dir) = fixture(true);
    let response = get(&store, json!({}));
    assert!(response.quality_scores.is_none());
    assert!(response
        .models
        .values()
        .all(|facts| !facts.keys().any(|key| key.starts_with("quality."))));
    assert!(serde_json::to_value(response)
        .unwrap()
        .get("quality_scores")
        .is_none());
    let filtered = get(&store, json!({"fact_prefixes":["quality."]}));
    assert!(filtered.models.is_empty());
    assert!(filtered.curated.is_empty());
    assert!(filtered.aliased.is_empty());
    assert!(filtered.quality_scores.is_none());
}

#[test]
fn quality_scores_aliases_require_canonical_identity_and_planes_match_plain_reads() {
    for canonical in [true, false] {
        let (store, _dir) = fixture(canonical);
        crate::billing_planes::record_test_antigravity(&store);
        seed_grades(&store);
        for auth in [Value::Null, json!("antigravity")] {
            let response = get(
                &store,
                json!({"provider_id":"google","model_id":"antigravity-gemini-4-carbon","auth_method":auth,"fact_prefixes":["quality."]}),
            );
            let facts = &response.models["google/antigravity-gemini-4-carbon"];
            if canonical {
                assert_eq!(facts["quality.elo"].to_string(), "1284");
                assert!(response.quality_scores.is_some());
            } else {
                assert!(facts.is_empty());
                assert!(response.quality_scores.is_none());
            }
        }
    }
}

#[test]
fn quality_scores_pages_without_graded_rows_omit_disclosure() {
    let (store, _dir) = fixture(false);
    seed_grades(&store);
    let mut response = get(&store, json!({}));
    scope_page(
        &mut response,
        &BTreeSet::from(["google".into(), "reseller".into()]),
    );
    let first = page_catalog(response.clone(), None, 1, false).unwrap();
    assert!(first.models.keys().all(|key| key.starts_with("google/")));
    assert!(first.quality_scores.is_none());
    let cursor = parse_page_token(first.next_page_token.as_deref().unwrap()).unwrap();
    let second = page_catalog(response.clone(), Some(&cursor), 1, false).unwrap();
    assert!(second.models.contains_key("reseller/own"));
    assert!(second.quality_scores.is_some());
    scope_page(&mut response, &BTreeSet::from(["missing".into()]));
    assert!(response.quality_scores.is_none());
}

#[test]
fn quality_scores_page_estimate_charges_each_task_disclosure_once() {
    for kind in [
        "transcription",
        "speech",
        "image",
        "video",
        "search",
        "decision",
    ] {
        let rows = ProviderRows {
            models: BTreeMap::from([(
                "test/model".into(),
                BTreeMap::from([(format!("quality.grade.{kind}"), json!(80))]),
            )]),
            ..Default::default()
        };
        let disclosure = QualityContribution {
            graded_at_ms: -100,
            bytes: 73,
        };
        let contribution = rows.contribution(Some(disclosure)).unwrap();
        let estimate = || {
            PageEstimate::default()
                .with_provider(&contribution)
                .unwrap()
        };
        assert_eq!(
            estimate().quality.unwrap().graded_at_ms,
            disclosure.graded_at_ms,
            "{kind} must charge attribution"
        );
        assert_eq!(estimate().bytes, contribution.bytes + 73);
        let twice = estimate().with_provider(&contribution).unwrap();
        assert_eq!(
            twice.bytes,
            contribution.bytes * 2 + 74,
            "the second provider adds its separator, not a second attribution"
        );

        let newer = rows
            .contribution(Some(QualityContribution {
                graded_at_ms: 1,
                bytes: 70,
            }))
            .unwrap();
        let twice_with_newer = estimate().with_provider(&newer).unwrap();
        assert_eq!(twice_with_newer.quality.unwrap().graded_at_ms, 1);
        assert_eq!(
            twice_with_newer.bytes,
            contribution.bytes * 2 + 71,
            "replace the older disclosure even when the newer timestamp is shorter"
        );
    }
}
