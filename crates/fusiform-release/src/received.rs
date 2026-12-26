//! Project verified curation onto the rows this build can read. The original
//! signed values remain separate from this projection and are used for hashes.

use std::collections::{BTreeMap, BTreeSet};

use fusiform_curate as curate;
use fusiform_protocol::{CurationSkipWire, CurationSkippedWire};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::curation::{
    valid_chat_grade, valid_effort_grade, valid_model_key, valid_task_grade, valid_workload,
};
use crate::{CurationSet, Hash, VendorDocument, fact_hash};

type Documents = BTreeMap<String, Value>;
type Identity = (String, String);

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CurationSkips {
    count: usize,
    entries: Vec<CurationSkipWire>,
}

impl CurationSkips {
    pub(crate) fn add(&mut self, document: &str, entry: &str, reason: &str) {
        self.count += 1;
        if self.entries.len() < 10 {
            let bounded = |text: &str| text.chars().take(400).collect();
            self.entries.push(CurationSkipWire {
                document: bounded(document),
                entry: bounded(entry),
                reason: bounded(reason),
            });
        }
    }

    pub fn extend(&mut self, other: Self) {
        self.count += other.count;
        self.entries
            .extend(other.entries.into_iter().take(10 - self.entries.len()));
    }

    pub fn report(&self, release: u64) -> Option<CurationSkippedWire> {
        (self.count != 0).then(|| CurationSkippedWire {
            count: self.count,
            release,
            entries: self.entries.clone(),
        })
    }
}

#[derive(Debug, Default)]
pub struct ReceivedDocuments {
    pub documents: Documents,
    pub retired_aliases: BTreeSet<Identity>,
    pub retired_models: BTreeSet<Identity>,
    pub skips: CurationSkips,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ReceivedCuration {
    pub set: CurationSet,
    pub retired_aliases: BTreeSet<Identity>,
    pub retired_models: BTreeSet<Identity>,
    pub skips: CurationSkips,
    plan_hash: Option<Hash>,
    plan_skips: CurationSkips,
}

impl ReceivedCuration {
    pub fn skip_report(&self, release: u64) -> Option<CurationSkippedWire> {
        let mut skips = self.skips.clone();
        skips.extend(self.plan_skips.clone());
        skips.report(release)
    }

    /// Resolve members once, when the signed plan document changes. The
    /// underlying model can later be withdrawn without changing that plan.
    pub fn resolve_plan_members(
        &mut self,
        previous: Option<&Self>,
        mut known_upstream: impl FnMut(&str, &str) -> bool,
    ) {
        let docs = &mut self.set.vendor_facts;
        if let Some(previous) = previous.filter(|previous| previous.plan_hash == self.plan_hash) {
            if let Some(doc) = previous.set.vendor_facts.get("plan-prices") {
                docs.insert("plan-prices".into(), doc.clone());
            }
            self.plan_skips = previous.plan_skips.clone();
            return;
        }
        if !docs.get("plan-prices").is_some_and(|doc| {
            doc["cells"]
                .as_array()
                .unwrap()
                .iter()
                .any(|cell| cell.get("model_service_tiers").is_some())
        }) {
            return;
        }
        let curated = docs
            .get("curated-models")
            .map(|doc| curate::curated_models::load_table_reporting_rejects(&doc.to_string()).0)
            .unwrap_or_default();
        let (aliases, retired) = docs
            .get("model-aliases")
            .map(|doc| {
                let text = doc.to_string();
                (
                    curate::aliases::load_reporting_rejects(&text).0,
                    curate::aliases::load_retired(&text),
                )
            })
            .unwrap_or_default();
        let Some(plan) = docs.get_mut("plan-prices") else {
            return;
        };
        for cell in plan["cells"].as_array_mut().expect("validated plan cells") {
            let plan_key = format!(
                "{}/{}",
                cell["provider_id"].as_str().unwrap(),
                cell["tier"].as_str().unwrap()
            );
            let Some(tiers) = cell
                .get_mut("model_service_tiers")
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            tiers.retain_mut(|tier| {
                let mode = tier["mode"]
                    .as_str()
                    .expect("validated speed tier")
                    .to_owned();
                let models = tier["models"]
                    .as_array_mut()
                    .expect("validated member list");
                models.retain(|member| {
                    let model = member.as_str().expect("validated plan member");
                    let (provider, id) = model.split_once('/').expect("qualified plan member");
                    let key = (provider.to_owned(), id.to_owned());
                    let known = known_upstream(provider, id)
                        || curated.is_active(&key)
                        || (aliases.contains_key(&key) && !retired.contains_key(&key));
                    if !known {
                        self.plan_skips.add(
                            "plan-prices",
                            &format!("{plan_key} {mode} {model}"),
                            "model not known to this build",
                        );
                    }
                    known
                });
                !models.is_empty()
            });
            // In this schema a model tier is metadata on an independently
            // priced plan, so its removal does not withdraw the price itself.
            if tiers.is_empty() {
                cell.as_object_mut().unwrap().remove("model_service_tiers");
            }
        }
    }
}

/// Interpret judgments only after the caller has checked the original curation
/// hash. A future row need not deserialize into today's judgment types.
pub fn project_received_curation(
    raw: &Value,
    knows_override: impl Fn(&str) -> bool,
) -> Result<ReceivedCuration, String> {
    fn rows<'a>(raw: &'a Value, field: &str) -> Result<&'a Map<String, Value>, String> {
        raw.get(field)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("curation: {field} must be an object"))
    }

    let empty = json!({
        "version":raw["version"], "approved_at_ms":rows_value(raw, "approved_at_ms")?,
        "approved_drafts":raw["approved_drafts"], "grades":{}, "effort_grades":{},
        "kind_grades":{}, "workload_efforts":{}, "decommissioned":{}, "vendor_facts":{},
    });
    let mut set: CurationSet = serde_json::from_value(empty).map_err(|error| error.to_string())?;
    let docs = rows(raw, "vendor_facts")?
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    let plan_hash = docs.get("plan-prices").map(fact_hash);
    let ReceivedDocuments {
        documents,
        retired_aliases,
        retired_models,
        mut skips,
    } = validate_received_with(&docs, knows_override, VendorDocument::from_name)?;
    set.vendor_facts = documents;
    set.grades = judgments(
        rows(raw, "grades")?,
        "grades",
        false,
        |_, row| valid_chat_grade(row),
        &mut skips,
    );
    set.decommissioned = judgments(
        rows(raw, "decommissioned")?,
        "decommissioned",
        false,
        |_, _| true,
        &mut skips,
    );
    set.effort_grades = nested_judgments(
        rows(raw, "effort_grades")?,
        "effort_grades",
        false,
        valid_effort_grade,
        &mut skips,
    );
    set.kind_grades = nested_judgments(
        rows(raw, "kind_grades")?,
        "kind_grades",
        true,
        valid_task_grade,
        &mut skips,
    );
    set.workload_efforts = nested_judgments(
        rows(raw, "workload_efforts")?,
        "workload_efforts",
        false,
        valid_workload,
        &mut skips,
    );
    Ok(ReceivedCuration {
        set,
        retired_aliases,
        retired_models,
        skips,
        plan_hash,
        plan_skips: CurationSkips::default(),
    })
}

fn rows_value<'a>(raw: &'a Value, field: &str) -> Result<&'a Value, String> {
    raw.get(field)
        .ok_or_else(|| format!("curation: missing {field}"))
}

fn judgment<T: DeserializeOwned + Serialize>(
    raw: &Value,
    valid: impl FnOnce(&T) -> bool,
) -> Result<T, String> {
    let row = serde_json::from_value(raw.clone()).map_err(|error| error.to_string())?;
    if serde_json::to_value(&row).as_ref().ok() != Some(raw) {
        return Err("unrecognized judgment fields or values".into());
    }
    if !valid(&row) {
        return Err("invalid judgment key or value".into());
    }
    Ok(row)
}

fn judgments<T: DeserializeOwned + Serialize>(
    rows: &Map<String, Value>,
    document: &str,
    task: bool,
    valid: impl Fn(&str, &T) -> bool,
    skips: &mut CurationSkips,
) -> BTreeMap<String, T> {
    rows.iter()
        .filter_map(|(model, raw)| {
            match judgment(raw, |row| valid_model_key(model, task) && valid(model, row)) {
                Ok(row) => Some((model.clone(), row)),
                Err(error) => {
                    skips.add(document, model, &error);
                    None
                }
            }
        })
        .collect()
}

fn nested_judgments<T: DeserializeOwned + Serialize>(
    rows: &Map<String, Value>,
    document: &str,
    task: bool,
    valid: impl Fn(&str, &T) -> bool,
    skips: &mut CurationSkips,
) -> BTreeMap<String, BTreeMap<String, T>> {
    rows.iter()
        .filter_map(|(model, raw)| {
            let Some(raw) = raw.as_object() else {
                skips.add(document, model, "expected a judgment map");
                return None;
            };
            let rows: BTreeMap<_, _> = raw
                .iter()
                .filter_map(|(key, raw)| {
                    match judgment(raw, |row| valid_model_key(model, task) && valid(key, row)) {
                        Ok(row) => Some((key.clone(), row)),
                        Err(error) => {
                            skips.add(document, &format!("{model}/{key}"), &error);
                            None
                        }
                    }
                })
                .collect();
            (!rows.is_empty()).then_some((model.clone(), rows))
        })
        .collect()
}

/// A bad document envelope prevents replay. A rejected row does not: it is
/// omitted before any of the document's claims are written or served.
pub fn validate_received(documents: &Documents) -> Result<ReceivedDocuments, String> {
    validate_received_with(documents, |_| true, VendorDocument::from_name)
}

/// Apply the fact and document vocabulary known to the reader.
fn validate_received_with(
    documents: &Documents,
    knows_override: impl Fn(&str) -> bool,
    document_kind: impl Fn(&str) -> Option<VendorDocument>,
) -> Result<ReceivedDocuments, String> {
    let mut out = ReceivedDocuments::default();
    // Login rows must not override a curated model's own allowlist.
    if let Some(raw) = documents.get("curated-models") {
        let doc = project(
            "curated-models",
            VendorDocument::CuratedModels,
            raw,
            &mut out,
            |doc| curate::curated_models::load_table_reporting_rejects(doc).1,
        )?;
        out.documents.insert("curated-models".into(), doc);
    }
    let curated = out
        .documents
        .get("curated-models")
        .map_or_else(BTreeMap::new, |doc| {
            curate::curated_models::load_table_reporting_rejects(&doc.to_string())
                .0
                .models
        });
    let mut planes = curate::billing_planes::Planes::new();
    for (name, raw) in documents {
        use VendorDocument::*;
        let Some(kind) = document_kind(name) else {
            out.skips.add(name, "<document>", "unknown document name");
            continue;
        };
        if kind == CuratedModels {
            continue;
        }
        let known_plan = (kind == ChargeBasis)
            .then(|| curate::plan_prices::known_keys(documents.get("plan-prices")));
        let doc = project(name, kind, raw, &mut out, |text| match kind {
            AttachmentLimits => curate::attachment_limits::load_stored(text).1,
            BillingPlanes => curate::billing_planes::load_reporting_rejects(text).1,
            CacheLifetimes => curate::cache_lifetimes::load_reporting_rejects(text).1,
            CanonicalLinks => curate::canonical_links::load_reporting_rejects(text).1,
            ChargeBasis => {
                curate::charge_basis::load_stored_reporting_rejects(
                    text,
                    known_plan.as_ref().unwrap(),
                )
                .1
            }
            CreditBilling => curate::credit_billing::load_stored_reporting_rejects(text).1,
            CuratedModels => unreachable!("curated models were projected first"),
            // Only the envelope is known to the consumer; no read uses these rows.
            CuratedProviders => Vec::new(),
            FactOverrides => {
                let (rows, mut rejects) = curate::fact_overrides::load_with_planes(text, &planes);
                for ((provider, model, key, _), _) in rows {
                    if !knows_override(&key) {
                        rejects.push(format!("{provider}/{model} {key}: unknown fact key"));
                    }
                }
                rejects
            }
            InputAudioPerToken => curate::input_audio::load_reporting_rejects(text).1,
            OutputAudioPerToken => {
                curate::input_audio::load_for_schema(text, "output-audio-per-token/v1").1
            }
            LoginMethods => curate::login_methods::load_where(text, &curated, |_, _| true).1,
            ModelAliases => alias_rejects(text),
            ModelCreators => curate::creators::parse_document(text).1,
            ModelLineage => curate::model_lineage::load_reporting_rejects(text).1,
            PlanPrices => curate::plan_prices::load_stored_reporting_rejects(text).1,
            QuotaPools => curate::quota_pools::load_stored_reporting_rejects(text).1,
            SpeedTwins => curate::speed_twins::load_reporting_rejects(text).1,
            TemperatureRanges => curate::temperature_ranges::load_reporting_rejects(text).1,
            TimeWindows => curate::time_windows::load_stored_reporting_rejects(text).1,
            WireCorrections => curate::wire_corrections::load_stored_reporting_rejects(text).1,
            WireFamilies => curate::wire_families::load_reporting_rejects(text).1,
        })?;
        if kind == BillingPlanes {
            // Fact overrides use only planes this reader kept. The sorted
            // document names put billing-planes before fact-overrides.
            planes = curate::billing_planes::load_reporting_rejects(&doc.to_string()).0;
        }
        out.documents.insert(name.clone(), doc);
    }
    Ok(out)
}

fn alias_rejects(text: &str) -> Vec<String> {
    let (_, mut rejects) = curate::aliases::load_reporting_rejects(text);
    let doc: Value = serde_json::from_str(text).expect("projected JSON");
    if let Some(retired) = doc.get("retired")
        && let Err(error) =
            serde_json::from_value::<Vec<curate::aliases::RetiredAlias>>(retired.clone())
    {
        rejects.push(format!("retired aliases: {error}"));
    }
    rejects
}

fn identity(value: &Value) -> Option<Identity> {
    let provider = value["provider_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let model = value["model_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    Some((provider.to_owned(), model.to_owned()))
}

type RowSet = (&'static [&'static str], bool);

fn row_sets(kind: VendorDocument) -> &'static [RowSet] {
    use VendorDocument::*;
    // The boolean is true only for optional collections. Paths with two
    // components name a map of keyed rows rather than a list.
    match kind {
        AttachmentLimits | CuratedProviders => &[(&["providers"], false)],
        BillingPlanes => &[(&["planes"], false)],
        CacheLifetimes | WireFamilies => &[(&["rules"], false)],
        CanonicalLinks => &[(&["links"], false)],
        CuratedModels => &[(&["models"], false), (&["held"], true)],
        FactOverrides => &[(&["overrides"], false)],
        InputAudioPerToken | OutputAudioPerToken => {
            &[(&["providers"], false), (&["declined"], true)]
        }
        LoginMethods => &[(&["models"], false)],
        ModelAliases => &[(&["aliases"], false), (&["retired"], true)],
        ModelCreators => &[(&["creators"], false)],
        ModelLineage => &[
            (&["models", "entries"], false),
            (&["families", "entries"], false),
            (&["labs", "entries"], false),
            (&["providers", "entries"], false),
        ],
        PlanPrices => &[(&["cells"], false)],
        ChargeBasis => &[(&["entries"], false), (&["plans"], true)],
        CreditBilling | QuotaPools => &[(&["entries"], false)],
        SpeedTwins => &[(&["speed_twins"], false)],
        TemperatureRanges => &[(&["ranges"], false)],
        TimeWindows => &[(&["entries"], false)],
        WireCorrections => &[(&["corrections"], false)],
    }
}

pub(crate) struct Candidate<'a> {
    path: &'static [&'static str],
    key: Option<&'a str>,
    index: usize,
    pub(crate) value: &'a Value,
}

/// Check a document's envelope and list its rows. A reader can skip a row it
/// can't read, but not an envelope, so a new document has to pass this too.
pub(crate) fn document_rows<'a>(
    name: &str,
    kind: VendorDocument,
    raw: &'a Value,
) -> Result<Vec<Candidate<'a>>, String> {
    if !raw.is_object() {
        return Err(format!("{name}: expected a JSON object"));
    }
    if (kind == VendorDocument::CuratedProviders || raw.get("schema").is_some())
        && raw["schema"].as_str() != Some(&format!("{name}/v1"))
    {
        return Err(format!("{name}: expected schema {name}/v1"));
    }
    let mut candidates = Vec::new();
    for &(path, optional) in row_sets(kind) {
        let rows = path.iter().try_fold(raw, |value, field| value.get(field));
        match (rows, path.len()) {
            (None, _) if optional => continue,
            (Some(Value::Array(rows)), 1) => {
                candidates.extend(rows.iter().enumerate().map(|(index, value)| Candidate {
                    path,
                    key: None,
                    index,
                    value,
                }));
            }
            (Some(Value::Object(rows)), 2) => {
                candidates.extend(
                    rows.iter()
                        .enumerate()
                        .map(|(index, (key, value))| Candidate {
                            path,
                            key: Some(key.as_str()),
                            index,
                            value,
                        }),
                );
            }
            _ => {
                return Err(format!(
                    "{name}: unreadable {} row collection",
                    path.join(".")
                ));
            }
        }
    }
    Ok(candidates)
}

fn project(
    name: &str,
    kind: VendorDocument,
    raw: &Value,
    out: &mut ReceivedDocuments,
    rejects: impl Fn(&str) -> Vec<String>,
) -> Result<Value, String> {
    let candidates = document_rows(name, kind, raw)?;
    if rejects(&raw.to_string()).is_empty() {
        return Ok(raw.clone());
    }

    // The loaders are also the authoring rules. Reusing them here means a row
    // a loader only partially accepts (such as a plane with a bad nested rule)
    // is not accidentally served. Check the envelope with the rows removed.
    let mut accepted = raw.clone();
    for &(path, _) in row_sets(kind) {
        if let Some(rows) = path
            .iter()
            .try_fold(&mut accepted, |value, field| value.get_mut(field))
        {
            *rows = if path.len() == 1 {
                json!([])
            } else {
                json!({})
            };
        }
    }
    let envelope_rejects = rejects(&accepted.to_string());
    if !envelope_rejects.is_empty() {
        return Err(format!("{name}: {}", envelope_rejects.join("; ")));
    }

    accept_rows(&mut accepted, &candidates, &rejects, &mut |row, reason| {
        let entry = if let Some(key) = row.key {
            format!("{}.{key}", row.path.join("."))
        } else if let Some((provider, model)) = identity(row.value) {
            let fact = row.value["fact_key"]
                .as_str()
                .map_or(String::new(), |fact| format!(" {fact}"));
            format!("{provider}/{model}{fact}")
        } else {
            format!("{}[{}]", row.path.join("."), row.index)
        };
        out.skips.add(name, &entry, &reason);
        if let Some(id) = identity(row.value) {
            match kind {
                VendorDocument::ModelAliases => {
                    out.retired_aliases.insert(id);
                }
                VendorDocument::CuratedModels => {
                    out.retired_models.insert(id);
                }
                _ => {}
            }
        }
    });
    // A skipped row may be the instruction to hold or retire an otherwise
    // readable row with the same id. Never activate that row by omission.
    let retired = match kind {
        VendorDocument::ModelAliases => Some(&out.retired_aliases),
        VendorDocument::CuratedModels => Some(&out.retired_models),
        _ => None,
    };
    if let Some(retired) = retired {
        for &(path, _) in row_sets(kind) {
            if let Some(Value::Array(rows)) = accepted.get_mut(path[0]) {
                rows.retain(|row| identity(row).is_none_or(|id| !retired.contains(&id)));
            }
        }
    }
    Ok(accepted)
}

fn accept_rows(
    accepted: &mut Value,
    candidates: &[Candidate<'_>],
    rejects: &impl Fn(&str) -> Vec<String>,
    report: &mut impl FnMut(&Candidate<'_>, String),
) {
    if candidates.is_empty() {
        return;
    }
    let mut attempt = accepted.clone();
    for row in candidates {
        let collection = row
            .path
            .iter()
            .try_fold(&mut attempt, |value, field| value.get_mut(field))
            .expect("candidate collection exists");
        if let Some(key) = row.key {
            collection
                .as_object_mut()
                .unwrap()
                .insert(key.into(), row.value.clone());
        } else {
            collection.as_array_mut().unwrap().push(row.value.clone());
        }
    }
    let failures = rejects(&attempt.to_string());
    if failures.is_empty() {
        *accepted = attempt;
    } else if let [row] = candidates {
        report(row, failures.join("; "));
    } else {
        // Most runs contain no rejects. On the fallback, retry chunks rather
        // than reparsing the accepted prefix once for every readable row.
        let (left, right) = candidates.split_at(candidates.len() / 2);
        accept_rows(accepted, left, rejects, report);
        accept_rows(accepted, right, rejects, report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_billing_preserves_new_words_and_counts_unreadable_rows() {
        let newer = json!({
            "provider_id":"p", "auth_method":"passkey", "basis":"daily",
            "above_context":"surcharge", "unstated":["region"],
            "billed_as":{"rate.future_class":"rate.input"}, "extra":"new field",
            "established_at_ms":1, "source":{"ref":"https://example.test/credits", "quote":"Quote"},
        });
        let docs = Documents::from([(
            "credit-billing".into(),
            json!({
                "schema":"credit-billing/v1", "entries":[{"auth_method":false}, newer],
            }),
        )]);
        let current = validate_received(&docs).unwrap();
        assert_eq!(
            current.documents["credit-billing"]["entries"],
            json!([newer])
        );
        let report = current.skips.report(1).unwrap();
        assert_eq!(report.count, 1);
        assert_eq!(report.entries[0].entry, "entries[0]");
        assert!(report.entries[0].reason.contains("did not parse"));
    }

    #[test]
    fn credit_billing_counts_as_one_unknown_document_for_an_older_reader() {
        let credit = json!({"schema":"credit-billing/v1", "entries":[{
            "provider_id":"p", "auth_method":"oauth", "basis":"list_price",
            "established_at_ms":1, "review_by_ms":5184000001_i64,
            "source":{"ref":"https://example.test/credits", "quote":"Quote"},
        }]});
        let docs = Documents::from([
            ("credit-billing".into(), credit),
            (
                "charge-basis".into(),
                json!({"schema":"charge-basis/v1", "entries":[]}),
            ),
        ]);
        let older = validate_received_with(
            &docs,
            |_| true,
            |name| {
                VendorDocument::from_name(name)
                    .filter(|kind| *kind != VendorDocument::CreditBilling)
            },
        )
        .unwrap();
        assert_eq!(
            older
                .documents
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["charge-basis"]
        );
        let report = older.skips.report(1).unwrap();
        assert_eq!(report.count, 1);
        assert_eq!(report.entries[0].document, "credit-billing");
        assert_eq!(report.entries[0].reason, "unknown document name");
        assert!(validate_received(&docs).unwrap().skips.report(1).is_none());
    }
}
