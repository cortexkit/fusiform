use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use cortexkit_store::{Isolation, StorageBackend, StorageDescriptor};
use rusqlite::ErrorCode;

use crate::CatalogStore;

const READ_DEADLINE: Duration = Duration::from_secs(2);
const HOLD_DEADLINE: Duration = Duration::from_secs(10);

#[test]
fn catalog_writer_and_readers_have_small_page_caches() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let cache_size = |conn: &rusqlite::Connection| -> rusqlite::Result<i64> {
        conn.pragma_query_value(None, "cache_size", |row| row.get(0))
    };
    assert_eq!(store.inner.with_conn(cache_size).unwrap(), -512);
    assert_eq!(store.raw_conn(cache_size).unwrap(), -512);
}

#[test]
fn checkpoint_waits_for_a_committed_rates_version_to_be_published() {
    use fusiform_core::Timestamp;

    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let first = store
        .advance_catalog_version_at_start(Timestamp(10))
        .unwrap();
    let publishing = store.publishing_rates();
    let rates = store
        .advance_catalog_version_for_trust(Timestamp(first + 1))
        .unwrap();
    let catalog = store
        .advance_catalog_version_for_trust(Timestamp(rates + 1))
        .unwrap();
    // A later catalog-only write can publish while the rates writer is still
    // between its commit and its rates publication.
    assert_eq!(store.rates_version(), first as u64);
    assert_eq!(store.checkpoint_versions(), None);
    store.record_rates_version(rates);
    drop(publishing);
    assert_eq!(store.checkpoint_versions(), Some((catalog, rates as u64)));
}

#[test]
fn catalog_store_uses_sqlite_with_the_wal_reset_fix() {
    let dir = tempfile::tempdir().unwrap();
    let version: String = open(&dir)
        .raw_conn(|conn| conn.query_row("SELECT sqlite_version()", [], |row| row.get(0)))
        .unwrap();
    let parts: Vec<u32> = version
        .split('.')
        .map(|part| part.parse().unwrap())
        .collect();
    assert!(
        parts.as_slice() >= [3, 51, 3].as_slice(),
        "SQLite {version} is older than 3.51.3"
    );
}

#[test]
fn read_snapshot_keeps_same_commit_across_nested_getters() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let source = fusiform_core::SourceId::ModelsDev;
    let query = crate::serve::CatalogQuery::current(source);
    let (before, during, nested) = store
        .with_read_snapshot(|| {
            let before = store.read_catalog(&query).unwrap().catalog_version;
            thread::scope(|scope| {
                scope
                    .spawn(|| {
                        store
                            .advance_catalog_version_at_start(fusiform_core::Timestamp(1))
                            .unwrap()
                    })
                    .join()
                    .unwrap();
            });
            let during = store.catalog_version().unwrap();
            let nested = store
                .with_read_snapshot(|| store.read_catalog(&query).unwrap().catalog_version)
                .unwrap();
            (before, during, nested)
        })
        .unwrap();
    assert_eq!((before, during, nested), (0, 0, 0));
    assert_eq!(store.catalog_version().unwrap(), 1);
}

fn open(dir: &tempfile::TempDir) -> CatalogStore {
    CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into(),
        },
    })
    .unwrap()
}

#[test]
fn catalog_read_completes_during_writer_transaction_and_sees_commit() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    assert_eq!(store.catalog_version().unwrap(), 0);

    let (ready_tx, ready_rx) = mpsc::channel();
    let (commit_tx, commit_rx) = mpsc::channel();
    let (read_tx, read_rx) = mpsc::channel();
    let during_write = thread::scope(|scope| {
        let store = &store;
        let writer = scope.spawn(move || {
            store
                .inner
                .with_conn_fenced(|tx| {
                    tx.execute("UPDATE catalog_version SET version = 1 WHERE id = 1", [])?;
                    assert_eq!(
                        tx.query_row(
                            "SELECT version FROM catalog_version WHERE id = 1",
                            [],
                            |r| { r.get::<_, i64>(0) }
                        )?,
                        1,
                        "the writer reads its own uncommitted change"
                    );
                    ready_tx.send(()).unwrap();
                    commit_rx.recv_timeout(HOLD_DEADLINE).unwrap();
                    Ok(())
                })
                .unwrap();
        });
        ready_rx.recv_timeout(HOLD_DEADLINE).unwrap();
        let reader = scope.spawn(move || read_tx.send(store.catalog_version()).unwrap());
        let result = read_rx.recv_timeout(READ_DEADLINE);

        // Release before asserting or joining: routing a read onto the writer
        // must fail by the deadline rather than deadlock the test's cleanup.
        commit_tx.send(()).unwrap();
        writer.join().unwrap();
        reader.join().unwrap();
        result
    });

    assert_eq!(
        during_write
            .expect("catalog read waited on the writer instead of completing within two seconds")
            .unwrap(),
        0,
        "a concurrent catalog read must return the last committed version"
    );
    assert_eq!(
        store.catalog_version().unwrap(),
        1,
        "the next catalog read must see the committed write"
    );
}

#[test]
fn quality_grade_reads_use_pool_and_see_the_next_commit() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let watermark = store.latest_quality_grade_id().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (commit_tx, commit_rx) = mpsc::channel();
    let (read_tx, read_rx) = mpsc::channel();
    let during_write = thread::scope(|scope| {
        let store = &store;
        let writer = scope.spawn(move || {
            store.inner.with_conn_fenced(|tx| {
                tx.execute("INSERT INTO quality_grade_era (model, elo, eq, withdrawn, graded_by, reason, recorded_at_ms) VALUES ('test/model', '1000.00', '1500', 0, 'operator', 'evaluation', 1)", [])?;
                ready_tx.send(()).unwrap();
                commit_rx.recv_timeout(HOLD_DEADLINE).unwrap();
                Ok(())
            }).unwrap();
        });
        ready_rx.recv_timeout(HOLD_DEADLINE).unwrap();
        let reader = scope.spawn(move || {
            read_tx
                .send((
                    store.quality_grades(),
                    store.quality_grade_history("test/model"),
                    store.latest_quality_grade_id(),
                ))
                .unwrap();
        });
        let result = read_rx.recv_timeout(READ_DEADLINE);
        commit_tx.send(()).unwrap();
        writer.join().unwrap();
        reader.join().unwrap();
        result
    });
    let (current, history, latest) =
        during_write.expect("quality reads must not wait for the writer");
    assert!(!current.unwrap().iter().any(|r| r.model == "test/model"));
    assert!(history.unwrap().is_empty());
    assert_eq!(latest.unwrap(), watermark);
    assert_eq!(
        store.quality_grade_history("test/model").unwrap()[0]
            .grade
            .as_ref()
            .unwrap()
            .elo()
            .unwrap()
            .to_string(),
        "1000.00"
    );
    assert_eq!(store.latest_quality_grade_id().unwrap(), watermark + 1);
}

#[test]
fn every_read_connection_rejects_writes() {
    fn check(store: &CatalogStore, remaining: usize) {
        store
            .raw_conn(|conn| {
                let err = conn
                    .execute("UPDATE catalog_version SET version = 99 WHERE id = 1", [])
                    .expect_err("a read connection must reject even a valid write");
                assert_eq!(err.sqlite_error_code(), Some(ErrorCode::ReadOnly));
                // Nested checkouts hold the previous connections so this probes
                // every pool member, not the same idle connection four times.
                if remaining > 1 {
                    check(store, remaining - 1);
                }
                Ok(())
            })
            .unwrap();
    }

    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    check(&store, 4);
    assert_eq!(store.catalog_version().unwrap(), 0);
}

#[test]
fn a_slow_read_does_not_serialize_other_catalog_reads() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (read_tx, read_rx) = mpsc::channel();
    let parallel_read = thread::scope(|scope| {
        let store = &store;
        let slow_reader = scope.spawn(move || {
            store
                .raw_conn(|conn| {
                    let tx = conn.unchecked_transaction()?;
                    let version = tx.query_row(
                        "SELECT version FROM catalog_version WHERE id = 1",
                        [],
                        |r| r.get::<_, i64>(0),
                    )?;
                    ready_tx.send(()).unwrap();
                    release_rx.recv_timeout(HOLD_DEADLINE).unwrap();
                    tx.commit()?;
                    Ok(version)
                })
                .unwrap()
        });
        ready_rx.recv_timeout(HOLD_DEADLINE).unwrap();
        let reader = scope.spawn(move || read_tx.send(store.catalog_version()).unwrap());
        let result = read_rx.recv_timeout(READ_DEADLINE);
        release_tx.send(()).unwrap();
        assert_eq!(slow_reader.join().unwrap(), 0);
        reader.join().unwrap();
        result
    });
    assert_eq!(
        parallel_read
            .expect("a catalog read waited on a slow reader despite an idle pool connection")
            .unwrap(),
        0
    );
}
