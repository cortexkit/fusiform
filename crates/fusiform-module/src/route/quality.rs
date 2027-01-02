//! Preview and record live operator judgments without changing upstream facts.

use super::*;
use curate::TaskGradeRequirement;
use fusiform_protocol::{
    ModelMarkWire, QualityGradeRequest, QualityGradeWire, QualityGradesRequest,
    QualityGradesResponse, QualityMarkRequest, QualityMarkWriteResponse, QualityMarksRequest,
    QualityMarksResponse, QualityWithdrawRequest, QualityWriteResponse,
};
use fusiform_store::{QualityGrade, QualityGradeEra};

/// Read all identities and only the facts used to resolve a judgment target.
/// Only the affected IDs and count go on the wire, so this read has no size limit
/// and is not measured.
pub(super) fn judgment_targets(store: &CatalogStore) -> Result<CatalogGetResponse, RouteError> {
    serve_catalog_get_with_limits(
        store,
        br#"{"fact_prefixes":["model.canonical_id","model.type","model.kind",
            "capability.input_modalities","capability.output_modalities",
            "capability.reasoning_options","existence"]}"#,
        usize::MAX,
        NOT_SENT,
    )
}

/// The `bad_request` refusal for a non-local judgment write whose key reached
/// no current row (`affected` is empty). Shared by all four judgment write
/// paths, and called only on that refusal path.
///
/// A key that IS a current row's `provider/model` id (or a served alias row)
/// is known to Model Catalog, so it must not be called unknown:
/// - A row with `model.canonical_id` takes judgments under that canonical id.
/// - An alias row without one takes them from the target `catalog.aliased`
///   names; name that target's judgment key (its canonical id if it has one,
///   else the target row key).
///
/// Only a key that names no current row or alias gets near-id suggestions.
pub(super) fn judgment_key_refusal(
    models: &BTreeMap<String, curate::Facts>,
    aliased: &[fusiform_protocol::AliasedModelWire],
    typed: &str,
) -> RouteError {
    let canonical_of = |id: &str| {
        models
            .get(id)
            .and_then(|facts| facts.get("model.canonical_id"))
            .and_then(serde_json::Value::as_str)
    };
    if let Some(canonical) = canonical_of(typed) {
        return RouteError::bad_request(format!(
            "{typed:?} is offered under this name by one provider. Use the model's own name: {canonical:?}"
        ));
    }
    if let Some(alias) = aliased.iter().find(|alias| alias.model == typed) {
        let target_row = format!("{}/{}", alias.target_provider_id, alias.target_model_id);
        let key = canonical_of(&target_row).unwrap_or(&target_row);
        return RouteError::bad_request(format!(
            "{typed:?} is another name for a model. Use the model's own name: {key:?}"
        ));
    }
    let candidates: BTreeSet<String> = models
        .iter()
        .filter_map(|(id, facts)| {
            let canonical = facts
                .get("model.canonical_id")
                .and_then(serde_json::Value::as_str);
            if canonical.is_none() && aliased.iter().any(|alias| &alias.model == id) {
                return None;
            }
            Some(canonical.unwrap_or(id).to_owned())
        })
        .collect();
    let suggestions = super::near_models::suggestions(typed, &candidates);
    RouteError::bad_request(super::near_models::message(typed, &suggestions, None))
}

/// The `no_coverage` refusal for a history read that found nothing. A model
/// the catalog knows (currently or in its recorded history, or a `local:`
/// engine key) keeps its plain no-history message; an unknown model gets near
/// ids and how to look. Runs only when the history came back empty.
fn unknown_read_model_message(
    store: &CatalogStore,
    model: &str,
    no_history_message: String,
) -> Result<RouteError, RouteError> {
    if model.starts_with("local:") {
        return Ok(RouteError {
            code: "no_coverage",
            message: no_history_message,
        });
    }
    let keys = store
        .current_model_keys(SourceId::ModelsDev, None)
        .map_err(|e| store_error(&e))?;
    let mut known = false;
    let mut candidates = BTreeSet::new();
    for key in keys {
        let row_key = format!("{}/{}", key.provider_id, key.model_id);
        if model == row_key || key.canonical_id.as_deref() == Some(model) {
            known = true;
        }
        candidates.insert(key.canonical_id.unwrap_or(row_key));
    }
    if !known {
        if let Some((provider, rest)) = model.split_once('/') {
            if store
                .model_is_known(SourceId::ModelsDev, provider, rest)
                .map_err(|e| store_error(&e))?
            {
                known = true;
            }
        }
    }
    if known {
        return Ok(RouteError {
            code: "no_coverage",
            message: no_history_message,
        });
    }
    let suggestions = super::near_models::suggestions(model, &candidates);
    Ok(RouteError {
        code: "no_coverage",
        message: super::near_models::message(model, &suggestions, None),
    })
}

/// Keep the rows that show ELO and EQ. Another seller can offer the same model as a
/// decision or speech model, and that must not stop a grade for the chat rows.
pub(super) fn keep_chat(
    models: &BTreeMap<String, curate::Facts>,
    ids: &mut Vec<String>,
) -> Result<(), RouteError> {
    let reached = !ids.is_empty();
    ids.retain(|id| curate::takes_chat_scores(&models[id]));
    if reached && ids.is_empty() {
        return Err(RouteError::bad_request(
            "ELO/EQ requires chat rows; media grades require kind and grade",
        ));
    }
    Ok(())
}

fn local_key(model: &str) -> Result<bool, RouteError> {
    let Some(key) = model.strip_prefix("local:") else {
        return Ok(false);
    };
    if !crate::model_lineage::valid_model_key(key) {
        return Err(RouteError::bad_request("local engine keys must be local:<provider>/<model> with nonempty parts and no whitespace or control characters"));
    }
    Ok(true)
}

fn mark_wire(row: fusiform_store::ModelMarkEra) -> ModelMarkWire {
    ModelMarkWire {
        model: row.model,
        decommissioned: row.decommissioned,
        marked_by: row.marked_by,
        reason: row.reason,
        recorded_at_ms: row.recorded_at_ms,
    }
}

fn local_mark_wire(row: fusiform_store::LocalMark) -> ModelMarkWire {
    ModelMarkWire {
        model: row.model,
        decommissioned: row.decommissioned,
        marked_by: "user".into(),
        reason: row.reason,
        recorded_at_ms: row.recorded_at_ms,
    }
}

pub(super) fn marks(store: &CatalogStore, body: &[u8]) -> Result<QualityMarksResponse, RouteError> {
    let request: QualityMarksRequest = if body.is_empty() {
        QualityMarksRequest::default()
    } else {
        serde_json::from_slice(body)
            .map_err(|e| RouteError::bad_request(format!("request did not parse: {e}")))?
    };
    let read = || mark_rows(store, request.model.as_deref());
    let marks = store
        .with_read_snapshot(read)
        .map_err(|e| store_error(&e))??;
    Ok(QualityMarksResponse {
        trust_id: None,
        marks,
    })
}

fn mark_rows(store: &CatalogStore, model: Option<&str>) -> Result<Vec<ModelMarkWire>, RouteError> {
    if let Some(model) = model {
        let mut history = store
            .model_mark_history(model)
            .map_err(|e| store_error(&e))?;
        history.extend(
            store
                .local_mark_history(model)
                .map_err(|e| store_error(&e))?,
        );
        if history.is_empty() {
            return Err(unknown_read_model_message(
                store,
                model,
                format!("no model mark history for {model:?}"),
            )?);
        }
        history.reverse();
        // The reverse insertion order breaks timestamp ties, putting local marks first.
        history.sort_by_key(|row| std::cmp::Reverse(row.recorded_at_ms));
        return Ok(history.into_iter().map(mark_wire).collect());
    }

    let published = store.model_marks().map_err(|e| store_error(&e))?;
    let local = store
        .local_overrides_at(None)
        .map_err(|e| store_error(&e))?
        .marks;
    let effective: BTreeMap<_, _> = published
        .into_iter()
        .map(mark_wire)
        .chain(local.into_iter().map(local_mark_wire))
        .map(|row| (row.model.clone(), row))
        .collect();
    Ok(effective
        .into_values()
        .filter(|row| row.decommissioned)
        .collect())
}

pub(super) fn mark(
    store: &CatalogStore,
    body: &[u8],
    decommissioned: bool,
) -> Result<QualityMarkWriteResponse, RouteError> {
    let request: QualityMarkRequest = serde_json::from_slice(body)
        .map_err(|e| RouteError::bad_request(format!("request did not parse: {e}")))?;
    if request.model.starts_with("local:") {
        return Err(RouteError::bad_request(
            "local engine keys cannot carry decommission marks; their declaring module owns their availability",
        ));
    }
    if request.reason.trim().is_empty() {
        return Err(RouteError::bad_request("reason must not be empty"));
    }
    let catalog = judgment_targets(store)?;
    let affected: Vec<_> = catalog
        .models
        .iter()
        .filter_map(|(id, facts)| {
            if model_provider(id).starts_with("own-") {
                return (id == &request.model).then(|| id.clone());
            }
            let canonical = facts
                .get("model.canonical_id")
                .and_then(serde_json::Value::as_str);
            if canonical.is_none() && catalog.aliased.iter().any(|a| &a.model == id) {
                return None;
            }
            (canonical.unwrap_or(id) == request.model).then(|| id.clone())
        })
        .collect();
    // The person's own mark can outlive the last row it reached.
    if !request.withdraw && affected.is_empty() {
        return Err(judgment_key_refusal(
            &catalog.models,
            &catalog.aliased,
            &request.model,
        ));
    }
    let published = || {
        store
            .model_mark_history(&request.model)
            .map(|mut history| history.pop().map(mark_wire))
            .map_err(|e| store_error(&e))
    };
    let local_override = store
        .local_overrides_at(None)
        .map_err(|e| store_error(&e))?
        .marks
        .into_iter()
        .find(|row| row.model == request.model)
        .map(local_mark_wire);
    if request.withdraw && local_override.is_none() {
        return Err(RouteError::no_coverage(
            "no current local override to withdraw",
        ));
    }
    let current = match local_override {
        Some(row) => Some(row),
        None => published()?,
    };
    let restored = if request.withdraw {
        published()?.is_some_and(|row| row.decommissioned)
    } else {
        decommissioned
    };
    let new = ModelMarkWire {
        model: request.model.clone(),
        decommissioned: restored,
        marked_by: "user".into(),
        reason: request.reason.clone(),
        recorded_at_ms: now_ms(),
    };
    if !request.dry_run {
        store
            .append_override_mark(
                &request.model,
                (!request.withdraw).then_some(decommissioned),
                &request.reason,
                new.recorded_at_ms,
            )
            .map_err(|e| store_error(&e))?;
    }
    Ok(QualityMarkWriteResponse {
        dry_run: request.dry_run,
        model: request.model,
        current,
        new,
        affected_count: affected.len(),
        affected_ids: affected.into_iter().take(10).collect(),
        catalog_withheld: false,
    })
}

fn wire(row: QualityGradeEra) -> QualityGradeWire {
    QualityGradeWire {
        model: row.model,
        kind: row.kind,
        graded_effort: row.graded_effort,
        effort_grade: None,
        elo: row.grade.as_ref().and_then(QualityGrade::elo).cloned(),
        eq: row.grade.as_ref().and_then(QualityGrade::eq).cloned(),
        grade: row.grade.as_ref().and_then(QualityGrade::grade).cloned(),
        withdrawn: row.grade.is_none(),
        graded_by: row.graded_by,
        reason: row.reason,
        recorded_at_ms: row.recorded_at_ms,
    }
}

pub(super) fn grades(
    store: &CatalogStore,
    body: &[u8],
) -> Result<QualityGradesResponse, RouteError> {
    let request: QualityGradesRequest = if body.is_empty() {
        QualityGradesRequest::default()
    } else {
        serde_json::from_slice(body)
            .map_err(|e| RouteError::bad_request(format!("request did not parse: {e}")))?
    };
    if request.model.is_some() && request.prefix.is_some() {
        return Err(RouteError::bad_request("model and prefix are exclusive"));
    }
    let read = || match request.model.as_deref() {
        Some(model) => judgment_history(store, model),
        None => current_grades(store, request.prefix.as_deref()),
    };
    store
        .with_read_snapshot(read)
        .map_err(|e| store_error(&e))?
}

/// Order one key's published rows and the local rows after them, each in
/// insertion order. IDs are only ordered within one table, so timestamp ties
/// keep the newest insertion first, with local rows before published rows.
pub(super) fn newest_first<T>(mut rows: Vec<T>, recorded_at: impl Fn(&T) -> i64) -> Vec<T> {
    rows.reverse();
    rows.sort_by_key(|row| std::cmp::Reverse(recorded_at(row)));
    rows
}

fn judgment_history(
    store: &CatalogStore,
    model: &str,
) -> Result<QualityGradesResponse, RouteError> {
    let mut grades = store
        .quality_grade_history(model)
        .map_err(|e| store_error(&e))?;
    grades.extend(
        store
            .local_quality_grade_history(model)
            .map_err(|e| store_error(&e))?,
    );
    let (effort_grades, workloads) = super::quality_efforts::history(store, model)?;
    if grades.is_empty() && effort_grades.is_empty() && workloads.is_empty() {
        return Err(unknown_read_model_message(
            store,
            model,
            format!("no quality grade history for {model:?}"),
        )?);
    }
    Ok(QualityGradesResponse {
        trust_id: None,
        grades: newest_first(grades, |row| row.recorded_at_ms)
            .into_iter()
            .map(wire)
            .collect(),
        effort_grades,
        workloads,
    })
}

/// The current grades that other programs refresh from. They identify a row by
/// its model and kind, so effort-specific grades stay out.
fn current_grades(
    store: &CatalogStore,
    prefix: Option<&str>,
) -> Result<QualityGradesResponse, RouteError> {
    let published = store
        .quality_grades_with_prefix(prefix)
        .map_err(|e| store_error(&e))?;
    let local = store
        .local_quality_grades_with_prefix(prefix)
        .map_err(|e| store_error(&e))?;
    let by_key: std::collections::BTreeMap<_, _> = published
        .into_iter()
        .chain(local)
        .map(|row| ((row.model.clone(), row.kind.clone()), row))
        .collect();
    Ok(QualityGradesResponse {
        trust_id: None,
        grades: by_key.into_values().map(wire).collect(),
        effort_grades: Vec::new(),
        workloads: Vec::new(),
    })
}

pub(super) fn grade(store: &CatalogStore, body: &[u8]) -> Result<QualityWriteResponse, RouteError> {
    let request: QualityGradeRequest = serde_json::from_slice(body)
        .map_err(|e| RouteError::bad_request(format!("request did not parse: {e}")))?;
    for (name, number) in [
        ("elo", &request.elo),
        ("eq", &request.eq),
        ("grade", &request.grade),
    ] {
        let Some(number) = number else { continue };
        if !number.as_f64().is_some_and(|n| n.is_finite() && n > 0.0) {
            return Err(RouteError::bad_request(format!(
                "{name} must be a finite positive number"
            )));
        }
    }
    let grade = match (request.elo, request.eq, request.grade) {
        (Some(elo), Some(eq), None) => Some(QualityGrade::Chat { elo, eq }),
        (None, None, Some(grade)) => Some(QualityGrade::NonChat { grade }),
        _ => None,
    };
    if let Some(effort) = request.effort_grade {
        let Some(QualityGrade::Chat { elo, eq }) = grade else {
            return Err(RouteError::bad_request("effort-grade requires elo and eq"));
        };
        if request.kind.is_some() || request.graded_effort.is_some() {
            return Err(RouteError::bad_request(
                "effort-grade cannot be combined with kind or graded_effort",
            ));
        }
        return super::quality_efforts::grade(
            store,
            request.model,
            effort,
            Some((elo, eq)),
            request.reason,
            request.dry_run,
        );
    }
    if request.graded_effort.is_some()
        && !matches!(
            (&grade, &request.kind),
            (Some(QualityGrade::Chat { .. }), None)
        )
    {
        return Err(RouteError::bad_request(
            "graded_effort requires elo and eq without kind",
        ));
    }
    write(
        store,
        request.model,
        request.kind,
        grade,
        request.reason,
        request.dry_run,
        request.graded_effort,
        false,
    )
}

pub(super) fn withdraw(
    store: &CatalogStore,
    body: &[u8],
) -> Result<QualityWriteResponse, RouteError> {
    let request: QualityWithdrawRequest = serde_json::from_slice(body)
        .map_err(|e| RouteError::bad_request(format!("request did not parse: {e}")))?;
    if let Some(effort) = request.effort_grade {
        if request.kind.is_some() {
            return Err(RouteError::bad_request(
                "effort-grade cannot be combined with kind",
            ));
        }
        return super::quality_efforts::grade(
            store,
            request.model,
            effort,
            None,
            request.reason,
            request.dry_run,
        );
    }
    write(
        store,
        request.model,
        request.kind,
        None,
        request.reason,
        request.dry_run,
        None,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn write(
    store: &CatalogStore,
    model: String,
    kind: Option<String>,
    grade: Option<QualityGrade>,
    reason: String,
    dry_run: bool,
    graded_effort: Option<String>,
    withdraw: bool,
) -> Result<QualityWriteResponse, RouteError> {
    if reason.trim().is_empty() {
        return Err(RouteError::bad_request("reason must not be empty"));
    }
    let requirement = kind
        .as_deref()
        .map(|kind| {
            TaskGradeRequirement::for_kind(kind)
                .map(|requirement| (kind, requirement))
                .ok_or_else(|| {
                    RouteError::bad_request(
                        "kind must be transcription, speech, image, video, search or decision",
                    )
                })
        })
        .transpose()?;
    let local = local_key(&model)?;
    if local && (kind.is_none() || matches!(&grade, Some(QualityGrade::Chat { .. }))) {
        return Err(RouteError::bad_request(
            "local engine keys require a task kind and cannot carry ELO/EQ",
        ));
    }
    if !withdraw
        && !matches!(
            (&grade, &kind),
            (Some(QualityGrade::Chat { .. }), None) | (Some(QualityGrade::NonChat { .. }), Some(_))
        )
    {
        return Err(RouteError::bad_request(
            "quality.grade requires elo and eq without kind, or grade with a task kind",
        ));
    }
    let published = || {
        store
            .quality_grade_history(&model)
            .map(|history| {
                history
                    .into_iter()
                    .rev()
                    .find(|row| row.kind == kind)
                    .filter(|row| row.grade.is_some())
                    .map(wire)
            })
            .map_err(|e| store_error(&e))
    };
    let local_override = store
        .local_overrides_at(None)
        .map_err(|e| store_error(&e))?
        .grades
        .into_iter()
        .find(|row| row.model == model && row.kind == kind)
        .map(wire);
    let current = match local_override {
        None if withdraw => None,
        Some(local) => Some(local),
        None => published()?,
    };
    if withdraw && current.is_none() {
        return Err(RouteError {
            code: "no_coverage",
            message: format!("no current quality grade for {model:?}"),
        });
    }
    let catalog = if local {
        None
    } else {
        Some(judgment_targets(store)?)
    };
    let mut affected: Vec<_> = catalog
        .as_ref()
        .into_iter()
        .flat_map(|catalog| {
            catalog.models.iter().filter_map(|(id, facts)| {
                let canonical = facts
                    .get("model.canonical_id")
                    .and_then(serde_json::Value::as_str);
                if canonical.is_none() && catalog.aliased.iter().any(|a| &a.model == id) {
                    return None;
                }
                (!local && canonical.unwrap_or(id) == model).then(|| id.clone())
            })
        })
        .collect();
    if !withdraw && !local && affected.is_empty() {
        let catalog = catalog.as_ref().expect("catalog keys resolve current rows");
        return Err(judgment_key_refusal(
            &catalog.models,
            &catalog.aliased,
            &model,
        ));
    }
    if let (Some((kind, requirement)), Some(catalog)) = (requirement, &catalog) {
        affected.retain(|id| requirement.matches_row(&catalog.models[id]));
        if !withdraw && affected.is_empty() {
            let message = match requirement {
                TaskGradeRequirement::Contains(fact, required) => format!(
                    "quality grade kind {kind:?} requires {fact} containing {required:?} on at least one current row reached by {model:?}"
                ),
                TaskGradeRequirement::Equals(fact, required) => format!(
                    "quality grade kind {kind} requires {fact}={required} on at least one current row reached by the key"
                ),
            };
            return Err(RouteError::bad_request(message));
        }
    } else if !withdraw && !local {
        let catalog = catalog.as_ref().expect("catalog keys resolve current rows");
        keep_chat(&catalog.models, &mut affected)?;
        if let Some(effort) = &graded_effort {
            super::quality_efforts::require_effort(&catalog.models, &affected, effort)?;
        }
    }
    let new = QualityGradeWire {
        model: model.clone(),
        kind: kind.clone(),
        graded_effort,
        effort_grade: None,
        elo: grade.as_ref().and_then(QualityGrade::elo).cloned(),
        eq: grade.as_ref().and_then(QualityGrade::eq).cloned(),
        grade: grade.as_ref().and_then(QualityGrade::grade).cloned(),
        withdrawn: grade.is_none(),
        graded_by: "user".into(),
        reason: reason.clone(),
        recorded_at_ms: now_ms(),
    };
    if !dry_run {
        store
            .append_override_grade(
                &model,
                kind.as_deref(),
                grade.as_ref(),
                &reason,
                new.recorded_at_ms,
                new.graded_effort.as_deref(),
            )
            .map_err(|e| store_error(&e))?;
    }
    Ok(QualityWriteResponse {
        dry_run,
        model,
        current,
        new,
        affected_count: affected.len(),
        affected_ids: affected.into_iter().take(10).collect(),
        catalog_withheld: false,
    })
}
