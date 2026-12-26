use rusqlite::Row;
use serde_json::Number;

use crate::{CatalogError, CatalogStore};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortGradeEra {
    pub model: String,
    pub effort: String,
    pub elo: Option<Number>,
    pub eq: Option<Number>,
    pub reason: String,
    pub recorded_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkloadEffortEra {
    pub model: String,
    pub workload: String,
    pub effort_default: Option<String>,
    pub effort_minimum: Option<String>,
    pub excluded: bool,
    pub reason: String,
    pub recorded_at_ms: i64,
}

impl WorkloadEffortEra {
    pub fn is_withdrawn(&self) -> bool {
        !self.excluded && self.effort_default.is_none()
    }
}

fn effort_row(r: &Row<'_>) -> rusqlite::Result<EffortGradeEra> {
    Ok(EffortGradeEra {
        model: r.get(0)?,
        effort: r.get(1)?,
        elo: number(r, 2)?,
        eq: number(r, 3)?,
        reason: r.get(4)?,
        recorded_at_ms: r.get(5)?,
    })
}

pub(super) fn workload_row(r: &Row<'_>) -> rusqlite::Result<WorkloadEffortEra> {
    Ok(WorkloadEffortEra {
        model: r.get(0)?,
        workload: r.get(1)?,
        effort_default: r.get(2)?,
        effort_minimum: r.get(3)?,
        excluded: r.get(4)?,
        reason: r.get(5)?,
        recorded_at_ms: r.get(6)?,
    })
}

pub(super) fn number(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<Number>> {
    row.get::<_, Option<String>>(index)?
        .map(|text| {
            serde_json::from_str(&text).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        })
        .transpose()
}

impl CatalogStore {
    pub fn effort_grades_at(&self, at: Option<i64>) -> Result<Vec<EffortGradeEra>, CatalogError> {
        self.raw_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT model, effort, elo, eq, reason, recorded_at_ms FROM effort_grade_era e \
                 WHERE withdrawn = 0 AND id = (SELECT MAX(id) FROM effort_grade_era \
                   WHERE model = e.model AND effort = e.effort AND recorded_at_ms <= ?1) \
                 ORDER BY model, effort",
            )?;
            let rows = stmt
                .query_map([at.unwrap_or(i64::MAX)], effort_row)?
                .collect();
            rows
        })
    }

    /// A model's published or local effort grades in insertion order,
    /// withdrawals included.
    pub fn effort_grade_history(
        &self,
        model: &str,
        local: bool,
    ) -> Result<Vec<EffortGradeEra>, CatalogError> {
        let table = if local {
            "override_effort_grade_era"
        } else {
            "effort_grade_era"
        };
        self.raw_conn(|conn| {
            conn.prepare(&format!(
                "SELECT model, effort, elo, eq, reason, recorded_at_ms FROM {table} \
                 WHERE model = ?1 ORDER BY id"
            ))?
            .query_map([model], effort_row)?
            .collect()
        })
    }

    /// A model's published or local workload settings in insertion order,
    /// withdrawals included.
    pub fn workload_effort_history(
        &self,
        model: &str,
        local: bool,
    ) -> Result<Vec<WorkloadEffortEra>, CatalogError> {
        let table = if local {
            "override_workload_effort_era"
        } else {
            "workload_effort_era"
        };
        self.raw_conn(|conn| {
            conn.prepare(&format!(
                "SELECT model, workload, effort_default, effort_minimum, excluded, reason, recorded_at_ms \
                 FROM {table} WHERE model = ?1 ORDER BY id"
            ))?
            .query_map([model], workload_row)?
            .collect()
        })
    }

    pub fn workload_efforts_at(
        &self,
        at: Option<i64>,
    ) -> Result<Vec<WorkloadEffortEra>, CatalogError> {
        self.raw_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT model, workload, effort_default, effort_minimum, excluded, reason, recorded_at_ms \
                 FROM workload_effort_era e WHERE withdrawn = 0 AND id = ( \
                   SELECT MAX(id) FROM workload_effort_era WHERE model = e.model AND workload = e.workload \
                   AND recorded_at_ms <= ?1) ORDER BY model, workload",
            )?;
            let rows = stmt.query_map([at.unwrap_or(i64::MAX)], workload_row)?.collect();
            rows
        })
    }
}
