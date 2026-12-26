//! The repository's `speed-twins.json`, for tests and benchmarks.
//! A computer reads the copy that signed releases put in its store.

pub use fusiform_curate::speed_twins::*;

use fusiform_core::{SourceId, Timestamp};
use fusiform_store::serve::{CatalogQuery, FactFilter};
use fusiform_store::CatalogStore;

use crate::route::{store_error, RouteError};

/// Record a speed-twin conflict notice in the module log. The text stays fixed
/// and the detail sits in a field the doctor manifest does not publish.
pub(crate) fn report(notice: &str) {
    tracing::warn!(notice = %notice, "speed-twins:");
}

fn report_notices(resolution: &mut FireworksResolution) {
    let (separate_count, notices) = resolution.take_notices();
    if let Some(count) = separate_count {
        tracing::info!(count, "speed-twins: combined or regional ids stay separate");
    }
    for notice in notices {
        report(&notice);
    }
}

pub(crate) fn native_level_notice(base: &str, mode: &str, twin: &str) -> String {
    format!("{base}: upstream .mode.{mode} conflicts with {twin}; keeping the upstream level")
}

/// Drop the signed pairs whose base row prices the level itself at `at`.
/// Upstream can start to do that after a pairing was signed, so the check at
/// signing is not enough. Only pairs that `models` serves cost a store read.
pub(crate) fn drop_native_levels(
    store: &CatalogStore,
    source: SourceId,
    at: Timestamp,
    models: &std::collections::BTreeMap<String, fusiform_curate::Facts>,
    pairs: &mut SpeedTwins,
) -> Result<(), RouteError> {
    let mut native = Vec::new();
    for (key, pair) in pairs.iter() {
        let base = format!("{}/{}", pair.provider_id, pair.base_model_id);
        let twin = format!("{}/{}", pair.provider_id, pair.twin_model_id);
        if !models.contains_key(&base) && !models.contains_key(&twin) {
            continue;
        }
        let (row, withheld) = store
            .read_model(source, &pair.provider_id, &pair.base_model_id, Some(at))
            .map_err(|error| store_error(&error))?;
        if publishes_mode(
            row.iter()
                .flat_map(|row| &row.facts)
                .map(|(key, raw)| (key.as_str(), raw.as_str())),
            withheld.iter().map(|row| row.fact_key.as_str()),
            &pair.mode,
        ) {
            report(&native_level_notice(&base, &pair.mode, &pair.twin_model_id));
            native.push(key.clone());
        }
    }
    for key in native {
        pairs.remove(&key);
    }
    Ok(())
}

const DOCUMENT: &str = include_str!("../data/speed-twins.json");

pub(crate) fn rule_at(store: &CatalogStore, at: i64) -> Result<Option<FireworksRule>, RouteError> {
    let doc = store
        .store_document_at("speed-twins", at)
        .map_err(|error| store_error(&error))?;
    doc.as_deref().map_or(Ok(None), |doc| {
        fireworks_rule(doc).map_err(RouteError::unavailable)
    })
}

/// Classify routers against upstream rows at the same instant, independently
/// of the caller's fact filter and of which model rows it requested.
pub(crate) fn fireworks_at(
    store: &CatalogStore,
    source: SourceId,
    at: Timestamp,
) -> Result<FireworksResolution, RouteError> {
    let Some(rule) = rule_at(store, at.0)? else {
        return Ok(FireworksResolution::default());
    };
    let mut query = CatalogQuery::at(source, at);
    query.facts = FactFilter::Prefixes(
        ["existence", "model.canonical_id", "rate."]
            .map(str::to_owned)
            .into(),
    );
    let snapshot = store
        .read_catalog_for_provider(&query, Some(FIREWORKS_PROVIDER))
        .map_err(|error| store_error(&error))?;
    let mut resolution = rule.resolve_upstream(
        snapshot.models.iter().map(|model| {
            (
                model.model_id.as_str(),
                model
                    .facts
                    .iter()
                    .map(|(key, raw)| (key.as_str(), raw.as_str())),
            )
        }),
        snapshot
            .withheld
            .iter()
            .filter(|withheld| withheld.provider_id == FIREWORKS_PROVIDER)
            .map(|withheld| (withheld.model_id.as_str(), withheld.fact_key.as_str())),
    );
    report_notices(&mut resolution);
    Ok(resolution)
}

#[cfg(feature = "test-support")]
pub(crate) fn embedded_rule() -> Option<&'static FireworksRule> {
    static RULE: std::sync::OnceLock<Option<FireworksRule>> = std::sync::OnceLock::new();
    RULE.get_or_init(|| fireworks_rule(DOCUMENT).expect("valid embedded speed-twins rule"))
        .as_ref()
}

/// Embedded curation is immutable for the process, so parse and validate it once.
pub fn rows() -> &'static SpeedTwins {
    static ROWS: std::sync::OnceLock<SpeedTwins> = std::sync::OnceLock::new();
    ROWS.get_or_init(|| load_reporting_rejects(DOCUMENT).0)
}

pub fn twin(provider: &str, model: &str) -> Option<&'static SpeedTwin> {
    rows()
        .values()
        .find(|row| row.provider_id == provider && row.twin_model_id == model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn document() -> serde_json::Value {
        serde_json::from_str(DOCUMENT).unwrap()
    }

    #[test]
    fn shipped_speed_twins_load_and_match_the_seed() {
        let (rows, rejects) = load_reporting_rejects(DOCUMENT);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(rows.len(), 2);
        let seed = serde_json::from_str(include_str!("../data/models-dev-seed.json")).unwrap();
        assert!(missing_seed_rows(&rows, &seed).is_empty());
        assert!(native_mode_collisions(&rows, &crate::seed::catalog().unwrap()).is_empty());
        assert!(twin("kimi-code-plan-global", "kimi-for-coding-highspeed").is_none());
    }

    #[test]
    fn fireworks_rule_names_every_refused_candidate() {
        let rule = fireworks_rule(DOCUMENT).unwrap().unwrap();
        let models = [
            ("accounts/fireworks/models/one", "\"vendor/one\""),
            ("accounts/fireworks/routers/one-spot", "\"vendor/one\""),
            ("accounts/fireworks/routers/one-flex", "\"vendor/two\""),
            ("accounts/fireworks/routers/one-flex-spot", "\"vendor/one\""),
            ("accounts/fireworks/routers/one-us", "\"vendor/one\""),
            ("accounts/fireworks/routers/one-us-spot", "\"vendor/one\""),
            ("accounts/fireworks/routers/missing-spot", "\"vendor/one\""),
            (
                "accounts/fireworks/routers/one-fast-latest",
                "\"vendor/one\"",
            ),
        ];
        let resolution = rule.resolve_upstream(
            models.map(|(model, canonical)| (model, [("model.canonical_id", canonical)])),
            [],
        );
        let FireworksResolution {
            pairs,
            variants,
            notices,
        } = resolution;
        assert_eq!(pairs.len(), 1);
        assert!(!variants.contains_key("accounts/fireworks/routers/one-spot"));
        assert!(!variants.contains_key("accounts/fireworks/routers/one-fast-latest"));
        assert_eq!(variants.len(), 5);
        for id in ["one-flex-spot", "one-us", "one-us-spot"] {
            assert!(variants.contains_key(&format!("accounts/fireworks/routers/{id}")));
        }
        assert_eq!(notices.len(), 2, "{notices:?}");
        for (id, reason) in [
            ("one-flex", "no matching model.canonical_id"),
            ("missing-spot", "no base row"),
        ] {
            assert!(
                notices
                    .iter()
                    .any(|notice| notice.contains(&format!("/routers/{id}:"))
                        && notice.contains(reason)),
                "{id}: {notices:?}"
            );
        }
    }

    #[test]
    fn planted_missing_base_and_twin_fire_the_seed_fence() {
        let mut seed: serde_json::Value =
            serde_json::from_str(include_str!("../data/models-dev-seed.json")).unwrap();
        for model in ["k3.1-pro", "k3.1-pro-highspeed"] {
            let saved = seed["kimi-code-plan-global"]["models"]
                .as_object_mut()
                .unwrap()
                .remove(model)
                .unwrap();
            let missing = missing_seed_rows(rows(), &seed);
            assert_eq!(missing.len(), 1);
            assert!(missing[0].contains(model));
            seed["kimi-code-plan-global"]["models"][model] = saved;
        }
    }

    #[test]
    fn planted_native_mode_fires_the_collision_fence() {
        let mut catalog = crate::seed::catalog().unwrap();
        let base = catalog
            .providers
            .iter_mut()
            .flat_map(|provider| &mut provider.models)
            .find(|model| {
                model.key.provider_id == "kimi-code-plan-global" && model.key.model_id == "k3.1-pro"
            })
            .unwrap();
        let mut rate = base.rates[0].clone();
        rate.condition = fusiform_core::RateCondition::Mode {
            name: "fast".into(),
        };
        base.rates.push(rate);
        let collisions = native_mode_collisions(rows(), &catalog);
        assert_eq!(collisions.len(), 1);
        assert!(collisions[0].contains(".mode.fast"));
    }

    #[test]
    fn planted_twin_as_base_is_rejected() {
        let mut doc = document();
        let mut chained = doc["speed_twins"][0].clone();
        chained["base_model_id"] = json!("k3.1-pro-highspeed");
        chained["twin_model_id"] = json!("another-model");
        doc["speed_twins"].as_array_mut().unwrap().push(chained);
        let (_, rejects) = load_reporting_rejects(&doc.to_string());
        assert_eq!(rejects.len(), 1);
        assert!(rejects[0].contains("also a base"));
    }

    #[test]
    fn planted_unknown_mode_is_rejected() {
        let mut doc = document();
        doc["speed_twins"][0]["mode"] = json!("highspeed");
        let (rows, rejects) = load_reporting_rejects(&doc.to_string());
        assert_eq!(rows.len(), 1);
        assert!(rows.values().all(|row| row.provider_id == "moonshotai"));
        assert_eq!(rejects.len(), 1);
        assert!(rejects[0].contains("supported service level"));
        for mode in ["fast", "ultrafast", "priority", "flex", "spot"] {
            doc["speed_twins"][0]["mode"] = json!(mode);
            assert!(
                load_reporting_rejects(&doc.to_string()).1.is_empty(),
                "{mode}"
            );
        }
    }

    #[test]
    fn malformed_duplicate_and_self_referential_claims_are_rejected() {
        for (key, value) in [
            ("quote", json!(" ")),
            ("api_card", json!("missing-provider")),
            ("review_by_ms", json!(1)),
            ("unknown", json!(true)),
            ("twin_model_id", json!("k3.1-pro")),
        ] {
            let mut doc = document();
            doc["speed_twins"][0][key] = value;
            assert_eq!(load_reporting_rejects(&doc.to_string()).1.len(), 1, "{key}");
        }
        let mut doc = document();
        let duplicate = doc["speed_twins"][0].clone();
        doc["speed_twins"].as_array_mut().unwrap().push(duplicate);
        assert_eq!(load_reporting_rejects(&doc.to_string()).1.len(), 1);
    }

    #[test]
    fn speed_twins_are_within_their_review_dates() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let overdue = overdue_at(rows(), now);
        assert!(
            overdue.is_empty(),
            "NOT A BUILD FAILURE. A speed twin review date passed.\n{}",
            overdue.join("\n")
        );
        let rule = fireworks_rule(DOCUMENT).unwrap().unwrap();
        assert!(rule.review_by_ms >= now, "Re-verify the Fireworks speed-twins source and update its review dates, or remove the rule.");
    }

    #[test]
    fn planted_overdue_claim_names_the_source_and_remedy() {
        for (key, row) in rows() {
            let pair = SpeedTwins::from([(key.clone(), row.clone())]);
            assert!(overdue_at(&pair, row.review_by_ms).is_empty());
            let overdue = overdue_at(&pair, row.review_by_ms + 1);
            assert_eq!(overdue.len(), 1);
            assert!(overdue[0].contains(&row.source_ref));
            assert!(overdue[0].contains("60 days later"));
        }
    }
}
