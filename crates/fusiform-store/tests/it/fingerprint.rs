//! The digest of signed rows covers all of them and nothing else.

use std::collections::BTreeSet;

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{FieldId, LimitId, SourceId, Timestamp};
use fusiform_store::{
    correct::{apply_correction, plan_correction},
    signed_tables, CatalogStore, FactKey, ImportedTables, PointInTime, ReleaseArrival, SignedRows,
    StoreRelease, NOT_SIGNED,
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

#[test]
fn published_own_provider_is_dropped_from_base_and_arrivals() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("private-namespace.db"));
    let base = rows(&[(
        "era",
        json!({
            "id":1,"source":"models.dev","provider_id":"own-badbase0","model_id":"base-model",
            "fact_key":"existence","value_json":"\"present\"","boundary_at_ms":1000,"boundary_kind":"seed"
        }),
    )]);
    let mut next = arrival(2, &[]);
    next.upstream = Some(fusiform_store::ReleaseObservation {
        id: 2,
        at: Timestamp(2000),
        prior_at: Timestamp(1000),
        models: [
            (
                ("own-badstep0".into(), "arrival-model".into()),
                Some(Default::default()),
            ),
            (
                ("public".into(), "arrival-model".into()),
                Some(Default::default()),
            ),
        ]
        .into(),
    });
    next.rows = rows(&[(
        "observation",
        json!({"id":2,"source":"models.dev","observed_at_ms":2000,"outcome":"changed"}),
    )]);
    store
        .apply_store_releases(Some(&base), &[arrival(1, &[]), next])
        .unwrap();
    for (provider, model, expected) in [
        ("own-badbase0", "base-model", false),
        ("own-badstep0", "arrival-model", false),
        ("public", "arrival-model", true),
    ] {
        assert_eq!(
            store
                .model_is_known(SourceId::ModelsDev, provider, model)
                .unwrap(),
            expected,
            "{provider}"
        );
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

/// A correction that repeats the first value of `limit.context`.
fn correction(boundary_at_ms: i64) -> Value {
    json!({"id":2,"source":"models.dev","provider_id":"p","model_id":"m","fact_key":"limit.context",
        "value_json":"1","boundary_at_ms":boundary_at_ms,"boundary_kind":"corrected",
        "corrected_fields_json":"[]","affected_from_ms":1,"affected_until_ms":2,
        "correction_reason":"r"})
}

fn corrected_value(path: &std::path::Path, boundary_at_ms: i64) -> String {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT value_json FROM era WHERE boundary_kind = 'corrected' AND boundary_at_ms = ?1",
            [boundary_at_ms],
            |row| row.get(0),
        )
        .unwrap()
}

/// A release that sets `limit.context` to its own number.
fn change(release: u64) -> ReleaseArrival {
    change_at(release, 2_000 + release as i64)
}

fn change_at(release: u64, at: i64) -> ReleaseArrival {
    let observation =
        json!({"id":release,"source":"models.dev","observed_at_ms":at,"outcome":"changed"});
    let era = json!({"source":"models.dev","provider_id":"p","model_id":"m",
        "fact_key":"limit.context","value_json":release.to_string(),"boundary_at_ms":at,
        "boundary_kind":"observed","prior_observation_at_ms":at - 1,"observation_id":release});
    arrival(release, &[("observation", observation), ("era", era)])
}

/// Applying a change that predates a local correction updates the value the
/// correction repeats. A correction in the signed base must never change, even
/// if its own date makes it look newer than the change.
#[test]
fn a_late_change_updates_only_corrections_made_on_this_computer() {
    // The commit that imports the base knows where it ends, so not even an
    // impossible date matters. A later one without a digest goes by the time of
    // the first release here, 3_001.
    for (signed_at, together) in [(9_000, true), (3_000, false)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = open(&path);
        let mut base = rows(&[(
            "observation",
            json!({"id":1,"source":"models.dev","observed_at_ms":1_000,"outcome":"changed"}),
        )]);
        let era = json!({"id":1,"source":"models.dev","provider_id":"p","model_id":"m",
            "fact_key":"limit.context","value_json":"1","boundary_at_ms":1_000,"boundary_kind":"seed"});
        let eras = [era, correction(signed_at)];
        base.insert(
            "era".into(),
            eras.iter()
                .map(|row| row.as_object().unwrap().clone())
                .collect(),
        );
        let first = arrival(1, &[]);
        if together {
            store
                .apply_store_releases(Some(&base), &[first, change(2)])
                .unwrap();
        } else {
            store.apply_store_releases(Some(&base), &[first]).unwrap();
            store.apply_store_releases(None, &[change(2)]).unwrap();
        }
        assert_eq!(corrected_value(&path, signed_at), "1", "a signed row");
        if together {
            continue;
        }

        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute(
            "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
             boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, \
             correction_reason) VALUES ('models.dev', 'p', 'm', 'limit.context', '2', 5000, \
             'corrected', '[]', 1, 2, 'r')",
            [],
        )
        .unwrap();
        drop(db);
        store.apply_store_releases(None, &[change(3)]).unwrap();
        assert_eq!(corrected_value(&path, 5_000), "3", "a local row");
        assert_eq!(corrected_value(&path, signed_at), "1", "a signed row");
    }
}

/// A change that was observed before the newest correction leaves that
/// correction's boundary where it is, so a plan made before the change arrived
/// must be refused for the claim behind it.
#[test]
fn a_change_arriving_behind_a_correction_makes_an_older_plan_stale() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("store.db"));
    let base = rows(&[
        (
            "observation",
            json!({"id":1,"source":"models.dev","observed_at_ms":1_000,"outcome":"changed"}),
        ),
        (
            "era",
            json!({"id":1,"source":"models.dev","provider_id":"p","model_id":"m",
                "fact_key":"limit.context","value_json":"1","boundary_at_ms":1_000,"boundary_kind":"seed"}),
        ),
    ]);
    store
        .apply_store_releases(Some(&base), &[arrival(1, &[]), change(2)])
        .unwrap();
    let source = SourceId::ModelsDev;
    let plan = |reason: &str, now: i64| {
        plan_correction(
            &store,
            source,
            "p",
            "m",
            &[FieldId::Limit {
                limit: LimitId::Context,
            }],
            Timestamp(1_000),
            Timestamp(2_002),
            reason,
            Timestamp(now),
        )
        .unwrap()
        .unwrap()
    };
    let first = plan("first", 5_000);
    apply_correction(&store, source, &first, Timestamp(5_000)).unwrap();
    let stale = plan("second", 6_000);

    store.apply_store_releases(None, &[change(3)]).unwrap();
    let error = apply_correction(&store, source, &stale, Timestamp(6_000))
        .expect_err("the plan holds the value from before the change");
    assert!(error.to_string().contains("the catalog changed"), "{error}");
    let current = || {
        let fact = FactKey::limit("context");
        let era = store.recorded_value_at(source, "p", "m", &fact, Timestamp(7_000));
        era.unwrap().unwrap().value_json
    };
    assert_eq!(current(), "3");

    // Planned again, the same correction repeats the signed change.
    let fresh = plan("second", 6_000);
    apply_correction(&store, source, &fresh, Timestamp(6_000)).unwrap();
    assert_eq!(current(), "3");
}

/// A fact has one row for each instant. A release that was observed in the very
/// millisecond of a correction takes that place, and the correction moves on.
#[test]
fn a_correction_makes_room_for_a_change_in_its_millisecond() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let store = open(&path);
    let base = rows(&[
        (
            "observation",
            json!({"id":1,"source":"models.dev","observed_at_ms":1_000,"outcome":"changed"}),
        ),
        (
            "era",
            json!({"id":1,"source":"models.dev","provider_id":"p","model_id":"m",
                "fact_key":"limit.context","value_json":"1","boundary_at_ms":1_000,"boundary_kind":"seed"}),
        ),
    ]);
    store
        .apply_store_releases(Some(&base), &[arrival(1, &[]), change(2)])
        .unwrap();
    let source = SourceId::ModelsDev;
    for (reason, now) in [("first", 5_000), ("second", 5_001)] {
        let fields = [FieldId::Limit {
            limit: LimitId::Context,
        }];
        let (from, until, now) = (Timestamp(1_000), Timestamp(2_001), Timestamp(now));
        let plan = plan_correction(&store, source, "p", "m", &fields, from, until, reason, now);
        apply_correction(&store, source, &plan.unwrap().unwrap(), now).unwrap();
    }
    let fact = FactKey::limit("context");
    let recorded = |at: i64| {
        let era = store.recorded_value_at(source, "p", "m", &fact, Timestamp(at));
        era.unwrap().unwrap().value_json
    };

    // The second release needs the place that a correction has just moved to.
    for (release, at) in [(3, 5_000), (4, 5_001)] {
        let change = change_at(release, at);
        store.apply_store_releases(None, &[change]).unwrap();
        let value = release.to_string();
        assert_eq!((recorded(at), recorded(9_000)), (value.clone(), value));
        let inside = store.value_at(source, "p", "m", &fact, Timestamp(1_500));
        let PointInTime::Corrected { corrections } = inside.unwrap() else {
            panic!("the corrected window is still withheld");
        };
        assert_eq!(corrections.len(), 2);
        let base = SignedRows {
            observation_artifact_event: 0,
            ..BASE
        };
        store.signed_fingerprint(base).unwrap().unwrap();
    }
    assert_eq!(corrected_value(&path, 5_002), "4");
    assert_eq!(corrected_value(&path, 5_003), "4");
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
