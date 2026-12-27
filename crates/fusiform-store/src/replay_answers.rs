//! Compare the answers of a fixed-key catalog with a signed reconstruction of
//! the same release. The comparison runs in SQLite, not on two decoded catalogs.

use rusqlite::{Connection, OpenFlags};

use crate::{store_consumer::first_release_applied_at, CatalogError, CatalogStore};

#[derive(Debug)]
pub struct AnswerDifference {
    pub table: &'static str,
    pub rows: i64,
    pub examples: Vec<String>,
}

struct Answers {
    table: &'static str,
    keys: &'static str,
    time: &'static str,
    omit: &'static [&'static str],
}

const fn era(table: &'static str, keys: &'static str) -> Answers {
    Answers {
        table,
        keys,
        time: "boundary_at_ms",
        omit: &[],
    }
}

const fn recorded(table: &'static str, keys: &'static str) -> Answers {
    Answers {
        table,
        keys,
        time: "recorded_at_ms",
        omit: &[],
    }
}

const ANSWERS: &[Answers] = &[
    Answers {
        omit: &["observation_id"],
        ..era("era", "source,provider_id,model_id,fact_key")
    },
    era("fact_override_era", "provider_id,model_id,fact_key"),
    era("curated_model_era", "provider_id,model_id"),
    era("plan_price_era", "provider_id,tier"),
    era("cache_lifetime_era", "provider_id,model_id"),
    recorded("quality_grade_era", "model,kind"),
    recorded("model_mark_era", "model"),
    recorded("effort_grade_era", "model,effort"),
    recorded("workload_effort_era", "model,workload"),
    recorded("store_document_era", "document"),
    Answers {
        table: "observation",
        keys: "source",
        time: "observed_at_ms",
        omit: &["etag"],
    },
    Answers {
        table: "store_release",
        keys: "release",
        time: "release",
        omit: &["applied_at_ms", "curation_skips_json"],
    },
];

impl CatalogStore {
    /// Differences at the release that `self` is serving. Call before carrying
    /// local rows into `rebuilt`. Newly available answers do not change trust.
    pub fn replay_answer_differences(
        &self,
        rebuilt: &Self,
    ) -> Result<Vec<AnswerDifference>, CatalogError> {
        let complete = self.has_complete_history()?;
        let result = (|| {
            let db = Connection::open_with_flags(self.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            db.execute("ATTACH ?1 AS replay", [rebuilt.path().to_str()])?;
            db.execute_batch("PRAGMA temp_store=FILE; PRAGMA cache_size=-8192; PRAGMA replay.cache_size=-8192; BEGIN")?;
            let first_applied = first_release_applied_at(&db)?.unwrap_or(0);
            let mut differences = Vec::new();
            for answers in ANSWERS
                .iter()
                .filter(|answers| complete || answers.table != "observation")
            {
                if let Some(difference) = answers.compare(&db, complete, first_applied)? {
                    differences.push(difference);
                }
            }
            if complete {
                if let Some(difference) = artifact_differences(&db, first_applied)? {
                    differences.push(difference);
                }
            }
            Ok::<_, rusqlite::Error>(differences)
        })();
        result.map_err(|why| {
            CatalogError::Invariant(format!("compare replayed catalog answers: {why}"))
        })
    }
}

fn artifact_differences(
    db: &Connection,
    first_applied: i64,
) -> rusqlite::Result<Option<AnswerDifference>> {
    let rows = |schema: &str, filter: &str| {
        format!(
        "SELECT o.source, o.observed_at_ms, o.outcome, e.action, e.reason, e.recorded_at_ms \
         FROM {schema}.observation_artifact_event e JOIN {schema}.observation o ON o.id = e.observation_id \
         WHERE {filter}"
    )
    };
    // Marks made on this computer since installation are carried over, not
    // compared with the signed base. The observation's identity is not its id.
    let old = rows("main", &format!("e.recorded_at_ms < {first_applied}"));
    let new = rows("replay", "TRUE");
    let new_on_old = rows("replay", "EXISTS (SELECT 1 FROM main.observation seen WHERE \
        seen.source = o.source AND seen.observed_at_ms = o.observed_at_ms AND seen.outcome = o.outcome)");
    let differs = format!(
        "SELECT * FROM ({old} EXCEPT {new}) UNION ALL SELECT * FROM ({new_on_old} EXCEPT {old})"
    );
    describe(
        db,
        "observation_artifact_event",
        &differs,
        &["source", "observed_at_ms", "action"],
    )
}

fn describe(
    db: &Connection,
    table: &'static str,
    differs: &str,
    names: &[&str],
) -> rusqlite::Result<Option<AnswerDifference>> {
    let rows: i64 = db.query_row(&format!("SELECT count(*) FROM ({differs})"), [], |row| {
        row.get(0)
    })?;
    if rows == 0 {
        return Ok(None);
    }
    let summary = names
        .iter()
        .map(|name| format!("coalesce(CAST({name} AS TEXT), 'null')"))
        .collect::<Vec<_>>()
        .join(" || ' / ' || ");
    let mut query = db.prepare(&format!("SELECT {summary} FROM ({differs}) LIMIT 3"))?;
    let examples = query
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(Some(AnswerDifference {
        table,
        rows,
        examples,
    }))
}

impl Answers {
    fn compare(
        &self,
        db: &Connection,
        complete: bool,
        first_applied: i64,
    ) -> rusqlite::Result<Option<AnswerDifference>> {
        let Self {
            table,
            keys,
            time,
            omit,
        } = *self;
        let mut info =
            db.prepare("SELECT name FROM pragma_table_info(?1, 'replay') ORDER BY cid")?;
        let columns = info.query_map([table], |row| row.get::<_, String>(0))?;
        let columns = columns.collect::<Result<Vec<_>, _>>()?;
        let columns = columns
            .iter()
            .map(String::as_str)
            .filter(|name| {
                *name != "id"
                    && !omit.contains(name)
                    && (complete
                        || ![time, "boundary_kind", "prior_observation_at_ms"].contains(name)
                        || table == "store_release")
            })
            .collect::<Vec<_>>();
        let projected = columns.join(",");
        let key_names: Vec<_> = keys.split(',').collect();
        let local = |alias: &str| {
            if table == "era" {
                format!("({alias}.boundary_kind <> 'corrected' OR {alias}.boundary_at_ms < {first_applied})")
            } else if table == "observation" {
                format!("({alias}.observed_at_ms < {first_applied} OR {alias}.outcome = 'changed')")
            } else {
                "TRUE".into()
            }
        };
        let identify = |a: &str, b: &str| {
            key_names
                .iter()
                .map(|key| format!("{a}.{key} IS {b}.{key}"))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let order = if table == "store_release" {
            "release DESC".to_owned()
        } else if table == "quality_grade_era" || table == "store_document_era" {
            "id DESC".to_owned()
        } else {
            format!("{time} DESC,id DESC")
        };
        let rows = |schema: &str, filter: &str| {
            if complete {
                format!("SELECT {projected} FROM {schema}.{table} t WHERE {filter}")
            } else {
                // A snapshot starts all current facts afresh. Its synthetic dates
                // are not dates of changes that the older reader knew.
                format!("SELECT {projected} FROM (SELECT {projected}, row_number() OVER (PARTITION BY {keys} ORDER BY {order}) AS row_number FROM {schema}.{table} t WHERE {filter}) WHERE row_number = 1")
            }
        };
        let old = rows("main", &local("t"));
        let new = rows("replay", "TRUE");
        let missing = format!("{old} EXCEPT {new}");
        let differs = if complete {
            // An extra boundary inside an already answered history changes that
            // answer too, even if none of its old rows disappeared. A new key
            // or a value before the first known one only adds an answer.
            let inserted = rows("replay", &format!(
                "EXISTS (SELECT 1 FROM main.{table} o WHERE {} AND {} AND o.{time} < t.{time}) \
                 AND NOT EXISTS (SELECT 1 FROM main.{table} o WHERE {} AND {} AND o.{time} = t.{time})",
                identify("o", "t"), local("o"), identify("o", "t"), local("o")
            ));
            format!("SELECT * FROM ({missing}) UNION ALL SELECT * FROM ({inserted})")
        } else {
            missing
        };
        let mut names = key_names;
        if complete && !names.contains(&time) {
            names.push(time);
        }
        describe(db, table, &differs, &names)
    }
}
