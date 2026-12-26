//! Refusals on judgment writes and judgment history reads: known row keys and
//! alias rows name the key judgments belong to; unknown model ids name close
//! ids that exist, or how to list the provider's ids when nothing is close.

use super::*;
use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::BoundaryKind;
use fusiform_store::NewEra;
use serde_json::{json, Value};

fn seed_row(
    store: &CatalogStore,
    provider: &str,
    model: &str,
    canonical: Option<&str>,
    present: bool,
) {
    let mut eras = vec![NewEra {
        source: SourceId::ModelsDev,
        provider_id: provider.into(),
        model_id: model.into(),
        fact_key: FactKey::existence(),
        value_json: json!(if present { "present" } else { "absent" }).to_string(),
        boundary_at: Timestamp(1_000),
        boundary_kind: BoundaryKind::Seed,
        observation_id: None,
    }];
    if let Some(canonical) = canonical {
        eras.push(NewEra {
            source: SourceId::ModelsDev,
            provider_id: provider.into(),
            model_id: model.into(),
            fact_key: FactKey::from_stored("model.canonical_id".into()),
            value_json: json!(canonical).to_string(),
            boundary_at: Timestamp(1_000),
            boundary_kind: BoundaryKind::Seed,
            observation_id: None,
        });
    }
    eras.push(NewEra {
        source: SourceId::ModelsDev,
        provider_id: provider.into(),
        model_id: model.into(),
        fact_key: FactKey::from_stored("capability.reasoning_options".into()),
        value_json: json!([{"type":"effort","values":["low","high"]}]).to_string(),
        boundary_at: Timestamp(1_000),
        boundary_kind: BoundaryKind::Seed,
        observation_id: None,
    });
    store.append_eras(&eras).unwrap();
}

fn fixture() -> (CatalogStore, tempfile::TempDir) {
    let dir = crate::test_tempdir();
    let descriptor = StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("near-models.db").to_string_lossy().into(),
        },
    };
    let store = CatalogStore::open_for_store(&descriptor).unwrap();
    seed_row(
        &store,
        "anthropic",
        "claude-sonnet-5-6",
        Some("anthropic/claude-sonnet-5-6"),
        true,
    );
    seed_row(
        &store,
        "anthropic",
        "claude-opus-4-5",
        Some("anthropic/claude-opus-4-5"),
        true,
    );
    seed_row(&store, "xai", "grok-4.7", Some("xai/grok-4.7"), true);
    seed_row(&store, "localvendor", "bare-model-1", None, true);
    seed_row(&store, "anthropic", "claude-old-9-9", None, false);
    (store, dir)
}

fn call_err(store: &CatalogStore, tool: &str, arguments: Value) -> RouteError {
    let body = json!({"name": tool, "arguments": arguments});
    serve_tool_call(store, &serde_json::to_vec(&body).unwrap())
        .expect_err("the unknown model must refuse")
}

fn assert_suggests(err: &RouteError, code: &str, typed: &str, expected_id: &str) {
    assert_eq!(err.code, code, "refusal code changed: {err:?}");
    assert!(
        err.message.contains("Model Catalog doesn't know model"),
        "message must say Model Catalog doesn't know the model: {}",
        err.message
    );
    assert!(
        err.message.contains(typed) && err.message.contains(expected_id),
        "message must name both the typed id and the close id: {}",
        err.message
    );
}

#[test]
fn quality_grade_near_miss_names_the_real_id() {
    let (store, _dir) = fixture();
    let err = call_err(
        &store,
        "quality.grade",
        json!({"model":"anthropic/claude-sonnet-5.6","elo":1500,"eq":1400,"reason":"ranking","dry_run":true}),
    );
    assert_suggests(
        &err,
        "bad_request",
        "anthropic/claude-sonnet-5.6",
        "anthropic/claude-sonnet-5-6",
    );

    // A dot that really is in the id is kept in the suggestion.
    let err = call_err(
        &store,
        "quality.grade",
        json!({"model":"xai/grok-4-7","elo":1500,"eq":1400,"reason":"ranking","dry_run":true}),
    );
    assert_suggests(&err, "bad_request", "xai/grok-4-7", "xai/grok-4.7");
}

#[test]
fn quality_grade_handles_wrong_case_and_missing_provider_prefix() {
    let (store, _dir) = fixture();
    for typed in ["Anthropic/Claude-Sonnet-5.6", "claude-sonnet-5.6"] {
        let err = call_err(
            &store,
            "quality.grade",
            json!({"model":typed,"elo":1500,"eq":1400,"reason":"ranking","dry_run":true}),
        );
        assert_suggests(&err, "bad_request", typed, "anthropic/claude-sonnet-5-6");
    }
}

#[test]
fn quality_grade_with_nothing_near_says_how_to_look() {
    let (store, _dir) = fixture();
    let err = call_err(
        &store,
        "quality.grade",
        json!({"model":"anthropic/zzzz-qwerty-9","elo":1500,"eq":1400,"reason":"ranking","dry_run":true}),
    );
    assert_eq!(err.code, "bad_request");
    assert!(err.message.contains("anthropic/zzzz-qwerty-9"), "{err:?}");
    assert!(
        err.message.contains("ck models get --provider anthropic"),
        "nothing-near refusal must give the command that lists the provider's models: {}",
        err.message
    );
    assert!(
        !err.message.contains("claude-sonnet-5-6") && !err.message.contains("grok-4.7"),
        "unrelated models must not be offered as close ids: {}",
        err.message
    );

    // With no provider in the input, the hint still gives a working command.
    let err = call_err(
        &store,
        "quality.grade",
        json!({"model":"zzzz-qwerty-9","elo":1500,"eq":1400,"reason":"ranking","dry_run":true}),
    );
    assert_eq!(err.code, "bad_request");
    assert!(err.message.contains("ck models get"), "{err:?}");
}

#[test]
fn workload_decommission_and_their_reads_suggest_close_ids() {
    let (store, _dir) = fixture();
    let write_cases = [
        (
            "quality.workload",
            json!({"model":"anthropic/claude-sonnet-5.6","workload":"code","effort_default":"high","reason":"r","dry_run":true}),
        ),
        (
            "quality.workload",
            json!({"model":"anthropic/claude-sonnet-5.6","workload":"code","exclude":true,"reason":"r","dry_run":true}),
        ),
        (
            "quality.decommission",
            json!({"model":"anthropic/claude-sonnet-5.6","reason":"r","dry_run":true}),
        ),
        (
            "quality.grade",
            json!({"model":"anthropic/claude-sonnet-5.6","effort_grade":"high","elo":1500,"eq":1400,"reason":"r","dry_run":true}),
        ),
    ];
    for (tool, args) in write_cases {
        let err = call_err(&store, tool, args);
        assert_suggests(
            &err,
            "bad_request",
            "anthropic/claude-sonnet-5.6",
            "anthropic/claude-sonnet-5-6",
        );
    }

    for tool in ["quality.grades", "quality.marks"] {
        let err = call_err(&store, tool, json!({"model":"anthropic/claude-sonnet-5.6"}));
        assert_suggests(
            &err,
            "no_coverage",
            "anthropic/claude-sonnet-5-6",
            "anthropic/claude-sonnet-5-6",
        );

        // A model the catalog knows that simply has no judgment yet keeps the
        // "no history" answer rather than being called unknown.
        let known_err = call_err(&store, tool, json!({"model":"anthropic/claude-opus-4-5"}));
        assert_eq!(known_err.code, "no_coverage", "{tool}: {known_err:?}");
        assert!(
            !known_err.message.contains("doesn't know model"),
            "{tool} must not call a current model unknown: {}",
            known_err.message
        );
    }
}

#[test]
fn row_key_fallback_and_retired_rows_behave() {
    let (store, _dir) = fixture();
    // A present row without model.canonical_id is addressed by provider/model.
    let err = call_err(
        &store,
        "quality.decommission",
        json!({"model":"localvendor/bare-model-1.0","reason":"r","dry_run":true}),
    );
    assert_suggests(
        &err,
        "bad_request",
        "localvendor/bare-model-1.0",
        "localvendor/bare-model-1",
    );

    // A retired row is not a current id and must not be offered as one.
    let err = call_err(
        &store,
        "quality.decommission",
        json!({"model":"anthropic/claude-old-9.9","reason":"r","dry_run":true}),
    );
    assert_eq!(err.code, "bad_request");
    assert!(
        !err.message.contains("claude-old-9-9"),
        "a retired row id must not be suggested: {}",
        err.message
    );
}

#[test]
fn very_long_and_odd_inputs_are_harmless() {
    let (store, _dir) = fixture();
    let long = format!("anthropic/{}", "x".repeat(200_000));
    for (tool, args, code) in [
        (
            "quality.grade",
            json!({"model":long,"elo":1500,"eq":1400,"reason":"r","dry_run":true}),
            "bad_request",
        ),
        (
            "quality.decommission",
            json!({"model":long,"reason":"r","dry_run":true}),
            "bad_request",
        ),
        ("quality.marks", json!({"model":long}), "no_coverage"),
        (
            "catalog.get",
            json!({"provider_id":"anthropic","model_id":long}),
            "no_coverage",
        ),
    ] {
        let err = call_err(&store, tool, args);
        assert_eq!(err.code, code, "{tool}: {err:?}");
        assert!(
            err.message.len() < 2_000,
            "{tool} message too long: {}",
            err.message.len()
        );
        assert!(err.message.contains("anthropic/xxxx"), "{tool}: {err:?}");
    }

    let odd = [
        "anthropic/claude\n\u{1b}[2J\"-sonnet\t",
        "\u{1b}[31m",
        "🦀/日本語",
        "///",
        "\0",
    ];
    for typed in odd {
        let err = call_err(
            &store,
            "quality.grade",
            json!({"model":typed,"elo":1500,"eq":1400,"reason":"r"}),
        );
        assert_eq!(err.code, "bad_request", "{typed:?}");
        assert!(
            !err.message.contains('\n')
                && !err.message.contains('\r')
                && !err.message.contains('\u{1b}')
                && !err.message.contains('\0'),
            "refusal must escape control characters so it stays one safe line: {:?}",
            err.message
        );
        let err = call_err(&store, "quality.marks", json!({"model":typed}));
        assert_eq!(err.code, "no_coverage", "{typed:?}");
        assert!(!err.message.contains('\n') && !err.message.contains('\u{1b}'));
    }
}

#[test]
fn catalog_get_and_history_suggest_close_ids_under_the_provider() {
    let (store, _dir) = fixture();
    for tool in ["catalog.get", "catalog.history"] {
        let base = if tool == "catalog.get" {
            json!({"provider_id":"anthropic"})
        } else {
            json!({"provider_id":"anthropic","fact_key":"rate.input"})
        };
        let run = |model_id: &str| {
            let mut args = base.clone();
            args["model_id"] = json!(model_id);
            call_err(&store, tool, args)
        };

        for typed in ["claude-sonnet-5.6", "Claude-Sonnet-5-6"] {
            let err = run(typed);
            assert_suggests(&err, "no_coverage", typed, "anthropic/claude-sonnet-5-6");
            assert!(
                err.message.contains("anthropic"),
                "provider must be named: {}",
                err.message
            );
        }

        // What `ck models get --provider anthropic --model anthropic/claude-sonnet-5.6`
        // asks the module after its shorter form also fails.
        let err = run("anthropic/claude-sonnet-5.6");
        assert_suggests(
            &err,
            "no_coverage",
            "anthropic/claude-sonnet-5.6",
            "anthropic/claude-sonnet-5-6",
        );
        assert!(
            !err.message.contains("anthropic/anthropic"),
            "must not glue the provider onto an id that already carries it: {}",
            err.message
        );

        let err = run("zzz-not-a-model-123");
        assert_eq!(err.code, "no_coverage");
        assert!(
            err.message.contains("ck models get --provider anthropic"),
            "{tool}: {}",
            err.message
        );
        assert!(
            !err.message.contains("anthropic/claude"),
            "{tool}: {}",
            err.message
        );

        // A history request with served: true resolves each instant separately
        // and must give the same unknown-model suggestion.
        if tool == "catalog.history" {
            let err = call_err(
                &store,
                "catalog.history",
                json!({"provider_id":"anthropic","model_id":"claude-sonnet-5.6","fact_key":"rate.input","served":true}),
            );
            assert_suggests(
                &err,
                "no_coverage",
                "claude-sonnet-5.6",
                "anthropic/claude-sonnet-5-6",
            );
        }
    }
}

fn four_judgment_writes(model: &str) -> [(&'static str, Value); 4] {
    [
        (
            "quality.grade",
            json!({"model":model,"elo":1500,"eq":1400,"reason":"r","dry_run":true}),
        ),
        (
            "quality.decommission",
            json!({"model":model,"reason":"r","dry_run":true}),
        ),
        (
            "quality.grade",
            json!({"model":model,"effort_grade":"high","elo":1500,"eq":1400,"reason":"r","dry_run":true}),
        ),
        (
            "quality.workload",
            json!({"model":model,"workload":"code","effort_default":"high","reason":"r","dry_run":true}),
        ),
    ]
}

fn assert_names_own_judgment_key(store: &CatalogStore, typed: &str, own_key: &str) {
    for (tool, args) in four_judgment_writes(typed) {
        let err = call_err(store, tool, args);
        assert_eq!(err.code, "bad_request", "{tool} on {typed}: {err:?}");
        assert!(
            !err.message.contains("doesn't know model") && !err.message.contains("Did you mean"),
            "{tool} on {typed} is a known model and must not be called unknown: {}",
            err.message
        );
        assert!(
            err.message.contains(typed) && err.message.contains("model's own name"),
            "{tool} on {typed} must say judgments belong to the model's own name: {}",
            err.message
        );
        assert!(
            err.message.contains(&format!("{own_key:?}")),
            "{tool} on {typed} must name the judgment key {own_key}: {}",
            err.message
        );
    }

    // The named key itself is accepted on each of the four write tools.
    for (tool, args) in four_judgment_writes(own_key) {
        let body = json!({"name":tool, "arguments":args});
        serve_tool_call(store, &serde_json::to_vec(&body).unwrap()).unwrap_or_else(|err| {
            panic!("{tool} on named judgment key {own_key} should preview cleanly, got {err:?}")
        });
    }
}

#[test]
fn reseller_row_keys_name_their_canonical_judgment_key() {
    let (store, _dir) = fixture();
    // Similar canonical id: same model name, different provider prefix.
    seed_row(
        &store,
        "reseller",
        "claude-sonnet-5-6",
        Some("anthropic/claude-sonnet-5-6"),
        true,
    );
    // The provider/model form repeated inside a provider's row id.
    seed_row(
        &store,
        "openrouter",
        "anthropic/claude-sonnet-5-6",
        Some("anthropic/claude-sonnet-5-6"),
        true,
    );
    // A quite different canonical id under a reseller's own key.
    seed_row(
        &store,
        "reseller",
        "off-brand-key-77",
        Some("lab/different-weights-9"),
        true,
    );

    assert_names_own_judgment_key(
        &store,
        "reseller/claude-sonnet-5-6",
        "anthropic/claude-sonnet-5-6",
    );
    assert_names_own_judgment_key(
        &store,
        "openrouter/anthropic/claude-sonnet-5-6",
        "anthropic/claude-sonnet-5-6",
    );
    assert_names_own_judgment_key(
        &store,
        "reseller/off-brand-key-77",
        "lab/different-weights-9",
    );
}

#[test]
fn alias_row_without_canonical_names_the_target_it_stands_for() {
    let (store, _dir) = super::temp_store_with_curation();
    seed_row(&store, "google", "gemini-4-carbon", None, true);

    // Setup check: the curated alias row is served with no canonical id, and
    // points at google/gemini-4-carbon.
    let catalog = super::quality::judgment_targets(&store).unwrap();
    let alias = catalog
        .aliased
        .iter()
        .find(|a| a.model == "google/antigravity-gemini-4-carbon")
        .expect("curated alias row must be served for the seeded target");
    assert_eq!(
        (
            alias.target_provider_id.as_str(),
            alias.target_model_id.as_str()
        ),
        ("google", "gemini-4-carbon")
    );
    assert!(catalog.models["google/antigravity-gemini-4-carbon"]
        .get("model.canonical_id")
        .and_then(Value::as_str)
        .is_none());

    assert_names_own_judgment_key(
        &store,
        "google/antigravity-gemini-4-carbon",
        "google/gemini-4-carbon",
    );
}
