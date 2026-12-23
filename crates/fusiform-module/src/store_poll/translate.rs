use std::collections::{BTreeMap, BTreeSet};

use fusiform_core::Timestamp;
use fusiform_release::{
    ChangeOp, CurationSet, ProviderFacts, ReceivedCuration, ReleaseEnvelope, Upstream,
};
use fusiform_store::{FactKey, ImportedTables, ReleaseArrival, ReleaseObservation, StoreRelease};
use serde_json::{json, Value};

use super::state::{ReplayUpstream, Verified};

#[derive(Clone, Copy)]
pub(super) struct ArrivalState<'a> {
    pub envelope: &'a ReleaseEnvelope,
    pub curation: &'a ReceivedCuration,
    // Partitioned replay holds only the providers touched by the current release.
    upstream: &'a Upstream,
}

impl<'a, U: ReplayUpstream> From<&'a Verified<U>> for ArrivalState<'a> {
    fn from(verified: &'a Verified<U>) -> Self {
        Self {
            envelope: &verified.envelope,
            curation: &verified.curation,
            upstream: verified.upstream.arriving_providers(),
        }
    }
}

fn add(rows: &mut ImportedTables, table: &str, row: Value) {
    let Value::Object(row) = row else {
        unreachable!("an era row is an object");
    };
    rows.entry(table.to_owned()).or_default().push(row);
}

/// The whole state of a snapshot as one arrival, for a store without history.
/// `providers` are all its providers in order, and `nothing` is a curation without
/// entries. The facts are translated one provider at a time, so that the whole state
/// is never decoded at once.
pub(super) fn snapshot_arrival(
    state: ArrivalState<'_>,
    providers: impl Iterator<Item = Result<(String, ProviderFacts), String>>,
    nothing: &ReceivedCuration,
) -> Result<ReleaseArrival, String> {
    let at = state.envelope.published_at_ms;
    let before = Some(state.envelope.upstream_observed_at_ms - 1);
    let mut whole = arrival(before, Some(nothing), state, &[], true, &mut 0)?;
    // Plan prices have the vendor's own dates. Compared with an empty curation, they
    // would all seem to begin with this snapshot.
    let mut dated_plans = ImportedTables::new();
    crate::curation::received_document_rows(&mut dated_plans, None, state.curation, at)?;
    if let Some(plans) = dated_plans.remove("plan_price_era") {
        whole.rows.insert("plan_price_era".into(), plans);
    }
    for provider in providers {
        let one = Upstream::from([provider?]);
        let upstream = ArrivalState {
            upstream: &one,
            ..state
        };
        let part = arrival(before, None, upstream, &everything(&one), false, &mut 0)?;
        for (table, rows) in part.rows {
            let known = whole.rows.entry(table).or_default();
            known.extend(rows);
        }
        match (&mut whole.upstream, part.upstream) {
            (Some(whole), Some(part)) => whole.models.extend(part.models),
            (whole, part) => *whole = whole.take().or(part),
        }
    }
    // All providers were seen in the same observation.
    if let Some(observations) = whole.rows.get_mut("observation") {
        observations.truncate(1);
    }
    Ok(whole)
}

/// Operations that bring every fact of a state. For a model only its name counts: the
/// facts come from the state.
pub(super) fn everything(upstream: &Upstream) -> Vec<ChangeOp> {
    let mut operations = Vec::new();
    for (provider, row) in upstream {
        for (fact, value) in &row.provider {
            operations.push(ChangeOp::SetProvider {
                provider: provider.clone(),
                fact: fact.clone(),
                value: value.clone(),
            });
        }
        for model in row.models.keys() {
            operations.push(ChangeOp::Set {
                provider: provider.clone(),
                model: model.clone(),
                fact: "existence".into(),
                value: "present".into(),
            });
        }
    }
    operations
}

pub(super) fn arrival(
    previous_observed_at_ms: Option<i64>,
    before: Option<&ReceivedCuration>,
    next: ArrivalState<'_>,
    operations: &[ChangeOp],
    curation_changed: bool,
    last_observation: &mut i64,
) -> Result<ReleaseArrival, String> {
    let mut rows = ImportedTables::new();
    let mut upstream = None;
    let release = next.envelope;
    if let Some(previous_observed_at_ms) = previous_observed_at_ms {
        if !operations.is_empty() {
            *last_observation = last_observation
                .checked_add(1)
                .ok_or("observation id overflow")?;
            add(
                &mut rows,
                "observation",
                json!({"id":last_observation,"source":"models.dev","outcome":"changed",
                "observed_at_ms":release.upstream_observed_at_ms,"normalized_hash":release.upstream_hash.to_string()}),
            );
            let mut touched = BTreeSet::new();
            for op in operations {
                let (provider, model, fact) = op.key();
                if let Some(model) = model {
                    touched.insert((provider, model));
                    continue;
                }
                // Provider-scoped facts have no counterpart in direct polling.
                // Keep their release-defined history separate from model ingest.
                let value = match op {
                    ChangeOp::SetProvider { value, .. } => value.to_string(),
                    _ if fact == "existence" => r#""absent""#.to_owned(),
                    _ if fact.starts_with("rate.") => {
                        json!({"state":"unpriced","reason":"missing_rate"}).to_string()
                    }
                    _ => "null".to_owned(),
                };
                add(
                    &mut rows,
                    "era",
                    json!({"source":"models.dev","provider_id":provider,"model_id":"",
                    "fact_key":fact,"value_json":value,"boundary_at_ms":release.upstream_observed_at_ms,
                    "boundary_kind":"observed","observation_id":last_observation,
                    "prior_observation_at_ms":previous_observed_at_ms}),
                );
            }
            if !touched.is_empty() {
                // The signed operations reconstruct the state, not the eras.
                // A model's absence is represented by its missing state entry;
                // for a present model, ingest decides the existence era itself.
                let models = touched
                    .into_iter()
                    .map(|(provider, model)| {
                        let facts = next
                            .upstream
                            .get(provider)
                            .and_then(|provider| provider.models.get(model))
                            .map(|facts| {
                                facts
                                    .iter()
                                    .filter(|(fact, _)| fact.as_str() != "existence")
                                    .map(|(fact, value)| {
                                        (FactKey::from_stored(fact.clone()), value.to_string())
                                    })
                                    .collect()
                            });
                        ((provider.to_owned(), model.to_owned()), facts)
                    })
                    .collect();
                upstream = Some(ReleaseObservation {
                    id: *last_observation,
                    at: Timestamp(release.upstream_observed_at_ms),
                    prior_at: Timestamp(previous_observed_at_ms),
                    models,
                });
            }
        }
    }
    if curation_changed {
        let curation = next.curation;
        let at = release.published_at_ms;
        if let Some(before) = before {
            quality_rows(&mut rows, &before.set, &curation.set, at);
        }
        crate::curation::received_document_rows(&mut rows, before, curation, at)?;
    }
    Ok(ReleaseArrival {
        published_at_ms: release.published_at_ms,
        release: StoreRelease {
            release: release.release,
            state_hash: release.state_hash.to_string(),
            curation_hash: release.curation_hash.to_string(),
            applied_at_ms: crate::route::now_ms(),
        },
        rows,
        upstream,
    })
}

pub(crate) fn changes<'a, K: Ord, V: PartialEq>(
    old: Option<&'a BTreeMap<K, V>>,
    new: &'a BTreeMap<K, V>,
) -> impl Iterator<Item = (&'a K, Option<&'a V>)> {
    let keys: BTreeSet<_> = old
        .into_iter()
        .flat_map(|map| map.keys())
        .chain(new.keys())
        .collect();
    keys.into_iter().filter_map(move |key| {
        let old = old.and_then(|map| map.get(key));
        let value = new.get(key);
        (old != value).then_some((key, value))
    })
}

fn nested_changes<'a, V: PartialEq>(
    old: &'a BTreeMap<String, BTreeMap<String, V>>,
    new: &'a BTreeMap<String, BTreeMap<String, V>>,
) -> Vec<(&'a str, &'a str, Option<&'a V>)> {
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    let mut out = Vec::new();
    for key in keys {
        let previous = old.get(key);
        if let Some(current) = new.get(key) {
            out.extend(
                changes(previous, current)
                    .map(|(dimension, value)| (key.as_str(), dimension.as_str(), value)),
            );
        } else if let Some(previous) = previous {
            out.extend(
                previous
                    .keys()
                    .map(|dimension| (key.as_str(), dimension.as_str(), None)),
            );
        }
    }
    out
}

fn quality_rows(rows: &mut ImportedTables, old: &CurationSet, new: &CurationSet, at: i64) {
    let reason = format!("published curation version {}", new.version);
    for (model, value) in changes(Some(&old.grades), &new.grades) {
        add(
            rows,
            "quality_grade_era",
            json!({"model":model,"elo":value.map(|g| g.elo.to_string()),
            "eq":value.map(|g| g.eq.to_string()),"graded_effort":value.and_then(|g| g.graded_effort.as_deref()),
            "withdrawn":value.is_none(),"graded_by":"operator","reason":reason,"recorded_at_ms":at}),
        );
    }
    for (model, effort, value) in nested_changes(&old.effort_grades, &new.effort_grades) {
        add(
            rows,
            "effort_grade_era",
            json!({"model":model,"effort":effort,"elo":value.map(|g| g.elo.to_string()),
            "eq":value.map(|g| g.eq.to_string()),"withdrawn":value.is_none(),"graded_by":"operator",
            "reason":reason,"recorded_at_ms":at}),
        );
    }
    for (model, kind, value) in nested_changes(&old.kind_grades, &new.kind_grades) {
        add(
            rows,
            "quality_grade_era",
            json!({"model":model,"kind":kind,"grade":value.map(ToString::to_string),
            "withdrawn":value.is_none(),"graded_by":"operator","reason":reason,"recorded_at_ms":at}),
        );
    }
    for (model, workload, value) in nested_changes(&old.workload_efforts, &new.workload_efforts) {
        add(
            rows,
            "workload_effort_era",
            json!({"model":model,"workload":workload,"effort_default":value.and_then(|g| g.default.as_deref()),
            "effort_minimum":value.and_then(|g| g.minimum.as_deref()),"excluded":value.is_some_and(|g| g.excluded),
            "withdrawn":value.is_none(),"set_by":"operator",
            "reason":reason,"recorded_at_ms":at}),
        );
    }
    for (model, value) in changes(Some(&old.decommissioned), &new.decommissioned) {
        add(
            rows,
            "model_mark_era",
            json!({"model":model,"decommissioned":value.is_some(),"marked_by":"operator",
            "reason":value.map_or(reason.as_str(), |mark| &mark.reason),"recorded_at_ms":at}),
        );
    }
}
