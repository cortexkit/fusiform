//! Which failures to open the store can pass by themselves, so that the module tries
//! again.

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_store::{open_failure_can_pass, schema, CatalogStore};

fn descriptor(dir: &tempfile::TempDir) -> StorageDescriptor {
    StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_str().unwrap().into(),
        },
    }
}

/// Why the store doesn't open, and whether that can pass.
fn refusal(descriptor: &StorageDescriptor) -> (String, bool) {
    let error = CatalogStore::open_for_store(descriptor).err();
    let reason = error.expect("the store must not open").to_string();
    let can_pass = open_failure_can_pass(descriptor, &reason);
    (reason, can_pass)
}

#[test]
fn a_full_disk_and_a_failing_device_can_pass() {
    let dir = tempfile::tempdir().unwrap();
    let descriptor = descriptor(&dir);
    drop(CatalogStore::open_for_store(&descriptor).unwrap());

    // SQLite's own text for a write without room.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let full = conn.execute_batch(
        "PRAGMA max_page_count = 2; CREATE TABLE t(x); INSERT INTO t VALUES (zeroblob(100000));",
    );
    let full = full.unwrap_err();
    let code = full.sqlite_error_code();
    assert_eq!(code, Some(rusqlite::ErrorCode::DiskFull), "{full}");
    let mut reasons = vec![full.to_string(), "storage backend: disk I/O error".into()];
    // No space and a device error, as the lease file reports them.
    #[cfg(unix)]
    let codes = [28, 5];
    #[cfg(windows)]
    let codes = [112, 1117];
    reasons.extend(codes.map(|code| std::io::Error::from_raw_os_error(code).to_string()));
    for reason in reasons {
        assert!(open_failure_can_pass(&descriptor, &reason), "{reason}");
    }

    // The log file can't be created although the database can be written.
    let log = dir.path().join("store.db-wal");
    std::fs::create_dir(&log).unwrap();
    let (reason, can_pass) = refusal(&descriptor);
    assert!(can_pass, "{reason}");
    std::fs::remove_dir(&log).unwrap();
    CatalogStore::open_for_store(&descriptor).unwrap();
}

#[test]
fn a_store_that_only_a_person_can_repair_is_not_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let newer = descriptor(&dir);
    drop(CatalogStore::open_for_store(&newer).unwrap());
    rusqlite::Connection::open(dir.path().join("store.db"))
        .unwrap()
        .execute(
            "INSERT INTO cortexkit_schema_version VALUES (?1, 2147483647, 1700000000)",
            [schema::NAMESPACE],
        )
        .unwrap();
    let (reason, can_pass) = refusal(&newer);
    assert!(reason.contains("newer version"), "{reason}");
    assert!(!can_pass, "{reason}");

    let dir = tempfile::tempdir().unwrap();
    let damaged = descriptor(&dir);
    std::fs::write(dir.path().join("store.db"), [7; 8192]).unwrap();
    let (reason, can_pass) = refusal(&damaged);
    assert!(!can_pass, "{reason}");

    // SQLite has the same text for a database that it may not open and for this one.
    let dir = tempfile::tempdir().unwrap();
    let unusable = descriptor(&dir);
    std::fs::create_dir(dir.path().join("store.db")).unwrap();
    let (reason, can_pass) = refusal(&unusable);
    assert!(reason.contains("unable to open database file"), "{reason}");
    assert!(!can_pass, "{reason}");
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert!(!open_failure_can_pass(&unusable, &denied.to_string()));
}
