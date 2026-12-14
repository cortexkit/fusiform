//! Load the dated billing basis for sign-in methods and subscription plans.

use std::collections::BTreeSet;

use fusiform_protocol::{ChargeAuthMethod, ChargeBasis, ChargeBasisSource, ChargeBasisWire};
use serde_json::Value;

const REVIEW_INTERVAL_MS: i64 = 60 * 86_400_000;

#[derive(Default)]
pub struct ChargeBasisRows {
    pub entries: Vec<ChargeBasisWire>,
    pub plans: Vec<PlanChargeBasis>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanChargeBasis {
    pub provider_id: String,
    pub tier: String,
    pub basis: ChargeBasis,
    pub established_at_ms: i64,
    pub review_by_ms: Option<i64>,
    pub source: ChargeBasisSource,
}

/// A provider that existed at publication may be absent from today's model catalog.
pub fn load_stored_reporting_rejects(
    doc: &str,
    known_plan: impl Fn(&str, &str) -> bool,
) -> (ChargeBasisRows, Vec<String>) {
    load_where(doc, |_| true, known_plan)
}

/// Validate curation against the caller's catalog. Multiple dates per pair
/// are a timeline; two claims for the same pair on the same date are ambiguous.
pub fn load_where(
    doc: &str,
    known_provider: impl Fn(&str) -> bool,
    known_plan: impl Fn(&str, &str) -> bool,
) -> (ChargeBasisRows, Vec<String>) {
    #[derive(serde::Deserialize)]
    struct Document {
        schema: String,
        entries: Vec<Value>,
        #[serde(default)]
        plans: Vec<Value>,
    }
    let doc = match serde_json::from_str::<Document>(doc) {
        Ok(doc) if doc.schema == "charge-basis/v1" => doc,
        Ok(_) => {
            return (
                ChargeBasisRows::default(),
                vec!["expected schema charge-basis/v1".into()],
            )
        }
        Err(error) => {
            return (
                ChargeBasisRows::default(),
                vec![format!("unreadable document: {error}")],
            )
        }
    };

    let mut rows = ChargeBasisRows::default();
    let mut rejects = Vec::new();
    let mut seen = BTreeSet::new();
    for (i, raw) in doc.entries.into_iter().enumerate() {
        if raw.get("until_ms").is_some() {
            rejects.push(format!("entry {i}: until_ms is computed at read time"));
            continue;
        }
        let row: ChargeBasisWire = match serde_json::from_value(raw) {
            Ok(row) => row,
            Err(error) => {
                rejects.push(format!("entry {i} did not parse: {error}"));
                continue;
            }
        };
        let invalid = validate(&row, &known_provider).err().or_else(|| {
            (!seen.insert((
                row.provider_id.clone(),
                row.auth_method.0.clone(),
                row.established_at_ms,
            )))
            .then(|| "duplicate provider, auth method and date".into())
        });
        if let Some(reason) = invalid {
            rejects.push(format!(
                "entry {i} {}/{}: {reason}",
                row.provider_id, row.auth_method.0
            ));
        } else {
            rows.entries.push(row);
        }
    }
    let mut seen = BTreeSet::new();
    for (i, raw) in doc.plans.into_iter().enumerate() {
        let row: PlanChargeBasis = match serde_json::from_value(raw) {
            Ok(row) => row,
            Err(error) => {
                rejects.push(format!("plan {i} did not parse: {error}"));
                continue;
            }
        };
        let invalid = if row.provider_id.trim().is_empty()
            || row.tier.trim().is_empty()
            || !known_plan(&row.provider_id, &row.tier)
        {
            Some("unknown plan tier".into())
        } else {
            validate_claim(
                &row.basis,
                &row.source,
                row.established_at_ms,
                row.review_by_ms,
            )
            .err()
            .or_else(|| {
                (!seen.insert((
                    row.provider_id.clone(),
                    row.tier.clone(),
                    row.established_at_ms,
                )))
                .then(|| "duplicate provider, tier and date".into())
            })
        };
        if let Some(reason) = invalid {
            rejects.push(format!(
                "plan {i} {}/{}: {reason}",
                row.provider_id, row.tier
            ));
        } else {
            rows.plans.push(row);
        }
    }
    (rows, rejects)
}

fn validate(row: &ChargeBasisWire, known_provider: impl Fn(&str) -> bool) -> Result<(), String> {
    if row.provider_id.trim().is_empty() || !known_provider(&row.provider_id) {
        return Err("unknown catalog provider".into());
    }
    if !matches!(
        row.auth_method.0.as_str(),
        ChargeAuthMethod::APIKEY
            | ChargeAuthMethod::CHATGPT
            | ChargeAuthMethod::OAUTH
            | ChargeAuthMethod::ANTIGRAVITY
            | ChargeAuthMethod::GATEWAY
    ) {
        return Err("unknown auth_method".into());
    }
    validate_claim(
        &row.basis,
        &row.source,
        row.established_at_ms,
        row.review_by_ms,
    )
}

fn validate_claim(
    basis: &ChargeBasis,
    source: &ChargeBasisSource,
    established_at_ms: i64,
    review_by_ms: Option<i64>,
) -> Result<(), String> {
    if !matches!(
        basis.0.as_str(),
        ChargeBasis::METERED_API | ChargeBasis::SUBSCRIPTION_INCLUDED
    ) {
        return Err("unknown basis".into());
    }
    if source.source_ref.trim().is_empty() || source.quote.trim().is_empty() {
        return Err("source reference and source quote must not be empty".into());
    }
    if established_at_ms <= 0 {
        return Err("established_at_ms must be positive".into());
    }
    if review_by_ms
        .is_some_and(|review| review.checked_sub(established_at_ms) != Some(REVIEW_INTERVAL_MS))
    {
        return Err("review_by_ms must be 60 days after established_at_ms".into());
    }
    Ok(())
}
