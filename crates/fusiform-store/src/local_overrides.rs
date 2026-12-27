use fusiform_core::Timestamp;
use rusqlite::{params, Row};

use crate::{
    advance_catalog_version_in, quality, quality_efforts, CatalogError, CatalogStore,
    EffortGradeEra, ModelMarkEra, QualityGrade, QualityGradeEra, WorkloadEffortEra,
};

#[derive(Debug)]
pub struct LocalMark {
    pub model: String,
    pub decommissioned: bool,
    pub reason: String,
    pub recorded_at_ms: i64,
}

#[derive(Default)]
pub struct LocalOverrides {
    pub grades: Vec<QualityGradeEra>,
    pub efforts: Vec<EffortGradeEra>,
    pub workloads: Vec<WorkloadEffortEra>,
    pub marks: Vec<LocalMark>,
}

fn active_grades(conn: &rusqlite::Connection, at: i64) -> rusqlite::Result<Vec<QualityGradeEra>> {
    conn.prepare(
        "SELECT id,model,elo,eq,graded_by,reason,recorded_at_ms,grade,kind,graded_effort FROM override_grade_era e
         WHERE withdrawn=0 AND id=(SELECT MAX(id) FROM override_grade_era WHERE model=e.model AND kind IS e.kind AND recorded_at_ms<=?1)",
    )?
    .query_map([at], quality::decode)?
    .collect()
}

impl CatalogStore {
    pub fn append_override_mark(
        &self,
        model: &str,
        value: Option<bool>,
        reason: &str,
        at: i64,
    ) -> Result<i64, CatalogError> {
        let (id, issued) = self.inner.with_conn_fenced(|tx| {
            tx.execute("INSERT INTO override_mark_era (model,decommissioned,marked_by,reason,recorded_at_ms) VALUES (?1,?2,'user',?3,?4)", params![model,value,reason,at])?;
            let issued = advance_catalog_version_in(tx, None, Timestamp(at))?;
            Ok((tx.last_insert_rowid(), issued))
        })?;
        self.signal_catalog_changed(issued);
        Ok(id)
    }

    pub fn append_override_grade(
        &self,
        model: &str,
        kind: Option<&str>,
        grade: Option<&QualityGrade>,
        reason: &str,
        at: i64,
        effort: Option<&str>,
    ) -> Result<i64, CatalogError> {
        let (id, issued) = self.inner.with_conn_fenced(|tx| {
            tx.execute("INSERT INTO override_grade_era (model,kind,elo,eq,grade,withdrawn,graded_by,reason,recorded_at_ms,graded_effort)
                VALUES (?1,?2,?3,?4,?5,?6,'user',?7,?8,?9)", params![model,kind,
                grade.and_then(QualityGrade::elo).map(ToString::to_string),grade.and_then(QualityGrade::eq).map(ToString::to_string),
                grade.and_then(QualityGrade::grade).map(ToString::to_string),grade.is_none(),reason,at,effort])?;
            let issued = advance_catalog_version_in(tx, None, Timestamp(at))?;
            Ok((tx.last_insert_rowid(), issued))
        })?;
        self.signal_catalog_changed(issued);
        Ok(id)
    }

    pub fn append_override_effort(&self, row: &EffortGradeEra) -> Result<(), CatalogError> {
        let issued = self.inner.with_conn_fenced(|tx| {
            tx.execute("INSERT INTO override_effort_grade_era (model,effort,elo,eq,withdrawn,graded_by,reason,recorded_at_ms) VALUES (?1,?2,?3,?4,?5,'user',?6,?7)",
                params![row.model,row.effort,row.elo.as_ref().map(ToString::to_string),row.eq.as_ref().map(ToString::to_string),row.elo.is_none(),row.reason,row.recorded_at_ms])?;
            advance_catalog_version_in(tx, None, Timestamp(row.recorded_at_ms))
        })?;
        self.signal_catalog_changed(issued);
        Ok(())
    }

    pub fn append_override_workload(&self, row: &WorkloadEffortEra) -> Result<(), CatalogError> {
        let issued = self.inner.with_conn_fenced(|tx| {
            tx.execute("INSERT INTO override_workload_effort_era (model,workload,effort_default,effort_minimum,excluded,withdrawn,set_by,reason,recorded_at_ms) VALUES (?1,?2,?3,?4,?5,?6,'user',?7,?8)",
                params![row.model,row.workload,row.effort_default,row.effort_minimum,row.excluded,row.is_withdrawn(),row.reason,row.recorded_at_ms])?;
            advance_catalog_version_in(tx, None, Timestamp(row.recorded_at_ms))
        })?;
        self.signal_catalog_changed(issued);
        Ok(())
    }

    /// Current local grades. A withdrawal clears the override for its kind.
    pub fn local_quality_grades(&self) -> Result<Vec<QualityGradeEra>, CatalogError> {
        self.raw_conn(|conn| active_grades(conn, i64::MAX))
    }

    /// Current local grades restricted to an exact, case-sensitive model prefix.
    pub fn local_quality_grades_with_prefix(
        &self,
        prefix: Option<&str>,
    ) -> Result<Vec<QualityGradeEra>, CatalogError> {
        match prefix {
            Some(prefix) => self.raw_conn(|conn| quality::current_grades(conn, Some(prefix), true)),
            None => self.local_quality_grades(),
        }
    }

    /// Full local grade history in insertion order, including withdrawals.
    pub fn local_quality_grade_history(
        &self,
        model: &str,
    ) -> Result<Vec<QualityGradeEra>, CatalogError> {
        self.raw_conn(|conn| {
            conn.prepare(
                "SELECT id,model,elo,eq,graded_by,reason,recorded_at_ms,grade,kind,graded_effort
                 FROM override_grade_era WHERE model=?1 ORDER BY id",
            )?
            .query_map([model], quality::decode)?
            .collect()
        })
    }

    pub fn local_overrides_at(&self, at: Option<i64>) -> Result<LocalOverrides, CatalogError> {
        self.raw_conn(|conn| {
            fn read<T>(db: &rusqlite::Connection, sql: &str, at: i64, decode: impl FnMut(&Row<'_>) -> rusqlite::Result<T>) -> rusqlite::Result<Vec<T>> {
                db.prepare(sql)?.query_map([at], decode)?.collect()
            }
            let at = at.unwrap_or(i64::MAX);
            let grades = active_grades(conn, at)?;
            let efforts = read(conn, "SELECT model,effort,elo,eq,reason,recorded_at_ms FROM override_effort_grade_era e
                WHERE withdrawn=0 AND id=(SELECT MAX(id) FROM override_effort_grade_era WHERE model=e.model AND effort=e.effort AND recorded_at_ms<=?1)", at,
                |r| Ok(EffortGradeEra { model:r.get(0)?, effort:r.get(1)?, elo:quality_efforts::number(r,2)?, eq:quality_efforts::number(r,3)?, reason:r.get(4)?, recorded_at_ms:r.get(5)? }))?;
            let workloads = read(conn, "SELECT model,workload,effort_default,effort_minimum,excluded,reason,recorded_at_ms FROM override_workload_effort_era e
                WHERE withdrawn=0 AND id=(SELECT MAX(id) FROM override_workload_effort_era WHERE model=e.model AND workload=e.workload AND recorded_at_ms<=?1)", at,
                quality_efforts::workload_row)?;
            let marks = read(conn, "SELECT model,decommissioned,reason,recorded_at_ms FROM override_mark_era e
                WHERE decommissioned IS NOT NULL AND id=(SELECT MAX(id) FROM override_mark_era WHERE model=e.model AND recorded_at_ms<=?1)", at,
                |r| Ok(LocalMark { model:r.get(0)?, decommissioned:r.get(1)?,reason:r.get(2)?,recorded_at_ms:r.get(3)? }))?;
            Ok(LocalOverrides { grades, efforts, workloads, marks })
        })
    }

    /// Local decommissions and restorations in insertion order. A withdrawal
    /// removes an override; it is not itself a decommission or restoration.
    pub fn local_mark_history(&self, model: &str) -> Result<Vec<ModelMarkEra>, CatalogError> {
        self.raw_conn(|conn| {
            conn.prepare(
                "SELECT id,model,decommissioned,marked_by,reason,recorded_at_ms
                 FROM override_mark_era WHERE model=?1 AND decommissioned IS NOT NULL ORDER BY id",
            )?
            .query_map([model], quality::decode_mark)?
            .collect()
        })
    }
}
