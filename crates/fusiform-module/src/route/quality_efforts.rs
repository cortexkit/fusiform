use super::*;
use fusiform_protocol::{
    AliasedModelWire, QualityGradeWire, QualityWriteResponse, WorkloadEffortRequest,
    WorkloadEffortWire, WorkloadEffortWriteResponse, WORKLOADS,
};
use fusiform_store::{EffortGradeEra, QualityGradeEra, WorkloadEffortEra};
use serde_json::Number;

type TargetModels = BTreeMap<String, curate::Facts>;

fn target(
    store: &CatalogStore,
    model: &str,
    reason: &str,
) -> Result<(TargetModels, Vec<AliasedModelWire>, Vec<String>), RouteError> {
    if reason.trim().is_empty() {
        return Err(RouteError::bad_request("reason must not be empty"));
    }
    if model.starts_with("local:") {
        return Ok((BTreeMap::new(), Vec::new(), Vec::new()));
    }
    let catalog = super::quality::judgment_targets(store)?;
    let affected = catalog
        .models
        .iter()
        .filter_map(|(id, facts)| {
            let canonical = facts
                .get("model.canonical_id")
                .and_then(serde_json::Value::as_str);
            if canonical.is_none() && catalog.aliased.iter().any(|alias| &alias.model == id) {
                return None;
            }
            (canonical.unwrap_or(id) == model).then(|| id.clone())
        })
        .collect();
    Ok((catalog.models, catalog.aliased, affected))
}

pub(super) fn require_effort(
    models: &TargetModels,
    ids: &[String],
    effort: &str,
) -> Result<(), RouteError> {
    let reached = ids
        .iter()
        .filter_map(|id| models[id].get("capability.reasoning_options"));
    if !curate::is_request_effort(reached, effort) {
        return Err(RouteError::bad_request(format!("effort {effort:?} is not listed in capability.reasoning_options on any current row reached by this key")));
    }
    Ok(())
}

fn missing() -> RouteError {
    RouteError {
        code: "no_coverage",
        message: "no current judgment for that key".into(),
    }
}

fn grade_wire(row: EffortGradeEra, graded_by: &str) -> QualityGradeWire {
    QualityGradeWire {
        model: row.model,
        kind: None,
        graded_effort: None,
        effort_grade: Some(row.effort),
        withdrawn: row.elo.is_none(),
        elo: row.elo,
        eq: row.eq,
        grade: None,
        graded_by: graded_by.into(),
        reason: row.reason,
        recorded_at_ms: row.recorded_at_ms,
    }
}

/// The score at the measured effort is `quality.elo` itself, so an effort grade for it
/// would be saved and never served. A local grade stands in for the published one,
/// even if it names no effort.
fn refuse_measured_effort(
    store: &CatalogStore,
    local: Vec<QualityGradeEra>,
    model: &str,
    effort: &str,
) -> Result<(), RouteError> {
    let ordinary = |row: &QualityGradeEra| row.model == model && row.kind.is_none();
    let in_force = match local.into_iter().find(ordinary) {
        Some(row) => Some(row),
        None => store
            .quality_grade_history(model)
            .map_err(|e| store_error(&e))?
            .into_iter()
            .rfind(ordinary),
    };
    if in_force.and_then(|row| row.graded_effort).as_deref() == Some(effort) {
        return Err(RouteError::bad_request(format!("the ELO/EQ in force for {model:?} were measured at effort {effort:?}, so a separate grade for that effort would never be shown; replace them with: ck models grade {model} --effort {effort} --elo N --eq N --reason TEXT (graded_effort instead of effort_grade in a tool call)")));
    }
    Ok(())
}

pub(super) fn grade(
    store: &CatalogStore,
    model: String,
    effort: String,
    pair: Option<(Number, Number)>,
    reason: String,
    dry_run: bool,
) -> Result<QualityWriteResponse, RouteError> {
    let (models, aliased, mut affected) = target(store, &model, &reason)?;
    let overrides = store
        .local_overrides_at(None)
        .map_err(|e| store_error(&e))?;
    let local = overrides
        .efforts
        .into_iter()
        .find(|row| row.model == model && row.effort == effort);
    let current = if local.is_some() || pair.is_none() {
        local.map(|row| grade_wire(row, "user"))
    } else {
        store
            .effort_grades_at(None)
            .map_err(|e| store_error(&e))?
            .into_iter()
            .find(|row| row.model == model && row.effort == effort)
            .map(|row| grade_wire(row, "operator"))
    };
    if pair.is_some() {
        if !model.starts_with("local:") && affected.is_empty() {
            return Err(super::quality::judgment_key_refusal(
                &models, &aliased, &model,
            ));
        }
        super::quality::keep_chat(&models, &mut affected)?;
        require_effort(&models, &affected, &effort)?;
        refuse_measured_effort(store, overrides.grades, &model, &effort)?;
    } else if current.is_none() {
        return Err(missing());
    }
    let (elo, eq) = pair
        .map(|(elo, eq)| (Some(elo), Some(eq)))
        .unwrap_or_default();
    let row = EffortGradeEra {
        model: model.clone(),
        effort,
        elo,
        eq,
        reason,
        recorded_at_ms: now_ms(),
    };
    if !dry_run {
        store
            .append_override_effort(&row)
            .map_err(|e| store_error(&e))?;
    }
    Ok(QualityWriteResponse {
        dry_run,
        model,
        current,
        new: grade_wire(row, "user"),
        affected_count: affected.len(),
        affected_ids: affected.into_iter().take(10).collect(),
        catalog_withheld: false,
    })
}

fn workload_wire(row: WorkloadEffortEra) -> WorkloadEffortWire {
    let withdrawn = row.is_withdrawn();
    WorkloadEffortWire {
        model: row.model,
        workload: row.workload,
        withdrawn,
        effort_default: row.effort_default,
        effort_minimum: row.effort_minimum,
        excluded: row.excluded,
        set_by: None,
        reason: row.reason,
        recorded_at_ms: row.recorded_at_ms,
    }
}

/// One key's effort grades and workload settings, newest first.
pub(super) fn history(
    store: &CatalogStore,
    model: &str,
) -> Result<(Vec<QualityGradeWire>, Vec<WorkloadEffortWire>), RouteError> {
    let mut efforts = Vec::new();
    let mut workloads = Vec::new();
    for (local, by) in [(false, "operator"), (true, "user")] {
        efforts.extend(
            store
                .effort_grade_history(model, local)
                .map_err(|e| store_error(&e))?
                .into_iter()
                .map(|row| grade_wire(row, by)),
        );
        workloads.extend(
            store
                .workload_effort_history(model, local)
                .map_err(|e| store_error(&e))?
                .into_iter()
                .map(|row| WorkloadEffortWire {
                    set_by: Some(by.into()),
                    ..workload_wire(row)
                }),
        );
    }
    Ok((
        super::quality::newest_first(efforts, |row| row.recorded_at_ms),
        super::quality::newest_first(workloads, |row| row.recorded_at_ms),
    ))
}

pub(super) fn workload(
    store: &CatalogStore,
    body: &[u8],
) -> Result<WorkloadEffortWriteResponse, RouteError> {
    let request: WorkloadEffortRequest = serde_json::from_slice(body)
        .map_err(|e| RouteError::bad_request(format!("request did not parse: {e}")))?;
    if !WORKLOADS.contains(&request.workload.as_str()) {
        return Err(RouteError::bad_request(
            "workload must be reason, code, synthesize, lookup or quick",
        ));
    }
    let valid = match (request.exclude, request.withdraw) {
        (false, false) => request.effort_default.is_some(),
        (true, false) | (false, true) => {
            request.effort_default.is_none() && request.effort_minimum.is_none()
        }
        (true, true) => false,
    };
    if !valid {
        return Err(RouteError::bad_request(
            "specify a default effort (and optionally minimum), exclude, or withdraw; exclude and withdraw take no effort",
        ));
    }
    let (models, aliased, affected) = target(store, &request.model, &request.reason)?;
    if !request.withdraw && !request.model.starts_with("local:") && affected.is_empty() {
        return Err(super::quality::judgment_key_refusal(
            &models,
            &aliased,
            &request.model,
        ));
    }
    if request.exclude && affected.is_empty() {
        return Err(RouteError::bad_request(
            "no current row reached by this key",
        ));
    }
    let local = store
        .local_overrides_at(None)
        .map_err(|e| store_error(&e))?
        .workloads
        .into_iter()
        .find(|row| row.model == request.model && row.workload == request.workload);
    let current = if local.is_some() || request.withdraw {
        local.map(workload_wire)
    } else {
        store
            .workload_efforts_at(None)
            .map_err(|e| store_error(&e))?
            .into_iter()
            .find(|row| row.model == request.model && row.workload == request.workload)
            .map(workload_wire)
    };
    if request.withdraw && current.is_none() {
        return Err(missing());
    }
    if let Some(effort) = &request.effort_default {
        require_effort(&models, &affected, effort)?;
    }
    if let Some(effort) = &request.effort_minimum {
        let catalog = models
            .values()
            .filter_map(|facts| facts.get("capability.reasoning_options"));
        if !curate::is_minimum_effort(catalog, effort) {
            return Err(RouteError::bad_request(format!("minimum effort {effort:?} is not listed in capability.reasoning_options on any current catalog row")));
        }
    }
    let row = WorkloadEffortEra {
        model: request.model.clone(),
        workload: request.workload,
        effort_default: request.effort_default,
        effort_minimum: request.effort_minimum,
        excluded: request.exclude,
        reason: request.reason,
        recorded_at_ms: now_ms(),
    };
    if !request.dry_run {
        store
            .append_override_workload(&row)
            .map_err(|e| store_error(&e))?;
    }
    Ok(WorkloadEffortWriteResponse {
        dry_run: request.dry_run,
        model: request.model,
        current,
        new: workload_wire(row),
        affected_count: affected.len(),
        affected_ids: affected.into_iter().take(10).collect(),
        catalog_withheld: false,
    })
}
