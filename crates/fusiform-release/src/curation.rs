use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use fusiform_curate as curate;
use serde_json::Value;

use crate::received::document_rows;
use crate::{CurationSet, EffortGrade, Grade, Upstream, VendorDocument, WorkloadEffort};

type Documents = BTreeMap<String, Value>;

/// Check every document of a set as a new one. Model references in login
/// allowlists, quota pools and model speed tiers must be known.
pub fn validate_published(documents: &Documents, upstream: &Upstream) -> Result<(), String> {
    validate_vendor_documents(documents, Some(upstream), false, None).map(drop)
}

/// Check a draft that replaces the document `changed` in a signed set. A draft
/// can repair only one document, so a name that the catalog no longer has is
/// refused there and only reported from the other documents. Otherwise two
/// documents naming a withdrawn model would block each other's repair. An id that
/// is both an alias and a curated model is refused in a draft of either document
/// and reported from a draft of any other.
pub fn validate_draft(
    documents: &Documents,
    changed: &str,
    upstream: &Upstream,
) -> Result<Vec<String>, String> {
    validate_vendor_documents(documents, Some(upstream), false, Some(changed))
}

/// Check model references when a plan-prices document is first applied. An
/// upstream-only change need not revalidate model references of an older era.
/// A curated model on hold doesn't count: when a computer applies a new plan
/// document, it leaves such a model out of the plan.
pub fn validate_plan_model_membership(
    documents: &Documents,
    known_upstream: impl Fn(&str, &str) -> bool,
) -> Result<(), String> {
    let Some(doc) = documents.get("plan-prices") else {
        return Ok(());
    };
    let plans = accepted(
        "plan-prices",
        curate::plan_prices::load_stored_reporting_rejects(&doc.to_string()),
    )?;
    if plans.iter().all(|plan| plan.model_service_tiers.is_empty()) {
        return Ok(());
    }
    let curated = documents
        .get("curated-models")
        .map(curated)
        .transpose()?
        .unwrap_or_default();
    let (aliases, retired) = match documents.get("model-aliases") {
        Some(raw) => {
            let text = raw.to_string();
            let aliases = accepted(
                "model-aliases",
                curate::aliases::load_stored_reporting_rejects(&text),
            )?;
            (aliases, curate::aliases::load_retired(&text))
        }
        None => Default::default(),
    };
    curate::plan_prices::validate_model_service_tier_membership(&plans, |provider, model| {
        known_upstream(provider, model) || {
            let id = (provider.to_owned(), model.to_owned());
            curated.is_active(&id) || (aliases.contains_key(&id) && !retired.contains_key(&id))
        }
    })
    .map_err(|err| format!("plan-prices: {err}"))
}

/// Check the publisher's already-stored documents without reauthoring them.
pub(crate) fn validate_stored_documents(documents: &Documents) -> Result<(), String> {
    validate_vendor_documents(documents, None, true, None).map(drop)
}

pub(crate) fn validate_new_release_documents(documents: &Documents) -> Result<(), String> {
    // The draft was checked against upstream and the rules for new documents. A
    // withdrawal after approval must not prevent the approved release from being
    // built, and neither must a document of the set that the draft didn't touch.
    validate_vendor_documents(documents, None, false, None).map(drop)
}

/// Returns the faults that don't refuse the set, see [`validate_draft`].
fn validate_vendor_documents(
    documents: &Documents,
    upstream: Option<&Upstream>,
    stored: bool,
    changed: Option<&str>,
) -> Result<Vec<String>, String> {
    use VendorDocument::*;

    let curated = documents
        .get("curated-models")
        .map(curated)
        .transpose()?
        .unwrap_or_default();
    let (aliases, retired) = documents
        .get("model-aliases")
        .map(|raw| {
            let doc = raw.to_string();
            let loaded = if stored {
                curate::aliases::load_stored_reporting_rejects(&doc)
            } else {
                curate::aliases::load_reporting_rejects(&doc)
            };
            Ok::<_, String>((
                accepted("model-aliases", loaded)?,
                curate::aliases::load_retired(&doc),
            ))
        })
        .transpose()?
        .unwrap_or_default();

    let is_new = |name: &str| !stored && changed.is_none_or(|changed| changed == name);
    let warnings = RefCell::new(BTreeSet::new());
    // Whether the document may name this model or provider.
    let admits = |document: &str, id: String, known: bool| {
        if known || upstream.is_none() {
            return true;
        }
        if is_new(document) {
            return false;
        }
        warnings.borrow_mut().insert(format!(
            "{document} names {id}, which the catalog no longer has"
        ));
        true
    };
    let has_model = |provider: &str, model: &str| {
        upstream
            .and_then(|upstream| upstream.get(provider))
            .is_some_and(|row| row.models.contains_key(model))
    };
    let admits_provider = |document: &str, provider: &str| {
        let known = upstream.is_some_and(|rows| rows.contains_key(provider))
            || curated.models.keys().any(|(id, _)| id == provider);
        admits(document, provider.to_owned(), known)
    };

    let mut refused = Vec::new();
    let mut planes = curate::billing_planes::Planes::new();
    for (name, raw) in documents {
        let doc = raw.to_string();
        let rejects = match document_kind(name)? {
            // Only a draft is checked for alias targets that don't exist.
            ModelAliases if changed.is_none() => continue,
            ModelAliases => aliases
                .iter()
                .filter_map(|((provider, model), alias)| {
                    let target = format!("{}/{}", alias.target_provider_id, alias.target_model_id);
                    let known = has_model(&alias.target_provider_id, &alias.target_model_id);
                    (!admits(name, target.clone(), known)).then(|| {
                        format!(
                            "{provider}/{model} targets {target}, absent from verified upstream"
                        )
                    })
                })
                .collect(),
            AttachmentLimits => {
                curate::attachment_limits::load_where(&doc, |provider, model| {
                    let id = (provider.to_owned(), model.to_owned());
                    let known = has_model(provider, model) || curated.models.contains_key(&id);
                    admits(name, format!("{provider}/{model}"), known)
                })
                .1
            }
            // The document map orders billing-planes before fact-overrides.
            BillingPlanes => {
                let (loaded, rejects) = curate::billing_planes::load_reporting_rejects(&doc);
                planes = loaded;
                rejects
            }
            CacheLifetimes => curate::cache_lifetimes::load_reporting_rejects(&doc).1,
            CanonicalLinks => curate::canonical_links::load_reporting_rejects(&doc).1,
            ChargeBasis => {
                let known_plan = curate::plan_prices::known_keys(documents.get("plan-prices"));
                curate::charge_basis::load_where(&doc, |id| admits_provider(name, id), known_plan).1
            }
            CreditBilling => {
                curate::credit_billing::load_where(&doc, |id| admits_provider(name, id)).1
            }
            ModelCreators => curate::creators::parse_document(&doc).1,
            CuratedModels => continue,
            CuratedProviders => {
                // The provider vector uses this document; no serve route does.
                // Retain it intact in the signed curation history.
                if raw["schema"] != "curated-providers/v1" || !raw["providers"].is_array() {
                    return Err(format!(
                        "{name}: expected curated-providers/v1 and a providers array"
                    ));
                }
                continue;
            }
            FactOverrides => curate::fact_overrides::load_with_planes(&doc, &planes).1,
            InputAudioPerToken => curate::input_audio::load_reporting_rejects(&doc).1,
            OutputAudioPerToken => {
                curate::input_audio::load_for_schema(&doc, "output-audio-per-token/v1").1
            }
            LoginMethods => {
                curate::login_methods::load_where(&doc, &curated.models, |provider, model| {
                    let id = (provider.to_owned(), model.to_owned());
                    let known = has_model(provider, model) || aliases.contains_key(&id);
                    admits(name, format!("{provider}/{model}"), known)
                })
                .1
            }
            ModelLineage => curate::model_lineage::load_reporting_rejects(&doc).1,
            SpeedTwins => curate::speed_twins::load_reporting_rejects(&doc).1,
            TemperatureRanges => curate::temperature_ranges::load_reporting_rejects(&doc).1,
            WireCorrections if stored => {
                curate::wire_corrections::load_stored_reporting_rejects(&doc).1
            }
            WireCorrections => curate::wire_corrections::load_reporting_rejects(&doc).1,
            WireFamilies => curate::wire_families::load_reporting_rejects(&doc).1,
            PlanPrices if upstream.is_some() => {
                let (plans, mut rejects) = curate::plan_prices::load_reporting_rejects(&doc);
                let members = curate::plan_prices::validate_model_service_tier_membership(
                    &plans,
                    |provider, model| {
                        let id = (provider.to_owned(), model.to_owned());
                        // A published plan keeps naming a model that is put on
                        // hold later. A new one can't start with a held model.
                        let offered = if changed == Some(name.as_str()) {
                            curated.is_active(&id)
                        } else {
                            curated.models.contains_key(&id)
                        };
                        let known = offered
                            || has_model(provider, model)
                            || (aliases.contains_key(&id) && !retired.contains_key(&id));
                        admits(name, format!("{provider}/{model}"), known)
                    },
                );
                rejects.extend(members.err());
                rejects
            }
            PlanPrices => curate::plan_prices::load_stored_reporting_rejects(&doc).1,
            QuotaPools => {
                curate::quota_pools::load_where(&doc, |provider, model| {
                    let id = (provider.to_owned(), model.to_owned());
                    let known = has_model(provider, model)
                        || (aliases.contains_key(&id) && !retired.contains_key(&id));
                    admits(name, format!("{provider}/{model}"), known)
                })
                .1
            }
            // A window's model scope must name rows the draft catalog serves, so
            // a typo cannot leave a priced model without its peak rate.
            TimeWindows => {
                curate::time_windows::load_where(&doc, |provider, model| {
                    let known = has_model(provider, model);
                    admits(name, format!("{provider}/{model}"), known)
                })
                .1
            }
        };
        refused.extend(accepted(name, ((), rejects)).err());
    }
    if refused.is_empty() {
        for (name, raw) in documents.iter().filter(|(name, _)| is_new(name)) {
            refused.extend(check_new_document(name, raw, &curated, upstream.is_some()).err());
        }
    }
    let mut warnings = warnings.into_inner();
    // A read of the named model would serve the alias, and a read of its
    // provider the curated model. A held model isn't served, so it leaves the id
    // to the alias. Without an upstream catalog the set belongs to a release that
    // is signed or approved already, and must pass.
    if upstream.is_some() {
        for id in aliases.keys().filter(|id| curated.is_active(id)) {
            let both = format!(
                "{}/{} is both an alias in model-aliases and a model in curated-models",
                id.0, id.1
            );
            if is_new("model-aliases") || is_new("curated-models") {
                refused.push(both);
            } else {
                warnings.insert(both);
            }
        }
    }
    if refused.is_empty() {
        Ok(warnings.into_iter().collect())
    } else {
        refused.extend(warnings);
        Err(refused.join("; "))
    }
}

/// Rules for a newly written document that the loaders don't have, because a
/// signed document may break them. Only the check of a draft knows which document is
/// new. The builder checks no more than the schema and the lists of rows, because a
/// reader stops at a document in which those are wrong.
fn check_new_document(
    name: &str,
    raw: &Value,
    curated: &curate::curated_models::Table,
    is_draft: bool,
) -> Result<(), String> {
    let kind = document_kind(name)?;
    let field = match kind {
        VendorDocument::CuratedProviders => "id",
        VendorDocument::TimeWindows | VendorDocument::WireCorrections => "provider",
        _ => "provider_id",
    };
    let rows = document_rows(name, kind, raw)?;
    if !is_draft {
        return Ok(());
    }
    for row in rows {
        // Replies name a model `provider/model`, so a provider with a slash
        // could take the name of another provider's model.
        if let Some(provider) = row.value[field].as_str()
            && provider.contains('/')
        {
            return Err(format!("{name}: {field} {provider:?} contains a slash"));
        }
    }
    if kind == VendorDocument::CuratedModels {
        let rejects = curate::curated_models::authoring_rejects(&curated.models);
        accepted(name, ((), rejects))?;
    }
    Ok(())
}

fn document_kind(name: &str) -> Result<VendorDocument, String> {
    VendorDocument::from_name(name)
        .ok_or_else(|| format!("unrecognized published vendor document {name:?}"))
}

fn accepted<T>(document: &str, (rows, rejects): (T, Vec<String>)) -> Result<T, String> {
    if rejects.is_empty() {
        Ok(rows)
    } else {
        Err(format!("{document}: {}", rejects.join("; ")))
    }
}

fn curated(value: &Value) -> Result<curate::curated_models::Table, String> {
    accepted(
        "curated-models",
        curate::curated_models::load_table_reporting_rejects(&value.to_string()),
    )
}

/// Check the keys, grade values and workload names in a curation set.
pub fn validate_judgments(set: &CurationSet) -> Result<(), String> {
    let model_keys = set
        .grades
        .keys()
        .chain(set.effort_grades.keys())
        .chain(set.workload_efforts.keys())
        .chain(set.decommissioned.keys())
        .map(|model| (model, false))
        .chain(set.kind_grades.keys().map(|model| (model, true)));
    for (model, task) in model_keys {
        if !valid_model_key(model, task) {
            return Err(format!("invalid published model key {model:?}"));
        }
    }
    for (model, grade) in &set.grades {
        if !valid_chat_grade(grade) {
            return Err(format!("invalid chat grade for {model}"));
        }
    }
    for (model, efforts) in &set.effort_grades {
        if efforts
            .iter()
            .any(|(effort, grade)| !valid_effort_grade(effort, grade))
        {
            return Err(format!("invalid effort grade for {model}"));
        }
    }
    for (model, kinds) in &set.kind_grades {
        if kinds
            .iter()
            .any(|(kind, grade)| !valid_task_grade(kind, grade))
        {
            return Err(format!("invalid task grade for {model}"));
        }
    }
    for (model, workloads) in &set.workload_efforts {
        if workloads
            .iter()
            .any(|(name, effort)| !valid_workload(name, effort))
        {
            return Err(format!("invalid workload effort for {model}"));
        }
    }
    Ok(())
}

pub(crate) fn valid_model_key(model: &str, task: bool) -> bool {
    !model.is_empty()
        && (task || !model.starts_with("local:"))
        && !model.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn valid_number(number: &serde_json::Number) -> bool {
    number.as_f64().is_some_and(|n| n > 0.0 && n.is_finite())
}

pub(crate) fn valid_chat_grade(grade: &Grade) -> bool {
    grade
        .graded_effort
        .as_deref()
        .is_none_or(|effort| !effort.trim().is_empty())
        && valid_number(&grade.elo)
        && valid_number(&grade.eq)
}

pub(crate) fn valid_effort_grade(effort: &str, grade: &EffortGrade) -> bool {
    !effort.trim().is_empty() && valid_number(&grade.elo) && valid_number(&grade.eq)
}

pub(crate) fn valid_task_grade(kind: &str, grade: &serde_json::Number) -> bool {
    matches!(
        kind,
        "transcription" | "speech" | "image" | "video" | "search" | "decision"
    ) && valid_number(grade)
}

pub(crate) fn valid_workload(name: &str, effort: &WorkloadEffort) -> bool {
    fusiform_protocol::WORKLOADS.contains(&name)
        && effort
            .default
            .as_deref()
            .is_none_or(|effort| !effort.trim().is_empty())
        && effort
            .minimum
            .as_deref()
            .is_none_or(|effort| !effort.trim().is_empty())
}
