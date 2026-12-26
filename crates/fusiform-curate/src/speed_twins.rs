//! Sourced speed variants that expose the same model under a separate wire id.
//! Current reads join these claims; neither identity nor derived prices is stored.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use fusiform_protocol::{ModelVariantOfWire, ServiceTier};

const REVIEW_INTERVAL_MS: i64 = 60 * 86_400_000;

pub const KEYS: &[&str] = &["model.mode_of", "route.mode_wire_ids", "route.mode_labels"];
pub const VARIANT_OF: &str = "model.variant_of";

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

pub type FireworksVariants = BTreeMap<String, ModelVariantOfWire>;

#[derive(Default)]
pub struct FireworksResolution {
    pub pairs: SpeedTwins,
    pub variants: FireworksVariants,
    pub notices: Vec<String>,
}

impl FireworksResolution {
    /// Drain the notices to report: the count of ids that stay separate when
    /// that set changed since the last report, and the individual conflicts.
    ///
    /// Returned rather than printed so a caller with a logger (the module) can
    /// record them in its log format without this crate taking a logging
    /// dependency, since the WebAssembly publisher also builds this crate.
    pub fn take_notices(&mut self) -> (Option<usize>, Vec<String>) {
        let separate_count = {
            static LAST_SEPARATE: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
            let mut last = LAST_SEPARATE.lock().unwrap_or_else(|p| p.into_inner());
            changed_separate_count(&mut last, &self.variants)
        };
        (separate_count, std::mem::take(&mut self.notices))
    }
}

fn changed_separate_count(
    last: &mut BTreeSet<String>,
    variants: &FireworksVariants,
) -> Option<usize> {
    // A router with just one level and no region stays separate only when it
    // could not pair with a base model; those conflicts get individual notices.
    let separate_ids = || {
        variants
            .iter()
            .filter(|(_, variant)| variant.region.is_some() || variant.levels.len() > 1)
            .map(|(id, _)| id)
    };
    if last.iter().eq(separate_ids()) {
        return None;
    }
    *last = separate_ids().cloned().collect();
    Some(last.len())
}

pub const FIREWORKS_PROVIDER: &str = "fireworks-ai";
const FIREWORKS_MODEL: &str = "accounts/fireworks/models/";
const FIREWORKS_ROUTER: &str = "accounts/fireworks/routers/";
const FIREWORKS_LEVELS: [ServiceTier; 4] = [
    ServiceTier::Fast,
    ServiceTier::Flex,
    ServiceTier::Spot,
    ServiceTier::Ultrafast,
];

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
            || self
                .levels
                .iter()
                .any(|(name, label)| fireworks_level(name).is_none() || label.trim().is_empty())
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
            FIREWORKS_LEVELS.into_iter().filter_map(move |mode| {
                let twin = format!("{name}-{}", mode.as_str());
                let (_, levels, region) = variant_suffix(&twin);
                (levels.len() == 1 && region.is_none())
                    .then(|| (mode, format!("{FIREWORKS_ROUTER}{twin}")))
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
    ) -> FireworksResolution
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut canonical = BTreeMap::new();
        let mut upstream_levels = BTreeSet::new();
        for (model, facts) in models {
            canonical.entry(model).or_insert(None);
            for (key, raw) in facts {
                if key == "model.canonical_id" {
                    canonical.insert(model, canonical_id(raw));
                } else if let Some(level) = native_mode(key) {
                    if !is_missing_rate(&crate::fact_for_the_wire(raw)) {
                        upstream_levels.insert((model, level));
                    }
                }
            }
        }
        upstream_levels.extend(
            withheld
                .into_iter()
                .filter_map(|(model, key)| native_mode(key).map(|level| (model, level))),
        );
        self.resolve(&canonical, &upstream_levels)
    }

    fn resolve(
        &self,
        models: &BTreeMap<&str, Option<&str>>,
        upstream_levels: &BTreeSet<(&str, &str)>,
    ) -> FireworksResolution {
        let mut result = FireworksResolution::default();
        for (&twin, &canonical) in models {
            let Some(name) = twin.strip_prefix(FIREWORKS_ROUTER) else {
                continue;
            };
            let (name, levels, region) = variant_suffix(name);
            if name.is_empty() || (levels.is_empty() && region.is_none()) {
                continue;
            }
            let model_base = format!("{FIREWORKS_MODEL}{name}");
            if levels.len() != 1 || region.is_some() {
                result.variants.insert(
                    twin.into(),
                    ModelVariantOfWire {
                        model_id: models
                            .contains_key(model_base.as_str())
                            .then_some(model_base),
                        levels,
                        region: region.map(str::to_owned),
                    },
                );
                continue;
            }
            let mode = levels[0].as_str();
            let Some(label) = self.levels.get(mode) else {
                continue;
            };
            let mut found = false;
            let mut matched_model = false;
            let mut paired = false;
            for prefix in [FIREWORKS_MODEL, FIREWORKS_ROUTER] {
                let base = format!("{prefix}{name}");
                let Some(&base_canonical) = models.get(base.as_str()) else {
                    continue;
                };
                found = true;
                if canonical.is_none() || canonical != base_canonical {
                    result.notices.push(format!(
                        "{FIREWORKS_PROVIDER}/{twin}: {base} has no matching model.canonical_id"
                    ));
                    continue;
                }
                matched_model |= prefix == FIREWORKS_MODEL;
                if upstream_levels.contains(&(base.as_str(), mode)) {
                    result.notices.push(format!(
                        "{FIREWORKS_PROVIDER}/{base}: upstream .mode.{mode} conflicts with {twin}; keeping the upstream level"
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
                paired = true;
                result
                    .pairs
                    .insert((FIREWORKS_PROVIDER.into(), base, mode.into()), row);
            }
            if !found {
                result.notices.push(format!(
                    "{FIREWORKS_PROVIDER}/{twin}: no base row for {name}"
                ));
            }
            if !paired {
                result.variants.insert(
                    twin.into(),
                    ModelVariantOfWire {
                        model_id: matched_model.then_some(model_base),
                        levels,
                        region: None,
                    },
                );
            }
        }
        result
    }
}

fn fireworks_level(name: &str) -> Option<ServiceTier> {
    FIREWORKS_LEVELS
        .into_iter()
        .find(|level| level.as_str() == name)
}

fn variant_suffix(mut name: &str) -> (&str, Vec<ServiceTier>, Option<&str>) {
    let mut levels = Vec::new();
    while let Some((base, suffix)) = name.rsplit_once('-') {
        if let Some(level) = fireworks_level(suffix) {
            levels.push(level);
            name = base;
        } else {
            if suffix.len() == 2 && suffix.bytes().all(|byte| byte.is_ascii_lowercase()) {
                levels.reverse();
                return (base, levels, Some(suffix));
            }
            break;
        }
    }
    levels.reverse();
    (name, levels, None)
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

/// Whether an upstream row prices a level itself. A withheld rate still
/// occupies its level, so a twin's price cannot stand in for it.
pub fn publishes_mode<'a>(
    facts: impl IntoIterator<Item = (&'a str, &'a str)>,
    withheld: impl IntoIterator<Item = &'a str>,
    mode: &str,
) -> bool {
    facts.into_iter().any(|(key, raw)| {
        is_native_mode_rate(key, mode) && !is_missing_rate(&crate::fact_for_the_wire(raw))
    }) || withheld
        .into_iter()
        .any(|key| is_native_mode_rate(key, mode))
}

pub fn is_missing_rate(value: &serde_json::Value) -> bool {
    value["state"] == "unpriced" && value["reason"] == "missing_rate"
}

pub fn mode_rate_key(key: &str, mode: &str) -> Option<String> {
    let dimension = key.strip_prefix("rate.")?;
    if crate::is_mode_rate(key) {
        return None;
    }
    // The twin's lifetime price stays exact; only insert the level selector.
    if let Some((base, ttl)) = dimension.split_once(".ttl.") {
        let family = if base == "cache_write" {
            "rate.cache_write.mode.<level>.ttl.<lifetime>"
        } else {
            "rate.cache_write.above_context.<n>.mode.<level>.ttl.<lifetime>"
        };
        let key = format!("rate.{base}.mode.{mode}.ttl.{ttl}");
        return fusiform_protocol::served_fact_key_matches(family, &key).then_some(key);
    }
    // The protocol names a context tier before the level.
    let mut end = dimension.find('.').unwrap_or(dimension.len());
    if let Some(threshold) = dimension[end..].strip_prefix(".above_context.") {
        end = dimension.len() - threshold.len() + threshold.find('.').unwrap_or(threshold.len());
    }
    // The protocol has no key for a price per character, second or image in a level.
    (end == dimension.len()).then(|| format!("rate.{dimension}.mode.{mode}"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_prices_with_a_key_in_the_protocol_move_into_a_level() {
        for (key, moved) in [
            ("rate.input", Some("rate.input.mode.fast")),
            (
                "rate.input.above_context.200000",
                Some("rate.input.above_context.200000.mode.fast"),
            ),
            ("rate.input_audio.per_second", None),
            ("rate.input.per_character", None),
            (
                "rate.cache_write.ttl.1h",
                Some("rate.cache_write.mode.fast.ttl.1h"),
            ),
            (
                "rate.cache_write.above_context.200000.ttl.1h",
                Some("rate.cache_write.above_context.200000.mode.fast.ttl.1h"),
            ),
            ("rate.input.ttl.1h", None),
            ("rate.input.mode.fast", None),
        ] {
            assert_eq!(mode_rate_key(key, "fast").as_deref(), moved, "{key}");
        }
    }

    #[test]
    fn speed_twins_summary_changes_only_when_separate_ids_change() {
        let variant = |levels, region| ModelVariantOfWire {
            model_id: None,
            levels,
            region,
        };
        let mut last = BTreeSet::new();
        let mut variants = FireworksVariants::new();
        assert_eq!(changed_separate_count(&mut last, &variants), None);

        let regional = variant(vec![ServiceTier::Spot], Some("us".into()));
        variants.insert("a-us-spot".into(), regional.clone());
        variants.insert(
            "b-flex-spot".into(),
            variant(vec![ServiceTier::Flex, ServiceTier::Spot], None),
        );
        assert_eq!(changed_separate_count(&mut last, &variants), Some(2));
        assert_eq!(changed_separate_count(&mut last, &variants), None);

        variants.insert(
            "conflicting-spot".into(),
            variant(vec![ServiceTier::Spot], None),
        );
        assert_eq!(changed_separate_count(&mut last, &variants), None);

        variants.remove("a-us-spot");
        variants.insert("c-us-spot".into(), regional);
        assert_eq!(changed_separate_count(&mut last, &variants), Some(2));
        assert_eq!(changed_separate_count(&mut last, &variants), None);

        variants.clear();
        assert_eq!(changed_separate_count(&mut last, &variants), Some(0));
        assert_eq!(changed_separate_count(&mut last, &variants), None);
    }
}
