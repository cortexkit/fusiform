//! The embedded speed twins document and its local adapter.

pub use fusiform_curate::speed_twins::*;

use fusiform_core::{SourceId, Timestamp};
use fusiform_store::serve::{CatalogQuery, FactFilter};
use fusiform_store::{CatalogStore, FactKey};

use crate::route::{store_error, RouteError};

const DOCUMENT: &str = include_str!("../data/speed-twins.json");

pub(crate) fn rule_at(store: &CatalogStore, at: i64) -> Result<Option<FireworksRule>, RouteError> {
    let doc = store
        .store_document_at("speed-twins", at)
        .map_err(|error| store_error(&error))?;
    doc.as_deref().map_or(Ok(None), |doc| {
        fireworks_rule(doc).map_err(RouteError::unavailable)
    })
}

pub(crate) fn report(notice: &str) {
    eprintln!("fusiform: speed-twins: {notice}");
}

/// Select pairs against the upstream rows at the same instant, independent of
/// the caller's fact filter or whether it asked for the base or the twin.
pub(crate) fn fireworks_at(
    store: &CatalogStore,
    source: SourceId,
    at: Timestamp,
) -> Result<SpeedTwins, RouteError> {
    let Some(rule) = rule_at(store, at.0)? else {
        return Ok(SpeedTwins::new());
    };
    let mut query = CatalogQuery::at(source, at);
    query.facts = FactFilter::Prefixes(["model.canonical_id", "rate."].map(str::to_owned).into());
    let snapshot = store
        .read_catalog_for_provider(&query, Some(FIREWORKS_PROVIDER))
        .map_err(|error| store_error(&error))?;
    let canonical = FactKey::from_stored("model.canonical_id".into());
    let models = snapshot
        .models
        .iter()
        .map(|model| {
            (
                model.model_id.as_str(),
                model
                    .facts
                    .get(&canonical)
                    .and_then(|raw| canonical_id(raw)),
            )
        })
        .collect();
    let (mut pairs, notices) = rule.resolve(&models);
    for notice in &notices {
        report(notice);
    }
    let by_id: std::collections::BTreeMap<_, _> = snapshot
        .models
        .iter()
        .map(|row| (row.model_id.as_str(), row))
        .collect();
    pairs.retain(|_, pair| {
        let native = by_id[pair.base_model_id.as_str()]
            .facts
            .iter()
            .any(|(key, value)| {
                is_native_mode_rate(key.as_str(), &pair.mode)
                    && !is_missing_rate(&fusiform_curate::fact_for_the_wire(value))
            })
            || snapshot.withheld.iter().any(|withheld| {
                withheld.model_id == pair.base_model_id
                    && is_native_mode_rate(withheld.fact_key.as_str(), &pair.mode)
            });
        if native {
            report(&conflict(pair));
        }
        !native
    });
    Ok(pairs)
}

pub(crate) fn conflict(pair: &SpeedTwin) -> String {
    format!(
        "{}/{}: upstream .mode.{} conflicts with {}; keeping the upstream level",
        pair.provider_id, pair.base_model_id, pair.mode, pair.twin_model_id
    )
}

pub(crate) fn canonical_id(raw: &str) -> Option<&str> {
    raw.strip_prefix('"')
        .and_then(|raw| raw.strip_suffix('"'))
        .filter(|id| !id.is_empty())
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
            ("accounts/fireworks/models/one", Some("vendor/one")),
            ("accounts/fireworks/routers/one-spot", Some("vendor/one")),
            ("accounts/fireworks/routers/one-flex", Some("vendor/two")),
            (
                "accounts/fireworks/routers/one-flex-spot",
                Some("vendor/one"),
            ),
            ("accounts/fireworks/routers/one-us", Some("vendor/one")),
            ("accounts/fireworks/routers/one-us-spot", Some("vendor/one")),
            (
                "accounts/fireworks/routers/missing-spot",
                Some("vendor/one"),
            ),
            (
                "accounts/fireworks/routers/one-fast-latest",
                Some("vendor/one"),
            ),
        ]
        .into();
        let (pairs, notices) = rule.resolve(&models);
        assert_eq!(pairs.len(), 1);
        assert_eq!(notices.len(), 5, "{notices:?}");
        for (id, reason) in [
            ("one-flex", "no matching model.canonical_id"),
            ("one-flex-spot", "stays separate"),
            ("one-us", "stays separate"),
            ("one-us-spot", "stays separate"),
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
