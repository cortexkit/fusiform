//! Replacing a store's content with one rebuilt from the signed releases.

use std::{
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_store::{
    CatalogError, CatalogStore, ImportedTables, ProvenRows, ReleaseArrival, ReplaceOptions,
    ReplaceStep, Replaced, SignedFingerprint, SignedRows, StoreRelease, REPLACED_STORE_FILE,
    STORE_HISTORY_TABLES,
};
use rusqlite::Connection;
use serde_json::{json, Value};

const DIR: &str = "FUSIFORM_REBUILD_DIR";
const STEP: &str = "FUSIFORM_REBUILD_STEP";
const TAMPERED: &str = "SELECT value_json = 'true' FROM era WHERE id = 1";

fn descriptor(path: &Path, namespace: &str) -> StorageDescriptor {
    StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: namespace.into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: path.to_string_lossy().into_owned(),
        },
    }
}

fn open(path: &Path, namespace: &str) -> CatalogStore {
    CatalogStore::open_for_store(&descriptor(path, namespace)).unwrap()
}

fn open_scratch(path: &Path) -> CatalogStore {
    CatalogStore::open_scratch(&descriptor(path, "catalog-proof")).unwrap()
}

fn era(fact: &str, value: &str, at: i64) -> Value {
    json!({"source":"models.dev","provider_id":"p","model_id":"m","fact_key":fact,
        "value_json":value,"boundary_at_ms":at})
}

/// `filler` rows of 2 KB each make the database large enough to be copied in
/// several steps.
fn base(filler: usize) -> Cursor<Vec<u8>> {
    let large = format!("\"{}\"", "x".repeat(2_000));
    base_of((0..=filler).map(|row| match row {
        0 => era("limit.context", "1", 1_000),
        row => era(&format!("filler.{row}"), &large, 1_000),
    }))
}

fn base_of(eras: impl Iterator<Item = Value>) -> Cursor<Vec<u8>> {
    let mut tables: serde_json::Map<String, Value> = STORE_HISTORY_TABLES
        .iter()
        .map(|table| ((*table).to_owned(), json!([])))
        .collect();
    tables["observation"] =
        json!([{"id":1,"source":"models.dev","observed_at_ms":1_000,"outcome":"changed"}]);
    let eras: Vec<_> = eras
        .enumerate()
        .map(|(row, mut era)| {
            era["id"] = json!(row + 1);
            era["boundary_kind"] = json!("seed");
            era
        })
        .collect();
    tables["era"] = json!(eras);
    let base = json!({"format":"ck-models-history-base/v1","release":1,"tables":tables});
    Cursor::new(serde_json::to_vec(&base).unwrap())
}

/// Release 2 changes the context limit to 2.
fn spool() -> Vec<u8> {
    let mut spool = Vec::new();
    for release in [1, 2] {
        let mut rows = ImportedTables::new();
        if release == 2 {
            let mut change = era("limit.context", "2", 2_000);
            change["boundary_kind"] = json!("observed");
            change["prior_observation_at_ms"] = json!(1_000);
            change["observation_id"] = json!(2);
            let observation =
                json!({"id":2,"source":"models.dev","observed_at_ms":2_000,"outcome":"changed"});
            for (table, row) in [("observation", observation), ("era", change)] {
                rows.insert(table.into(), vec![row.as_object().unwrap().clone()]);
            }
        }
        ReleaseArrival {
            published_at_ms: 2_000,
            release: StoreRelease {
                release,
                state_hash: "a".repeat(64),
                curation_hash: "b".repeat(64),
                applied_at_ms: 3_000,
            },
            rows,
            upstream: None,
        }
        .spool(&mut spool, None)
        .unwrap();
    }
    spool
}

/// This computer's own rows, a signed row with another value, and a trigger.
const TAMPER: &str = "
    INSERT INTO override_grade_era (model, elo, eq, withdrawn, graded_by, reason, recorded_at_ms)
        VALUES ('p/m', '1', '1', 0, 'user', 'mine', 5);
    INSERT INTO override_mark_era (model, decommissioned, marked_by, reason, recorded_at_ms)
        VALUES ('p/m', 1, 'user', 'mine', 5);
    INSERT INTO observation (source, observed_at_ms, outcome) VALUES ('models.dev', 4000, 'failed');
    INSERT INTO observation_artifact_event (observation_id, action, reason, recorded_at_ms)
        VALUES (2, 'marked', 'signed poll', 5), (3, 'marked', 'failed poll', 5);
    INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms,
        boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, correction_reason)
        VALUES ('models.dev','p','m','limit.context','2',5000,'corrected','[]',1,2,'honest'),
               ('models.dev','p','m','limit.context','9',6000,'corrected','[]',1,2,'forged');
    UPDATE store_release SET applied_at_ms = 2500 WHERE release = 1;
    UPDATE catalog_version SET version = 9000000000000 WHERE id = 1;
    UPDATE era SET value_json = 'true' WHERE id = 1;
    CREATE TRIGGER planted AFTER INSERT ON era BEGIN SELECT 1; END;";

fn damaged(dir: &Path, filler: usize) -> PathBuf {
    let path = dir.join("store.db");
    let store = open(&path, "default");
    store
        .apply_spooled_store_releases(Some(base(filler)), spool().as_slice(), 2, None)
        .unwrap();
    drop(store);
    Connection::open(&path)
        .unwrap()
        .execute_batch(TAMPER)
        .unwrap();
    path
}

fn replay(dir: &Path, filler: usize) -> (CatalogStore, SignedRows) {
    let folder = dir.join("replay");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir(&folder).unwrap();
    let scratch = open_scratch(&folder.join("replay.db"));
    let rows = scratch
        .apply_spooled_store_releases(Some(base(filler)), spool().as_slice(), 2, None)
        .unwrap()
        .expect("the base was imported");
    (scratch, rows)
}

fn replace(
    store: &CatalogStore,
    filler: usize,
    free_space: Option<u64>,
    progress: &dyn Fn(ReplaceStep),
) -> Result<Replaced, CatalogError> {
    let options = ReplaceOptions {
        keep_old: true,
        free_space,
        progress,
    };
    replace_as(store, filler, &options)
}

fn replace_as(
    store: &CatalogStore,
    filler: usize,
    options: &ReplaceOptions<'_>,
) -> Result<Replaced, CatalogError> {
    let (scratch, rows) = replay(store.path().parent().unwrap(), filler);
    let mut confirmed = String::new();
    let (result, digest) = store.replace_with(&scratch, rows, options, &mut |digest| {
        confirmed = digest.hex();
        Ok(())
    })?;
    // The digest given before the swap is the one of the store after it.
    assert_eq!(digest.hex(), confirmed);
    assert_eq!(store.signed_fingerprint(rows)?.unwrap().hex(), confirmed);
    Ok(result)
}

fn one<T: rusqlite::types::FromSql>(path: &Path, sql: &str) -> T {
    Connection::open(path)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

#[test]
fn a_rebuilt_store_keeps_only_this_computers_own_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    let store = open(&path, "default");
    let epoch: i64 = one(&path, "SELECT epoch FROM cortexkit_fence");
    let result = replace(&store, 0, None, &|_| ()).unwrap();
    assert!(result.lost.is_empty(), "{:?}", result.lost);
    assert_eq!(result.copy_error, None);
    assert_eq!(result.dropped.len(), 1, "{:?}", result.dropped);
    assert!(result.dropped[0].contains("does not repeat the value in force"));

    assert!(!one::<bool>(&path, TAMPERED));
    for (sql, expected) in [
        (
            "SELECT count(*) FROM override_grade_era WHERE reason = 'mine'",
            1,
        ),
        (
            "SELECT count(*) FROM override_mark_era WHERE reason = 'mine'",
            1,
        ),
        (
            "SELECT count(*) FROM era WHERE correction_reason = 'honest' AND value_json = '2'",
            1,
        ),
        (
            "SELECT count(*) FROM era WHERE boundary_kind = 'corrected'",
            1,
        ),
        (
            "SELECT count(*) FROM observation WHERE outcome = 'failed'",
            1,
        ),
        (
            "SELECT count(*) FROM observation_artifact_event e JOIN observation o \
          ON o.id = e.observation_id WHERE (e.reason = 'signed poll' AND o.id = 2) \
          OR (e.reason = 'failed poll' AND o.outcome = 'failed')",
            2,
        ),
        (
            "SELECT applied_at_ms FROM store_release WHERE release = 1",
            2_500,
        ),
        (
            "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger'",
            0,
        ),
        (
            "SELECT count(*) FROM cortexkit_owner WHERE storage_namespace = 'default'",
            1,
        ),
    ] {
        assert_eq!(one::<i64>(&path, sql), expected, "{sql}");
    }
    assert!(store.catalog_version().unwrap() > 9_000_000_000_000);
    assert_eq!(store.quick_check(), "ok");
    assert!(one::<i64>(&path, "SELECT epoch FROM cortexkit_fence") >= epoch);
    // The write-ahead log held the whole database during the swap.
    let log = path.with_file_name("store.db-wal");
    assert!(std::fs::metadata(log).map_or(0, |log| log.len()) < 100_000);

    // The old content is there for diagnosis, and the open handle still writes.
    let kept = path.with_file_name(REPLACED_STORE_FILE);
    assert!(one::<bool>(&kept, TAMPERED));
    store
        .append_override_mark("p/m", Some(false), "after the swap", 7)
        .unwrap();
    drop(store);
    let store = open(&path, "default");
    store
        .append_override_mark("p/m", None, "after a restart", 8)
        .unwrap();
    assert_eq!(
        one::<i64>(&path, "SELECT count(*) FROM override_mark_era"),
        3
    );
}

/// The copied database has no write-ahead log, and says so in its first page.
#[test]
fn the_swap_leaves_the_store_with_its_write_ahead_log() {
    let mode = |path: &Path| one::<String>(path, "PRAGMA journal_mode");
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    let store = open(&path, "default");
    let (scratch, rows) = replay(dir.path(), 0);
    assert_eq!(mode(scratch.path()), "delete", "the scratch has no log");
    let options = ReplaceOptions {
        keep_old: false,
        free_space: None,
        progress: &|_| (),
    };
    store
        .replace_with(&scratch, rows, &options, &mut |_| Ok(()))
        .unwrap();
    // Another program sees the mode that the file itself names.
    assert_eq!(mode(&path), "wal");
    // An open read and a write don't wait for each other.
    store
        .with_read_snapshot(|| {
            let before = store.catalog_version().unwrap();
            store
                .append_override_mark("p/m", Some(false), "during a read", 7)
                .unwrap();
            assert_eq!(store.catalog_version().unwrap(), before);
        })
        .unwrap();
    drop(store);
    assert_eq!(mode(&path), "wal");
}

#[test]
fn a_scratch_store_gets_the_same_rows_as_an_ordinary_one() {
    let dir = tempfile::tempdir().unwrap();
    let (scratch, rows) = replay(dir.path(), FILLER);
    let ordinary = open(&dir.path().join("store.db"), "default");
    let again = ordinary
        .apply_spooled_store_releases(Some(base(FILLER)), spool().as_slice(), 2, None)
        .unwrap();
    assert_eq!(again, Some(rows));
    let digest = |store: &CatalogStore| store.signed_fingerprint(rows).unwrap().unwrap().hex();
    assert_eq!(digest(&scratch), digest(&ordinary));
    assert_eq!(scratch.quick_check(), "ok");
}

/// The indexes of `era` get their entries in no order, so a small page cache writes
/// the same pages again and again, and a write-ahead log writes each of them twice.
/// Linux counts what one thread writes; elsewhere only the settings are tested.
#[cfg(target_os = "linux")]
#[test]
fn filling_a_scratch_store_writes_little_more_than_its_size() {
    fn written() -> u64 {
        let counters = std::fs::read_to_string("/proc/thread-self/io").unwrap();
        let count = counters
            .lines()
            .find_map(|line| line.strip_prefix("wchar: "));
        count.unwrap().parse().unwrap()
    }
    const ROWS: usize = 12_000;
    let base = base_of((0..ROWS).map(|row| {
        // The factor has no divisor in common with the count, so each name comes once.
        let name = row * 7_919 % ROWS;
        let mut era = era("limit.context", "1", 1_000);
        era["model_id"] = json!(format!("{name:0>200}"));
        era
    }));
    let dir = tempfile::tempdir().unwrap();
    let scratch = open_scratch(&dir.path().join("new.db"));
    let before = written();
    scratch
        .apply_spooled_store_releases(Some(base), spool().as_slice(), 2, None)
        .unwrap();
    let written = written() - before;
    let size = std::fs::metadata(scratch.path()).unwrap().len();
    assert!(size > 5_000_000, "larger than SQLite's usual page cache");
    assert!(written < size * 3 / 2, "{written} bytes for {size}");
}

/// Another build may have written the same value in another form.
#[test]
fn an_honest_correction_survives_a_change_of_the_stored_form() {
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    Connection::open(&path)
        .unwrap()
        .execute_batch("UPDATE era SET value_json = '2.0' WHERE value_json = '2'")
        .unwrap();
    let store = open(&path, "default");
    let result = replace(&store, 0, None, &|_| ()).unwrap();
    assert_eq!(result.dropped.len(), 1, "{:?}", result.dropped);
    let kept = "SELECT value_json FROM era WHERE correction_reason = 'honest'";
    assert_eq!(one::<String>(&path, kept), "2");
}

/// The releases can hold a change that this store didn't have yet, at the very instant
/// of a correction.
#[test]
fn a_correction_makes_room_for_a_change_that_a_rebuild_brings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let store = open(&path, "default");
    let spool = spool();
    let first = spool.split_inclusive(|byte| *byte == b'\n').next().unwrap();
    store
        .apply_spooled_store_releases(Some(base(0)), first, 1, None)
        .unwrap();
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
             boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, correction_reason) \
             VALUES ('models.dev','p','m','limit.context','1',2000,'corrected','[]',1,2,'first'), \
                    ('models.dev','p','m','limit.context','1',2001,'corrected','[]',1,2,'second')",
        )
        .unwrap();
    let result = replace(&store, 0, None, &|_| ()).unwrap();
    assert!(result.dropped.is_empty(), "{:?}", result.dropped);
    let rows = "SELECT group_concat(boundary_at_ms || ' ' || boundary_kind || ' ' || value_json) \
        FROM (SELECT * FROM era WHERE boundary_at_ms > 1000 ORDER BY boundary_at_ms)";
    assert_eq!(
        one::<String>(&path, rows),
        "2000 observed 2,2001 corrected 2,2002 corrected 2"
    );
}

/// An error that isn't about damage can be gone at the next try, so it must not cost a
/// row. A view in the place of a table raises one at a chosen row: at the second grade,
/// which takes back the first, and at the value that shows that a correction was honest.
#[test]
fn a_passing_read_error_stops_a_rebuild_and_the_next_one_keeps_every_row() {
    for (table, column, fails) in [
        ("override_grade_era", "withdrawn", "id = 2"),
        ("era", "value_json", "prior_observation_at_ms IS NOT NULL"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = damaged(dir.path(), 0);
        let store = open(&path, "default");
        store
            .append_override_grade("p/m", None, None, "taken back", 6, None)
            .unwrap();
        // SQLite refuses the absolute value of the smallest integer.
        let failing = format!(
            "CASE WHEN abs(-9223372036854775807 - ({fails})) THEN {column} END AS {column}"
        );
        let columns: String = one(
            &path,
            &format!(
                "SELECT group_concat(CASE name WHEN '{column}' THEN '{failing}' ELSE name END) \
                 FROM pragma_table_info('{table}')"
            ),
        );
        let change = |sql: &str| {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(sql).unwrap();
        };
        change(&format!(
            "ALTER TABLE {table} RENAME TO hidden; \
             CREATE VIEW {table} AS SELECT {columns} FROM hidden;"
        ));
        let error = replace(&store, 0, None, &|_| ()).unwrap_err().to_string();
        assert!(error.contains("integer overflow"), "{table}: {error}");
        assert!(one::<bool>(&path, TAMPERED), "nothing was replaced");

        change(&format!(
            "DROP VIEW {table}; ALTER TABLE hidden RENAME TO {table};"
        ));
        let result = replace(&store, 0, None, &|_| ()).unwrap();
        assert!(result.lost.is_empty(), "{:?}", result.lost);
        assert!(!one::<bool>(&path, TAMPERED));
        assert_eq!(
            one::<i64>(&path, "SELECT count(*) FROM override_grade_era"),
            2
        );
        assert!(store.local_quality_grades().unwrap().is_empty());
    }
}

/// SQLite calls the database corrupt if the disk fails for a moment. The rows are still
/// there, so one such error at the second grade, which takes back the first, or at the
/// value that shows that a correction was honest, loses nothing.
#[test]
fn a_disk_that_fails_for_a_moment_costs_a_rebuild_no_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    // The old value is only read if the new one has another form.
    Connection::open(&path)
        .unwrap()
        .execute_batch("UPDATE era SET value_json = '2.0' WHERE value_json = '2'")
        .unwrap();
    let store = open(&path, "default");
    store
        .append_override_grade("p/m", None, None, "taken back", 6, None)
        .unwrap();
    for part in ["override_grade_era", "value in force"] {
        fusiform_store::test_support::break_next_read(part);
    }
    let result = replace(&store, 0, None, &|_| ()).unwrap();
    assert!(result.lost.is_empty(), "{:?}", result.lost);
    assert_eq!(result.dropped.len(), 1, "{:?}", result.dropped);
    assert_eq!(
        one::<i64>(&path, "SELECT count(*) FROM override_grade_era"),
        2
    );
    assert!(store.local_quality_grades().unwrap().is_empty());
    let kept = "SELECT value_json FROM era WHERE correction_reason = 'honest'";
    assert_eq!(one::<String>(&path, kept), "2");
}

#[test]
fn damaged_pages_never_stop_a_rebuild_and_losses_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    let page = |table: &str| -> u64 {
        let sql = format!("SELECT rootpage FROM sqlite_schema WHERE name = '{table}'");
        db.query_row(&sql, [], |row| row.get::<_, i64>(0)).unwrap() as u64
    };
    let (grades, prices) = (page("override_grade_era"), page("plan_price_era"));
    drop(db);
    let mut bytes = std::fs::read(&path).unwrap();
    for page in [grades, prices] {
        let start = (page as usize - 1) * 4096;
        bytes[start..start + 4096].fill(0xff);
    }
    std::fs::write(&path, bytes).unwrap();

    let store = open(&path, "default");
    assert_ne!(store.quick_check(), "ok");
    let options = ReplaceOptions {
        keep_old: false,
        free_space: None,
        progress: &|_| (),
    };
    let result = replace_as(&store, 0, &options).unwrap();
    // What was lost stays in the old database, also if nobody asked for a copy.
    assert!(path.with_file_name(REPLACED_STORE_FILE).exists());
    assert_eq!(result.lost.len(), 1, "{:?}", result.lost);
    assert!(result.lost[0].starts_with("override_grade_era"));
    assert_eq!(store.quick_check(), "ok");
    assert_eq!(
        one::<i64>(&path, "SELECT count(*) FROM override_mark_era"),
        1
    );
}

/// Unless the copy would be the only place that still has a row of this computer.
#[test]
fn a_full_disk_costs_the_kept_copy_before_the_repair() {
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    let store = open(&path, "default");
    let error = replace(&store, 0, Some(4_096), &|_| ()).unwrap_err();
    assert!(error.to_string().contains("free disk space"), "{error}");
    assert!(one::<bool>(&path, TAMPERED), "nothing was replaced");

    let (scratch, _) = replay(dir.path(), 0);
    let pages: i64 = one(scratch.path(), "PRAGMA page_count");
    drop(scratch);
    let room = (pages as u64 + 10) * (4_096 + 24);
    let error = replace(&store, 0, Some(room), &|_| ()).unwrap_err();
    assert!(matches!(error, CatalogError::NoSpace { .. }), "{error}");
    assert!(one::<bool>(&path, TAMPERED), "nothing was replaced");

    // The new database keeps every other local row.
    Connection::open(&path)
        .unwrap()
        .execute("DELETE FROM era WHERE correction_reason = 'forged'", [])
        .unwrap();
    let result = replace(&store, 0, Some(room), &|_| ()).unwrap();
    assert_eq!(
        result.copy_error.as_deref(),
        Some("not enough free disk space")
    );
    assert!(!path.with_file_name(REPLACED_STORE_FILE).exists());
    assert!(!one::<bool>(&path, TAMPERED));
}

/// The first copy can be the only place of a row that its rebuild could not carry over.
#[test]
fn a_rebuild_that_loses_nothing_leaves_an_earlier_copy_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    let store = open(&path, "default");
    let first = replace(&store, 0, None, &|_| ()).unwrap();
    assert_eq!((first.dropped.len(), first.copy_error), (1, None));

    Connection::open(&path)
        .unwrap()
        .execute("UPDATE era SET value_json = 'true' WHERE id = 1", [])
        .unwrap();
    let second = replace(&store, 0, None, &|_| ()).unwrap();
    assert!(!one::<bool>(&path, TAMPERED));
    assert!(second.dropped.is_empty(), "{:?}", second.dropped);
    assert!(second.copy_error.unwrap().contains("an earlier one"));
    let kept = path.with_file_name(REPLACED_STORE_FILE);
    let forged = "SELECT count(*) FROM era WHERE correction_reason = 'forged'";
    assert_eq!(one::<i64>(&kept, forged), 1);
}

#[test]
fn an_unconfirmed_digest_leaves_the_store_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    let store = open(&path, "default");
    let (scratch, rows) = replay(dir.path(), 0);
    let options = ReplaceOptions {
        keep_old: false,
        free_space: None,
        progress: &|_| (),
    };
    let refuse = &mut |_: &SignedFingerprint| Err("not recorded".to_owned());
    let error = store.replace_with(&scratch, rows, &options, refuse);
    assert!(error.unwrap_err().to_string().contains("not recorded"));
    assert!(one::<bool>(&path, TAMPERED), "nothing was replaced");

    // The same for releases that are added to proven rows.
    drop(scratch);
    let (scratch, rows) = replay(dir.path(), 0);
    let mut added = Vec::new();
    ReleaseArrival {
        published_at_ms: 4_000,
        release: StoreRelease {
            release: 3,
            state_hash: "c".repeat(64),
            curation_hash: "b".repeat(64),
            applied_at_ms: 4_000,
        },
        rows: ImportedTables::new(),
        upstream: None,
    }
    .spool(&mut added, None)
    .unwrap();
    let release = || scratch.latest_store_release().unwrap().unwrap().release;
    let proven = scratch.signed_fingerprint(rows).unwrap().unwrap();
    let append = |confirm: &mut dyn FnMut(&SignedFingerprint) -> Result<(), String>| {
        let proven = ProvenRows {
            fingerprint: proven.clone(),
            confirm,
        };
        scratch.append_to_proven_releases(added.as_slice(), 3, proven)
    };
    append(&mut |_| Err("not recorded".into())).unwrap_err();
    assert_eq!(release(), 2);
    let mut confirmed = String::new();
    let digest = append(&mut |digest| {
        confirmed = digest.hex();
        Ok(())
    });
    assert_eq!(digest.unwrap().hex(), confirmed);
    assert_eq!(
        scratch.signed_fingerprint(rows).unwrap().unwrap().hex(),
        confirmed
    );
    assert_eq!(release(), 3);
    // The rows are not the proven ones any more.
    let error = append(&mut |_| Ok(())).unwrap_err().to_string();
    assert!(error.contains("another program"), "{error}");
}

#[test]
fn a_store_with_another_page_size_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let db = Connection::open(dir.path().join("store.db")).unwrap();
    db.execute_batch("PRAGMA page_size = 8192; VACUUM;")
        .unwrap();
    drop(db);
    let path = damaged(dir.path(), 0);
    assert_eq!(one::<i64>(&path, "PRAGMA page_size"), 8_192);
    let store = open(&path, "default");
    let error = replace(&store, 0, None, &|_| ()).unwrap_err();
    assert!(error.to_string().contains("page size is 8192"), "{error}");
    assert!(one::<bool>(&path, TAMPERED), "nothing was replaced");
}

#[test]
fn an_open_read_keeps_its_snapshot_during_the_swap() {
    let dir = tempfile::tempdir().unwrap();
    let path = damaged(dir.path(), 0);
    let store = open(&path, "default");
    store
        .with_read_snapshot(|| {
            let before = store.catalog_version().unwrap();
            let (scratch, rows) = replay(dir.path(), 0);
            let options = ReplaceOptions {
                keep_old: false,
                free_space: None,
                progress: &|_| (),
            };
            store
                .replace_with(&scratch, rows, &options, &mut |_| Ok(()))
                .unwrap();
            assert_eq!(store.catalog_version().unwrap(), before);
        })
        .unwrap();
    assert!(store.catalog_version().unwrap() > 9_000_000_000_000);
}

const FILLER: usize = 3_000;

/// The process that a crash test stops. It does nothing in an ordinary run.
#[test]
fn a_rebuild_that_stops_at_the_requested_step() {
    let (Some(dir), Ok(stop)) = (std::env::var_os(DIR), std::env::var(STEP)) else {
        return;
    };
    let store = open(&Path::new(&dir).join("store.db"), "default");
    let _ = replace(&store, FILLER, None, &|step| {
        if format!("{step:?}") == stop {
            std::process::abort();
        }
    });
    panic!("the rebuild never reached {stop}");
}

#[test]
fn a_crash_at_any_step_leaves_one_complete_store() {
    for step in [
        ReplaceStep::LocalRowsCarried,
        ReplaceStep::KeepingOld,
        ReplaceStep::BeforeSwap,
        ReplaceStep::Swapping,
        ReplaceStep::Swapped,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = damaged(dir.path(), FILLER);
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rebuild::a_rebuild_that_stops_at_the_requested_step",
            ])
            .env(DIR, dir.path())
            .env(STEP, format!("{step:?}"))
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&child.stdout);
        assert!(!child.status.success(), "{step:?}: {output}");
        assert!(!output.contains("never reached"), "{output}");

        let store = open(&path, "default");
        assert_eq!(store.quick_check(), "ok", "{step:?}");
        let swapped = step == ReplaceStep::Swapped;
        assert_eq!(one::<bool>(&path, TAMPERED), !swapped, "{step:?}");
        let mine = "SELECT count(*) FROM override_grade_era WHERE reason = 'mine'";
        assert_eq!(one::<i64>(&path, mine), 1, "{step:?}");
        // The next start rebuilds again, or finds everything in place.
        if swapped {
            let (scratch, rows) = replay(dir.path(), FILLER);
            let digest = |store: &CatalogStore| store.signed_fingerprint(rows).unwrap().unwrap();
            assert_eq!(digest(&store).hex(), digest(&scratch).hex());
        } else {
            replace(&store, FILLER, None, &|_| ()).unwrap();
        }
        assert!(!one::<bool>(&path, TAMPERED), "{step:?}");
        assert_eq!(one::<i64>(&path, mine), 1, "{step:?}");
        let kept: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains("before-rebuild"))
            .collect();
        assert_eq!(kept, [REPLACED_STORE_FILE], "{step:?}");
    }
}

/// A new computer: the newest snapshot first, then everything from release 1.
#[test]
fn a_store_from_a_snapshot_has_no_history_until_it_is_replaced() {
    let arrival = |release: u64| ReleaseArrival {
        published_at_ms: 2_000,
        release: StoreRelease {
            release,
            state_hash: "a".repeat(64),
            curation_hash: "b".repeat(64),
            applied_at_ms: 3_000,
        },
        rows: ImportedTables::new(),
        upstream: None,
    };
    let mut current = Vec::new();
    for release in [2, 3] {
        arrival(release).spool(&mut current, None).unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("store.db"), "default");
    assert!(
        store.has_complete_history().unwrap(),
        "nothing is missing yet"
    );
    let refused = |spool: &[u8], snapshot, head| {
        store
            .apply_current_catalog(spool, snapshot, head)
            .unwrap_err()
            .to_string()
    };
    let mut first = Vec::new();
    arrival(1).spool(&mut first, None).unwrap();
    assert!(refused(&first, 1, 1).contains("can't stand for a history"));
    assert!(refused(&current, 3, 3).contains("release 2 does not follow 2"));
    assert!(refused(&current, 2, 4).contains("did not end at the verified head"));
    assert!(store.latest_store_release().unwrap().is_none());

    store
        .apply_current_catalog(current.as_slice(), 2, 3)
        .unwrap();
    assert!(!store.has_complete_history().unwrap());
    assert!(refused(&current, 2, 3).contains("bootstrap needs"));
    let far = fusiform_core::Timestamp(9_000_000_000_000);
    store.advance_catalog_version_at_start(far).unwrap();

    let (scratch, rows) = replay(dir.path(), 0);
    let options = ReplaceOptions {
        keep_old: false,
        free_space: None,
        progress: &|_| (),
    };
    store
        .replace_with(&scratch, rows, &options, &mut |_| Ok(()))
        .unwrap();
    assert!(store.has_complete_history().unwrap());
    assert!(store.catalog_version().unwrap() > far.0);
    assert!(store.rates_version() > far.0 as u64);
}
