//! Parse curated subscription prices without depending on their storage.

/// One curated row: a price, or a positive refusal saying why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPrice {
    pub provider_id: String,
    pub tier: String,
    /// The vendor's current display name, independent of the tier key.
    pub name: Option<String>,
    /// `None` means the tier was observed and no price is published for it at
    /// `source_ref`. That is a claim rather than a gap, which is why
    /// `refusal_reason` is required alongside it.
    pub price: Option<Amount>,
    /// Served on this plan's `plan.prices` row, never part of the stored price claim.
    pub quota_value: Option<fusiform_protocol::QuotaValueWire>,
    /// Speed tiers the plan includes, served on its `plan.prices` row and not
    /// part of the stored price claim.
    pub service_tiers: Option<fusiform_protocol::ServiceTiersWire>,
    /// Model-specific speed tiers share this plan's dated claim.
    pub model_service_tiers: Vec<ModelServiceTier>,
    /// Concurrent-request limits, served on the plan's `plan.prices` row and
    /// not part of the stored price claim.
    pub concurrency: Option<fusiform_protocol::ConcurrencyWire>,
    pub refusal_reason: Option<String>,
    /// When the price took effect, as best the source allows.
    ///
    /// No vendor of these subscription plans publishes effective dates, so in practice this
    /// is when the source was read, the earliest instant the price can be
    /// defended from. An effective date would imply a date the vendor stated.
    pub boundary_at_ms: i64,
    pub established_by: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
    pub source_ref: String,
}

/// A model group inherits its provider and plan key from the containing cell.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelServiceTier {
    pub mode: ServiceTier,
    pub models: Vec<String>,
    pub included_usage_rate: QuotaDecimal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_rate: Option<QuotaDecimal>,
    pub source_ref: String,
    pub quote: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
}

impl ModelServiceTier {
    pub fn into_wire(self, provider_id: String, tier: String) -> ServiceTierModelWire {
        let Self {
            mode,
            models,
            included_usage_rate,
            credit_rate,
            source_ref,
            quote,
            established_at_ms,
            review_by_ms,
        } = self;
        ServiceTierModelWire {
            provider_id,
            tier,
            mode,
            models,
            included_usage_rate,
            credit_rate,
            source_ref,
            quote,
            established_at_ms,
            review_by_ms,
        }
    }
}

/// A subscription price in minor units, matching the catalog's money shape.
///
/// A price is money and must not become a float here for the same reason it
/// must not there: 20.00 is not representable in binary floating point, and a
/// figure that feeds a ratio is exactly where that bites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Amount {
    pub minor_units: i64,
    pub exponent: i32,
    pub currency: String,
    pub period: String,
}

/// Parse, returning the rows and a reason for each one refused.
///
/// Release validation treats any reject as fatal. Returning the accepted
/// rows separately lets the embedded catalog keep serving usable prices and
/// report defects with their source positions.
pub fn load_reporting_rejects(doc: &str) -> (Vec<PlanPrice>, Vec<String>) {
    load(doc, true)
}

/// Signed documents can predate plan names; a name they do carry must be valid.
pub fn load_stored_reporting_rejects(doc: &str) -> (Vec<PlanPrice>, Vec<String>) {
    load(doc, false)
}

/// Build an exact plan-key check from the accepted rows of a plan-prices
/// document, so charge-basis plan entries can only name listed plans.
pub fn known_keys(doc: Option<&serde_json::Value>) -> impl Fn(&str, &str) -> bool {
    let mut providers = std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
    if let Some(doc) = doc {
        for plan in load_stored_reporting_rejects(&doc.to_string()).0 {
            providers
                .entry(plan.provider_id)
                .or_default()
                .insert(plan.tier);
        }
    }
    move |provider, tier| {
        providers
            .get(provider)
            .is_some_and(|tiers| tiers.contains(tier))
    }
}

// OpenAI has not published a crosswalk from these keys to its current plan names.
const PRICED_KEYS_WITHOUT_A_SOURCED_NAME: &[(&str, &str)] = &[
    ("openai", "pro_100"),
    ("openai", "pro_200"),
    ("openai", "pro_500"),
];

const MAX_NAME_CHARS: usize = 128;

fn load(doc: &str, authoring: bool) -> (Vec<PlanPrice>, Vec<String>) {
    let mut rows = Vec::new();
    let mut rejects = Vec::new();

    let parsed: serde_json::Value = match serde_json::from_str(doc) {
        Ok(v) => v,
        Err(e) => return (rows, vec![format!("the document is not JSON: {e}")]),
    };

    let Some(cells) = parsed["cells"].as_array() else {
        return (rows, vec!["no `cells` array".to_string()]);
    };

    for (i, cell) in cells.iter().enumerate() {
        let at = |what: &str| format!("cell {i}: {what}");

        let (Some(provider_id), Some(tier)) = (cell["provider_id"].as_str(), cell["tier"].as_str())
        else {
            rejects.push(at("missing provider_id or tier"));
            continue;
        };

        // Every provenance field is required, and a missing one is a REJECT
        // rather than a default. A row whose establisher defaulted to empty
        // would serve exactly like one whose establisher is real, and the whole
        // point of this plane is that a hand-authored fact carries who stated
        // it.
        let (
            Some(boundary_at_ms),
            Some(established_at_ms),
            Some(review_by_ms),
            Some(established_by),
            Some(source_ref),
        ) = (
            cell["boundary_at_ms"].as_i64(),
            cell["established_at_ms"].as_i64(),
            cell["review_by_ms"].as_i64(),
            cell["established_by"].as_str(),
            cell["source_ref"].as_str(),
        )
        else {
            rejects.push(at(
                "missing provenance: boundary, establisher, or review date",
            ));
            continue;
        };

        let price_value = &cell["price"];
        let refusal = cell["refusal_reason"].as_str();

        // The same coherence the table enforces, checked here so a malformed
        // row is named with its cell index rather than arriving as a SQLite
        // constraint violation with no file position in it.
        let price = if price_value.is_null() {
            let Some(reason) = refusal else {
                rejects.push(at(
                    "no price and no refusal_reason: an absent price must say WHICH \
                     absence it is, because 'not observed' and 'observed and unpriced' \
                     are different states and only one is work",
                ));
                continue;
            };
            let _ = reason;
            None
        } else {
            if refusal.is_some() {
                rejects.push(at(
                    "carries both a price and a refusal_reason: a row cannot state a \
                     price and explain why it has none",
                ));
                continue;
            }
            let (Some(minor_units), Some(exponent), Some(currency), Some(period)) = (
                price_value["minor_units"].as_i64(),
                price_value["exponent"].as_i64(),
                price_value["currency"].as_str(),
                price_value["period"].as_str(),
            ) else {
                rejects.push(at(
                    "incomplete price: a value without its exponent, currency and \
                     period is a number rather than an amount",
                ));
                continue;
            };
            let Ok(exponent) = i32::try_from(exponent) else {
                rejects.push(at(&format!(
                    "price exponent {exponent} is outside the supported range"
                )));
                continue;
            };
            // Published documents are reparsed during verification and replay.
            // Keep these strings owned so discarding the rows frees them.
            Some(Amount {
                minor_units,
                exponent,
                currency: currency.to_owned(),
                period: period.to_owned(),
            })
        };

        let name = match cell.get("name") {
            Some(value) => match value.as_str() {
                Some(name)
                    if !name.is_empty()
                        && name.trim() == name
                        && name.chars().count() <= MAX_NAME_CHARS =>
                {
                    Some(name.to_owned())
                }
                _ => {
                    rejects.push(at(&format!(
                        "name must be a non-empty, trimmed string of at most {MAX_NAME_CHARS} characters"
                    )));
                    continue;
                }
            },
            None if authoring
                && price.is_some()
                && !PRICED_KEYS_WITHOUT_A_SOURCED_NAME.contains(&(provider_id, tier)) =>
            {
                rejects.push(at("a priced cell requires name"));
                continue;
            }
            None => None,
        };

        // The same cell twice is a contradiction in an AUTHORED artifact, and
        // it is refused here rather than by a unique index in the store.
        //
        // The store must accept the same key at the same vendor instant twice,
        // because that is how a mistyped price is corrected: the vendor's
        // effective date did not change, fusiform's reading of it did. A file
        // carrying the shape twice is a different thing — nobody edits a row by
        // pasting a second copy below it — and whichever copy lost would be
        // silently ignored.
        if let Some(prior) = rows.iter().position(|r: &PlanPrice| {
            r.provider_id == provider_id && r.tier == tier && r.boundary_at_ms == boundary_at_ms
        }) {
            rejects.push(at(&format!(
                "duplicates cell {prior}: {provider_id}/{tier} already has a row at \
                 this boundary, and one of the two would be silently ignored"
            )));
            continue;
        }

        // A bad multiplier must not erase an independently sourced price.
        let quota_value = match cell.get("quota_value") {
            None => None,
            Some(value) => match parse_quota_value(value, price.is_some()) {
                Ok(value) => Some(value),
                Err(reason) => {
                    rejects.push(at(&format!("quota_value: {reason}")));
                    None
                }
            },
        };

        // Invalid entitlements must not discard an independently sourced price.
        let service_tiers = match cell.get("service_tiers") {
            None => None,
            Some(value) => match parse_service_tiers(value) {
                Ok(value) => Some(value),
                Err(reason) => {
                    rejects.push(at(&format!("service_tiers: {reason}")));
                    None
                }
            },
        };

        let model_service_tiers = match cell.get("model_service_tiers") {
            None => Vec::new(),
            Some(value) => match serde_json::from_value::<Vec<ModelServiceTier>>(value.clone())
                .map_err(|error| error.to_string())
                .and_then(|entries| {
                    validate_model_service_tiers(&entries, provider_id, tier, price.is_some())?;
                    Ok(entries)
                }) {
                Ok(entries) => entries,
                Err(reason) => {
                    rejects.push(at(&format!("model_service_tiers: {reason}")));
                    continue;
                }
            },
        };

        // A malformed cap must not erase an independently sourced price.
        let concurrency = match cell.get("concurrency") {
            None => None,
            Some(value) => match parse_concurrency(value) {
                Ok(value) => Some(value),
                Err(reason) => {
                    rejects.push(at(&format!("concurrency: {reason}")));
                    None
                }
            },
        };

        rows.push(PlanPrice {
            provider_id: provider_id.to_string(),
            tier: tier.to_string(),
            name,
            price,
            quota_value,
            service_tiers,
            model_service_tiers,
            concurrency,
            refusal_reason: refusal.map(str::to_string),
            boundary_at_ms,
            established_by: established_by.to_string(),
            established_at_ms,
            review_by_ms,
            source_ref: source_ref.to_string(),
        });
    }

    (rows, rejects)
}

/// Refuse cells that take effect after a new document can be published. Replay
/// treats a plan's latest date as its current claim, so a later change to the
/// plan could start such a price early or bring a cancelled one back.
pub fn validate_in_force(plans: &[PlanPrice], published_at_ms: i64) -> Result<(), String> {
    for plan in plans {
        if plan.boundary_at_ms > published_at_ms {
            return Err(format!(
                "{}/{}: boundary_at_ms {} is in the future; publish this price on the day it takes effect",
                plan.provider_id, plan.tier, plan.boundary_at_ms
            ));
        }
    }
    Ok(())
}

/// Refuse speed tiers and concurrency limits on a new cell without a price. Such
/// a cell is served without them, so they would only look recorded.
pub fn validate_entitlements(plans: &[PlanPrice]) -> Result<(), String> {
    for plan in plans.iter().filter(|plan| plan.price.is_none()) {
        for (field, present) in [
            ("service_tiers", plan.service_tiers.is_some()),
            ("concurrency", plan.concurrency.is_some()),
        ] {
            if present {
                return Err(format!(
                    "{}/{}: a cell without a price cannot carry {field}",
                    plan.provider_id, plan.tier
                ));
            }
        }
    }
    Ok(())
}

/// Validate one model speed-tier list, including when it is read back from
/// the stored plan era.
pub fn validate_model_service_tiers(
    entries: &[ModelServiceTier],
    provider: &str,
    tier: &str,
    priced: bool,
) -> Result<(), String> {
    if !entries.is_empty() && (!priced || provider.trim().is_empty() || tier.trim().is_empty()) {
        return Err("model speed tiers require a known, priced plan".into());
    }
    let mut seen_fast = std::collections::BTreeSet::new();
    let mut seen_ultrafast = std::collections::BTreeSet::new();
    for entry in entries {
        if entry.models.is_empty() {
            return Err("mode must list at least one model".into());
        }
        let seen = match entry.mode {
            ServiceTier::Fast => &mut seen_fast,
            ServiceTier::Ultrafast => &mut seen_ultrafast,
            _ => return Err("plan speed tiers must be fast or ultrafast".into()),
        };
        for id in &entry.models {
            let valid = id.split_once('/').is_some_and(|(p, model)| {
                p == provider
                    && !model.is_empty()
                    && !id.chars().any(|c| c.is_whitespace() || c.is_control())
            });
            if !valid {
                return Err(format!("model {id:?} must be qualified by {provider:?}"));
            }
            if !seen.insert(id) {
                return Err(format!(
                    "model {id:?} is listed more than once for {:?}",
                    entry.mode
                ));
            }
        }
        validate_rates(entry.included_usage_rate, entry.credit_rate)?;
        if entry.source_ref.trim().is_empty() || entry.quote.trim().is_empty() {
            return Err("source_ref and quote must not be empty".into());
        }
        if entry.review_by_ms <= entry.established_at_ms {
            return Err("review_by_ms must be after established_at_ms".into());
        }
    }
    Ok(())
}

/// Check lists already parsed with `load_reporting_rejects` against a catalog.
pub fn validate_model_service_tier_membership(
    plans: &[PlanPrice],
    known_model: impl Fn(&str, &str) -> bool,
) -> Result<(), String> {
    let mut unknown = Vec::new();
    for plan in plans {
        for id in plan
            .model_service_tiers
            .iter()
            .flat_map(|entry| &entry.models)
        {
            if !id
                .split_once('/')
                .is_some_and(|(provider, model)| known_model(provider, model))
            {
                unknown.push(format!(
                    "{}/{}: unknown catalog model {id:?}",
                    plan.provider_id, plan.tier
                ));
            }
        }
    }
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(unknown.join("; "))
    }
}

fn parse_quota_value(
    value: &serde_json::Value,
    has_price: bool,
) -> Result<fusiform_protocol::QuotaValueWire, String> {
    use fusiform_protocol::QuotaValueWire;
    if !has_price {
        return Err("a refusal row has no subscription dollar to divide by".to_string());
    }
    let value: QuotaValueWire = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    match &value {
        QuotaValueWire::Measured {
            low,
            high,
            basis,
            token_mix,
            established_by,
            source_ref,
            as_of_ms,
            review_by_ms,
        } => {
            if low.units <= 0 || high.units <= 0 || low.exponent > 6 || high.exponent > 6 {
                return Err("endpoints must be positive exact decimals with exponent <= 6".into());
            }
            // Scale in integers, including differently scaled endpoints. i128
            // holds every i64 endpoint multiplied by at most a million.
            if i128::from(low.units) * 10i128.pow(6 - low.exponent)
                > i128::from(high.units) * 10i128.pow(6 - high.exponent)
            {
                return Err("low is greater than high".into());
            }
            if [basis, token_mix, established_by, source_ref]
                .iter()
                .any(|s| s.trim().is_empty())
            {
                return Err("required strings must not be empty".into());
            }
            if review_by_ms <= as_of_ms {
                return Err("review_by_ms must be after as_of_ms".into());
            }
        }
        QuotaValueWire::NotEstablished { refusal_reason, .. } => {
            if refusal_reason.trim().is_empty() {
                return Err("refusal_reason must not be empty".into());
            }
        }
    }
    Ok(value)
}

fn parse_service_tiers(
    value: &serde_json::Value,
) -> Result<fusiform_protocol::ServiceTiersWire, String> {
    use fusiform_protocol::ServiceTiersWire;
    let wire: ServiceTiersWire =
        serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    // Wire readers tolerate additive fields, but curation should still catch
    // misspelled keys rather than quietly dropping the author's intent.
    let reject_unknown = |object: &serde_json::Value, allowed: &[&str]| {
        if let Some(key) = object
            .as_object()
            .into_iter()
            .flat_map(|obj| obj.keys())
            .find(|key| !allowed.contains(&key.as_str()))
        {
            return Err(format!("unknown field {key:?}"));
        }
        Ok(())
    };
    match &wire {
        ServiceTiersWire::Established {
            tiers,
            source_ref,
            established_by,
            established_at_ms,
            review_by_ms,
        } => {
            reject_unknown(
                value,
                &[
                    "state",
                    "tiers",
                    "source_ref",
                    "established_by",
                    "established_at_ms",
                    "review_by_ms",
                ],
            )?;
            if tiers.is_empty() {
                return Err("an established entitlement must list at least one tier".into());
            }
            for (i, tier) in tiers.iter().enumerate() {
                if !matches!(tier.tier, ServiceTier::Fast | ServiceTier::Ultrafast) {
                    return Err("plan speed tiers must be fast or ultrafast".into());
                }
                if tiers[..i].iter().any(|prior| prior.tier == tier.tier) {
                    return Err("a service tier is listed more than once".into());
                }
                reject_unknown(
                    &value["tiers"][i],
                    &["tier", "included_usage_rate", "credit_rate"],
                )?;
                validate_rates(tier.included_usage_rate, tier.credit_rate)?;
            }
            if [source_ref, established_by]
                .iter()
                .any(|s| s.trim().is_empty())
            {
                return Err("required strings must not be empty".into());
            }
            if review_by_ms <= established_at_ms {
                return Err("review_by_ms must be after established_at_ms".into());
            }
        }
        ServiceTiersWire::NotEstablished { refusal_reason, .. } => {
            reject_unknown(value, &["state", "refusal_reason", "review_by_ms"])?;
            if refusal_reason.trim().is_empty() {
                return Err("refusal_reason must not be empty".into());
            }
        }
    }
    Ok(wire)
}

fn validate_rates(included: QuotaDecimal, credit: Option<QuotaDecimal>) -> Result<(), String> {
    if std::iter::once(included)
        .chain(credit)
        .any(|rate| rate.units <= 0 || rate.exponent > 6)
    {
        return Err("rates must be positive exact decimals with exponent <= 6".into());
    }
    Ok(())
}

fn parse_concurrency(
    value: &serde_json::Value,
) -> Result<fusiform_protocol::ConcurrencyWire, String> {
    use fusiform_protocol::{ConcurrencyScope, ConcurrencyWire};
    if value
        .get("per_model")
        .is_some_and(serde_json::Value::is_null)
    {
        return Err("per_model must be a map when present".into());
    }
    let value: ConcurrencyWire =
        serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    if value.limit == 0 {
        return Err("limit must be a positive integer".into());
    }
    if let Some(per_model) = &value.per_model {
        if value.scope != ConcurrencyScope::AccountModel {
            return Err("per_model requires account_model scope".into());
        }
        if per_model.values().any(|limit| *limit == 0) {
            return Err("per_model limits must be positive integers".into());
        }
    }
    if [&value.source_ref, &value.quote]
        .iter()
        .any(|s| s.trim().is_empty())
    {
        return Err("source_ref and quote must not be empty".into());
    }
    if value.review_by_ms <= value.established_at_ms {
        return Err("review_by_ms must be after established_at_ms".into());
    }
    Ok(value)
}
use fusiform_protocol::{QuotaDecimal, ServiceTier, ServiceTierModelWire};

#[cfg(test)]
mod tests {
    use super::{load_reporting_rejects, load_stored_reporting_rejects};
    use serde_json::{json, Value};

    fn priced_document(provider: &str, tier: &str) -> Value {
        json!({"cells": [{
            "provider_id": provider, "tier": tier,
            "price": {"minor_units": 100, "exponent": 2, "currency": "USD", "period": "month"},
            "boundary_at_ms": 1, "established_at_ms": 1, "review_by_ms": 2,
            "established_by": "test", "source_ref": "https://example.test/plan",
        }]})
    }

    #[test]
    fn plan_price_names_are_required_on_priced_cells() {
        for (provider, tier) in [
            ("anthropic", "pro_100"),
            ("openai", "plus"),
            ("openai", "pro"),
        ] {
            let doc = priced_document(provider, tier).to_string();
            let (rows, rejects) = load_reporting_rejects(&doc);
            assert!(rows.is_empty());
            assert_eq!(rejects, ["cell 0: a priced cell requires name"]);
            let (stored, rejects) = load_stored_reporting_rejects(&doc);
            assert!(rejects.is_empty());
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].name, None);
        }
    }

    #[test]
    fn plan_price_names_are_validated_even_in_previously_signed_documents() {
        let mut doc = priced_document("openai", "pro_100");
        for invalid in [
            Value::Null,
            json!(""),
            json!(" Pro"),
            json!("Pro "),
            json!("é".repeat(129)),
        ] {
            doc["cells"][0]["name"] = invalid;
            let text = doc.to_string();
            for load in [load_reporting_rejects, load_stored_reporting_rejects] {
                let (rows, rejects) = load(&text);
                assert!(rows.is_empty());
                assert_eq!(rejects, ["cell 0: name must be a non-empty, trimmed string of at most 128 characters"]);
            }
        }
        doc["cells"][0]["name"] = json!("Pro Max");
        let (rows, rejects) = load_stored_reporting_rejects(&doc.to_string());
        assert!(rejects.is_empty());
        assert_eq!(rows[0].name.as_deref(), Some("Pro Max"));
    }
}
