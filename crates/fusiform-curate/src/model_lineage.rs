//! Routing's curated diversity groups, joined to current rows without storage.

use std::collections::BTreeMap;

const LINEAGES: &[&str] = &[
    "claude", "gpt", "gemini", "grok", "qwen", "kimi", "glm", "deepseek", "minimax", "mistral",
    "llama",
];
const LABS: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "xai",
    "alibaba",
    "moonshotai",
    "zhipuai",
    "deepseek",
    "minimax",
    "mistral",
    "meta",
];

#[derive(Debug, Default)]
pub struct ModelLineage {
    models: BTreeMap<String, String>,
    families: BTreeMap<String, String>,
    labs: BTreeMap<String, String>,
    providers: BTreeMap<String, String>,
}

impl ModelLineage {
    pub fn lookup(
        &self,
        model: &str,
        family: Option<&str>,
        canonical: Option<&str>,
        alias: bool,
    ) -> Option<&str> {
        if let Some(lineage) = self.models.get(model) {
            return Some(lineage);
        }
        // Alias families are copied from the target. Only the alias's explicit
        // classification or served canonical identity establishes its lineage.
        if !alias {
            if let Some(family) = family {
                return self.families.get(family).map(String::as_str);
            }
        }
        if let Some(canonical) = canonical {
            return canonical
                .split_once('/')
                .and_then(|(lab, _)| self.labs.get(lab))
                .map(String::as_str);
        }
        if alias {
            return None;
        }
        // With no upstream classification or canonical identity, only a
        // first-party provider establishes origin; reseller names do not.
        model
            .split_once('/')
            .and_then(|(provider, _)| self.providers.get(provider))
            .map(String::as_str)
    }
}

/// Reject invalid entries independently, so one bad classification cannot hide
/// the remaining valid entries. Unknown lineage strings are never served.
pub fn load_reporting_rejects(doc: &str) -> (ModelLineage, Vec<String>) {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Doc {
        models: serde_json::Value,
        families: serde_json::Value,
        labs: serde_json::Value,
        providers: serde_json::Value,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Map {
        purpose: String,
        entries: BTreeMap<String, serde_json::Value>,
    }
    let doc: Doc = match serde_json::from_str(doc) {
        Ok(doc) => doc,
        Err(error) => {
            return (
                ModelLineage::default(),
                vec![format!("model lineage unreadable: {error}")],
            )
        }
    };
    let mut rows = ModelLineage::default();
    let mut rejects = Vec::new();
    for (name, raw, destination) in [
        ("models", doc.models, &mut rows.models),
        ("families", doc.families, &mut rows.families),
        ("labs", doc.labs, &mut rows.labs),
        ("providers", doc.providers, &mut rows.providers),
    ] {
        let map: Map = match serde_json::from_value(raw) {
            Ok(map) => map,
            Err(error) => {
                rejects.push(format!("model lineage {name} did not parse: {error}"));
                continue;
            }
        };
        if map.purpose.trim().is_empty() {
            rejects.push(format!("model lineage {name} requires a purpose"));
            continue;
        }
        for (key, value) in map.entries {
            let valid_key = !key.is_empty()
                && !key.chars().any(char::is_whitespace)
                && match name {
                    "models" => valid_model_key(&key),
                    "families" => !key.contains('/'),
                    "labs" => LABS.contains(&key.as_str()),
                    "providers" => LABS.contains(&key.as_str()) || key == "zai",
                    _ => unreachable!(),
                };
            if !valid_key || !value.as_str().is_some_and(|v| LINEAGES.contains(&v)) {
                rejects.push(format!(
                    "model lineage {name}/{key}: invalid key or lineage"
                ));
            } else {
                destination.insert(key, value.as_str().unwrap().into());
            }
        }
    }
    (rows, rejects)
}

/// Model keys have two nonempty parts; nested model paths remain valid.
pub fn valid_model_key(key: &str) -> bool {
    !key.chars().any(|c| c.is_whitespace() || c.is_control())
        && key
            .split_once('/')
            .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DOCUMENT: &str = include_str!("../../fusiform-module/data/model-lineage.json");

    #[test]
    fn shipped_classifications_load_without_rejects() {
        let (rows, rejects) = load_reporting_rejects(DOCUMENT);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(rows.families.len(), 199);
        assert_eq!(rows.providers.len(), 12);
    }

    #[test]
    fn kimi_flash_plan_rows_are_grouped_with_kimi() {
        // An unmapped family has no lineage even when the canonical id names a
        // known lab, so these rows need the family entry itself.
        let rows = load_reporting_rejects(DOCUMENT).0;
        for model in [
            "kimi-code-plan-global/k3.2-flash",
            "kimi-code-plan-cn/k3.2-flash",
        ] {
            assert_eq!(
                rows.lookup(
                    model,
                    Some("kimi-flash"),
                    Some("moonshotai/kimi-k3.2-flash"),
                    false
                ),
                Some("kimi"),
                "{model}"
            );
        }
    }

    #[test]
    fn lookup_precedence_and_conservative_absence() {
        let rows = load_reporting_rejects(DOCUMENT).0;
        assert_eq!(
            rows.lookup(
                "google/antigravity-claude-opus-5-5",
                Some("gemini"),
                Some("google/anything"),
                true
            ),
            Some("claude")
        );
        assert_eq!(
            rows.lookup("reseller/id", Some("glm"), Some("openai/id"), false),
            Some("glm")
        );
        assert_eq!(
            rows.lookup("reseller/id", None, Some("google/id"), false),
            Some("gemini")
        );
        assert_eq!(rows.lookup("zai/id", None, None, false), Some("glm"));
        assert_eq!(
            rows.lookup("openai/id", Some("whisper"), Some("openai/id"), false),
            None
        );
        assert_eq!(
            rows.lookup("openai/id", None, Some("unknown/id"), false),
            None
        );
        assert_eq!(rows.lookup("reseller/gpt-id", None, None, false), None);
        assert_eq!(rows.lookup("openai/id", None, None, true), None);
        assert_eq!(rows.lookup("reseller/id", Some("glm"), None, true), None);
        assert_eq!(
            rows.lookup("reseller/id", Some("glm"), Some("openai/id"), true),
            Some("gpt")
        );
    }

    #[test]
    fn invalid_entries_and_maps_are_counted_without_discarding_valid_entries() {
        let mut doc: serde_json::Value = serde_json::from_str(DOCUMENT).unwrap();
        doc["models"]["entries"] = json!({"bad":"gpt", "p/m":"other", "p/n":3});
        doc["families"]["entries"] = json!({"glm":"glm", "bad family":"glm"});
        doc["labs"]["entries"] = json!({"reseller":"gpt"});
        doc["providers"]["entries"] = json!({"reseller":"gpt"});
        let (rows, rejects) = load_reporting_rejects(&doc.to_string());
        assert_eq!(rejects.len(), 6);
        assert_eq!(rows.lookup("p/m", Some("glm"), None, false), Some("glm"));
        assert_eq!(rows.lookup("p/m", None, None, false), None);
        doc["models"]["purpose"] = json!("");
        doc["labs"] = json!(false);
        let (_, rejects) = load_reporting_rejects(&doc.to_string());
        assert_eq!(rejects.len(), 4);
        let (_, rejects) = load_reporting_rejects("not json");
        assert_eq!(rejects.len(), 1);
    }
}
