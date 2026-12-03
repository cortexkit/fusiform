//! Operator quality judgments have their own append-only history, not upstream eras.

use crate::{CatalogError, CatalogStore};
use rusqlite::{Connection, ToSql};

fn prefix_end(prefix: &str) -> Option<String> {
    // UTF-8 byte order is scalar order. Advance the last scalar that can
    // grow and discard its suffix, skipping the surrogate gap.
    prefix.char_indices().rev().find_map(|(i, c)| {
        let next = if c == '\u{d7ff}' {
            '\u{e000}'
        } else {
            char::from_u32(u32::from(c) + 1)?
        };
        let mut end = prefix[..i].to_owned();
        end.push(next);
        Some(end)
    })
}

pub(crate) fn current_grades(
    conn: &Connection,
    prefix: Option<&str>,
    local: bool,
) -> rusqlite::Result<Vec<QualityGradeEra>> {
    let table = if local {
        "override_grade_era"
    } else {
        "quality_grade_era"
    };
    let mut sql = format!(
        "SELECT id, model, elo, eq, graded_by, reason, recorded_at_ms, grade, kind, graded_effort \
         FROM {table} q WHERE withdrawn = 0 \
         AND id = (SELECT MAX(id) FROM {table} WHERE model = q.model AND kind IS q.kind)"
    );
    let end = prefix.and_then(prefix_end);
    let mut args: Vec<&dyn ToSql> = Vec::new();
    if let Some(prefix) = prefix.as_ref().filter(|s| !s.is_empty()) {
        sql.push_str(" AND q.model >= ?1 COLLATE BINARY");
        args.push(prefix);
        if let Some(end) = &end {
            sql.push_str(" AND q.model < ?2 COLLATE BINARY");
            args.push(end);
        }
    }
    sql.push_str(" ORDER BY model, kind");
    conn.prepare(&sql)?
        .query_map(args.as_slice(), decode)?
        .collect()
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum QualityGrade {
    Chat {
        elo: serde_json::Number,
        eq: serde_json::Number,
    },
    NonChat {
        grade: serde_json::Number,
    },
}

impl QualityGrade {
    pub fn elo(&self) -> Option<&serde_json::Number> {
        match self {
            Self::Chat { elo, .. } => Some(elo),
            Self::NonChat { .. } => None,
        }
    }

    pub fn eq(&self) -> Option<&serde_json::Number> {
        match self {
            Self::Chat { eq, .. } => Some(eq),
            Self::NonChat { .. } => None,
        }
    }

    pub fn grade(&self) -> Option<&serde_json::Number> {
        match self {
            Self::NonChat { grade } => Some(grade),
            Self::Chat { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QualityGradeEra {
    pub id: i64,
    pub model: String,
    pub kind: Option<String>,
    pub grade: Option<QualityGrade>,
    pub graded_effort: Option<String>,
    pub graded_by: String,
    pub reason: String,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelMarkEra {
    pub id: i64,
    pub model: String,
    pub decommissioned: bool,
    pub marked_by: String,
    pub reason: String,
    pub recorded_at_ms: i64,
}

pub(super) fn decode_mark(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelMarkEra> {
    Ok(ModelMarkEra {
        id: row.get(0)?,
        model: row.get(1)?,
        decommissioned: row.get(2)?,
        marked_by: row.get(3)?,
        reason: row.get(4)?,
        recorded_at_ms: row.get(5)?,
    })
}

pub(super) fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<QualityGradeEra> {
    let elo: Option<String> = row.get(2)?;
    let eq: Option<String> = row.get(3)?;
    let grade: Option<String> = row.get(7)?;
    let number = |text: String| {
        serde_json::from_str(&text).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
        })
    };
    Ok(QualityGradeEra {
        id: row.get(0)?,
        model: row.get(1)?,
        grade: match (elo, eq, grade) {
            (Some(elo), Some(eq), None) => Some(QualityGrade::Chat {
                elo: number(elo)?,
                eq: number(eq)?,
            }),
            (None, None, Some(grade)) => Some(QualityGrade::NonChat {
                grade: number(grade)?,
            }),
            _ => None,
        },
        graded_by: row.get(4)?,
        reason: row.get(5)?,
        recorded_at_ms: row.get(6)?,
        kind: row.get(8)?,
        graded_effort: row.get(9)?,
    })
}

impl CatalogStore {
    /// Current decommissioned keys; a restoration hides the prior mark.
    pub fn model_marks(&self) -> Result<Vec<ModelMarkEra>, CatalogError> {
        self.raw_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, model, decommissioned, marked_by, reason, recorded_at_ms FROM model_mark_era m \
                 WHERE decommissioned = 1 AND id = (SELECT MAX(id) FROM model_mark_era WHERE model = m.model) ORDER BY model",
            )?;
            let rows = stmt.query_map([], decode_mark)?.collect();
            rows
        })
    }

    /// Full mark history in insertion order, including restorations.
    pub fn model_mark_history(&self, model: &str) -> Result<Vec<ModelMarkEra>, CatalogError> {
        self.raw_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, model, decommissioned, marked_by, reason, recorded_at_ms FROM model_mark_era WHERE model = ?1 ORDER BY id",
            )?;
            let rows = stmt.query_map([model], decode_mark)?.collect();
            rows
        })
    }

    /// Restorations also invalidate cached response packing.
    pub fn latest_model_mark_id(&self) -> Result<i64, CatalogError> {
        self.raw_conn(|conn| {
            conn.query_row("SELECT COALESCE(MAX(id), 0) FROM model_mark_era", [], |r| {
                r.get(0)
            })
        })
    }

    /// Append one local judgment or withdrawal without a graded effort.
    pub fn append_quality_grade(
        &self,
        model: &str,
        kind: Option<&str>,
        grade: Option<&QualityGrade>,
        reason: &str,
        recorded_at_ms: i64,
    ) -> Result<i64, CatalogError> {
        self.append_override_grade(model, kind, grade, reason, recorded_at_ms, None)
    }

    /// Current, non-withdrawn grades, read through the pool without a writer lease.
    pub fn quality_grades(&self) -> Result<Vec<QualityGradeEra>, CatalogError> {
        self.quality_grades_with_prefix(None)
    }

    /// Current published grades restricted to an exact, case-sensitive model prefix.
    pub fn quality_grades_with_prefix(
        &self,
        prefix: Option<&str>,
    ) -> Result<Vec<QualityGradeEra>, CatalogError> {
        self.raw_conn(|conn| current_grades(conn, prefix, false))
    }

    /// A model's full history, including withdrawals, in insertion order.
    pub fn quality_grade_history(&self, model: &str) -> Result<Vec<QualityGradeEra>, CatalogError> {
        self.raw_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, model, elo, eq, graded_by, reason, recorded_at_ms, grade, kind, graded_effort \
                 FROM quality_grade_era WHERE model = ?1 ORDER BY id",
            )?;
            let rows = stmt.query_map([model], decode)?.collect();
            rows
        })
    }

    pub fn quality_grades_at(&self, at: i64) -> Result<Vec<QualityGradeEra>, CatalogError> {
        self.raw_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, model, elo, eq, graded_by, reason, recorded_at_ms, grade, kind, graded_effort \
                 FROM quality_grade_era q WHERE withdrawn = 0 \
                 AND id = (SELECT MAX(id) FROM quality_grade_era WHERE model = q.model \
                           AND kind IS q.kind AND recorded_at_ms <= ?1) ORDER BY model, kind",
            )?;
            let rows = stmt.query_map([at], decode)?.collect();
            rows
        })
    }

    pub fn model_marks_at(&self, at: i64) -> Result<Vec<ModelMarkEra>, CatalogError> {
        self.raw_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id, model, decommissioned, marked_by, reason, recorded_at_ms FROM model_mark_era m
                WHERE decommissioned = 1 AND id = (SELECT MAX(id) FROM model_mark_era WHERE model = m.model AND recorded_at_ms <= ?1) ORDER BY model")?;
            let rows = stmt.query_map([at], decode_mark)?.collect();
            rows
        })
    }

    /// Includes withdrawals so every write invalidates cached response packing.
    pub fn latest_quality_grade_id(&self) -> Result<i64, CatalogError> {
        self.raw_conn(|conn| {
            conn.query_row(
                "SELECT COALESCE(MAX(id), 0) FROM quality_grade_era",
                [],
                |r| r.get(0),
            )
        })
    }
}
