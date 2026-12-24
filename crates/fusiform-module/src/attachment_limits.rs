//! The repository's `attachment-limits.json`, for tests and benchmarks.
//! A computer reads the copy that signed releases put in its store.

pub use fusiform_curate::attachment_limits::*;
#[cfg(feature = "test-support")]
use serde_json::Value;
#[cfg(feature = "test-support")]
use std::sync::OnceLock;

#[cfg(feature = "test-support")]
const DATA: &str = include_str!("../data/attachment-limits.json");

#[cfg(feature = "test-support")]
fn seed() -> Value {
    serde_json::from_slice(&crate::seed::snapshot_bytes().expect("read seed fixture"))
        .expect("valid seed fixture")
}

#[cfg(feature = "test-support")]
fn load(text: &str) -> (Sources, Vec<String>) {
    let seed = seed();
    load_where(text, |provider, model| {
        seed[provider]["models"].get(model).is_some()
            || crate::curated_models::models()
                .contains_key(&(provider.to_owned(), model.to_owned()))
    })
}

#[cfg(feature = "test-support")]
pub fn sources() -> &'static Sources {
    static ROWS: OnceLock<Sources> = OnceLock::new();
    ROWS.get_or_init(|| load(DATA).0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn rule_mut<'a>(doc: &'a mut Value, provider_id: &str, fact: &str) -> &'a mut Value {
        let provider = doc["providers"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["provider_id"] == provider_id)
            .unwrap();
        let limit = provider["limits"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["fact"] == fact)
            .unwrap();
        &mut limit["rule"]
    }

    #[test]
    fn shipped_attachment_limits_load_without_rejects() {
        let (rows, rejects) = load(DATA);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(rows.len(), 9);
        assert_eq!(rows.values().map(|row| row.limits.len()).sum::<usize>(), 54);
    }

    #[test]
    fn malformed_or_duplicate_attachment_evidence_is_rejected() {
        let doc: Value = serde_json::from_str(DATA).unwrap();
        let valid_providers = doc["providers"].as_array().unwrap().len() - 1;
        for (field, value) in [
            ("provider_id", json!("openrouter")),
            ("established_at_ms", json!(0)),
            ("review_by_ms", json!(1794268800001_i64)),
            ("notes", json!("")),
            ("limits", json!([])),
        ] {
            let mut bad = doc.clone();
            bad["providers"][0][field] = value;
            let (rows, rejects) = load(&bad.to_string());
            assert_eq!(rows.len(), valid_providers, "{field}");
            assert_eq!(rejects.len(), 1, "{field}");
        }
        for (field, value) in [
            ("fact", json!("limit.documents_per_request")),
            ("rule", json!({"kind":"fixed","value":0})),
            ("rule", json!({"kind":"fixed","value":1.5})),
            ("rule", json!({"kind":"fixed","value":-1})),
            (
                "rule",
                json!({"kind":"context_equals","context":0,"equal":1,"other":2}),
            ),
            (
                "rule",
                json!({"kind":"context_at_least","context":100,"below":0,"at_least":2}),
            ),
            (
                "source_ref",
                json!("https://platform.claude.com.evil.example/vision"),
            ),
            ("source_ref", json!("http://platform.claude.com/vision")),
            ("quote", json!("")),
            ("notes", json!("")),
            ("models", Value::Null),
            ("models", json!([])),
            ("models", json!(["claude-sonnet-5-5", "claude-sonnet-5-5"])),
        ] {
            let mut bad = doc.clone();
            bad["providers"][0]["limits"][0][field] = value;
            let (rows, rejects) = load(&bad.to_string());
            assert_eq!(rows.len(), valid_providers, "{field}");
            assert_eq!(rejects.len(), 1, "{field}");
        }
        let mut bad = doc.clone();
        let duplicate = bad["providers"][0]["limits"][0].clone();
        bad["providers"][0]["limits"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        assert_eq!(load(&bad.to_string()).1.len(), 1);
        let mut bad = doc.clone();
        bad["providers"]
            .as_array_mut()
            .unwrap()
            .push(doc["providers"][0].clone());
        assert_eq!(load(&bad.to_string()).1.len(), 1);
        assert_eq!(load("{}").1.len(), 1);
        let mut bad = doc;
        bad["schema"] = json!("unknown");
        assert_eq!(load(&bad.to_string()).1.len(), 1);
    }

    #[test]
    fn image_count_attachment_rules_require_stricter_quoted_unique_conditions() {
        let fact = "limit.image_long_edge_px";
        let doc: Value = serde_json::from_str(DATA).unwrap();
        let valid_providers = doc["providers"].as_array().unwrap().len() - 1;
        for rule in [
            json!({"kind":"image_count","value":0,"conditions":[{"above_images":20,"value":3000,"quote":"sourced"}]}),
            json!({"kind":"image_count","value":8000,"conditions":[]}),
            json!({"kind":"image_count","value":8000,"conditions":[{"above_images":0,"value":3000,"quote":"sourced"}]}),
            json!({"kind":"image_count","value":8000,"conditions":[{"above_images":"020","value":3000,"quote":"sourced"}]}),
            json!({"kind":"image_count","value":8000,"conditions":[{"above_images":20,"value":0,"quote":"sourced"}]}),
            json!({"kind":"image_count","value":8000,"conditions":[{"above_images":20,"value":8000,"quote":"sourced"}]}),
            json!({"kind":"image_count","value":8000,"conditions":[{"above_images":20,"value":9000,"quote":"sourced"}]}),
            json!({"kind":"image_count","value":8000,"conditions":[{"above_images":20,"value":3000,"quote":" "}]}),
            json!({"kind":"image_count","value":8000,"conditions":[{"above_images":20,"value":3000}]}),
            json!({"kind":"image_count","value":8000,"conditions":[{"above_images":20,"value":3000,"quote":"sourced"},{"above_images":20,"value":2000,"quote":"sourced"}]}),
        ] {
            let mut bad = doc.clone();
            *rule_mut(&mut bad, "anthropic", fact) = rule.clone();
            let (rows, rejects) = load(&bad.to_string());
            assert_eq!(rows.len(), valid_providers, "{rule}");
            assert_eq!(rejects.len(), 1, "{rule}");
        }
        let mut bad = doc;
        let image_count_rule = rule_mut(&mut bad, "anthropic", fact).clone();
        *rule_mut(&mut bad, "anthropic", "limit.images_per_request") = image_count_rule;
        assert_eq!(load(&bad.to_string()).1.len(), 1);
    }

    #[test]
    fn attachment_limits_are_within_their_review_dates() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let overdue = overdue_at(sources(), now);
        assert!(overdue.is_empty(), "{}", overdue.join("\n"));
    }

    #[test]
    fn planted_overdue_attachment_evidence_requires_rereading_or_removal() {
        let row = sources()["anthropic"].clone();
        let rows = Sources::from([(row.provider_id.clone(), row.clone())]);
        assert!(overdue_at(&rows, row.review_by_ms).is_empty());
        let overdue = overdue_at(&rows, row.review_by_ms + 1);
        assert_eq!(overdue.len(), 1);
        assert!(overdue[0].contains(&row.limits[0].source_ref));
        assert!(overdue[0].contains("or remove"));
    }

    #[test]
    fn every_attachment_limit_has_eligible_rows_in_the_embedded_seed() {
        let unused = unused_rows(sources(), &seed());
        assert!(unused.is_empty(), "{}", unused.join("\n"));
    }

    #[test]
    fn planted_seed_without_image_or_pdf_input_names_each_unused_limit() {
        let mut seed = seed();
        for model in seed["anthropic"]["models"]
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            model["modalities"]["input"] = json!(["text"]);
        }
        let unused = unused_rows(sources(), &seed);
        assert_eq!(unused.len(), 6, "{unused:?}");
        for key in [
            "limit.images_per_request",
            "limit.image_bytes",
            "limit.image_long_edge_px",
            "limit.document_pages",
            "capability.image_formats",
            "capability.document_formats",
        ] {
            assert!(unused
                .iter()
                .any(|line| line.contains(key) && line.starts_with("anthropic:")));
        }
    }

    #[test]
    fn absent_null_or_zero_context_never_implies_a_context_dependent_bound() {
        for context in [None, Some(Value::Null), Some(json!(0))] {
            let mut facts = BTreeMap::from([(
                "capability.input_modalities".into(),
                json!(["image", "pdf"]),
            )]);
            if let Some(context) = context {
                facts.insert("limit.context".into(), context);
            }
            apply(sources(), "anthropic", "claude-sonnet-5-5", &mut facts);
            assert!(!facts.contains_key("limit.images_per_request"));
            assert!(!facts.contains_key("limit.images_per_request.counted_kinds"));
            assert!(!facts.contains_key("limit.document_pages"));
            assert_eq!(facts["limit.image_bytes"], 7500000);
        }
    }

    #[test]
    fn absent_null_or_wrong_modalities_never_get_attachment_bounds() {
        for modalities in [
            None,
            Some(Value::Null),
            Some(json!(["audio"])),
            Some(json!("image")),
        ] {
            let mut facts = BTreeMap::from([("limit.context".into(), json!(1000000))]);
            if let Some(modalities) = modalities {
                facts.insert("capability.input_modalities".into(), modalities);
            }
            apply(sources(), "anthropic", "claude-sonnet-5-5", &mut facts);
            assert!(KEYS
                .iter()
                .filter(|&&key| key != "limit.request_bytes")
                .all(|key| !facts.contains_key(*key)));
            assert!(facts.keys().all(|key| !key.contains(".above_images.")));
        }
    }

    #[test]
    fn attachment_rule_lists_reject_unsorted_duplicate_empty_or_wrong_kind_values() {
        let doc: Value = serde_json::from_str(DATA).unwrap();
        let counted_kinds = "limit.images_per_request.counted_kinds";
        for (provider, fact, value) in [
            ("meta", counted_kinds, json!(["image", "document"])),
            ("meta", counted_kinds, json!(["image", "image"])),
            ("meta", counted_kinds, json!(["pdf"])),
            ("meta", counted_kinds, json!([])),
            (
                "anthropic",
                "capability.image_formats",
                json!(["application/pdf"]),
            ),
            ("anthropic", "capability.image_formats", json!(["image/*"])),
            (
                "anthropic",
                "capability.document_formats",
                json!(["not-a-mime-type"]),
            ),
            (
                "anthropic",
                "capability.document_formats",
                json!(["text/plain; charset=utf-8"]),
            ),
        ] {
            let mut bad = doc.clone();
            rule_mut(&mut bad, provider, fact)["value"] = value.clone();
            assert_eq!(load(&bad.to_string()).1.len(), 1, "{value}");
        }
    }
}
