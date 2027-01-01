//! The repository's `login-methods.json`, for tests and benchmarks.
//! A computer reads the copy that signed releases put in its store.

pub use fusiform_curate::login_methods::*;

#[cfg(feature = "test-support")]
const DOCUMENT: &str = include_str!("../data/login-methods.json");
/// Count malformed, duplicate or already-curated claims and unknown identities.
#[cfg(feature = "test-support")]
pub fn load_reporting_rejects(doc: &str) -> (Rows, Vec<String>) {
    let seed = serde_json::from_slice::<serde_json::Value>(
        &crate::seed::snapshot_bytes().expect("read seed fixture"),
    )
    .expect("valid seed fixture");
    let aliases = crate::aliases::aliases();
    load_where(doc, crate::curated_models::models(), |provider, model| {
        seed[provider]["models"][model].is_object()
            || aliases.contains_key(&(provider.to_owned(), model.to_owned()))
    })
}

#[cfg(feature = "test-support")]
pub fn rows() -> &'static Rows {
    static ROWS: std::sync::OnceLock<Rows> = std::sync::OnceLock::new();
    ROWS.get_or_init(|| load_reporting_rejects(DOCUMENT).0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn document() -> serde_json::Value {
        serde_json::from_str(DOCUMENT).unwrap()
    }

    #[test]
    fn shipped_login_methods_load_without_rejects_and_cover_the_documented_models() {
        let (rows, rejects) = load_reporting_rejects(DOCUMENT);
        assert!(rejects.is_empty(), "{rejects:?}");
        let antigravity_aliases =
            crate::aliases::aliases()
                .iter()
                .filter(|((provider, model), _)| {
                    provider == "google" && model.starts_with("antigravity-")
                });
        assert_eq!(rows.len(), 16 + antigravity_aliases.clone().count());
        for (id, alias) in antigravity_aliases {
            assert_eq!(rows[id].auth_methods, ["antigravity"]);
            assert_eq!(rows[id].source_ref, alias.source_ref);
        }
        for model in [
            "gpt-6.3-astra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.1-sol",
            "gpt-6-luna",
            "gpt-6-astra",
            "gpt-6.1-terra",
            "gpt-6-sol",
        ] {
            assert_eq!(
                rows[&("openai".into(), model.into())].auth_methods,
                ["apikey", "chatgpt"]
            );
        }
        for model in [
            "gpt-5.5",
            "gpt-5.4",
            "gpt-5.4-mini",
            "gpt-5.2",
            "gpt-5.3-codex",
        ] {
            assert_eq!(
                rows[&("openai".into(), model.into())].auth_methods,
                ["apikey"]
            );
        }
    }

    #[test]
    fn login_methods_are_within_their_review_dates() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let overdue = overdue_at(rows(), now);
        assert!(overdue.is_empty(), "{}", overdue.join("\n"));
    }

    #[test]
    fn planted_overdue_login_methods_require_reverification_or_removal() {
        let mut rows = load_reporting_rejects(DOCUMENT).0;
        let deadline = 1_799_712_000_000;
        let expected = [
            "gpt-6.1-sol",
            "gpt-6-luna",
            "gpt-6-astra",
            "gpt-6.1-terra",
            "gpt-5.2",
            "gpt-5.3-codex",
        ];
        // Plant an earlier deadline so re-verifying the shipped rows cannot
        // move the boundary this test exercises.
        for model in expected {
            let row = rows.get_mut(&("openai".into(), model.into())).unwrap();
            row.established_at_ms = deadline - 60 * 86_400_000;
            row.review_by_ms = deadline;
        }
        assert!(overdue_at(&rows, deadline).is_empty());
        let overdue = overdue_at(&rows, deadline + 1);
        assert_eq!(overdue.len(), expected.len());
        for model in expected {
            assert!(overdue
                .iter()
                .any(|message| message.starts_with(&format!("openai/{model}:"))));
        }
        let last_deadline = rows.values().map(|row| row.review_by_ms).max().unwrap();
        let overdue = overdue_at(&rows, last_deadline + 1);
        assert_eq!(overdue.len(), rows.len());
        assert!(overdue
            .iter()
            .all(|message| message.contains("re-verify https://")
                && message.contains("remove the login allowlist")));
    }

    #[test]
    fn planted_unknown_model_and_retired_alias_are_rejected() {
        let mut doc = document();
        for (provider, model) in [
            ("openai", "not-in-the-seed"),
            ("google", "antigravity-gemini-3.7-flash"),
        ] {
            doc["models"][0]["provider_id"] = json!(provider);
            doc["models"][0]["model_id"] = json!(model);
            let (rows, rejects) = load_reporting_rejects(&doc.to_string());
            assert_eq!(rows.len() + 1, doc["models"].as_array().unwrap().len());
            assert_eq!(rejects.len(), 1);
            assert!(rejects[0].contains(&format!("{provider}/{model}")));
            assert!(rejects[0].contains("neither an upstream model nor a current alias"));
        }
    }

    #[test]
    fn planted_curated_duplicate_is_rejected() {
        let mut doc = document();
        let curated = crate::curated_models::models().values().next().unwrap();
        doc["models"][0]["provider_id"] = json!(curated.provider_id);
        doc["models"][0]["model_id"] = json!(curated.model_id);
        let (_, rejects) = load_reporting_rejects(&doc.to_string());
        assert_eq!(rejects.len(), 1);
        assert!(rejects[0].contains("already curated"));
    }

    #[test]
    fn malformed_duplicate_and_unknown_method_rows_are_counted() {
        assert_eq!(load_reporting_rejects("not json").1.len(), 1);
        let count = document()["models"].as_array().unwrap().len();
        for (field, value) in [
            ("auth_methods", json!([])),
            ("auth_methods", json!(["unknown"])),
            ("auth_methods", json!(["apikey", "apikey"])),
            ("quote", json!("")),
            ("source_ref", json!("")),
            ("review_by_ms", json!(1)),
            ("established_at_ms", json!(0)),
            ("unexpected", json!(true)),
        ] {
            let mut doc = document();
            doc["models"][0][field] = value;
            let (rows, rejects) = load_reporting_rejects(&doc.to_string());
            assert_eq!(rows.len(), count - 1, "{field}: {rejects:?}");
            assert_eq!(rejects.len(), 1, "{field}: {rejects:?}");
        }
        let mut doc = document();
        let duplicate = doc["models"][0].clone();
        doc["models"].as_array_mut().unwrap().push(duplicate);
        let (rows, rejects) = load_reporting_rejects(&doc.to_string());
        assert_eq!(rows.len(), count);
        assert_eq!(rejects.len(), 1);
        assert!(rejects[0].contains("duplicate login methods identity"));
    }
}
