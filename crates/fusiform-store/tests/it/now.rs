//! "Now" is the clock, or the newest signed change if the clock is behind it.
//! Tests can't set the clock, so the releases here come from its future.

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{FieldId, LimitId, SourceId, Timestamp};
use fusiform_store::{
    correct::{apply_correction, plan_correction},
    serve::{CatalogQuery, NEWEST_SIGNED_CHANGE_SQL},
    signed_tables, CatalogStore, EffortGradeEra, FactKey, ImportedTables, ReleaseArrival,
    StoreRelease, WorkloadEffortEra,
};
use serde_json::{json, Value};

const SOURCE: SourceId = SourceId::ModelsDev;
const DAY: i64 = 86_400_000;

fn clock() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.unwrap().as_millis() as i64
}

fn open(dir: &tempfile::TempDir) -> CatalogStore {
    CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().into(),
        },
    })
    .unwrap()
}

fn rows(tables: &[(&str, &[Value])]) -> ImportedTables {
    let row = |row: &Value| row.as_object().unwrap().clone();
    tables
        .iter()
        .map(|(table, rows)| ((*table).into(), rows.iter().map(row).collect()))
        .collect()
}

fn era(fact: &str, value: Value, at: i64) -> Value {
    json!({"source":"models.dev","provider_id":"p","model_id":"m","fact_key":fact,
        "value_json":value.to_string(),"boundary_at_ms":at,"boundary_kind":"asserted"})
}

fn observation(id: u64, at: i64) -> Value {
    json!({"id":id,"source":"models.dev","observed_at_ms":at,"outcome":"changed"})
}

/// `applied_at_ms` is this computer's clock, which the release knows nothing about.
fn arrival(release: u64, at: i64, tables: &[(&str, &[Value])]) -> ReleaseArrival {
    ReleaseArrival {
        published_at_ms: at,
        release: StoreRelease {
            release,
            state_hash: "a".repeat(64),
            curation_hash: "b".repeat(64),
            applied_at_ms: clock(),
        },
        rows: rows(tables),
        upstream: None,
    }
}

/// One model whose facts all began in a release two days ahead of the clock. Its
/// limit rises a day after that.
fn ahead(dir: &tempfile::TempDir) -> (CatalogStore, i64) {
    let store = open(dir);
    let at = clock() + 2 * DAY;
    let eras = [
        era("existence", json!("present"), at),
        era("rate.input", json!({"state":"stated_zero"}), at),
        era("limit.context", json!(1), 1_000),
        era("limit.context", json!(2), at),
        era("limit.context", json!(3), at + DAY),
    ];
    store
        .apply_store_releases(
            Some(&ImportedTables::new()),
            &[arrival(
                1,
                at,
                &[("observation", &[observation(1, at)]), ("era", &eras)],
            )],
        )
        .unwrap();
    (store, at)
}

#[test]
fn a_clock_that_is_behind_reads_as_of_the_newest_signed_change() {
    let dir = tempfile::tempdir().unwrap();
    let (store, at) = ahead(&dir);
    let limit = FactKey::limit("context");

    let all = store.read_catalog(&CatalogQuery::current(SOURCE)).unwrap();
    assert_eq!(all.resolved_at, Timestamp(at));
    assert_eq!(all.models[0].facts[&limit], "2", "not the later limit");
    let (model, _) = store.read_model(SOURCE, "p", "m", None).unwrap();
    assert_eq!(model.unwrap().facts[&limit], "2");
    assert_eq!(store.catalog_counts(SOURCE, None).unwrap(), (1, 1));
    let counts = store.catalog_aggregates(SOURCE).unwrap();
    assert_eq!((counts.model_count, counts.models_priced), (1, 1));

    // A date is a date, also the clock's own.
    let query = CatalogQuery::at(SOURCE, Timestamp(clock()));
    assert_eq!(store.read_catalog(&query).unwrap().model_count(), 0);
    // A clock that is right again counts.
    assert_eq!(store.read_instant(at + 1).unwrap(), Timestamp(at + 1));
}

/// Curation has its publication's date, and a release can bring nothing else. A plan
/// price has the vendor's date, which can be later.
#[test]
fn a_release_of_curation_alone_moves_now() {
    let dir = tempfile::tempdir().unwrap();
    let (store, at) = ahead(&dir);
    let mark = json!({"model":"p/m","decommissioned":1,"marked_by":"operator","reason":"r",
        "recorded_at_ms":at + 5});
    let price = json!({"provider_id":"p","tier":"t","minor_units":2000,"exponent":2,
        "currency":"USD","period":"month","boundary_kind":"asserted",
        "boundary_at_ms":at + DAY,"established_by":"e","established_at_ms":at,
        "review_by_ms":at + DAY,"source_ref":"https://example.test"});
    let curation: [(&str, &[Value]); 2] =
        [("model_mark_era", &[mark]), ("plan_price_era", &[price])];
    store
        .apply_store_releases(None, &[arrival(2, at + 5, &curation)])
        .unwrap();
    assert_eq!(store.read_instant(0).unwrap(), Timestamp(at + 5));
}

/// A clock that once ran ahead gave its time to a person's own judgments and
/// corrections. They must not hold "now" there.
#[test]
fn rows_of_this_computer_do_not_move_now() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let far = clock() + 400 * DAY;
    // Without a release, nothing here is signed.
    assert_eq!(store.newest_signed_change().unwrap(), None);
    let eras = [era("existence", json!("present"), 1_000)];
    store
        .apply_store_releases(
            Some(&ImportedTables::new()),
            &[arrival(
                1,
                1_000,
                &[("observation", &[observation(1, 1_000)]), ("era", &eras)],
            )],
        )
        .unwrap();

    let grade = fusiform_store::QualityGrade::Chat {
        elo: 1.into(),
        eq: 1.into(),
    };
    store
        .append_override_grade("p/m", None, Some(&grade), "r", far, None)
        .unwrap();
    store
        .append_override_mark("p/m", Some(true), "r", far)
        .unwrap();
    store
        .append_override_effort(&EffortGradeEra {
            model: "p/m".into(),
            effort: "low".into(),
            elo: Some(1.into()),
            eq: Some(1.into()),
            reason: "r".into(),
            recorded_at_ms: far,
        })
        .unwrap();
    store
        .append_override_workload(&WorkloadEffortEra {
            model: "p/m".into(),
            workload: "code".into(),
            effort_default: None,
            effort_minimum: None,
            excluded: true,
            reason: "r".into(),
            recorded_at_ms: far,
        })
        .unwrap();
    store
        .mark_observation_artifact(1, "r", Timestamp(far))
        .unwrap();
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.execute(
        "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
         boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, \
         correction_reason) VALUES ('models.dev', 'p', 'm', 'existence', '\"present\"', ?1, \
         'corrected', '[]', 1, 2, 'r')",
        [far],
    )
    .unwrap();
    db.execute(
        "INSERT INTO observation (source, observed_at_ms, outcome, failure_class) \
         VALUES ('models.dev', ?1, 'failed', 'network')",
        [far],
    )
    .unwrap();

    let signed = store.newest_signed_change().unwrap();
    assert_eq!(signed, Some(Timestamp(1_000)));
    let now = clock();
    assert_eq!(store.read_instant(now).unwrap(), Timestamp(now));
}

#[test]
fn every_signed_table_dates_now_or_is_left_out_for_a_reason() {
    let left_out = [
        ("era", "an observation has the same date"),
        ("observation_artifact_event", "it only comes with the base"),
        ("plan_price_era", "a vendor's date can be in the future"),
        ("store_release", "it has this computer's time"),
    ];
    for table in signed_tables() {
        let is_read = NEWEST_SIGNED_CHANGE_SQL.contains(&format!("FROM {table} "));
        let is_left_out = left_out.iter().any(|(name, _)| *name == table);
        assert!(is_read != is_left_out, "{table}");
    }
}

/// "Now" is the very instant of the signed change then, and a fact has one row for
/// each instant.
#[test]
fn a_correction_by_a_clock_that_is_behind_follows_the_value_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let (store, at) = ahead(&dir);
    let fields = [FieldId::Limit {
        limit: LimitId::Context,
    }];
    let fact = FactKey::limit("context");
    for (reason, free) in [("first", at + 1), ("second", at + 2)] {
        let now = store.read_instant(clock()).unwrap();
        let (from, until) = (Timestamp(1_000), Timestamp(2_000));
        let plan = plan_correction(&store, SOURCE, "p", "m", &fields, from, until, reason, now);
        let plan = plan.unwrap().unwrap();
        assert_eq!(plan.rows[0].value_json, "2");
        apply_correction(&store, SOURCE, &plan, now).unwrap();
        let history = store.fact_history(SOURCE, "p", "m", &fact).unwrap();
        let written = history.iter().rfind(|row| row.boundary_kind == "corrected");
        assert_eq!(written.unwrap().boundary_at, Timestamp(free));
    }
}
