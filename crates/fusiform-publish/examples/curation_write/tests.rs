use std::{
    io::{BufRead as _, BufReader},
    net::TcpListener,
    num::NonZeroU64,
    path::Path,
};

use fusiform_release::{
    Change, ChangeOp, CurationSet, Head, HeadBody, Release, ReleaseEnvelope, ReleaseFormat,
    SigningKey, Snapshot, State, sign_envelope, sign_head, state_hash, upstream_state_hash,
};
use serde_json::json;

use super::*;

const KID: &str = "test-key";
const PUBLIC_KEY: &str = "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo";

fn fake_store(tamper_release: bool) -> String {
    fake_store_with(tamper_release, |_| ())
}

/// A store whose first release also carries what `edit` adds.
fn fake_store_with(tamper_release: bool, edit: impl FnOnce(&mut State)) -> String {
    // RFC 8032 test vector; this key has no authority outside the fake store.
    let signing = SigningKey::from_bytes(&[
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ]);
    let curation_set: CurationSet = serde_json::from_value(json!({
        "version": 1, "approved_at_ms": null, "approved_drafts": [], "grades": {},
        "effort_grades": {}, "kind_grades": {"local:workbench/transcriber":{"transcription":1200}},
        "workload_efforts": {}, "decommissioned": {},
        "vendor_facts": {},
    }))
    .unwrap();
    let options = json!([{"type":"effort","values":["low","high"]}]);
    let mut state = State {
        upstream: serde_json::from_value(json!({"google":{"provider":{},"models":{
            "neon":{"capability.reasoning_options":options}
        }}}))
        .unwrap(),
        curation_set,
    };
    edit(&mut state);
    let first_facts = state.upstream.iter().flat_map(|(provider, row)| {
        row.models.iter().flat_map(move |(model, facts)| {
            facts.iter().map(move |(fact, value)| ChangeOp::Set {
                provider: provider.clone(),
                model: model.clone(),
                fact: fact.clone(),
                value: value.clone(),
            })
        })
    });
    let first_facts = first_facts.collect();
    let sign_release = |state: &State, change: Change| {
        let n = state.curation_set.version;
        let upstream_hash = upstream_state_hash(&state.upstream);
        let curation_hash = state.curation_set.curation_hash();
        let envelope = ReleaseEnvelope {
            format: ReleaseFormat::V1,
            release: n,
            parent: (n > 1).then_some(n - 1),
            published_at_ms: 100 + i64::try_from(n).unwrap(),
            upstream_observed_at_ms: 100,
            upstream_hash,
            curation_version: n,
            curation_hash,
            state_hash: state_hash(curation_hash, upstream_hash),
            change_hash: change.change_hash(),
        };
        Release {
            signatures: sign_envelope(&envelope, KID, &signing).unwrap(),
            envelope,
            change,
        }
    };
    let first = sign_release(
        &state,
        Change {
            upstream: first_facts,
            curation_set: Some(state.curation_set.clone()),
        },
    );
    let snapshot = Snapshot {
        envelope: first.envelope.clone(),
        signatures: first.signatures.clone(),
        state: state.clone(),
        history_attestation: None,
    };
    state.curation_set.version += 1;
    state
        .curation_set
        .vendor_facts
        .entry("model-aliases".into())
        .or_insert_with(|| json!({"aliases":[]}));
    state.curation_set.grades.insert(
        "google/neon".into(),
        serde_json::from_value(json!({"elo":2100,"eq":2000,"graded_effort":"high"})).unwrap(),
    );
    state.curation_set.decommissioned.insert(
        "google/neon".into(),
        fusiform_release::Decommissioned {
            reason: "test case".into(),
        },
    );
    let mut latest = sign_release(
        &state,
        Change {
            upstream: Vec::new(),
            curation_set: Some(state.curation_set.clone()),
        },
    );
    let head = HeadBody {
        release: NonZeroU64::new(2).unwrap(),
        latest_snapshot: 1,
        state_hash: latest.envelope.state_hash,
        published_at_ms: latest.envelope.published_at_ms,
    };
    let head = Head {
        signatures: sign_head(&head, KID, &signing).unwrap(),
        head,
    };
    if tamper_release {
        latest
            .change
            .curation_set
            .as_mut()
            .unwrap()
            .vendor_facts
            .clear();
    }
    let routes = BTreeMap::from([
        ("/v1/head", json(head)),
        ("/v1/snapshots/1", json(snapshot)),
        ("/v1/releases/1", json(first)),
        ("/v1/releases/2", json(latest)),
    ]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().take(routes.len()) {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut parts = request.split_ascii_whitespace();
            assert_eq!(parts.next(), Some("GET"));
            let body = &routes[parts.next().unwrap()];
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    url
}

async fn invoke(url: &str, out: &Path, command: &[&str]) -> Result<()> {
    run([
        "--url",
        url,
        "--key-id",
        KID,
        "--public-key",
        PUBLIC_KEY,
        "--out",
        out.to_str().unwrap(),
    ]
    .into_iter()
    .chain(command.iter().copied())
    .map(str::to_owned))
    .await
}

async fn vendor(url: &str, dir: &Path, file: &str) -> Result<()> {
    vendor_document(url, dir, "model-aliases", file).await
}

async fn vendor_document(url: &str, dir: &Path, document: &str, file: &str) -> Result<()> {
    let input = dir.join("document.json");
    fs::write(&input, file).unwrap();
    invoke(
        url,
        dir,
        &[
            "vendor",
            document,
            "--file",
            input.to_str().unwrap(),
            "--note",
            "test note",
            "--source",
            "https://example.test/source",
            "--review-by",
            "2027-01-18",
        ],
    )
    .await
}

fn alias_file(model: &str) -> String {
    format!(
        r#"{{"aliases":[{{"provider_id":"google","model_id":"antigravity-neon","target":{{"provider_id":"google","model_id":"{model}"}},"basis":"test row","source_ref":"test source","established_at_ms":1,"review_by_ms":2}}]}}"#
    )
}

#[tokio::test]
async fn rejects_alias_target_absent_from_verified_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let error = vendor(&fake_store(false), dir.path(), &alias_file("not-here"))
        .await
        .unwrap_err();
    assert!(
        error.contains("targets google/not-here, absent from verified upstream"),
        "{error}"
    );
    assert!(!dir.path().join("request.json").exists());
}

#[tokio::test]
async fn valid_alias_produces_exact_request() {
    let dir = tempfile::tempdir().unwrap();
    let file = alias_file("neon");
    vendor(&fake_store(false), dir.path(), &file).await.unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("request.json")).unwrap(),
        format!(
            r#"{{"value":{file},"note":"test note","source":"https://example.test/source","review_by":"2027-01-18"}}"#,
        )
    );
}

#[tokio::test]
async fn vendor_numbers_keep_their_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let file = " \n{ \"aliases\": [], \"metadata\": [1E-09,1.2300,18446744073709551617] }\n";
    vendor(&fake_store(false), dir.path(), file).await.unwrap();
    let body = fs::read_to_string(dir.path().join("request.json")).unwrap();
    assert!(
        body.starts_with(&format!(r#"{{"value":{file},"note":"#)),
        "{body}"
    );
}

#[tokio::test]
async fn refuses_byte_identical_vendor_document_from_latest_curation() {
    let dir = tempfile::tempdir().unwrap();
    let error = vendor(&fake_store(false), dir.path(), r#"{"aliases":[]}"#)
        .await
        .unwrap_err();
    assert!(error.contains("byte-identical"), "{error}");
    assert!(!dir.path().join("request.json").exists());
}

#[tokio::test]
async fn rejects_tampered_later_release_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let error = vendor(&fake_store(true), dir.path(), &alias_file("neon"))
        .await
        .unwrap_err();
    assert!(error.contains("change_hash does not match"), "{error}");
    assert!(!dir.path().join("request.json").exists());
}

fn plan_file(boundary_at_ms: i64) -> String {
    json(json!({"cells":[{
        "provider_id":"google", "tier":"pro", "name":"Pro", "boundary_at_ms":boundary_at_ms,
        "price":{"minor_units":2000,"exponent":2,"currency":"USD","period":"month"},
        "source_ref":"https://example.test/prices", "established_by":"fixture",
        "established_at_ms":1000, "review_by_ms":2000,
    }]}))
}

#[tokio::test]
async fn refuses_a_plan_price_before_the_day_it_takes_effect() {
    const FAR_FUTURE: i64 = 4_000_000_000_000;
    let dir = tempfile::tempdir().unwrap();
    let file = plan_file(FAR_FUTURE);
    let error = vendor_document(&fake_store(false), dir.path(), "plan-prices", &file)
        .await
        .unwrap_err();
    assert!(
        error.contains("google/pro") && error.contains("on the day it takes effect"),
        "{error}"
    );
    assert!(!dir.path().join("request.json").exists());

    // A signed document that already has one must not stop other changes.
    let signed = fake_store_with(false, |state| {
        state
            .curation_set
            .vendor_facts
            .insert("plan-prices".into(), serde_json::from_str(&file).unwrap());
    });
    vendor(&signed, dir.path(), &alias_file("neon"))
        .await
        .unwrap();
    fs::remove_file(dir.path().join("request.json")).unwrap();
    let file = plan_file(1000);
    vendor_document(&fake_store(false), dir.path(), "plan-prices", &file)
        .await
        .unwrap();
    assert!(dir.path().join("request.json").exists());
}

#[tokio::test]
async fn a_signed_refusal_with_a_limit_does_not_stop_other_drafts() {
    let mut plan: serde_json::Value = serde_json::from_str(&plan_file(1000)).unwrap();
    let cell = &mut plan["cells"][0];
    cell["price"] = json!(null);
    cell["refusal_reason"] = json!("Synthetic refusal");
    cell["concurrency"] = json!({
        "limit":3, "scope":"account", "source_ref":"https://example.test/limits",
        "quote":"Synthetic limit", "established_at_ms":1000, "review_by_ms":2000,
    });
    let dir = tempfile::tempdir().unwrap();
    let file = plan.to_string();
    let error = vendor_document(&fake_store(false), dir.path(), "plan-prices", &file)
        .await
        .unwrap_err();
    assert!(
        error.contains("google/pro: a cell without a price cannot carry concurrency"),
        "{error}"
    );
    assert!(!dir.path().join("request.json").exists());

    let signed = fake_store_with(false, |state| {
        state
            .curation_set
            .vendor_facts
            .insert("plan-prices".into(), plan);
    });
    vendor(&signed, dir.path(), &alias_file("neon"))
        .await
        .unwrap();
}

fn plan_with_fast_tier(model: &str) -> serde_json::Value {
    let mut plan: serde_json::Value = serde_json::from_str(&plan_file(1000)).unwrap();
    plan["cells"][0]["model_service_tiers"] = json!([{
        "mode":"fast", "models":[model], "included_usage_rate":{"units":2,"exponent":0},
        "source_ref":"https://example.test/prices", "quote":"Synthetic model rate",
        "established_at_ms":1000, "review_by_ms":2000,
    }]);
    plan
}

#[tokio::test]
async fn a_new_plan_cannot_name_a_held_model_but_a_signed_one_keeps_it() {
    let models = |held: bool| {
        let mut doc = json!({"schema":"curated-models/v1", "models":[{
            "provider_id":"google", "model_id":"curated", "auth_methods":["apikey"],
            "facts":{"model.name":"Curated"}, "source_ref":"https://example.test/model",
            "established_at_ms":1, "review_by_ms":1 + 60 * 86_400_000_i64,
        }]});
        if held {
            doc["held"] = json!([{"provider_id":"google", "model_id":"curated",
                "held_since_ms":1, "reason":"held by a test"}]);
        }
        doc
    };
    let plan = plan_with_fast_tier("google/curated");
    let signed = |held: bool, with_plan: bool| {
        fake_store_with(false, |state| {
            let documents = &mut state.curation_set.vendor_facts;
            documents.insert("curated-models".into(), models(held));
            if with_plan {
                documents.insert("plan-prices".into(), plan.clone());
            }
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let file = plan.to_string();
    let error = vendor_document(&signed(true, false), dir.path(), "plan-prices", &file)
        .await
        .unwrap_err();
    assert!(error.contains("google/curated"), "{error}");

    for (index, (store, document, file)) in [
        (signed(false, false), "plan-prices", file),
        (
            signed(false, true),
            "curated-models",
            models(true).to_string(),
        ),
        // The signed release can bring the plan and the hold together.
        (signed(true, true), "model-aliases", alias_file("neon")),
    ]
    .into_iter()
    .enumerate()
    {
        let out = dir.path().join(index.to_string());
        fs::create_dir(&out).unwrap();
        vendor_document(&store, &out, document, &file)
            .await
            .unwrap_or_else(|error| panic!("{document}: {error}"));
    }
}

/// One release can bring a plan and the end of a model that it names.
#[tokio::test]
async fn a_signed_plan_that_names_a_removed_model_stops_no_other_draft_and_can_be_repaired() {
    let signed = || {
        fake_store_with(false, |state| {
            let documents = &mut state.curation_set.vendor_facts;
            documents.insert("plan-prices".into(), plan_with_fast_tier("google/gone"));
        })
    };
    let dir = tempfile::tempdir().unwrap();
    for (document, file) in [
        ("model-aliases", alias_file("neon")),
        ("plan-prices", plan_file(1000)),
    ] {
        let out = dir.path().join(document);
        fs::create_dir(&out).unwrap();
        vendor_document(&signed(), &out, document, &file)
            .await
            .unwrap_or_else(|error| panic!("{document}: {error}"));
        assert!(out.join("request.json").exists());
    }
    let mut unrepaired = plan_with_fast_tier("google/gone");
    unrepaired["cells"][0]["name"] = json!("Pro 2");
    let file = unrepaired.to_string();
    let error = vendor_document(&signed(), dir.path(), "plan-prices", &file)
        .await
        .unwrap_err();
    assert!(error.contains("google/gone"), "{error}");
}

#[tokio::test]
async fn two_documents_that_name_withdrawn_models_can_be_repaired_one_by_one() {
    let login = |models: &[&str]| {
        let rows: Vec<_> = models
            .iter()
            .map(|model| {
                json!({"provider_id":"google", "model_id":model, "auth_methods":["apikey"],
                    "source_ref":"https://example.test/login", "quote":"Synthetic login",
                    "established_at_ms":1, "review_by_ms":1 + 60 * 86_400_000_i64})
            })
            .collect();
        json!({"schema":"login-methods/v1", "models":rows})
    };
    let pools = |models: &[&str]| {
        json!({"schema":"quota-pools/v1", "entries":[{
            "provider_id":"google", "pool_id":"weekly", "models":models,
            "source_ref":"https://example.test/quota", "quote":"Synthetic pool",
            "established_at_ms":1, "review_by_ms":1 + 60 * 86_400_000_i64,
        }]})
    };
    let signed = || {
        fake_store_with(false, |state| {
            let documents = &mut state.curation_set.vendor_facts;
            documents.insert("login-methods".into(), login(&["gone", "neon"]));
            documents.insert(
                "quota-pools".into(),
                pools(&["google/gone", "google/lost", "google/neon"]),
            );
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let (repaired_login, repaired_pools) = (login(&["neon"]), pools(&["google/neon"]));
    for (document, repaired) in [
        ("login-methods", &repaired_login),
        ("quota-pools", &repaired_pools),
    ] {
        let out = dir.path().join(document);
        fs::create_dir(&out).unwrap();
        vendor_document(&signed(), &out, document, &repaired.to_string())
            .await
            .unwrap();
        assert!(out.join("request.json").exists());
    }

    let (url, keys) = validate_store(
        &signed(),
        &[PinnedKey::new(KID.to_owned(), PUBLIC_KEY.to_owned())],
    )
    .unwrap();
    let head = StorePoller::new(url, keys)
        .map_err(|error| error.to_string())
        .unwrap()
        .read_verified_head()
        .await
        .unwrap();
    let prepare = |document: &str, file: serde_json::Value| {
        vendor::Input::new(
            document,
            &file.to_string(),
            "test note".into(),
            "https://example.test/source".into(),
            "2027-01-18".into(),
        )
        .unwrap()
        .prepare(&head)
    };
    let request = prepare("login-methods", repaired_login).unwrap();
    for model in ["gone", "lost"] {
        let warning =
            format!("\nWarning: quota-pools names google/{model}, which the catalog no longer has");
        assert!(request.summary.contains(&warning), "{}", request.summary);
    }
    let error = prepare("quota-pools", pools(&["google/gone", "google/lost"]))
        .err()
        .unwrap();
    for expected in [
        r#"model "google/gone" is neither"#,
        r#"model "google/lost" is neither"#,
        "login-methods names google/gone",
    ] {
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test]
async fn rejects_draft_effort_outside_verified_reasoning_options() {
    let dir = tempfile::tempdir().unwrap();
    let error = invoke(
        &fake_store(false),
        dir.path(),
        &[
            "draft",
            "workload_efforts",
            "google/neon",
            "--value",
            r#"{"code":{"default":"high","minimum":"xhigh"}}"#,
            "--note",
            "test note",
        ],
    )
    .await
    .unwrap_err();
    assert!(
        error.contains(r#"effort "xhigh" is not listed in capability.reasoning_options"#),
        "{error}"
    );
    assert!(!dir.path().join("request.json").exists());
}

/// The same rules as for `quality.workload` in the module.
#[tokio::test]
async fn a_minimum_can_be_an_effort_that_only_another_model_offers() {
    let store = || {
        fake_store_with(false, |state| {
            let options = json!([{"type":"effort","values":["xhigh"]}]);
            let google = state.upstream.get_mut("google").unwrap();
            google.models.insert(
                "argon".into(),
                [("capability.reasoning_options".to_owned(), options)].into(),
            );
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let workload = r#"{"code":{"default":"high","minimum":"xhigh"}}"#;
    let expected = format!(r#"{{"note":"test note","value":{workload}}}"#);
    let draft = |family: &'static str, value: &'static str| {
        [
            "draft",
            family,
            "google/neon",
            "--value",
            value,
            "--note",
            "test note",
        ]
    };

    let out = dir.path().join("draft");
    invoke(&store(), &out, &draft("workload_efforts", workload))
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(out.join("request.json")).unwrap(),
        expected
    );

    let input = dir.path().join("local.json");
    fs::write(
        &input,
        format!(r#"{{"note":"test note","workload_efforts":{workload}}}"#),
    )
    .unwrap();
    let out = dir.path().join("local");
    invoke(
        &store(),
        &out,
        &[
            "from-local",
            "--model",
            "google/neon",
            "--local-json",
            input.to_str().unwrap(),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(out.join("workload_efforts/request.json")).unwrap(),
        expected
    );

    for (family, value) in [
        ("workload_efforts", r#"{"code":{"default":"xhigh"}}"#),
        ("grades", r#"{"elo":1,"eq":1,"graded_effort":"xhigh"}"#),
        ("effort_grades", r#"{"xhigh":{"elo":1,"eq":1}}"#),
    ] {
        let out = dir.path().join("refused");
        let error = invoke(&store(), &out, &draft(family, value))
            .await
            .unwrap_err();
        assert!(
            error.contains(r#"effort "xhigh" is not listed"#) && error.contains("google/neon"),
            "{family}: {error}"
        );
    }
}

#[tokio::test]
async fn drafts_need_the_key_that_the_catalog_looks_up() {
    let store = || {
        fake_store_with(false, |state| {
            state.upstream.insert(
                "r".into(),
                serde_json::from_value(json!({"provider":{}, "models":{
                    "m":{"model.canonical_id":"lab/base"},
                    "linked":{"model.name":"Linked"},
                }}))
                .unwrap(),
            );
            let documents = &mut state.curation_set.vendor_facts;
            documents.insert(
                "canonical-links".into(),
                json!({"links":[{
                    "provider_id":"r", "model_id":"linked", "canonical_id":"lab/linked",
                    "source_ref":"https://example.test/proxy", "quote":"Synthetic listing",
                    "lab_source_ref":"https://example.test/lab", "lab_quote":"Synthetic listing",
                    "established_by":"fusiform", "established_at_ms":1,
                    "review_by_ms":1 + 60 * 86_400_000_i64,
                }]}),
            );
            documents.insert(
                "model-aliases".into(),
                serde_json::from_str(&alias_file("neon")).unwrap(),
            );
            for key in ["r/m", "gone/model"] {
                state.curation_set.decommissioned.insert(
                    key.into(),
                    fusiform_release::Decommissioned {
                        reason: "stale".into(),
                    },
                );
            }
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let retire = [
        "--value",
        r#"{"reason":"Withdrawn by the lab"}"#,
        "--note",
        "n",
    ];
    for key in [
        "r/m",
        "r/linked",
        "google/antigravity-neon",
        "unknown/model",
    ] {
        let command: Vec<_> = ["draft", "decommissioned", key]
            .into_iter()
            .chain(retire)
            .collect();
        let error = invoke(&store(), &dir.path().join("refused"), &command)
            .await
            .unwrap_err();
        assert!(
            error.contains("no served model has the judgment key"),
            "{key}: {error}"
        );
    }
    for (index, key) in ["lab/base", "lab/linked", "google/neon"]
        .into_iter()
        .enumerate()
    {
        let command: Vec<_> = ["draft", "decommissioned", key]
            .into_iter()
            .chain(retire)
            .collect();
        invoke(
            &store(),
            &dir.path().join(format!("accepted-{index}")),
            &command,
        )
        .await
        .unwrap_or_else(|error| panic!("{key}: {error}"));
    }
    // A signed entry that reaches no row can only be taken back.
    for (index, key) in ["r/m", "gone/model"].into_iter().enumerate() {
        invoke(
            &store(),
            &dir.path().join(format!("removed-{index}")),
            &["draft", "decommissioned", key, "--remove", "--note", "n"],
        )
        .await
        .unwrap_or_else(|error| panic!("{key}: {error}"));
    }
}

#[tokio::test]
async fn rejects_unknown_family_without_a_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let error = invoke(
        "http://127.0.0.1:1",
        dir.path(),
        &[
            "draft",
            "unknown",
            "google/neon",
            "--remove",
            "--note",
            "test note",
        ],
    )
    .await
    .unwrap_err();
    assert_eq!(error, r#"unknown draft family "unknown""#);
    assert!(!dir.path().join("request.json").exists());
}

#[tokio::test]
async fn drafts_can_add_and_remove_local_task_grades_without_a_catalog_row() {
    let dir = tempfile::tempdir().unwrap();
    let removal = dir.path().join("remove");
    invoke(
        &fake_store(false),
        &removal,
        &[
            "draft",
            "kind_grades",
            "local:workbench/transcriber",
            "--remove",
            "--note",
            "test note",
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(removal.join("request.json")).unwrap(),
        r#"{"note":"test note","value":null}"#
    );

    let input = dir.path().join("local.json");
    fs::write(
        &input,
        r#"{"note":"test note","kind_grades":{"speech":1100}}"#,
    )
    .unwrap();
    let addition = dir.path().join("add");
    invoke(
        &fake_store(false),
        &addition,
        &[
            "from-local",
            "--model",
            "local:workbench/new/voice",
            "--local-json",
            input.to_str().unwrap(),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(addition.join("kind_grades/request.json")).unwrap(),
        r#"{"note":"test note","value":{"speech":1100}}"#
    );

    for (family, key, expected) in [
        (
            "kind_grades",
            "local:workbench/",
            "local engine keys must be",
        ),
        (
            "decommissioned",
            "local:workbench/transcriber",
            "only support kind_grades",
        ),
    ] {
        let error = invoke(
            "http://127.0.0.1:1",
            &dir.path().join("invalid"),
            &["draft", family, key, "--remove", "--note", "test note"],
        )
        .await
        .unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test]
async fn from_local_emits_only_changed_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("local.json");
    fs::write(&input, r#"{"note":"test note","grades":{"graded_effort":"high","elo":2100,"eq":2000},"workload_efforts":{"code":{"default":"high"}},"decommissioned":null}"#).unwrap();
    let out = dir.path().join("requests");
    invoke(
        &fake_store(false),
        &out,
        &[
            "from-local",
            "--model",
            "google/neon",
            "--local-json",
            input.to_str().unwrap(),
        ],
    )
    .await
    .unwrap();
    let produced: std::collections::BTreeSet<_> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        produced,
        ["decommissioned".into(), "workload_efforts".into()].into()
    );
    assert_eq!(
        fs::read_to_string(out.join("decommissioned/request.json")).unwrap(),
        r#"{"note":"test note","value":null}"#
    );
    assert_eq!(
        fs::read_to_string(out.join("workload_efforts/request.json")).unwrap(),
        r#"{"note":"test note","value":{"code":{"default":"high"}}}"#
    );
    assert_eq!(segment("google/neon"), "google%2Fneon");
    assert_eq!(
        draft_path("grades", "google/neon"),
        "/v1/curation/drafts/grades?key=google%2Fneon"
    );
}
