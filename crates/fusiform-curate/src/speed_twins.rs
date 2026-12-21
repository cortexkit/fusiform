//! Sourced speed variants that expose the same model under a separate wire id.
//! Current reads join these claims; neither identity nor derived prices is stored.

use std::collections::{BTreeMap, BTreeSet};

use fusiform_protocol::ServiceTier;

const REVIEW_INTERVAL_MS: i64 = 60 * 86_400_000;

pub const KEYS: &[&str] = &["model.mode_of", "route.mode_wire_ids", "route.mode_labels"];

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedTwin {
    pub provider_id: String,
    pub base_model_id: String,
    pub twin_model_id: String,
    pub mode: String,
    pub label: String,
    pub api_card: String,
    pub source_ref: String,
    pub quote: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
}

/// `(provider, base model, mode)` identifies one separately served speed tier.
pub type SpeedTwins = BTreeMap<(String, String, String), SpeedTwin>;

pub const FIREWORKS_PROVIDER: &str = "fireworks-ai";
const FIREWORKS_MODEL: &str = "accounts/fireworks/models/";
const FIREWORKS_ROUTER: &str = "accounts/fireworks/routers/";

/// A signed rule rather than a list of cards: newly observed variants pair
/// automatically once their base is present and their canonical IDs agree.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FireworksRule {
    provider_id: String,
    levels: BTreeMap<String, String>,
    source_ref: String,
    quote: String,
    established_at_ms: i64,
    pub review_by_ms: i64,
}

impl FireworksRule {
    fn validate(&self) -> Result<(), &'static str> {
        if self.provider_id != FIREWORKS_PROVIDER {
            return Err("provider_id must be fireworks-ai");
        }
        if self.levels.is_empty()
            || self.levels.iter().any(|(name, label)| {
                !matches!(
                    ServiceTier::from_name(name),
                    Some(
                        ServiceTier::Fast
                            | ServiceTier::Flex
                            | ServiceTier::Spot
                            | ServiceTier::Ultrafast
                    )
                ) || label.trim().is_empty()
            })
        {
            return Err("levels must name Fireworks router suffixes with nonempty labels (fast, flex, spot, ultrafast)");
        }
        if self.source_ref.trim().is_empty() || self.quote.trim().is_empty() {
            return Err("source_ref and quote must not be empty");
        }
        if !valid_review(self.established_at_ms, self.review_by_ms) {
            return Err("review_by_ms must be 60 days after established_at_ms");
        }
        Ok(())
    }

    pub fn base_name(model: &str) -> Option<&str> {
        model
            .strip_prefix(FIREWORKS_MODEL)
            .or_else(|| model.strip_prefix(FIREWORKS_ROUTER))
    }

    pub fn twin_ids(base: &str) -> impl Iterator<Item = (ServiceTier, String)> + '_ {
        Self::base_name(base).into_iter().flat_map(|name| {
            [
                ServiceTier::Fast,
                ServiceTier::Flex,
                ServiceTier::Spot,
                ServiceTier::Ultrafast,
            ]
            .into_iter()
            .filter_map(move |mode| {
                let twin = format!("{name}-{}", mode.as_str());
                (!excluded_variant(&twin)).then(|| (mode, format!("{FIREWORKS_ROUTER}{twin}")))
            })
        })
    }

    pub fn includes(&self, mode: ServiceTier) -> bool {
        self.levels.contains_key(mode.as_str())
    }

    pub fn established_by(&self, at_ms: i64) -> bool {
        self.established_at_ms <= at_ms
    }

    /// Resolve against present upstream rows, before any served identity or
    /// price corrections. A withheld upstream rate still occupies its level.
    pub fn resolve_upstream<'a, I>(
        &self,
        models: impl IntoIterator<Item = (&'a str, I)>,
        withheld: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (SpeedTwins, Vec<String>)
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut canonical = BTreeMap::new();
        let mut upstream_levels = BTreeSet::new();
        for (model, facts) in models {
            for (key, raw) in facts {
                if key == "model.canonical_id" {
                    canonical.insert(model, canonical_id(raw));
                } else if key.starts_with("rate.") {
                    canonical.entry(model).or_insert(None);
                    if let Some(level) = native_mode(key) {
                        if !is_missing_rate(&crate::fact_for_the_wire(raw)) {
                            upstream_levels.insert((model, level));
                        }
                    }
                }
            }
        }
        upstream_levels.extend(
            withheld
                .into_iter()
                .filter_map(|(model, key)| native_mode(key).map(|level| (model, level))),
        );
        let (mut pairs, mut notices) = self.resolve(&canonical);
        pairs.retain(|_, pair| {
            if upstream_levels.contains(&(pair.base_model_id.as_str(), pair.mode.as_str())) {
                notices.push(format!(
                    "{}/{}: upstream .mode.{} conflicts with {}; keeping the upstream level",
                    pair.provider_id, pair.base_model_id, pair.mode, pair.twin_model_id
                ));
                return false;
            }
            true
        });
        (pairs, notices)
    }

    pub fn resolve(&self, models: &BTreeMap<&str, Option<&str>>) -> (SpeedTwins, Vec<String>) {
        let mut pairs = SpeedTwins::new();
        let mut notices = Vec::new();
        for (&twin, &canonical) in models {
            let Some(name) = twin.strip_prefix(FIREWORKS_ROUTER) else {
                continue;
            };
            if excluded_variant(name) {
                notices.push(format!(
                    "{FIREWORKS_PROVIDER}/{twin}: combined or regional variant stays separate"
                ));
                continue;
            }
            let Some((name, mode)) = name.rsplit_once('-') else {
                continue;
            };
            let Some(label) = self.levels.get(mode) else {
                continue;
            };
            let mut found = false;
            for prefix in [FIREWORKS_MODEL, FIREWORKS_ROUTER] {
                let base = format!("{prefix}{name}");
                let Some(&base_canonical) = models.get(base.as_str()) else {
                    continue;
                };
                found = true;
                if canonical.is_none() || canonical != base_canonical {
                    notices.push(format!(
                        "{FIREWORKS_PROVIDER}/{twin}: {base} has no matching model.canonical_id"
                    ));
                    continue;
                }
                let row = SpeedTwin {
                    provider_id: FIREWORKS_PROVIDER.into(),
                    base_model_id: base.clone(),
                    twin_model_id: twin.into(),
                    mode: mode.into(),
                    label: label.clone(),
                    api_card: String::new(),
                    source_ref: self.source_ref.clone(),
                    quote: self.quote.clone(),
                    established_at_ms: self.established_at_ms,
                    review_by_ms: self.review_by_ms,
                };
                pairs.insert((FIREWORKS_PROVIDER.into(), base, mode.into()), row);
            }
            if !found {
                notices.push(format!(
                    "{FIREWORKS_PROVIDER}/{twin}: no base row for {name}"
                ));
            }
        }
        (pairs, notices)
    }
}

fn excluded_variant(name: &str) -> bool {
    name.ends_with("-flex-spot")
        || name.ends_with("-us-spot")
        || name.ends_with("-us")
        || name
            .rsplit_once('-')
            .is_some_and(|(base, _)| base.ends_with("-us"))
}

fn valid_review(established: i64, review: i64) -> bool {
    established > 0 && review.checked_sub(established) == Some(REVIEW_INTERVAL_MS)
}

pub fn fireworks_rule(doc: &str) -> Result<Option<FireworksRule>, String> {
    #[derive(serde::Deserialize)]
    struct Doc {
        fireworks_rule: Option<FireworksRule>,
    }
    let rule = serde_json::from_str::<Doc>(doc)
        .map_err(|error| error.to_string())?
        .fireworks_rule;
    if let Some(rule) = &rule {
        rule.validate()?;
    }
    Ok(rule)
}

pub fn report(notice: &str) {
    eprintln!("fusiform: speed-twins: {notice}");
}

pub fn canonical_id(raw: &str) -> Option<&str> {
    raw.strip_prefix('"')
        .and_then(|raw| raw.strip_suffix('"'))
        .filter(|id| !id.is_empty())
}

fn native_mode(key: &str) -> Option<&str> {
    if !key.starts_with("rate.") {
        return None;
    }
    key.split_once(".mode.")?.1.split('.').next()
}

pub fn is_native_mode_rate(key: &str, mode: &str) -> bool {
    native_mode(key) == Some(mode)
}

pub fn is_missing_rate(value: &serde_json::Value) -> bool {
    value["state"] == "unpriced" && value["reason"] == "missing_rate"
}

pub fn mode_rate_key(key: &str, mode: &str) -> Option<String> {
    let dimension = key.strip_prefix("rate.")?;
    if crate::is_mode_rate(key) {
        return None;
    }
    let (dimension, suffix) = dimension
        .split_once('.')
        .map_or((dimension, String::new()), |(dimension, suffix)| {
            (dimension, format!(".{suffix}"))
        });
    Some(format!("rate.{dimension}.mode.{mode}{suffix}"))
}

pub fn load_reporting_rejects(text: &str) -> (SpeedTwins, Vec<String>) {
    #[derive(serde::Deserialize)]
    struct Doc {
        speed_twins: Vec<serde_json::Value>,
    }
    let doc: Doc = match serde_json::from_str(text) {
        Ok(doc) => doc,
        Err(error) => {
            return (
                BTreeMap::new(),
                vec![format!("speed twins unreadable: {error}")],
            )
        }
    };
    let mut rows = SpeedTwins::new();
    let mut rejects: Vec<_> = fireworks_rule(text)
        .err()
        .map(|error| format!("fireworks_rule: {error}"))
        .into_iter()
        .collect();
    let mut twins = BTreeSet::new();
    for raw in doc.speed_twins {
        let row: SpeedTwin = match serde_json::from_value(raw) {
            Ok(row) => row,
            Err(error) => {
                rejects.push(format!("speed twin did not parse: {error}"));
                continue;
            }
        };
        let key = (
            row.provider_id.clone(),
            row.base_model_id.clone(),
            row.mode.clone(),
        );
        let invalid = if [
            &row.provider_id,
            &row.base_model_id,
            &row.twin_model_id,
            &row.label,
            &row.api_card,
            &row.source_ref,
            &row.quote,
        ]
        .iter()
        .any(|field| field.trim().is_empty())
        {
            Some("empty identity, label, API card, source or quote")
        } else if ServiceTier::from_name(&row.mode).is_none() {
            Some("mode must name a supported service level")
        } else if !row
            .api_card
            .split_once('/')
            .is_some_and(|(provider, model)| {
                !provider.is_empty()
                    && !model.is_empty()
                    && !model.contains('/')
                    && !row.api_card.chars().any(char::is_whitespace)
            })
        {
            Some("api_card must be provider/model")
        } else if !valid_review(row.established_at_ms, row.review_by_ms) {
            Some("review_by_ms must be 60 days after established_at_ms")
        } else if rows.contains_key(&key)
            || twins.contains(&(row.provider_id.clone(), row.twin_model_id.clone()))
        {
            Some("duplicate base mode or twin identity")
        } else {
            None
        };
        if let Some(reason) = invalid {
            rejects.push(format!("speed twin {}/{}: {reason}", key.0, key.1));
        } else {
            twins.insert((row.provider_id.clone(), row.twin_model_id.clone()));
            rows.insert(key, row);
        }
    }
    let bases: BTreeSet<_> = rows
        .values()
        .map(|row| (row.provider_id.clone(), row.base_model_id.clone()))
        .collect();
    rows.retain(|_, row| {
        if bases.contains(&(row.provider_id.clone(), row.twin_model_id.clone())) {
            rejects.push(format!(
                "speed twin {}/{}: a twin is also a base",
                row.provider_id, row.twin_model_id
            ));
            false
        } else {
            true
        }
    });
    (rows, rejects)
}

pub fn missing_seed_rows(rows: &SpeedTwins, seed: &serde_json::Value) -> Vec<String> {
    rows.values()
        .flat_map(|row| {
            [&row.base_model_id, &row.twin_model_id]
                .into_iter()
                .filter(|model| seed[&row.provider_id]["models"].get(*model).is_none())
                .map(|model| {
                    format!(
                        "{}/{model}: speed twin identity is missing from the seed",
                        row.provider_id
                    )
                })
        })
        .collect()
}

pub fn native_mode_collisions(
    rows: &SpeedTwins,
    catalog: &fusiform_core::normalize::NormalizedCatalog,
) -> Vec<String> {
    rows.values().filter(|row| catalog.models().any(|model| {
        model.key.provider_id == row.provider_id && model.key.model_id == row.base_model_id
            && model.rates.iter().any(|rate| matches!(&rate.condition, fusiform_core::RateCondition::Mode { name } if name == &row.mode))
    })).map(|row| format!("{}/{}: native .mode.{} collides with a speed twin; remove or correct the curated pair", row.provider_id, row.base_model_id, row.mode)).collect()
}

pub fn overdue_at(rows: &SpeedTwins, now_ms: i64) -> Vec<String> {
    rows.values().filter(|row| row.review_by_ms < now_ms).map(|row| {
        format!("{}/{} -> {}: re-verify {} and re-date established_at_ms and review_by_ms (60 days later), or remove the speed twin", row.provider_id, row.base_model_id, row.twin_model_id, row.source_ref)
    }).collect()
}
