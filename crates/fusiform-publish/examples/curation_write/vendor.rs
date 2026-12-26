use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use fusiform_curate::plan_prices;
use fusiform_module::store_poll::VerifiedStoreHead;
use fusiform_release::{VendorDocument, validate_draft};
use serde_json::{Value, value::RawValue};

use super::{Request, Result, json, metadata, segment};

pub(super) struct Input {
    document: String,
    kind: VendorDocument,
    file: String,
    value: Value,
    note: String,
    source: String,
    review_by: String,
}

impl Input {
    pub(super) fn new(
        document: &str,
        file: &str,
        note: String,
        source: String,
        review_by: String,
    ) -> Result<Self> {
        let kind = VendorDocument::from_name(document)
            .ok_or_else(|| format!("unrecognized published vendor document {document:?}"))?;
        metadata("note", &note)?;
        metadata("source", &source)?;
        if !is_date(&review_by) {
            return Err("review_by must be a valid date in YYYY-MM-DD form".into());
        }
        let raw: &RawValue =
            serde_json::from_str(file).map_err(|error| format!("value: {error}"))?;
        if raw.get().len() > 1_500_000 || !raw.get().starts_with('{') {
            return Err("value must be a JSON object of at most 1,500,000 bytes".into());
        }
        let value = serde_json::from_str(raw.get()).map_err(|error| format!("value: {error}"))?;
        Ok(Self {
            document: document.into(),
            kind,
            file: file.into(),
            value,
            note,
            source,
            review_by,
        })
    }

    pub(super) fn prepare(self, head: &VerifiedStoreHead) -> Result<Request> {
        let state = &head.state;
        let mut documents = state.curation_set.vendor_facts.clone();
        let previous = documents.insert(self.document.clone(), self.value.clone());
        let warnings = validate_draft(&documents, &self.document, &state.upstream)?;
        if self.kind == VendorDocument::PlanPrices {
            check_new_plan_prices(&self.file)?;
        }
        if head
            .vendor_documents
            .get(&self.document)
            .is_some_and(|current| current.get() == self.file.trim_matches([' ', '\t', '\r', '\n']))
        {
            return Err(format!(
                "{} is byte-identical to the signed copy",
                self.document
            ));
        }
        let mut summary = format!(
            "{}: {}",
            self.document,
            summarize(self.kind, previous.as_ref(), &self.value)
        );
        for warning in warnings {
            summary.push_str("\nWarning: ");
            summary.push_str(&warning);
        }
        // Insert the validated JSON text, including its whitespace, without re-encoding it.
        let body = format!(
            r#"{{"value":{},"note":{},"source":{},"review_by":{}}}"#,
            self.file,
            json(self.note),
            json(self.source),
            json(self.review_by),
        );
        Ok(Request {
            path: format!("/v1/curation/vendor-facts/{}", segment(&self.document)),
            body,
            summary,
            subdirectory: None,
        })
    }
}

fn is_date(text: &str) -> bool {
    if text.len() != 10
        || !text.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return false;
    }
    let year: u32 = text[0..4].parse().unwrap();
    let month: u32 = text[5..7].parse().unwrap();
    let day: u32 = text[8..].parse().unwrap();
    let days = match month {
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    year > 0 && (1..=days).contains(&day)
}

/// Only a new plan-prices document has to meet this rule. A signed one can
/// break it and must not hold up a change to another document.
fn check_new_plan_prices(file: &str) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_millis();
    let now = i64::try_from(now).expect("the clock fits in milliseconds");
    let plans = plan_prices::load_reporting_rejects(file).0;
    plan_prices::validate_entitlements(&plans)
        .and_then(|()| plan_prices::validate_in_force(&plans, now))
        .map_err(|error| format!("plan-prices: {error}"))
}

fn summarize(kind: VendorDocument, previous: Option<&Value>, next: &Value) -> String {
    let empty = Value::Null;
    let previous = previous.unwrap_or(&empty);
    let old = rows(kind, previous);
    let new = rows(kind, next);
    let added: Vec<_> = new.keys().filter(|key| !old.contains_key(*key)).collect();
    let removed: Vec<_> = old.keys().filter(|key| !new.contains_key(*key)).collect();
    let changed: Vec<_> = new
        .iter()
        .filter_map(|(key, value)| old.get(key).filter(|old| *old != value).map(|_| key))
        .collect();
    let describe = |keys: Vec<&String>| {
        let labels = keys
            .iter()
            .map(|key| key.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if labels.is_empty() {
            "0".to_owned()
        } else {
            format!("{} [{labels}]", keys.len())
        }
    };
    let row_count = added.len() + removed.len() + changed.len();
    let mut summary = format!(
        "added {}, removed {}, changed {}",
        describe(added),
        describe(removed),
        describe(changed)
    );
    if row_count == 0 && previous != next {
        summary.push_str(" (non-row fields or row ordering differ)");
    }
    summary
}

fn rows(kind: VendorDocument, doc: &Value) -> BTreeMap<String, &Value> {
    use VendorDocument::*;

    const MODEL: &[&str] = &["provider_id", "model_id"];
    const PROVIDER: &[&str] = &["provider_id"];
    const SIGN_IN_DATE: &[&str] = &["provider_id", "auth_method", "established_at_ms"];
    let collections: &[(&str, &[&str])] = match kind {
        AttachmentLimits => &[("providers", PROVIDER)],
        BillingPlanes => &[("planes", &["provider_id", "auth_method"])],
        CacheLifetimes => &[("rules", MODEL)],
        CanonicalLinks => &[("links", MODEL)],
        ChargeBasis => &[
            ("entries", SIGN_IN_DATE),
            ("plans", &["provider_id", "tier", "established_at_ms"]),
        ],
        CreditBilling => &[("entries", SIGN_IN_DATE)],
        CuratedModels => &[("models", MODEL), ("held", MODEL)],
        CuratedProviders => &[("providers", &["id"])],
        // Only a row for one billing plane has an `auth_method`.
        FactOverrides => &[(
            "overrides",
            &["provider_id", "model_id", "fact_key", "auth_method"],
        )],
        InputAudioPerToken | OutputAudioPerToken => {
            &[("providers", PROVIDER), ("declined", PROVIDER)]
        }
        LoginMethods => &[("models", MODEL)],
        ModelAliases => &[("aliases", MODEL), ("retired", MODEL)],
        ModelCreators => &[("creators", &["family"])],
        PlanPrices => &[("cells", &["provider_id", "tier"])],
        QuotaPools => &[("entries", &["provider_id", "pool_id"])],
        SpeedTwins => &[("speed_twins", &["provider_id", "base_model_id", "mode"])],
        TemperatureRanges => &[("ranges", PROVIDER)],
        TimeWindows => &[("entries", &["provider", "window", "established_at_ms"])],
        WireCorrections => &[("corrections", &["provider", "model"])],
        WireFamilies => &[("rules", &["npm", "shapes"])],
        ModelLineage => {
            return ["models", "families", "labs", "providers"]
                .into_iter()
                .flat_map(|name| {
                    doc[name]["entries"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(move |(key, value)| (format!("{name}:{key}"), value))
                })
                .collect();
        }
    };
    let mut rows = BTreeMap::new();
    for (collection, keys) in collections {
        for (index, row) in doc[*collection]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let key = keys
                .iter()
                .map(|key| &row[*key])
                .filter(|value| !value.is_null())
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    Value::Array(values) => {
                        let mut parts: Vec<_> = values.iter().map(Value::to_string).collect();
                        parts.sort_unstable();
                        parts.join("|")
                    }
                    value => value.to_string(),
                })
                .collect::<Vec<_>>()
                .join("/");
            let mut key = format!("{collection}:{key}");
            // Some documents are accepted without checking for duplicate keys.
            if rows.contains_key(&key) {
                key = format!("{key} (row {})", index + 1);
            }
            rows.insert(key, row);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn credit_billing_summary_uses_both_sign_in_and_start() {
        let old =
            json!({"entries":[{"provider_id":"p", "auth_method":"oauth", "established_at_ms":1}]});
        let next = json!({"entries":[old["entries"][0], {"provider_id":"p", "auth_method":"oauth", "established_at_ms":2}]});
        assert_eq!(
            summarize(VendorDocument::CreditBilling, Some(&old), &next),
            "added 1 [entries:p/oauth/2], removed 0, changed 0"
        );
    }

    #[test]
    fn the_summary_names_a_changed_plan_billing_and_a_plane_scoped_override() {
        let billing = |basis: &str| {
            json!({"entries":[], "plans":[
                {"provider_id":"google", "tier":"pro", "established_at_ms":1, "basis":basis},
                {"provider_id":"google", "tier":"ultra", "established_at_ms":1, "basis":"metered_api"},
            ]})
        };
        assert_eq!(
            summarize(
                VendorDocument::ChargeBasis,
                Some(&billing("subscription_included")),
                &billing("metered_api"),
            ),
            "added 0, removed 0, changed 1 [plans:google/pro/1]"
        );

        let limits = |on_the_plane: u64| {
            json!({"overrides":[
                {"provider_id":"google", "model_id":"neon", "fact_key":"limit.context", "value":1},
                {"provider_id":"google", "model_id":"neon", "fact_key":"limit.context",
                    "auth_method":"oauth", "value":on_the_plane},
            ]})
        };
        assert_eq!(
            summarize(VendorDocument::FactOverrides, Some(&limits(2)), &limits(3)),
            "added 0, removed 0, changed 1 [overrides:google/neon/limit.context/oauth]"
        );
    }

    #[test]
    fn the_summary_reads_every_list_of_every_shipped_document() {
        let data = concat!(env!("CARGO_MANIFEST_DIR"), "/../fusiform-module/data");
        for &(kind, name) in VendorDocument::ALL {
            let text = std::fs::read_to_string(format!("{data}/{name}.json")).unwrap();
            let doc: Value = serde_json::from_str(&text).unwrap();
            for (field, _) in doc
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, value)| value.is_array())
            {
                // A shipped list can be empty, so ask with a row of our own.
                let one_row = json!({(field.as_str()): [{}]});
                assert_eq!(rows(kind, &one_row).len(), 1, "{name}: {field}");
            }
        }
    }
}
