//! Load the dated billing basis for provider and sign-in method pairs.

use std::collections::BTreeSet;

use fusiform_protocol::{ChargeAuthMethod, ChargeBasis, ChargeBasisWire};
use serde_json::Value;

const REVIEW_INTERVAL_MS: i64 = 60 * 86_400_000;

/// A provider that existed at publication may be absent from today's catalog.
pub fn load_stored_reporting_rejects(doc: &str) -> (Vec<ChargeBasisWire>, Vec<String>) {
    load_where(doc, |_| true)
}

/// Validate curation against the caller's catalog. Multiple dates per pair
/// are a timeline; two claims for the same pair on the same date are ambiguous.
pub fn load_where(
    doc: &str,
    known_provider: impl Fn(&str) -> bool,
) -> (Vec<ChargeBasisWire>, Vec<String>) {
    #[derive(serde::Deserialize)]
    struct Document {
        schema: String,
        entries: Vec<Value>,
    }
    let doc = match serde_json::from_str::<Document>(doc) {
        Ok(doc) if doc.schema == "charge-basis/v1" => doc,
        Ok(_) => return (Vec::new(), vec!["expected schema charge-basis/v1".into()]),
        Err(error) => return (Vec::new(), vec![format!("unreadable document: {error}")]),
    };

    let mut rows = Vec::new();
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
            rows.push(row);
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
    if !matches!(
        row.basis.0.as_str(),
        ChargeBasis::METERED_API | ChargeBasis::SUBSCRIPTION_INCLUDED
    ) {
        return Err("unknown basis".into());
    }
    if row.source.source_ref.trim().is_empty() || row.source.quote.trim().is_empty() {
        return Err("source reference and source quote must not be empty".into());
    }
    if row.established_at_ms <= 0 {
        return Err("established_at_ms must be positive".into());
    }
    if row
        .review_by_ms
        .is_some_and(|review| review.checked_sub(row.established_at_ms) != Some(REVIEW_INTERVAL_MS))
    {
        return Err("review_by_ms must be 60 days after established_at_ms".into());
    }
    Ok(())
}
