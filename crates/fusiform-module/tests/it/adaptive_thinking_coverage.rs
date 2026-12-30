//! Every served Claude effort route needs an adaptive-thinking answer.

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_module::route::{serve_tool_call, ToolResponse};
use fusiform_module::seed::{seed_if_empty, SeedOutcome};
use serde_json::json;
use std::collections::BTreeMap;

#[test]
fn current_claude_effort_routes_have_adaptive_thinking_answer() {
    let dir = tempfile::tempdir().unwrap();
    let store = super::store_fixture::open_with_curation(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into(),
        },
    })
    .unwrap();
    assert!(matches!(
        seed_if_empty(&store).unwrap(),
        SeedOutcome::Seeded { .. }
    ));

    let mut models = BTreeMap::new();
    let mut args = json!({"paged": true, "fact_prefixes": ["wire.family", "model.canonical_id", "capability.reasoning_options", "capability.adaptive_thinking"]});
    loop {
        let call = json!({"name": "catalog.get", "arguments": args});
        let page = match serve_tool_call(&store, &serde_json::to_vec(&call).unwrap()).unwrap() {
            ToolResponse::Catalog(page) => page,
            other => panic!("expected a catalog, got {other:?}"),
        };
        models.extend(page.models);
        match page.next_page_token {
            Some(token) => args["page_token"] = token.into(),
            None => break,
        }
    }

    let mut checked = 0;
    let mut missing = Vec::new();
    for (id, facts) in &models {
        if !id
            .split_once('/')
            .is_some_and(|(_, model)| model.to_ascii_lowercase().contains("claude"))
            || facts.get("wire.family") != Some(&json!("anthropic.messages"))
            || !facts
                .get("capability.reasoning_options")
                .and_then(|v| v.as_array())
                .is_some_and(|options| {
                    options
                        .iter()
                        .any(|option| option.get("type") == Some(&json!("effort")))
                })
        {
            continue;
        }
        checked += 1;
        let canonical = facts.get("model.canonical_id").and_then(|v| v.as_str());
        let answer = facts
            .get("capability.adaptive_thinking")
            .and_then(|v| v.as_bool())
            .or_else(|| {
                canonical
                    .and_then(|key| models.get(key))
                    .and_then(|row| row.get("capability.adaptive_thinking"))
                    .and_then(|v| v.as_bool())
            });
        if answer.is_none() {
            missing.push(format!(
                "{id} (canonical: {})",
                canonical.unwrap_or("<absent>")
            ));
        }
    }
    assert!(
        checked >= 100,
        "expected at least 100 current Claude effort routes, checked {checked}"
    );
    assert!(missing.is_empty(), "Claude routes missing an adaptive-thinking answer; add a sourced entry to data/fact-overrides.json:\n{}", missing.join("\n"));
}
