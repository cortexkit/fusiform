//! Load dated rules for bought credit and extra usage on a plan.

use std::collections::BTreeSet;

use fusiform_protocol::{CreditBillingWire, FactClass, SERVED_FACTS};
use serde_json::Value;

pub fn load_where(
    doc: &str,
    known_provider: impl Fn(&str) -> bool,
) -> (Vec<CreditBillingWire>, Vec<String>) {
    load(doc, |row| validate_write(row, &known_provider))
}

/// Keep words that may have been added since this reader was built.
pub fn load_stored_reporting_rejects(doc: &str) -> (Vec<CreditBillingWire>, Vec<String>) {
    load(doc, |_| Ok(()))
}

fn load(
    doc: &str,
    check: impl Fn(&CreditBillingWire) -> Result<(), String>,
) -> (Vec<CreditBillingWire>, Vec<String>) {
    #[derive(serde::Deserialize)]
    struct Document {
        schema: String,
        entries: Vec<Value>,
    }

    let doc = match serde_json::from_str::<Document>(doc) {
        Ok(doc) if doc.schema == "credit-billing/v1" => doc,
        Ok(_) => return (Vec::new(), vec!["expected schema credit-billing/v1".into()]),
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
        let row: CreditBillingWire = match serde_json::from_value(raw) {
            Ok(row) => row,
            Err(error) => {
                rejects.push(format!("entry {i} did not parse: {error}"));
                continue;
            }
        };
        let result = check(&row).and_then(|()| {
            if row.provider_id.trim().is_empty() {
                return Err("empty provider_id".into());
            }
            crate::charge_basis::validate_evidence(&row.source, row.established_at_ms)?;
            if !seen.insert((
                row.provider_id.clone(),
                row.auth_method.0.clone(),
                row.established_at_ms,
            )) {
                return Err("duplicate provider, auth method and date".into());
            }
            Ok(())
        });
        match result {
            Ok(()) => rows.push(row),
            Err(reason) => rejects.push(format!(
                "entry {i} {}/{}: {reason}",
                row.provider_id, row.auth_method.0
            )),
        }
    }
    (rows, rejects)
}

fn validate_write(
    row: &CreditBillingWire,
    known_provider: impl Fn(&str) -> bool,
) -> Result<(), String> {
    if !known_provider(&row.provider_id) {
        return Err("unknown catalog provider".into());
    }
    if !crate::billing_planes::AUTH_METHODS.contains(&row.auth_method.0.as_str()) {
        return Err("unknown auth_method".into());
    }
    if row.basis != CreditBillingWire::LIST_PRICE {
        return Err("unknown basis".into());
    }
    if row
        .above_context
        .as_deref()
        .is_some_and(|mode| mode != CreditBillingWire::BASE)
    {
        return Err("unknown above_context rule".into());
    }
    if row
        .unstated
        .iter()
        .any(|rule| rule != CreditBillingWire::ABOVE_CONTEXT)
    {
        return Err("unknown unstated rule".into());
    }
    // Review is measured from when the source was read, which can be before
    // the date the billing rule takes effect.
    if row.review_by_ms.is_none_or(|review| review <= 0) {
        return Err("review_by_ms must be positive".into());
    }
    for (key, target) in &row.billed_as {
        if !is_base_rate(key) || !is_base_rate(target) {
            return Err(format!(
                "billed_as must name known rate.<class> keys: {key} -> {target}"
            ));
        }
        if row.billed_as.contains_key(target) {
            return Err(format!(
                "billed_as must not point to itself or another replacement: {key} -> {target}"
            ));
        }
    }
    Ok(())
}

fn is_base_rate(key: &str) -> bool {
    key.strip_prefix("rate.")
        .is_some_and(|class| !class.contains('.'))
        && SERVED_FACTS
            .iter()
            .any(|fact| fact.key == key && fact.class == FactClass::Money)
}
