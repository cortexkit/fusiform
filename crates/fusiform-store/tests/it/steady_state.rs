//! Query-plan guards for store reads that would be expensive as table scans.

use fusiform_core::normalize::normalize_models_dev;
use fusiform_core::{BoundaryKind, Timestamp};
use fusiform_store::ingest::plan_ingest;
use fusiform_store::CatalogStore;

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};

fn payload() -> Option<Vec<u8>> {
    let path = std::env::var("FUSIFORM_FULL_PAYLOAD").ok()?;
    std::fs::read(path).ok()
}

fn store(dir: &tempfile::TempDir) -> CatalogStore {
    CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".to_string(),
        storage_namespace: "default".to_string(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().to_string(),
        },
    })
    .unwrap()
}

/// It runs against `CURRENT_VALUES_SQL` — the constant the store actually
/// prepares — rather than a copy of the SQL. A test carrying its own duplicate
/// would be checking that the test's idea of the query is index-backed.
#[test]
fn the_steady_state_read_is_answered_from_an_index() {
    let Some(bytes) = payload() else {
        eprintln!("skipped: set FUSIFORM_FULL_PAYLOAD to a captured models.dev v2 document");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let catalog = normalize_models_dev(&bytes).unwrap().catalog;
    let plan = plan_ingest(&store, &catalog, Timestamp(1_000), BoundaryKind::Seed, None).unwrap();
    store.append_eras(&plan.eras).unwrap();
    drop(store);

    let conn = rusqlite::Connection::open(dir.path().join("store.db")).unwrap();
    let explain = format!(
        "EXPLAIN QUERY PLAN {}",
        fusiform_store::ingest::CURRENT_VALUES_SQL
    );
    let mut stmt = conn.prepare(&explain).unwrap();
    let steps: Vec<String> = stmt
        .query_map(rusqlite::params!["models.dev"], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();

    let plan_text = steps.join(" | ");
    eprintln!("query plan: {plan_text}");

    // The correlated subquery runs once per candidate row, so it is the half
    // that decides whether this finishes. What matters is not that it names an
    // index — SQLite will happily SCAN an index end to end — but that it can
    // SEEK on the full fact key. The plan prints the equality constraints it
    // resolved, and `fact_key=?` is the last of the four: if it is present, the
    // whole key was usable.
    //
    // Verified by mutation: an index whose columns are ordered so the seek is
    // impossible produces `SEARCH e2 USING COVERING INDEX <name>` with NO
    // constraint list, and reddens this assertion.
    assert!(
        plan_text.contains("fact_key=?"),
        "the per-fact MAX cannot seek on the full key, so it scans: {plan_text}"
    );

    // And the outer query must not scan either. The table alias is `e`, so the
    // string to look for is `SCAN e` — an earlier version of this test checked
    // for `SCAN era`, which the plan never contains, and passed unconditionally.
    assert!(
        !plan_text.contains("SCAN e"),
        "the steady-state read is scanning the era table: {plan_text}"
    );
}

/// The status composition counts must SEEK the observation index, not scan.
///
/// # What this pins and why a timing assertion would not
///
/// `catalog.status` derives what each poll changed by counting the eras that
/// poll wrote. Without an index on `era.observation_id` each count is a full
/// table scan, and the route runs four of them per poll.
///
/// Measured on the live store 2026-08-16 at 92,425 eras, before the index:
///
/// ```text
/// --polls 1     0.57s
/// --polls 10    3.25s     (the default)
/// --polls 60   30.00s
/// ```
///
/// Found the hard way. `catalog.status` timed out on the channel while
/// `ck health` reported ok — health reads atomic signals and never touches the
/// store, so it cannot see a slow query. The timeout only happened while a
/// poll tick held the CPU, which made it look transient rather than structural.
///
/// The assertion is on the QUERY PLAN rather than the clock, for the same
/// reason as the point-in-time guard: a wall-clock bound fails on a loaded
/// machine and passes on a fast one, so it measures the runner instead of the
/// query. `SEARCH` versus `SCAN` is a property of the plan and is stable.
#[test]
fn the_status_composition_seeks_rather_than_scans() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);

    // Opened directly, like the sibling plan test: the store's connection
    // helper is private, and a plan is a property of the schema on disk.
    drop(store);
    let conn = rusqlite::Connection::open(dir.path().join("store.db")).unwrap();
    let mut stmt = conn
        .prepare(
            "EXPLAIN QUERY PLAN \
             SELECT (SELECT COUNT(*) FROM era e WHERE e.observation_id = o.id) \
             FROM observation o ORDER BY o.observed_at_ms DESC LIMIT 10",
        )
        .unwrap();
    let plan: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("the plan must be readable");

    let joined = plan.join(" | ");
    assert!(
        joined.contains("era_by_observation"),
        "the per-poll era count must use the observation index, or every count \
         is a full scan of the era table and status cost grows with both the \
         poll window AND the catalog. Plan: {joined}"
    );
    assert!(
        !joined.contains("SCAN e\n") && !joined.ends_with("SCAN e"),
        "no step may scan the era table: {joined}"
    );
}
