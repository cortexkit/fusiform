//! The digest of signed rows covers all of them and nothing else.

use std::collections::BTreeSet;

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_store::{
    signed_tables, CatalogStore, ImportedTables, ReleaseArrival, SignedRows, StoreRelease,
    NOT_SIGNED,
};
use serde_json::{json, Value};

fn open(path: &std::path::Path) -> CatalogStore {
    CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: path.to_string_lossy().into_owned(),
        },
    })
    .unwrap()
}

fn rows(tables: &[(&str, Value)]) -> ImportedTables {
    tables
        .iter()
        .map(|(table, row)| ((*table).into(), vec![row.as_object().unwrap().clone()]))
        .collect()
}

fn arrival(release: u64, tables: &[(&str, Value)]) -> ReleaseArrival {
    ReleaseArrival {
        published_at_ms: 2_000 + release as i64,
        release: StoreRelease {
            release,
            state_hash: "a".repeat(64),
            curation_hash: "b".repeat(64),
            applied_at_ms: 3_000 + release as i64,
        },
        rows: rows(tables),
        upstream: None,
    }
}

/// One row in every table a release can fill.
fn filled(path: &std::path::Path) -> CatalogStore {
    let store = open(path);
    let base = rows(&[
        (
            "observation",
            json!({"id":1,"source":"models.dev","observed_at_ms":1_000,"outcome":"changed"}),
        ),
        (
            "era",
            json!({"id":1,"source":"models.dev","provider_id":"p","model_id":"m","fact_key":"existence",
            "value_json":"\"present\"","boundary_at_ms":1_000,"boundary_kind":"seed"}),
        ),
        (
            "observation_artifact_event",
            json!({"id":1,"observation_id":1,"action":"marked","reason":"r","recorded_at_ms":1_000}),
        ),
        (
            "quality_grade_era",
            json!({"id":1,"model":"p/m","elo":"1","eq":"1","withdrawn":0,"graded_by":"g","reason":"r","recorded_at_ms":1_000}),
        ),
        (
            "model_mark_era",
            json!({"id":1,"model":"p/m","decommissioned":1,"marked_by":"g","reason":"r","recorded_at_ms":1_000}),
        ),
        (
            "effort_grade_era",
            json!({"id":1,"model":"p/m","effort":"high","elo":"1","eq":"1","withdrawn":0,"graded_by":"g","reason":"r","recorded_at_ms":1_000}),
        ),
        (
            "workload_effort_era",
            json!({"id":1,"model":"p/m","workload":"code","effort_default":"high","excluded":0,"withdrawn":0,"set_by":"g","reason":"r","recorded_at_ms":1_000}),
        ),
        (
            "plan_price_era",
            json!({"id":1,"provider_id":"p","tier":"t","minor_units":2000,"exponent":2,"currency":"USD","period":"month",
            "boundary_kind":"asserted","boundary_at_ms":1_000,"established_by":"e","established_at_ms":1_000,"review_by_ms":9_000,"source_ref":"https://example.test"}),
        ),
    ]);
    store
        .apply_store_releases(
            Some(&base),
            &[arrival(
                1,
                &[(
                    "store_document_era",
                    json!({"document":"fixture","document_json":"{}","recorded_at_ms":2_001}),
                )],
            )],
        )
        .unwrap();
    store
}

const BASE: SignedRows = SignedRows {
    era: 1,
    observation: 1,
    observation_artifact_event: 1,
};

fn digest(store: &CatalogStore) -> Result<String, String> {
    store
        .signed_fingerprint(BASE)
        .unwrap()
        .map(|fingerprint| fingerprint.hex())
}

fn tables(path: &std::path::Path) -> BTreeSet<String> {
    let db = rusqlite::Connection::open(path).unwrap();
    let mut query = db
        .prepare("SELECT name FROM sqlite_schema WHERE type IN ('table', 'view')")
        .unwrap();
    let names = query.query_map([], |row| row.get(0)).unwrap();
    names.collect::<Result<_, _>>().unwrap()
}

#[test]
fn every_stored_table_is_named_as_signed_or_not_signed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    drop(open(&path));
    // Tables of the storage library and of SQLite hold no catalog facts.
    let stored: BTreeSet<String> = tables(&path)
        .into_iter()
        .filter(|name| !name.starts_with("cortexkit_") && !name.starts_with("sqlite_"))
        .collect();
    let named: BTreeSet<String> = signed_tables()
        .chain(NOT_SIGNED.iter().map(|(table, _)| *table))
        .map(str::to_owned)
        .collect();
    assert_eq!(
        stored, named,
        "decide for each new table whether signed releases fill it, in fingerprint.rs"
    );
    for (table, reason) in NOT_SIGNED {
        assert!(!signed_tables().any(|signed| signed == *table), "{table}");
        assert!(!reason.is_empty());
    }
}

#[test]
fn a_change_to_any_signed_table_changes_the_digest() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let store = filled(&path);
    let before = digest(&store).unwrap();
    assert_eq!(digest(&store).unwrap(), before);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    for table in signed_tables().collect::<BTreeSet<_>>() {
        let change = match table {
            // These are filled only from curated documents, so add a row.
            "fact_override_era" => {
                "INSERT INTO fact_override_era (provider_id, model_id, fact_key, boundary_at_ms, \
                 source_ref, established_by, established_at_ms, tombstone_reason) \
                 VALUES ('p', 'm', 'limit.context', 1, 's', 'e', 1, 'gone')"
                    .to_owned()
            }
            "curated_model_era" => {
                "INSERT INTO curated_model_era (provider_id, model_id, boundary_at_ms, source_ref, \
                 established_at_ms, tombstone_reason) VALUES ('p', 'm', 1, 's', 1, 'gone')"
                    .to_owned()
            }
            "cache_lifetime_era" => {
                "INSERT INTO cache_lifetime_era (provider_id, model_id, boundary_at_ms, \
                 recorded_at_ms) VALUES ('p', 'm', 1, 1)"
                    .to_owned()
            }
            // A store without a release does not open with rows in it.
            "store_release" => {
                "UPDATE store_release SET state_hash = replace(state_hash, 'a', 'c')".to_owned()
            }
            table => format!("DELETE FROM {table}"),
        };
        // One writer lease covers a folder, so each copy gets its own.
        let copy = dir.path().join(table);
        std::fs::create_dir(&copy).unwrap();
        let copy = copy.join("store.db");
        db.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
        let changed = rusqlite::Connection::open(&copy).unwrap();
        changed.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let count = changed.execute(&change, []);
        assert!(count.as_ref().is_ok_and(|&n| n > 0), "{table}: {count:?}");
        drop(changed);
        let changed = open(&copy);
        assert_ne!(digest(&changed).ok(), Some(before.clone()), "{table}");
    }
}
