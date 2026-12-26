use std::collections::BTreeMap;

use fusiform_curate as curate;
use serde_json::Value;

use crate::received::document_rows;
use crate::{CurationSet, EffortGrade, Grade, Upstream, VendorDocument, WorkloadEffort};

type Documents = BTreeMap<String, Value>;

/// Check vendor documents before an operator writes a draft. Model references
/// in login allowlists, quota pools and model speed tiers must be known.
pub fn validate_published(documents: &Documents, upstream: &Upstream) -> Result<(), String> {
    validate_vendor_documents(documents, Some(upstream), false)?;
    let held = documents
        .get("curated-models")
        .map(curated)
        .transpose()?
        .unwrap_or_default()
        .held;
    validate_plan_model_membership(documents, |provider, model| {
        // The plan document here can be an already published one. Its plans keep
        // naming a model that is put on hold later.
        upstream
            .get(provider)
            .is_some_and(|row| row.models.contains_key(model))
            || held.contains_key(&(provider.to_owned(), model.to_owned()))
    })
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
    validate_vendor_documents(documents, None, true)
}

pub(crate) fn validate_new_release_documents(documents: &Documents) -> Result<(), String> {
    // The draft was checked against upstream. A withdrawal after approval must
    // not prevent the approved release from being built.
    validate_vendor_documents(documents, None, false)
}

fn validate_vendor_documents(
    documents: &Documents,
    upstream: Option<&Upstream>,
    stored: bool,
) -> Result<(), String> {
    use VendorDocument::*;

    let curated = documents
        .get("curated-models")
        .map(curated)
        .transpose()?
        .unwrap_or_default();
    let aliases = documents
        .get("model-aliases")
        .map(|raw| {
            let doc = raw.to_string();
            let loaded = if stored {
                curate::aliases::load_stored_reporting_rejects(&doc)
            } else {
                curate::aliases::load_reporting_rejects(&doc)
            };
            accepted("model-aliases", loaded)
        })
        .transpose()?
        .unwrap_or_default();
    let mut planes = curate::billing_planes::Planes::new();
    for (name, raw) in documents {
        let doc = raw.to_string();
        let rejects = match document_kind(name)? {
            ModelAliases => continue,
            AttachmentLimits => match upstream {
                Some(upstream) => {
                    curate::attachment_limits::load_where(&doc, |provider, model| {
                        upstream
                            .get(provider)
                            .is_some_and(|row| row.models.contains_key(model))
                            || curated
                                .models
                                .contains_key(&(provider.to_owned(), model.to_owned()))
                    })
                    .1
                }
                None => curate::attachment_limits::load_stored(&doc).1,
            },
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
                match upstream {
                    Some(upstream) => {
                        curate::charge_basis::load_where(
                            &doc,
                            |provider| {
                                upstream.contains_key(provider)
                                    || curated.models.keys().any(|(id, _)| id == provider)
                            },
                            known_plan,
                        )
                        .1
                    }
                    None => curate::charge_basis::load_stored_reporting_rejects(&doc, known_plan).1,
                }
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
                    upstream.is_none_or(|upstream| {
                        upstream
                            .get(provider)
                            .is_some_and(|row| row.models.contains_key(model))
                            || aliases.contains_key(&(provider.to_owned(), model.to_owned()))
                    })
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
            PlanPrices if upstream.is_some() => curate::plan_prices::load_reporting_rejects(&doc).1,
            PlanPrices => curate::plan_prices::load_stored_reporting_rejects(&doc).1,
            QuotaPools => match upstream {
                Some(upstream) => {
                    let retired = documents
                        .get("model-aliases")
                        .map_or_else(BTreeMap::new, |raw| {
                            curate::aliases::load_retired(&raw.to_string())
                        });
                    curate::quota_pools::load_where(&doc, |provider, model| {
                        upstream
                            .get(provider)
                            .is_some_and(|row| row.models.contains_key(model))
                            || {
                                let id = (provider.to_owned(), model.to_owned());
                                aliases.contains_key(&id) && !retired.contains_key(&id)
                            }
                    })
                    .1
                }
                None => curate::quota_pools::load_stored_reporting_rejects(&doc).1,
            },
            // A window's model scope must name rows the draft catalog serves, so
            // a typo cannot leave a priced model without its peak rate.
            TimeWindows => match upstream {
                Some(upstream) => {
                    curate::time_windows::load_where(&doc, |provider, model| {
                        upstream
                            .get(provider)
                            .is_some_and(|row| row.models.contains_key(model))
                    })
                    .1
                }
                None => curate::time_windows::load_stored_reporting_rejects(&doc).1,
            },
        };
        accepted(name, ((), rejects))?;
    }
    if !stored {
        for (name, raw) in documents {
            let kind = document_kind(name)?;
            for row in document_rows(name, kind, raw)? {
                let field = match kind {
                    CuratedProviders => "id",
                    TimeWindows | WireCorrections => "provider",
                    _ => "provider_id",
                };
                // Replies name a model `provider/model`, so a provider with a
                // slash could take the name of another provider's model.
                if let Some(provider) = row.value[field].as_str()
                    && provider.contains('/')
                {
                    return Err(format!("{name}: {field} {provider:?} contains a slash"));
                }
            }
        }
        let rejects = curate::curated_models::authoring_rejects(&curated.models);
        accepted("curated-models", ((), rejects))?;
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
