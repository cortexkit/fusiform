//! First-party prompt-cache lifetime rules and guarded write prices.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const REVIEW_INTERVAL_MS: i64 = 60 * 86_400_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Multiplier {
    pub numerator: u64,
    pub denominator: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Rule {
    pub provider_id: String,
    pub model_ids: Vec<String>,
    pub lifetimes: Vec<String>,
    #[serde(default)]
    pub multipliers: BTreeMap<String, Multiplier>,
    pub source_ref: String,
    pub quote: String,
    /// When the vendor's documents show these lifetimes and prices in force.
    /// Dated reads apply the rule from then on. Without it, the rule starts
    /// when it is first served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_at_ms: Option<i64>,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
}

pub type Rules = BTreeMap<(String, String), Rule>;

pub fn load_reporting_rejects(doc: &str) -> (Rules, Vec<String>) {
    #[derive(Deserialize)]
    struct Document {
        schema: String,
        rules: Vec<Value>,
    }
    let mut rules = Rules::new();
    let mut rejects = Vec::new();
    let doc: Document = match serde_json::from_str(doc) {
        Ok(doc) => doc,
        Err(error) => return (rules, vec![error.to_string()]),
    };
    if doc.schema != "cache-lifetimes/v1" {
        return (rules, vec!["unknown cache-lifetimes schema".into()]);
    }
    for (index, raw) in doc.rules.into_iter().enumerate() {
        let rule: Rule = match serde_json::from_value(raw) {
            Ok(rule) => rule,
            Err(error) => {
                rejects.push(format!("rule {index}: {error}"));
                continue;
            }
        };
        let valid_lifetimes = match rule.provider_id.as_str() {
            "openai" => matches!(
                rule.lifetimes
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice(),
                ["30m", "12h"] | ["in_memory", "24h"] | ["24h"]
            ),
            "anthropic" | "moonshotai" => rule.lifetimes == ["5m", "1h"],
            _ => false,
        };
        let priced = rule
            .lifetimes
            .first()
            .is_some_and(|ttl| ttl == "30m" || ttl == "5m");
        if !valid_lifetimes
            || rule.model_ids.is_empty()
            || rule.model_ids.iter().any(|id| id.trim().is_empty())
            || rule.model_ids.iter().collect::<BTreeSet<_>>().len() != rule.model_ids.len()
            || rule.source_ref.trim().is_empty()
            || rule.quote.trim().is_empty()
            || rule.established_at_ms <= 0
            || rule
                .effective_at_ms
                .is_some_and(|at| at <= 0 || at > rule.established_at_ms)
            || rule.review_by_ms.checked_sub(rule.established_at_ms) != Some(REVIEW_INTERVAL_MS)
            || (priced
                && (rule.multipliers.len() != rule.lifetimes.len()
                    || rule
                        .lifetimes
                        .iter()
                        .any(|ttl| !rule.multipliers.contains_key(ttl))))
            || (!priced && !rule.multipliers.is_empty())
            || rule
                .multipliers
                .values()
                .any(|m| m.numerator == 0 || m.denominator == 0)
        {
            rejects.push(format!(
                "rule {index}: invalid scope, lifetimes, multipliers or provenance"
            ));
            continue;
        }
        for model in &rule.model_ids {
            let key = (rule.provider_id.clone(), model.clone());
            if let std::collections::btree_map::Entry::Vacant(entry) = rules.entry(key) {
                entry.insert(rule.clone());
            } else {
                rejects.push(format!(
                    "rule {index}: duplicate {}/{model}",
                    rule.provider_id
                ));
            }
        }
    }
    (rules, rejects)
}

pub fn overdue_at(rules: &Rules, now_ms: i64) -> Vec<String> {
    rules
        .iter()
        .filter(|(_, rule)| rule.review_by_ms < now_ms)
        .map(|((provider, model), rule)| {
            format!(
                "{provider}/{model}: re-verify {} and re-date the 60-day review",
                rule.source_ref
            )
        })
        .collect()
}

pub fn missing_seed_rows(rules: &Rules, seed: &Value) -> Vec<String> {
    rules
        .keys()
        .filter(|(provider, model)| seed[provider]["models"].get(model).is_none())
        .map(|(provider, model)| format!("{provider}/{model}: missing from embedded seed"))
        .collect()
}

// Refuse rounding: the advertised multiplier must be representable exactly in
// nano-units, and a malformed or borrowed price cannot establish an own rate.
fn nano_amount(value: &Value) -> Option<i64> {
    if value["state"] != "priced" || value.get("inherited_from").is_some() {
        return None;
    }
    let amount = value["units"].as_i64()?;
    let exponent = value["exponent"].as_u64()?;
    if amount < 0 || exponent > 9 {
        return None;
    }
    amount.checked_mul(10_i64.checked_pow((9 - exponent) as u32)?)
}

fn multiplied(input: i64, multiplier: &Multiplier) -> Option<i64> {
    let product = i128::from(input).checked_mul(i128::from(multiplier.numerator))?;
    let divisor = i128::from(multiplier.denominator);
    if product % divisor != 0 {
        return None;
    }
    i64::try_from(product / divisor).ok()
}

fn input_suffix(key: &str) -> Option<&str> {
    let suffix = key.strip_prefix("rate.input")?;
    (suffix.is_empty()
        || suffix
            .strip_prefix(".above_context.")
            .is_some_and(|n| n.parse::<u64>().is_ok()))
    .then_some(suffix)
}

/// The write prices per lifetime that another provider's plan borrows together
/// with this row's stored prices.
pub fn derived_write_prices(
    rules: &Rules,
    provider: &str,
    model: &str,
    stored: &crate::RawFacts,
) -> Vec<(String, Value)> {
    let mut rates: BTreeMap<String, Value> = stored
        .iter()
        .filter(|(key, _)| key.starts_with(crate::RATE))
        .map(|(key, raw)| (key.clone(), crate::fact_for_the_wire(raw)))
        .collect();
    apply(rules, provider, model, &mut rates);
    rates.retain(|key, _| key.contains(".ttl."));
    rates.into_iter().collect()
}

/// Return whether the row's cache-write prices disagree with the price
/// implied by the shortest TTL.
/// Lifetimes survive a mismatch, but no derived price from that row does.
pub fn apply(
    rules: &Rules,
    provider: &str,
    model: &str,
    facts: &mut BTreeMap<String, Value>,
) -> bool {
    let Some(rule) = rules.get(&(provider.to_string(), model.to_string())) else {
        return false;
    };
    facts.insert(
        "capability.cache_lifetimes".into(),
        serde_json::json!(rule.lifetimes),
    );
    if rule.multipliers.is_empty() {
        return false;
    }
    let shortest = &rule.multipliers[&rule.lifetimes[0]];
    let mut suffixes: BTreeSet<String> = facts
        .keys()
        .filter_map(|key| input_suffix(key).map(str::to_string))
        .collect();
    suffixes.insert(String::new());
    for key in facts.keys() {
        if let Some(suffix) = key.strip_prefix("rate.cache_write") {
            if suffix
                .strip_prefix(".above_context.")
                .is_some_and(|n| n.parse::<u64>().is_ok())
            {
                suffixes.insert(suffix.to_string());
            }
        }
    }
    let mut derived = Vec::new();
    for suffix in suffixes {
        let input = facts
            .get(&format!("rate.input{suffix}"))
            .and_then(nano_amount);
        let write = facts.get(&format!("rate.cache_write{suffix}"));
        let expected = input.and_then(|amount| multiplied(amount, shortest));
        if expected.is_none() || expected != write.and_then(nano_amount) {
            return true;
        }
        for ttl in &rule.lifetimes {
            let Some(amount) = multiplied(input.unwrap(), &rule.multipliers[ttl]) else {
                return true;
            };
            let mut value = write.unwrap().clone();
            value["units"] = amount.into();
            value["exponent"] = 9.into();
            derived.push((format!("rate.cache_write{suffix}.ttl.{ttl}"), value));
        }
    }
    facts.extend(derived);
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn moonshot_rules_need_both_lifetimes_and_a_plausible_start() {
        let rule = json!({
            "provider_id":"moonshotai", "model_ids":["kimi"], "lifetimes":["5m","1h"],
            "multipliers":{"5m":{"numerator":1,"denominator":1}, "1h":{"numerator":2,"denominator":1}},
            "source_ref":"https://example.test/prices", "quote":"Synthetic prices",
            "effective_at_ms":1000, "established_at_ms":2000,
            "review_by_ms":2000 + REVIEW_INTERVAL_MS,
        });
        let load = |rule: &Value| {
            load_reporting_rejects(
                &json!({"schema":"cache-lifetimes/v1", "rules":[rule]}).to_string(),
            )
        };
        let (rules, rejects) = load(&rule);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(rules.len(), 1);
        for (field, value) in [
            ("lifetimes", json!(["5m"])),
            ("lifetimes", json!(["30m", "12h"])),
            ("effective_at_ms", json!(0)),
            ("effective_at_ms", json!(2001)),
        ] {
            let mut planted = rule.clone();
            planted[field] = value.clone();
            let (rules, rejects) = load(&planted);
            assert!(rules.is_empty() && rejects.len() == 1, "{field}: {value}");
        }
    }

    #[test]
    fn cache_lifetime_math_is_exact_and_tier_mismatch_withholds_the_whole_card() {
        assert_eq!(
            multiplied(
                1,
                &Multiplier {
                    numerator: 5,
                    denominator: 4
                }
            ),
            None
        );
        assert_eq!(
            multiplied(
                i64::MAX,
                &Multiplier {
                    numerator: 5,
                    denominator: 2
                }
            ),
            None
        );
        let (rules, _) = load_reporting_rejects(include_str!(
            "../../fusiform-module/data/cache-lifetimes.json"
        ));
        let rate = |units| json!({"state":"priced", "units":units, "exponent":9});
        let mut facts = BTreeMap::from([
            ("rate.input".into(), rate(2_000_000_000_i64)),
            ("rate.cache_write".into(), rate(2_500_000_000_i64)),
            (
                "rate.input.above_context.272000".into(),
                rate(4_000_000_000_i64),
            ),
            (
                "rate.cache_write.above_context.272000".into(),
                rate(4_999_999_999_i64),
            ),
        ]);
        assert!(apply(&rules, "openai", "gpt-6.1-sol", &mut facts));
        assert!(facts.contains_key("capability.cache_lifetimes"));
        assert!(!facts.keys().any(|key| key.contains(".ttl.")));
        let mut unlisted = facts.clone();
        unlisted.remove("capability.cache_lifetimes");
        assert!(!apply(&rules, "gateway", "gpt-6.1-sol", &mut unlisted));
        assert!(!unlisted.contains_key("capability.cache_lifetimes"));
    }
}
