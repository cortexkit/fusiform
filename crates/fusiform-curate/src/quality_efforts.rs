use std::collections::BTreeMap;

use fusiform_protocol::{QualityScoresWire, WORKLOADS};
use serde_json::{Number, Value};

use crate::{fact_overrides::options_list_effort, takes_chat_scores, Quality, ServedState};

pub const GRADED_EFFORT: &str = "quality.graded_effort";
pub const ELO_EFFORT: &str = "quality.elo.effort.";
pub const EQ_EFFORT: &str = "quality.eq.effort.";

#[derive(Clone)]
pub struct RecordedEffortGrade {
    pub model: String,
    pub effort: String,
    pub elo: Number,
    pub eq: Number,
    pub recorded_at_ms: i64,
}

#[derive(Clone)]
pub struct RecordedWorkloadEffort {
    pub model: String,
    pub workload: String,
    pub effort_default: Option<String>,
    pub effort_minimum: Option<String>,
    pub excluded: bool,
    pub recorded_at_ms: i64,
}

/// Whether the fact is a judgment. Judgments have their own drafts, history and
/// local overrides, so no other source may state one.
pub fn is_judgment_key(key: &str) -> bool {
    key.starts_with("quality.") || key.starts_with("workload.")
}

pub fn is_effort_fact(key: &str) -> bool {
    key == GRADED_EFFORT
        || key.starts_with(ELO_EFFORT)
        || key.starts_with(EQ_EFFORT)
        || WORKLOADS.iter().any(|name| {
            key.strip_prefix("workload.")
                .and_then(|rest| rest.strip_prefix(name))
                .is_some_and(|rest| {
                    matches!(rest, ".effort_default" | ".effort_minimum" | ".excluded")
                })
        })
}

pub fn selects_effort_facts(prefix: &str) -> bool {
    GRADED_EFFORT.starts_with(prefix)
        || [ELO_EFFORT, EQ_EFFORT]
            .iter()
            .any(|base| base.starts_with(prefix) || prefix.starts_with(base))
        || WORKLOADS.iter().any(|name| {
            ["effort_default", "effort_minimum", "excluded"]
                .iter()
                .any(|field| format!("workload.{name}.{field}").starts_with(prefix))
        })
}

/// Whether a judgment may name an effort that a program then sends: the effort
/// of a grade, or a workload's default. `reached` has the
/// `capability.reasoning_options` of the rows that the judgment reaches, and one
/// of them must list the effort.
pub fn is_request_effort<'a>(reached: impl IntoIterator<Item = &'a Value>, effort: &str) -> bool {
    !effort.trim().is_empty()
        && reached
            .into_iter()
            .any(|options| options_list_effort(Some(options), effort))
}

/// Whether a judgment may name an effort as a workload's minimum. A minimum is a
/// threshold and may rule out every row that the judgment reaches, so any row of
/// the catalog can list it. `catalog` has the options of all of them. This still
/// refuses a misspelled effort.
pub fn is_minimum_effort<'a>(catalog: impl IntoIterator<Item = &'a Value>, effort: &str) -> bool {
    is_request_effort(catalog, effort)
}

pub fn apply_effort_facts(
    quality: &Quality,
    response: &mut ServedState,
    prefixes: Option<&Vec<String>>,
) {
    let graded: BTreeMap<_, _> = quality
        .grades
        .iter()
        .filter_map(|row| {
            row.graded_effort
                .as_deref()
                .map(|effort| (row.model.as_str(), (effort, row.recorded_at_ms)))
        })
        .collect();
    let mut derived = BTreeMap::<_, Vec<_>>::new();
    for row in &quality.efforts {
        derived.entry(row.model.as_str()).or_default().push(row);
    }
    let mut workloads = BTreeMap::<_, Vec<_>>::new();
    for row in &quality.workloads {
        workloads.entry(row.model.as_str()).or_default().push(row);
    }
    if graded.is_empty() && derived.is_empty() && workloads.is_empty() {
        return;
    }
    let mut newest = response
        .quality_scores
        .as_ref()
        .map(|score| score.graded_at_ms);
    for (identity, facts) in &mut response.models {
        let canonical = facts.get("model.canonical_id").and_then(Value::as_str);
        if canonical.is_none()
            && response
                .aliased
                .iter()
                .any(|alias| alias.model == *identity)
        {
            continue;
        }
        let model = canonical.unwrap_or(identity);
        let options = facts.get("capability.reasoning_options");
        let chat = takes_chat_scores(facts);
        let mut additions = Vec::new();
        let mut add = |fact: String, value: Value, effort: Option<&str>, at: i64| {
            if prefixes.is_none_or(|prefixes| prefixes.iter().any(|p| fact.starts_with(p)))
                && effort.is_none_or(|effort| options_list_effort(options, effort))
            {
                additions.push((fact, value));
                newest = Some(newest.map_or(at, |old| old.max(at)));
            }
        };
        let measured = graded.get(model).filter(|_| chat);
        if let Some(&(effort, at)) = measured {
            add(
                GRADED_EFFORT.into(),
                Value::String(effort.into()),
                Some(effort),
                at,
            );
        }
        for row in derived.get(model).filter(|_| chat).into_iter().flatten() {
            if measured.is_some_and(|(effort, _)| *effort == row.effort) {
                continue;
            }
            for (base, value) in [(ELO_EFFORT, &row.elo), (EQ_EFFORT, &row.eq)] {
                add(
                    format!("{base}{}", row.effort),
                    Value::Number(value.clone()),
                    Some(&row.effort),
                    row.recorded_at_ms,
                );
            }
        }
        for row in workloads.get(model).into_iter().flatten() {
            if row.excluded {
                add(
                    format!("workload.{}.excluded", row.workload),
                    Value::Bool(true),
                    None,
                    row.recorded_at_ms,
                );
                continue;
            }
            if let Some(effort) = &row.effort_default {
                add(
                    format!("workload.{}.effort_default", row.workload),
                    Value::String(effort.clone()),
                    Some(effort),
                    row.recorded_at_ms,
                );
            }
            // A minimum is a routing threshold, even on rows that cannot meet it.
            if let Some(effort) = &row.effort_minimum {
                add(
                    format!("workload.{}.effort_minimum", row.workload),
                    Value::String(effort.clone()),
                    None,
                    row.recorded_at_ms,
                );
            }
        }
        facts.extend(additions);
    }
    response.quality_scores = newest.map(|graded_at_ms| QualityScoresWire {
        graded_by: "operator".into(),
        graded_at_ms,
    });
}
