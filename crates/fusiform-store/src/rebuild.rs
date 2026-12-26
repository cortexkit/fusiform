//! Replace a stored catalog that does not match its signed releases.
//!
//! A second database, rebuilt from the signed files, is copied over the open one
//! in a single SQLite transaction. That replaces every page and definition, so
//! added triggers and damaged pages go too. Only a page that the disk can't read
//! stops it, because SQLite reads an old page before it overwrites it. Open
//! readers keep their snapshot until they finish, and a crash before the commit
//! leaves the old content.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::Path,
    time::{Duration, Instant},
};

use fusiform_core::Timestamp;
use rusqlite::{
    backup::{Backup, StepResult},
    params, params_from_iter,
    types::Value,
    Connection, ErrorCode, OpenFlags, OptionalExtension,
};

use crate::fingerprint::checked_fingerprint;
use crate::store_consumer::{free_instant, invalid, LOCAL_TABLES};
use crate::{
    advance_catalog_version_in, CatalogError, CatalogStore, SignedFingerprint, SignedRows,
};

/// The replaced database, kept beside the store. There is never more than one. It can be
/// the only place of rows made on this computer that the new database lacks.
pub const REPLACED_STORE_FILE: &str = "store.before-rebuild.db";
const REPLACED_STORE_TEMP: &str = "store.before-rebuild.tmp";
/// Pages copied at a time, 4 MB with the usual page size.
const PAGES_PER_STEP: i32 = 1000;
const LOCK_PATIENCE: Duration = Duration::from_secs(5);

/// How far a replacement has come.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplaceStep {
    LocalRowsCarried,
    KeepingOld,
    BeforeSwap,
    Swapping,
    Swapped,
}

pub struct ReplaceOptions<'a> {
    /// Keep the old database in [`REPLACED_STORE_FILE`] if that is possible and the file
    /// doesn't exist yet. If the new one lacks a row made on this computer, the old one
    /// is always kept, and nothing is replaced when it can't be.
    pub keep_old: bool,
    /// Free bytes on the store's disk, or `None` when that is unknown.
    pub free_space: Option<u64>,
    /// Called at each step, and repeatedly while pages are copied.
    pub progress: &'a dyn Fn(ReplaceStep),
}

/// What a replacement could not keep.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Replaced {
    /// This computer's own rows that could not all be read, by table.
    pub lost: Vec<String>,
    /// Single local rows that no longer hold, with the reason.
    pub dropped: Vec<String>,
    /// Why the old database was not kept, if it should have been.
    pub copy_error: Option<String>,
}

type Row = Vec<Value>;

/// The rows only this computer has. Everything else comes from the releases.
struct LocalRows {
    tables: Vec<(&'static str, Vec<String>, Vec<Row>)>,
    corrections: Vec<Row>,
    observation_columns: Vec<String>,
    observations: Vec<Row>,
    artifact_events: Vec<Row>,
    applied_at: Vec<Row>,
    catalog_version: Option<i64>,
}

const CORRECTION_COLUMNS: &str = "source, provider_id, model_id, fact_key, boundary_at_ms, \
    value_json, corrected_fields_json, affected_from_ms, affected_until_ms, correction_reason";
/// The signed value that a correction written at an instant has to repeat.
const VALUE_IN_FORCE: &str = "SELECT value_json FROM era p WHERE p.source = ?1 \
    AND p.provider_id = ?2 AND p.model_id = ?3 AND p.fact_key = ?4 \
    AND p.boundary_kind <> 'corrected' AND p.boundary_at_ms < ?5 \
    ORDER BY p.boundary_at_ms DESC LIMIT 1";

/// Column names without the row id, which the new database assigns itself.
fn columns(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut query =
        conn.prepare("SELECT name FROM pragma_table_info(?1) WHERE name <> 'id' ORDER BY cid")?;
    let names = query.query_map([table], |row| row.get(0))?;
    names.collect()
}

/// Whether the content of the old database is at fault: SQLite found a damaged page,
/// or a value can't be read as its type, which is an error without an SQLite code.
/// Any other error can pass, and says nothing about the rows.
fn is_damage(error: &rusqlite::Error) -> bool {
    error
        .sqlite_error_code()
        .is_none_or(|code| matches!(code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
}

/// Read once more before believing in damage. SQLite also calls the database corrupt if
/// the disk failed for a moment, and then the content is still there.
fn twice<T>(mut read: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    match read() {
        Err(error) if is_damage(&error) => read(),
        done => done,
    }
}

/// Read as many rows as a damaged database still gives, and note any loss. An error
/// that can pass is returned, because the rows are still there.
fn read_rows(
    old: &Connection,
    what: &str,
    sql: &str,
    lost: &mut Vec<String>,
) -> rusqlite::Result<Vec<Row>> {
    let mut found = Vec::new();
    let mut prepared = false;
    let result = twice(|| {
        found.clear();
        prepared = false;
        let mut query = old.prepare(sql)?;
        prepared = true;
        let width = query.column_count();
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            found.push((0..width).map(|i| row.get(i)).collect::<Result<Row, _>>()?);
            #[cfg(feature = "test-support")]
            crate::test_support::check_read(what)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        // SQLite has only its general code for a table that is gone, and says so
        // before it reads a row. The table doesn't come back by itself.
        let is_gone = !prepared && error.sqlite_error_code() == Some(ErrorCode::Unknown);
        if !is_gone && !is_damage(&error) {
            return Err(error);
        }
        lost.push(format!("{what} ({error}; {} rows kept)", found.len()));
    }
    Ok(found)
}

impl LocalRows {
    /// `new` gives the column names. The old database's own definitions are not
    /// trusted.
    fn read(
        old: &Connection,
        new: &Connection,
        base: &SignedRows,
        lost: &mut Vec<String>,
    ) -> rusqlite::Result<Self> {
        let mut tables = Vec::new();
        for &table in LOCAL_TABLES {
            let columns = columns(new, table)?;
            let sql = format!("SELECT {} FROM {table} ORDER BY id", columns.join(","));
            let rows = read_rows(old, table, &sql, lost)?;
            tables.push((table, columns, rows));
        }
        let corrections = read_rows(
            old,
            "era corrections",
            &format!(
                "SELECT {CORRECTION_COLUMNS} FROM era WHERE boundary_kind = 'corrected' \
                 AND id > {} ORDER BY id",
                base.era
            ),
            lost,
        )?;
        let observation_columns = columns(new, "observation")?;
        let observations = read_rows(
            old,
            "observation",
            &format!(
                "SELECT id, {} FROM observation WHERE id > {} \
                 AND outcome IN ('unchanged', 'not_modified', 'failed') ORDER BY id",
                observation_columns.join(","),
                base.observation
            ),
            lost,
        )?;
        let artifact_events = read_rows(
            old,
            "observation_artifact_event",
            &format!(
                "SELECT e.action, e.reason, e.recorded_at_ms, e.observation_id, o.source, \
                 o.observed_at_ms, o.outcome, o.normalized_hash \
                 FROM observation_artifact_event e \
                 LEFT JOIN observation o ON o.id = e.observation_id \
                 WHERE e.id > {} ORDER BY e.id",
                base.observation_artifact_event
            ),
            lost,
        )?;
        let applied_at = read_rows(
            old,
            "store_release times",
            "SELECT applied_at_ms, release, state_hash, curation_hash FROM store_release",
            lost,
        )?;
        let version = read_rows(
            old,
            "catalog_version",
            "SELECT version FROM catalog_version WHERE id = 1",
            lost,
        )?;
        let catalog_version = match version.first().and_then(|row| row.first()) {
            Some(Value::Integer(version)) => Some(*version),
            _ => None,
        };
        Ok(Self {
            tables,
            corrections,
            observation_columns,
            observations,
            artifact_events,
            applied_at,
            catalog_version,
        })
    }
}

/// Copy every page in one transaction. An unfinished copy rolls back.
fn copy_database(from: &Connection, to: &mut Connection, step: &dyn Fn()) -> rusqlite::Result<()> {
    let backup = Backup::new(from, to)?;
    let started = Instant::now();
    loop {
        match backup.step(PAGES_PER_STEP)? {
            StepResult::Done => return Ok(()),
            StepResult::More => step(),
            _ if started.elapsed() < LOCK_PATIENCE => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => return Err(invalid("the database stayed locked")),
        }
    }
}

fn keep_old_database(old: &Connection, store: &Path, step: &dyn Fn()) -> Result<(), String> {
    let temp = store.with_file_name(REPLACED_STORE_TEMP);
    let clean = || {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut name = temp.clone().into_os_string();
            name.push(suffix);
            let _ = fs::remove_file(name);
        }
    };
    // A crash during an earlier rebuild can have left a part of a copy.
    clean();
    let result = (|| {
        drop(cortexkit_lease::create_private_file(&temp).map_err(|error| error.to_string())?);
        let copied = (|| {
            let mut copy = Connection::open_with_flags(&temp, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            copy.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF")?;
            copy_database(old, &mut copy, step)?;
            copy.close().map_err(|(_, error)| error)
        })();
        copied.map_err(|error| error.to_string())?;
        let keep = || {
            #[cfg(feature = "test-support")]
            if crate::test_support::skips_fsync(store) {
                return fs::rename(&temp, store.with_file_name(REPLACED_STORE_FILE));
            }
            File::options().write(true).open(&temp)?.sync_all()?;
            fs::rename(&temp, store.with_file_name(REPLACED_STORE_FILE))?;
            cortexkit_lease::sync_dir(store.parent().unwrap_or(Path::new(".")))
        };
        keep().map_err(|error| error.to_string())
    })();
    clean();
    result
}

/// Open readers keep their snapshot during the swap only if the replaced database
/// has a write-ahead log. SQLite's backup leaves it in that mode, whatever the mode
/// of the database it copies.
fn require_wal(live: &Connection) -> rusqlite::Result<()> {
    let mode: String = live.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if mode.eq_ignore_ascii_case("wal") {
        return Ok(());
    }
    Err(invalid(format!(
        "cannot replace the store: it is in journal mode {mode:?}, not WAL"
    )))
}

/// Page size and page count.
fn layout(conn: &Connection) -> rusqlite::Result<(u64, u64)> {
    let number = |name| conn.pragma_query_value(None, name, |row| row.get::<_, i64>(0));
    Ok((
        number("page_size")?.unsigned_abs(),
        number("page_count")?.unsigned_abs(),
    ))
}

/// The epoch of the newest writer, if the old database can still tell.
fn fence_epoch(old: &Connection) -> Option<u64> {
    old.query_row(
        "SELECT epoch FROM cortexkit_fence WHERE id = 0",
        [],
        |row| row.get::<_, i64>(0),
    )
    .ok()
    .map(|epoch| epoch as u64)
}

impl CatalogStore {
    /// Replace everything in this store with `rebuilt`, a scratch store that
    /// holds exactly the verified releases, and carry over the rows that only
    /// this computer has. `base` says where its signed history base ends. Local
    /// writes wait until it is done.
    ///
    /// `confirm` gets the digest of the new signed rows right before the swap. An
    /// error leaves the old content in place.
    pub fn replace_with(
        &self,
        rebuilt: &CatalogStore,
        base: SignedRows,
        options: &ReplaceOptions<'_>,
        confirm: &mut dyn FnMut(&SignedFingerprint) -> Result<(), String>,
    ) -> Result<(Replaced, SignedFingerprint), CatalogError> {
        let mut result = Replaced::default();
        let failed = |error: CatalogError| invalid(error.to_string());
        let mut short = None;
        let replaced = self.inner.with_conn_mut(|live| {
            let epoch = self.inner.epoch();
            if fence_epoch(live).is_some_and(|newest| newest > epoch) {
                return Err(invalid("a newer writer owns the store"));
            }
            let local = rebuilt
                .raw_conn(|new| LocalRows::read(live, new, &base, &mut result.lost))
                .map_err(failed)?;
            let version = rebuilt
                .adopt(&local, live, (&self.owner, epoch), &mut result.dropped)
                .map_err(failed)?;
            (options.progress)(ReplaceStep::LocalRowsCarried);
            require_wal(live)?;
            let (old_page, old_pages) = layout(live)?;
            let new = rebuilt.inner.with_conn(layout).map_err(|error| failed(error.into()))?;
            if new.0 != old_page {
                return Err(invalid(format!(
                    "cannot replace the store: its page size is {old_page}, not {}",
                    new.0
                )));
            }
            // The new content goes through the write-ahead log, which adds a
            // short header to each page.
            let needed = new.1 * (new.0 + 24);
            let free = options.free_space.unwrap_or(u64::MAX);
            if free < needed {
                short = Some((needed, free));
                return Err(invalid("not enough free disk space"));
            }
            // Rows of a person that the new database lacks must stay somewhere.
            let must_keep = !result.lost.is_empty() || !result.dropped.is_empty();
            if options.keep_old || must_keep {
                let copy = old_pages * old_page;
                let earlier = self.path.with_file_name(REPLACED_STORE_FILE);
                let kept = if !must_keep && earlier.exists() {
                    // It may hold rows made on this computer that nothing else has.
                    Err(format!("{REPLACED_STORE_FILE} is an earlier one"))
                } else if free - needed < copy {
                    if must_keep {
                        short = Some((needed + copy, free));
                    }
                    Err("not enough free disk space".into())
                } else {
                    keep_old_database(live, &self.path, &|| {
                        (options.progress)(ReplaceStep::KeepingOld)
                    })
                };
                result.copy_error = kept.err();
                if let Some(error) = result.copy_error.as_ref().filter(|_| must_keep) {
                    return Err(invalid(format!(
                        "the new database lacks rows made on this computer, and the old one could not be kept: {error}"
                    )));
                }
            }
            let digest = rebuilt
                .raw_conn(|new| checked_fingerprint(new, base))
                .map_err(failed)?
                .map_err(invalid)?;
            confirm(&digest).map_err(invalid)?;
            (options.progress)(ReplaceStep::BeforeSwap);
            // The new content numbers its rows anew, so row ids can't tell a reader what
            // is new in it. A reader of that content must find this already raised. If
            // the copy fails, readers only measure their pages once more.
            self.curation_replay_version
                .fetch_max(version, std::sync::atomic::Ordering::Release);
            rebuilt
                .inner
                .with_conn(|new| {
                    copy_database(new, live, &|| (options.progress)(ReplaceStep::Swapping))
                })
                .map_err(|error| failed(error.into()))?;
            (options.progress)(ReplaceStep::Swapped);
            // The log now holds a whole database. Give the space back, unless a
            // long read still needs the old content.
            let checkpoint: rusqlite::Result<i64> =
                live.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0));
            if !matches!(checkpoint, Ok(0)) {
                tracing::warn!(checkpoint = ?checkpoint, "the write-ahead log of the rebuilt store shrinks later");
            }
            Ok((version, digest))
        });
        if let Some((needed, free)) = short {
            return Err(CatalogError::NoSpace { needed, free });
        }
        let (version, digest) = replaced?;
        *self.aggregates.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.record_rates_version(version);
        self.signal_catalog_changed();
        Ok((result, digest))
    }

    /// Make this scratch store the one that `owner` holds the lease of, with its
    /// local rows. One that breaks a rule of the schema, or repeats a value that
    /// never held, is dropped.
    fn adopt(
        &self,
        local: &LocalRows,
        old: &Connection,
        (owner, epoch): (&(String, String), u64),
        dropped: &mut Vec<String>,
    ) -> Result<i64, CatalogError> {
        Ok(self.inner.with_conn_fenced(|tx| {
            let mut insert = |table: &str, columns: &str, row: &[&Value]| {
                let marks = vec!["?"; row.len()].join(",");
                let sql = format!("INSERT INTO {table} ({columns}) VALUES ({marks})");
                match tx.prepare_cached(&sql)?.execute(params_from_iter(row)) {
                    Ok(_) => Ok(Some(tx.last_insert_rowid())),
                    Err(error)
                        if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) =>
                    {
                        dropped.push(format!("{table}: {error}"));
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            };
            for (table, columns, rows) in &local.tables {
                for row in rows {
                    insert(table, &columns.join(","), &row.iter().collect::<Vec<_>>())?;
                }
            }
            let mut renumbered = BTreeMap::new();
            for row in &local.observations {
                let values: Vec<_> = row[1..].iter().collect();
                let id = insert("observation", &local.observation_columns.join(","), &values)?;
                if let (Value::Integer(before), Some(now)) = (&row[0], id) {
                    renumbered.insert(*before, now);
                }
            }
            let mut refused = Vec::new();
            for row in &local.artifact_events {
                let known = match &row[3] {
                    Value::Integer(before) => renumbered.get(before).copied(),
                    _ => None,
                };
                let observation = match known {
                    Some(id) => Some(id),
                    // Two versions of a release can name the same instant, and only
                    // the hash tells their observations apart.
                    None => tx
                        .prepare_cached(
                            "SELECT id FROM observation WHERE source = ?1 AND observed_at_ms = ?2 \
                         AND outcome = ?3 AND (?4 IS NULL OR normalized_hash = ?4) \
                         ORDER BY id LIMIT 1",
                        )?
                        .query_row(params_from_iter(&row[4..8]), |found| found.get(0))
                        .optional()?,
                };
                let Some(observation) = observation else {
                    refused.push(format!(
                        "observation_artifact_event: observation {:?} no longer exists",
                        row[3]
                    ));
                    continue;
                };
                insert(
                    "observation_artifact_event",
                    "observation_id, action, reason, recorded_at_ms",
                    &[&Value::Integer(observation), &row[0], &row[1], &row[2]],
                )?;
            }
            for row in &local.corrections {
                // The releases can hold a change at the very instant of the correction.
                let at = match &row[4] {
                    Value::Integer(at) => {
                        let fact = [&row[0], &row[1], &row[2], &row[3]];
                        Value::Integer(free_instant(tx, fact, *at)?)
                    }
                    other => other.clone(),
                };
                let in_force = |conn: &Connection, at: &Value| {
                    conn.prepare_cached(VALUE_IN_FORCE)?
                        .query_row(params_from_iter(row[..4].iter().chain([at])), |found| {
                            found.get::<_, Value>(0)
                        })
                        .optional()
                };
                // A build that stores releases differently may write the same value
                // in another form. The old rows show that the correction was honest.
                let is_honest = |now: &Value| {
                    if *now == row[5] {
                        return Ok(true);
                    }
                    let then = twice(|| {
                        #[cfg(feature = "test-support")]
                        crate::test_support::check_read("value in force")?;
                        in_force(old, &row[4])
                    });
                    match then {
                        Err(error) if is_damage(&error) => Ok(false),
                        then => then.map(|then| then.as_ref() == Some(&row[5])),
                    }
                };
                let now = match in_force(tx, &at)? {
                    Some(now) if is_honest(&now)? => now,
                    _ => {
                        refused.push(format!(
                            "era: the correction of {:?} at {:?} does not repeat the value in force",
                            &row[..4],
                            row[4]
                        ));
                        continue;
                    }
                };
                let mut values: Vec<_> = row.iter().collect();
                values[4] = &at;
                values[5] = &now;
                let kind = Value::Text("corrected".into());
                values.push(&kind);
                insert(
                    "era",
                    &format!("{CORRECTION_COLUMNS}, boundary_kind"),
                    &values,
                )?;
            }
            for row in &local.applied_at {
                if matches!(row[..2], [Value::Integer(_), Value::Integer(_)]) {
                    // Another version of the same number was applied just now.
                    tx.prepare_cached(
                        "UPDATE store_release SET applied_at_ms = ?1 WHERE release = ?2 \
                         AND state_hash = ?3 AND curation_hash = ?4",
                    )?
                    .execute(params_from_iter(row))?;
                }
            }
            dropped.append(&mut refused);
            tx.execute(
                "UPDATE cortexkit_owner SET module_id = ?1, storage_namespace = ?2 WHERE id = 1",
                params![owner.0, owner.1],
            )?;
            tx.execute(
                "UPDATE cortexkit_fence SET epoch = ?1 WHERE id = 0",
                [epoch as i64],
            )?;
            // Readers refresh on a higher catalog version. If the old one is
            // unreadable, the clock is ahead of every honest version.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as i64);
            let next = local.catalog_version.and_then(|old| old.checked_add(1));
            advance_catalog_version_in(tx, None, Timestamp(now.max(next.unwrap_or(0))))
        })?)
    }
}

/// `2026-12-22 05:10 UTC`, for messages to a person.
pub fn utc_minute(at_ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(at_ms.div_euclid(1000)).map_or_else(
        |_| format!("{at_ms} ms"),
        |at| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02} UTC",
                at.year(),
                u8::from(at.month()),
                at.day(),
                at.hour(),
                at.minute()
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};

    use crate::CatalogStore;

    #[test]
    fn a_scratch_store_writes_no_log_and_has_a_large_page_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.db");
        let scratch = CatalogStore::open_scratch(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "scratch".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: path.to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let setting = |name: &str| {
            let sql = format!("SELECT CAST({name} AS TEXT) FROM pragma_{name}");
            let value = scratch
                .inner
                .with_conn(|conn| conn.query_row(&sql, [], |row| row.get::<_, String>(0)));
            value.unwrap()
        };
        assert_eq!(setting("journal_mode"), "memory");
        assert_eq!(setting("cache_size"), "-64000");
        // FULL: the commit reports a write that the disk refused.
        assert_eq!(setting("synchronous"), "2");
        assert!(!path.with_file_name("new.db-wal").exists());
    }
}
