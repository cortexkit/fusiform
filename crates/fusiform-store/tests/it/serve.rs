//! The read surface, against a real store.
//!
//! The cases here are the ones where a plausible implementation gives a
//! confidently wrong answer rather than an error: a point-in-time read that
//! silently returns current values, a retired model that keeps its last price
//! forever, a filtered read that makes every model look retired.

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::normalize::normalize_models_dev;
use fusiform_core::{BoundaryKind, ObservationOutcome, SourceId, Timestamp};
use fusiform_store::ingest::plan_ingest;
use fusiform_store::serve::{
    CatalogQuery, CATALOG_SCAN_ORDER, CATALOG_SCAN_SQL, POINT_IN_TIME_SQL, RECENT_OBSERVATIONS_SQL,
};
use fusiform_store::{CatalogStore, FactKey, NewObservation};

const FIXTURE: &str = include_str!("../../../fusiform-core/fixtures/models-dev-excerpt.json");

struct Fixture {
    store: CatalogStore,
    dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".to_string(),
        storage_namespace: "default".to_string(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_string_lossy().to_string(),
        },
    })
    .unwrap();
    Fixture { store, dir }
}

fn observe(f: &Fixture, at: i64) -> i64 {
    f.store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(at),
            outcome: ObservationOutcome::Unchanged,
            normalized_hash: Some("h".to_string()),
            raw_hash: None,
            etag: None,
            duration_ms: None,
            detail: None,
        })
        .unwrap()
}

/// Seed the store from the fixture, then apply a mutated document as a change.
fn seed(f: &Fixture, at: i64) {
    let catalog = normalize_models_dev(FIXTURE.as_bytes()).unwrap().catalog;
    let plan = plan_ingest(&f.store, &catalog, Timestamp(at), BoundaryKind::Seed, None).unwrap();
    f.store.append_eras(&plan.eras).unwrap();
}

fn apply(f: &Fixture, doc: &serde_json::Value, at: i64) {
    let bytes = serde_json::to_vec(doc).unwrap();
    let catalog = normalize_models_dev(&bytes).unwrap().catalog;
    let obs = observe(f, at - 500);
    let plan = plan_ingest(
        &f.store,
        &catalog,
        Timestamp(at),
        BoundaryKind::Observed,
        Some(obs),
    )
    .unwrap();
    f.store.append_eras(&plan.eras).unwrap();
}

fn doc() -> serde_json::Value {
    serde_json::from_str(FIXTURE).unwrap()
}

fn set_rate(doc: &mut serde_json::Value, provider: &str, model: &str, key: &str, value: f64) {
    doc.get_mut(provider)
        .and_then(|p| p.get_mut("models"))
        .and_then(|m| m.get_mut(model))
        .and_then(|m| m.get_mut("cost"))
        .and_then(|c| c.get_mut("text"))
        .and_then(|c| c.get_mut(key))
        .and_then(|c| c.as_object_mut())
        .expect("the fixture must carry this model's text rate")
        .insert("price".to_string(), serde_json::json!(value));
}

/// A point-in-time read returns what the catalog said THEN, not now.
///
/// The failure this guards is a read that resolves each fact's latest boundary
/// overall and then discards anything after the instant — which returns nothing
/// for every fact that has since moved, while looking correct for facts that
/// have not.
#[test]
fn a_point_in_time_read_returns_the_value_in_force_then() {
    let f = fixture();
    seed(&f, 1_000);
    observe(&f, 2_000);

    let mut d = doc();
    set_rate(&mut d, "anthropic", "claude-sonnet-4-5", "input", 9.0);
    apply(&f, &d, 3_000);

    let key = FactKey::rate(fusiform_core::TokenClass::Input);

    // Before the change: the seeded rate.
    let then = f
        .store
        .read_model(
            SourceId::ModelsDev,
            "anthropic",
            "claude-sonnet-4-5",
            Some(Timestamp(2_500)),
        )
        .unwrap()
        .0
        .expect("the model existed then");
    let value = then.facts.get(&key).expect("the rate was in force then");
    assert!(
        value.contains("3000000000"),
        "expected the seeded $3.00 rate, got {value}"
    );

    // After: the new one.
    let now = f
        .store
        .read_model(
            SourceId::ModelsDev,
            "anthropic",
            "claude-sonnet-4-5",
            Some(Timestamp(9_000)),
        )
        .unwrap()
        .0
        .unwrap();
    let value = now.facts.get(&key).unwrap();
    assert!(
        value.contains("9000000000"),
        "expected the repriced $9.00 rate, got {value}"
    );

    // And every OTHER fact still resolves at the earlier instant, rather than
    // vanishing because its own latest boundary is now later.
    assert!(
        then.facts.len() > 5,
        "a point-in-time read must return the model's whole fact set, got {}",
        then.facts.len()
    );
    assert_eq!(
        then.facts.len(),
        now.facts.len(),
        "the same facts exist at both instants; only a value moved"
    );
}

/// Facts that moved at different times resolve independently.
///
/// The case a single "snapshot id" design gets wrong: a model repriced at one
/// instant and re-limited at another has two different answers at any instant
/// between, and both must be correct in one read.
#[test]
fn facts_that_moved_at_different_times_resolve_independently() {
    let f = fixture();
    seed(&f, 1_000);
    observe(&f, 2_000);

    let mut d = doc();
    set_rate(&mut d, "anthropic", "claude-sonnet-4-5", "input", 9.0);
    apply(&f, &d, 3_000);

    // A second change, later, to a different fact.
    d.get_mut("anthropic")
        .and_then(|p| p.get_mut("models"))
        .and_then(|m| m.get_mut("claude-sonnet-4-5"))
        .and_then(|m| m.get_mut("limit"))
        .and_then(|l| l.as_object_mut())
        .unwrap()
        .insert("output".to_string(), serde_json::json!(128_000));
    apply(&f, &d, 5_000);

    let between = f
        .store
        .read_model(
            SourceId::ModelsDev,
            "anthropic",
            "claude-sonnet-4-5",
            Some(Timestamp(4_000)),
        )
        .unwrap()
        .0
        .unwrap();

    // The rate has moved by now; the limit has not.
    assert!(between
        .facts
        .get(&FactKey::rate(fusiform_core::TokenClass::Input))
        .unwrap()
        .contains("9000000000"));
    assert_eq!(
        between.facts.get(&FactKey::limit("output")).unwrap(),
        "64000",
        "the limit had not moved yet at this instant"
    );
}

/// A retired model is excluded by default and available on request.
#[test]
fn a_retired_model_is_excluded_by_default() {
    let f = fixture();
    seed(&f, 1_000);
    observe(&f, 2_000);

    // Remove a model from the document: the upstream stopped describing it.
    let mut d = doc();
    d.get_mut("anthropic")
        .and_then(|p| p.get_mut("models"))
        .and_then(|m| m.as_object_mut())
        .unwrap()
        .remove("claude-sonnet-4-5");
    apply(&f, &d, 3_000);

    let present = f
        .store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev))
        .unwrap();
    assert!(
        !present
            .models
            .iter()
            .any(|m| m.model_id == "claude-sonnet-4-5"),
        "a retired model is not part of what models exist"
    );

    let all = f
        .store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev).including_retired())
        .unwrap();
    let retired = all
        .models
        .iter()
        .find(|m| m.model_id == "claude-sonnet-4-5")
        .expect("an audit read must still find it");
    assert!(!retired.is_present());
    assert_eq!(
        retired.facts.get(&FactKey::existence()).unwrap(),
        "\"absent\""
    );

    // And it was present before the withdrawal, so the tombstone has a boundary
    // rather than the model having simply never existed.
    let earlier = f
        .store
        .read_catalog(&CatalogQuery::at(SourceId::ModelsDev, Timestamp(2_500)))
        .unwrap();
    assert!(earlier
        .models
        .iter()
        .any(|m| m.model_id == "claude-sonnet-4-5"));
}

/// A model with facts but no existence fact is not present.
///
/// The store cannot produce this state through its own ingest — the planner
/// always writes existence — so the row is inserted directly. That is the
/// point: the read layer must not assume its input came from its own writer,
/// because the state it is being asked about is one where something ELSE went
/// wrong. A partial write, a truncated restore, a future migration that adds a
/// fact kind and backfills incompletely.
///
/// Defaulting to present would make such a model look real, and it would carry
/// whatever rates it happened to have. Defaulting to absent hides it, which is
/// the survivable direction: a consumer that cannot see a model asks about it,
/// while a consumer that prices against a phantom does not.
#[test]
fn a_model_with_no_existence_fact_is_not_present() {
    let f = fixture();
    seed(&f, 1_000);
    let path = f.dir.path().join("store.db");
    drop(f.store);

    // A model carrying a rate and nothing else: no existence era at all.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO era \
         (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, boundary_kind) \
         VALUES ('models.dev', 'ghost', 'phantom-1', 'rate.input', \
                 '{\"state\":\"priced\",\"units\":1000000000}', 1000, 'seed')",
        [],
    )
    .unwrap();
    drop(conn);

    let store = CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".to_string(),
        storage_namespace: "default".to_string(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: path.to_string_lossy().to_string(),
        },
    })
    .unwrap();

    // The row exists — so this test is not passing because the insert failed.
    let all = store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev).including_retired())
        .unwrap();
    let ghost = all
        .models
        .iter()
        .find(|m| m.model_id == "phantom-1")
        .expect("the inserted row must be readable");
    assert!(ghost
        .facts
        .contains_key(&FactKey::rate(fusiform_core::TokenClass::Input)));
    assert!(
        !ghost.facts.contains_key(&FactKey::existence()),
        "this test requires a model with no existence fact"
    );

    // And it is not present, so a default read never returns it.
    assert!(!ghost.is_present());
    let present = store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev))
        .unwrap();
    assert!(
        !present.models.iter().any(|m| m.model_id == "phantom-1"),
        "a model with no existence fact must not appear in the catalog"
    );
}

/// A withdrawn rate stops being current instead of persisting forever.
#[test]
fn a_withdrawn_rate_does_not_stay_current() {
    let f = fixture();
    seed(&f, 1_000);
    observe(&f, 2_000);

    // The model stays; its cache_read rate stops being published.
    let mut d = doc();
    d.get_mut("anthropic")
        .and_then(|p| p.get_mut("models"))
        .and_then(|m| m.get_mut("claude-sonnet-4-5"))
        .and_then(|m| m.get_mut("cost"))
        .and_then(|c| c.pointer_mut("/text/input/cache"))
        .and_then(|c| c.as_object_mut())
        .unwrap()
        .remove("read")
        .expect("the fixture has a cache-read price to withdraw");
    apply(&f, &d, 3_000);

    let key = FactKey::rate(fusiform_core::TokenClass::CacheRead);
    let now = f
        .store
        .read_model(SourceId::ModelsDev, "anthropic", "claude-sonnet-4-5", None)
        .unwrap()
        .0
        .unwrap();

    let value = now.facts.get(&key).expect("the fact still has an era");
    assert!(
        value.contains("missing_rate"),
        "a withdrawn rate must become explicitly unpriced, got {value}"
    );
    assert!(
        !value.contains("300000000"),
        "the last published rate must not still be current"
    );
}

/// A filtered read still decides presence on the full fact set.
///
/// Filtering before the presence check would drop the existence fact for a
/// rates-only read and make every model look retired — returning an empty
/// catalog that looks like a legitimate answer.
#[test]
fn a_filtered_read_does_not_make_every_model_look_retired() {
    let f = fixture();
    seed(&f, 1_000);

    let rates_only = f
        .store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev).with_prefixes(&["rate."]))
        .unwrap();

    assert!(
        rates_only.model_count() > 5,
        "a rates-only read must still return models, got {}",
        rates_only.model_count()
    );
    for model in &rates_only.models {
        for key in model.facts.keys() {
            assert!(
                key.as_str().starts_with("rate."),
                "the filter must exclude {}",
                key.as_str()
            );
        }
    }

    // And the filter genuinely narrows: the unfiltered read carries more.
    let all = f
        .store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev))
        .unwrap();
    assert!(
        all.fact_count() > rates_only.fact_count(),
        "the filter must remove facts, {} vs {}",
        all.fact_count(),
        rates_only.fact_count()
    );
}

/// A model with no facts in the requested plane is omitted, not returned empty.
#[test]
fn a_model_outside_the_requested_plane_is_omitted() {
    let f = fixture();
    seed(&f, 1_000);

    // The fixture carries a model with no cost object at all.
    let rates_only = f
        .store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev).with_prefixes(&["rate."]))
        .unwrap();

    assert!(
        !rates_only
            .models
            .iter()
            .any(|m| m.model_id.contains("command-r-plus")),
        "a model with no rates must not appear in a rates-only read as an empty entry"
    );
    // It does exist in the full read, so its absence above is the filter's
    // doing rather than the model being missing.
    let all = f
        .store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev))
        .unwrap();
    assert!(all
        .models
        .iter()
        .any(|m| m.model_id.contains("command-r-plus")));
}

/// A read for "now" records the instant it resolved at.
#[test]
fn a_read_records_the_instant_it_resolved_at() {
    let f = fixture();
    seed(&f, 1_000);

    let snapshot = f
        .store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev))
        .unwrap();

    // A real wall-clock instant, so the same snapshot is re-askable.
    assert!(
        snapshot.resolved_at.0 > 1_700_000_000_000,
        "resolved_at must be a real instant, got {}",
        snapshot.resolved_at.0
    );

    let again = f
        .store
        .read_catalog(&CatalogQuery::at(SourceId::ModelsDev, snapshot.resolved_at))
        .unwrap();
    assert_eq!(
        snapshot.models, again.models,
        "re-asking for the recorded instant must return the same snapshot"
    );
}

/// The poll-composition query behind `catalog.status` runs no subquery per row.
///
/// SQLite re-runs a correlated subquery for every outer row, so a per-era
/// subquery makes the count quadratic in a poll's size. That shipped twice: a
/// per-era `NOT EXISTS`, then a correlated `IN (...)`. Both took over 13 s on a
/// real 17,610-era poll, timing out every status read. Asserted on the plan
/// rather than wall clock, because the plan is deterministic and the cost only
/// shows on a large poll. The control proves the check can see a correlated
/// subquery when one is present.
#[test]
fn the_poll_composition_query_has_no_correlated_subquery() {
    let f = fixture();
    seed(&f, 1_000);
    let path = f.dir.path().join("store.db");
    drop(f.store);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let plan = |sql: &str| -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(rusqlite::params!["models.dev", 10i64], |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join(" | ")
    };

    // Control: the form that shipped in the first fix, correlated on the outer
    // poll. The planner reports it, so the check below can see one.
    let correlated = plan(
        "SELECT o.id, (SELECT COUNT(*) FROM era e WHERE e.observation_id = o.id \
           AND (e.provider_id, e.model_id) IN (SELECT x.provider_id, x.model_id \
           FROM era x WHERE x.observation_id = o.id AND x.fact_key = 'existence')) \
         FROM observation o WHERE o.source = ?1 LIMIT ?2",
    );
    assert!(
        correlated.contains("CORRELATED"),
        "control: the planner must report a correlated subquery here: {correlated}"
    );

    let shipped = plan(RECENT_OBSERVATIONS_SQL);
    assert!(
        !shipped.contains("CORRELATED"),
        "the poll-composition query runs a subquery per row, which is quadratic \
         in a poll's size: {shipped}"
    );
}

/// The point-in-time query resolves each fact's maximum from the index.
///
/// Asserted on the plan rather than on wall clock: the timing is dominated by
/// machine noise, while the plan is deterministic. The failure this guards is
/// not a slow query but an unusable one — the same read written so SQLite
/// cannot use the covering index did not finish in 300 seconds on 126k rows.
#[test]
fn the_point_in_time_query_seeks_rather_than_scans() {
    let f = fixture();
    seed(&f, 1_000);
    let path = f.dir.path().join("store.db");
    drop(f.store);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {POINT_IN_TIME_SQL}"))
        .unwrap();
    let steps: Vec<String> = stmt
        .query_map(rusqlite::params!["models.dev", 9_999i64], |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let plan_text = steps.join(" | ");
    eprintln!("query plan: {plan_text}");

    // The correlated subquery must SEEK on the full fact key. Naming an index
    // is not enough — SQLite will scan an index end to end — so the assertion
    // is on the constraint list the planner resolved. `fact_key=?` is the last
    // of the four key columns: present means the whole key was usable.
    assert!(
        plan_text.contains("fact_key=?"),
        "the per-fact MAX cannot seek on the full key, so it scans: {plan_text}"
    );

    // The outer query must not scan the table either. The alias is `e`, so the
    // string is `SCAN e` — a sibling test once checked for `SCAN era`, which
    // the plan never contains, and passed unconditionally.
    assert!(
        !plan_text.contains("SCAN e"),
        "the point-in-time read is scanning the era table: {plan_text}"
    );
}

/// The bulk read takes the first row of each fact as the one in force, so it
/// needs the rows newest first. The index holds them in that order; sorting a
/// whole catalog instead would cost more than the read.
#[test]
fn the_bulk_read_takes_its_order_from_the_index() {
    let f = fixture();
    seed(&f, 1_000);
    let conn = rusqlite::Connection::open(f.dir.path().join("store.db")).unwrap();
    for range in ["", " AND e.provider_id > 'a' AND e.provider_id <= 'b'"] {
        let steps: Vec<String> = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {CATALOG_SCAN_SQL}{range} AND \
                 (e.fact_key >= 'rate.' AND e.fact_key < 'rate/' OR e.fact_key = 'existence') \
                 {CATALOG_SCAN_ORDER}"
            ))
            .unwrap()
            .query_map(rusqlite::params!["models.dev", 9_999i64], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!(steps[0].starts_with("SEARCH e USING INDEX"), "{steps:?}");
        assert_eq!(
            steps[0].contains("provider_id>? AND provider_id<?"),
            !range.is_empty(),
            "{steps:?}"
        );
    }
}

/// The priced count against a real store, when one is available.
///
/// Runs only with FUSIFORM_LIVE_STORE pointing at a copy of a production
/// database. The fixture proves the counting rule; this proves the rule
/// produces the number a live catalog actually has, which is the part a
/// synthetic fixture cannot establish.
#[test]
fn priced_count_matches_a_real_catalog() {
    let Ok(path) = std::env::var("FUSIFORM_LIVE_STORE") else {
        return;
    };
    let store = CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".to_string(),
        storage_namespace: "default".to_string(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite { path },
    })
    .unwrap();

    let snap = store
        .read_catalog(&CatalogQuery::current(SourceId::ModelsDev))
        .unwrap();
    let priced = snap.priced_model_count();
    let total = snap.model_count();
    eprintln!(
        "live catalog: {total} models, {priced} priced, {} with no rate",
        total - priced
    );
    assert!(
        priced > 0 && priced < total,
        "a real catalog has both kinds"
    );
}

/// A read at exactly a boundary instant returns the era that STARTS there.
///
/// The interval is closed on the left: an era's `boundary_at` is the first
/// instant its value is in force, so `at == boundary_at` must return the new
/// value, not the one it replaced.
///
/// Untested until now, and both mutations that flip it survived the suite. The
/// failure is quiet in the worst way: `boundary_at_ms < ?` instead of `<=`
/// returns the PREVIOUS era's value at exactly that instant — a stale answer,
/// confidently, for the one instant an auditor asking "what changed at T" is
/// most likely to name.
///
/// A boundary instant is not an obscure input. Every era boundary is an
/// observation instant fusiform recorded and reports in `catalog.history`, so
/// it is precisely the timestamp someone copies out of a history line and pastes
/// into a point-in-time query.
#[test]
fn a_read_at_a_boundary_instant_returns_the_new_value() {
    let f = fixture();
    seed(&f, 1_000);
    observe(&f, 2_000);

    let mut d = doc();
    set_rate(&mut d, "anthropic", "claude-sonnet-4-5", "input", 9.0);
    apply(&f, &d, 3_000);

    let key = FactKey::rate(fusiform_core::TokenClass::Input);
    let rate_at = |at: i64| -> String {
        f.store
            .read_model(
                SourceId::ModelsDev,
                "anthropic",
                "claude-sonnet-4-5",
                Some(Timestamp(at)),
            )
            .unwrap()
            .0
            .expect("the model exists")
            .facts
            .get(&key)
            .expect("the rate is in force")
            .clone()
    };

    // One millisecond before the boundary: the old value.
    assert!(
        rate_at(2_999).contains("3000000000"),
        "before the boundary the seeded rate is in force, got {}",
        rate_at(2_999)
    );

    // AT the boundary: the new value. This is the assertion the mutations
    // survive without.
    assert!(
        rate_at(3_000).contains("9000000000"),
        "at the boundary instant the NEW value is in force, got {}",
        rate_at(3_000)
    );

    // The bulk read must agree with the single-model read at that instant:
    // two surfaces resolving the same fact, and a consumer may use either.
    let snapshot = f
        .store
        .read_catalog(&CatalogQuery::at(SourceId::ModelsDev, Timestamp(3_000)))
        .unwrap();
    let bulk = snapshot
        .models
        .iter()
        .find(|m| m.model_id == "claude-sonnet-4-5")
        .expect("the model is in the catalog")
        .facts
        .get(&key)
        .expect("the rate is in force");
    assert_eq!(
        *bulk,
        rate_at(3_000),
        "the bulk and single-model reads must agree at a boundary instant"
    );
}

#[test]
fn sql_catalog_counts_match_snapshot_with_withholding_and_withdrawal() {
    use fusiform_core::Correction;
    use fusiform_store::NewEra;

    let f = fixture();
    let row = |model: &str, key: &str, value: &str, at, kind| NewEra {
        source: SourceId::ModelsDev,
        provider_id: "counts".into(),
        model_id: model.into(),
        fact_key: FactKey::from_stored(key.into()),
        value_json: value.into(),
        boundary_at: Timestamp(at),
        boundary_kind: kind,
        observation_id: None,
    };
    let mut rows = Vec::new();
    for model in [
        "bad-existence",
        "withdrawn",
        "zero",
        "unpriced",
        "bad-rate",
        "withdrawn-rate",
        "partial",
    ] {
        rows.push(row(
            model,
            "existence",
            "\"present\"",
            1_000,
            BoundaryKind::Seed,
        ));
        if model != "unpriced" {
            rows.push(row(
                model,
                "rate.input",
                "{\"state\":\"stated_zero\"}",
                1_000,
                BoundaryKind::Seed,
            ));
        }
    }
    rows.push(row(
        "partial",
        "rate.output",
        "{\"state\":\"stated_zero\"}",
        1_000,
        BoundaryKind::Seed,
    ));
    rows.push(row(
        "withdrawn",
        "existence",
        "\"retired\"",
        1_400,
        BoundaryKind::Asserted,
    ));
    rows.push(row(
        "withdrawn-rate",
        "rate.input",
        "{\"state\":\"unpriced\",\"reason\":\"missing_rate\"}",
        1_400,
        BoundaryKind::Asserted,
    ));
    for (model, key) in [
        ("bad-existence", "existence"),
        ("bad-rate", "rate.input"),
        ("partial", "rate.input"),
    ] {
        rows.push(row(
            model,
            key,
            "null",
            3_000,
            BoundaryKind::Corrected(Correction {
                fields: vec![if key == "existence" {
                    fusiform_core::FieldId::Existence
                } else {
                    fusiform_core::FieldId::Rate {
                        class: fusiform_core::TokenClass::Input,
                    }
                }],
                affected_from: Timestamp(1_200),
                affected_until: Timestamp(2_000),
                reason: "invalid recorded fact".into(),
            }),
        ));
    }
    f.store.append_eras(&rows).unwrap();
    let at = Timestamp(1_500);
    let snapshot = f
        .store
        .read_catalog(&CatalogQuery::at(SourceId::ModelsDev, at))
        .unwrap();
    assert_eq!(
        (snapshot.model_count(), snapshot.priced_model_count()),
        (5, 2)
    );
    for provider in ["counts", "missing"] {
        let scoped = f
            .store
            .read_catalog_for_provider(&CatalogQuery::at(SourceId::ModelsDev, at), Some(provider))
            .unwrap();
        assert_eq!(
            scoped.models,
            snapshot
                .models
                .iter()
                .filter(|m| m.provider_id == provider)
                .cloned()
                .collect::<Vec<_>>()
        );
        assert_eq!(scoped.withheld, snapshot.withheld);
        assert_eq!(scoped.uncertain, snapshot.uncertain);
    }
    for at in [1_000, 1_200, 1_500, 2_000, 2_001, 3_000] {
        let snapshot = f
            .store
            .read_catalog(&CatalogQuery::at(SourceId::ModelsDev, Timestamp(at)))
            .unwrap();
        assert_eq!(
            f.store
                .catalog_counts(SourceId::ModelsDev, Some(Timestamp(at)))
                .unwrap(),
            (snapshot.model_count(), snapshot.priced_model_count()),
            "at {at}"
        );
    }
}

#[test]
fn counts_distinguish_never_priced_withdrawn_and_stated_zero() {
    use fusiform_store::NewEra;

    let f = fixture();
    let source = SourceId::ModelsDev;
    let row = |model: &str, key: &str, value: &str, at| NewEra {
        source,
        provider_id: "counts".into(),
        model_id: model.into(),
        fact_key: FactKey::from_stored(key.into()),
        value_json: value.into(),
        boundary_at: Timestamp(at),
        boundary_kind: BoundaryKind::Asserted,
        observation_id: None,
    };
    f.store
        .append_eras(&[
            row("never", "existence", "\"present\"", 1_000),
            row("withdrawn", "existence", "\"present\"", 1_000),
            row("zero", "existence", "\"present\"", 1_000),
            row(
                "withdrawn",
                "rate.input",
                r#"{"state":"priced","units":1,"exponent":9,"currency":"USD"}"#,
                1_000,
            ),
            row("zero", "rate.input", r#"{"state":"stated_zero"}"#, 1_000),
            row(
                "withdrawn",
                "rate.input",
                r#"{"state":"unpriced","reason":"missing_rate"}"#,
                2_000,
            ),
        ])
        .unwrap();
    for (at, priced) in [(1_999, 2), (2_000, 1)] {
        let at = Timestamp(at);
        assert_eq!(
            f.store.catalog_counts(source, Some(at)).unwrap(),
            (3, priced)
        );
        assert_eq!(
            f.store
                .read_catalog(&CatalogQuery::at(source, at))
                .unwrap()
                .priced_model_count(),
            priced
        );
    }
}

/// The fact filter runs inside the SQL query. It must return exactly what the
/// unfiltered read returns once the unwanted facts are taken out, and must not
/// hide a correction on a fact the caller did not ask for.
#[test]
fn a_filtered_read_equals_the_whole_read_without_the_other_facts() {
    let f = fixture();
    seed(&f, 1_000);
    let mut d = doc();
    d["anthropic"]["models"]
        .as_object_mut()
        .unwrap()
        .remove("claude-sonnet-4-5");
    apply(&f, &d, 3_000);

    let compare = |whole: CatalogQuery| {
        let all = f.store.read_catalog(&whole).unwrap();
        for prefixes in [
            &["rate."][..],
            &["rate.input", "rate.", "rate.output"],
            &["limit.context"],
            &["limit.", "exist", "model.family"],
            &["existence"],
            &["", "rate."],
            &["rate/", "ratf", "\u{10FFFF}"],
            &[],
        ] {
            let read = f
                .store
                .read_catalog(&whole.clone().with_prefixes(prefixes))
                .unwrap();
            let mut expected = all.models.clone();
            for model in &mut expected {
                model
                    .facts
                    .retain(|key, _| prefixes.iter().any(|p| key.as_str().starts_with(p)));
            }
            expected.retain(|model| !model.facts.is_empty());
            assert_eq!(read.models, expected, "{prefixes:?}");
            assert_eq!(read.withheld, all.withheld, "{prefixes:?}");
            assert_eq!(read.uncertain, all.uncertain, "{prefixes:?}");
        }
        all
    };
    let current = CatalogQuery::current(SourceId::ModelsDev);
    compare(current.clone());
    compare(current.including_retired());
    // At this instant the withdrawal was already under way but not yet seen.
    let uncertain = compare(CatalogQuery::at(SourceId::ModelsDev, Timestamp(2_700)));
    assert!(!uncertain.uncertain.is_empty());

    let path = f.dir.path().join("store.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    let corrected = conn
        .execute(
            "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
             boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, correction_reason) \
             SELECT source, provider_id, model_id, fact_key, value_json, 5000, 'corrected', '[]', 1000, 2000, 'test' \
             FROM era WHERE fact_key = 'rate.input' LIMIT 1",
            [],
        )
        .unwrap();
    assert_eq!(corrected, 1);
    let withheld = compare(CatalogQuery::at(SourceId::ModelsDev, Timestamp(1_500)));
    assert_eq!(withheld.withheld.len(), 1);
}

#[test]
fn current_model_keys_reads_present_models_and_latest_canonical_ids() {
    use fusiform_store::serve::CurrentModelKey;
    use fusiform_store::NewEra;

    let f = fixture();
    let era = |provider: &str, model: &str, key: &str, value: String, at: i64| NewEra {
        source: SourceId::ModelsDev,
        provider_id: provider.to_string(),
        model_id: model.to_string(),
        fact_key: FactKey::from_stored(key.to_string()),
        value_json: value,
        boundary_at: Timestamp(at),
        boundary_kind: BoundaryKind::Seed,
        observation_id: None,
    };
    f.store
        .append_eras(&[
            era(
                "openai",
                "gpt-6.2-sol",
                "existence",
                "\"present\"".into(),
                1_000,
            ),
            era(
                "openai",
                "gpt-6.2-sol",
                "model.canonical_id",
                "\"openai/old\"".into(),
                1_000,
            ),
            era(
                "openai",
                "gpt-6.2-sol",
                "model.canonical_id",
                "\"openai/gpt-6.2-sol\"".into(),
                2_000,
            ),
            // A later era of an unrelated fact must not disturb resolution.
            era("openai", "gpt-6.2-sol", "rate.input", "1".into(), 3_000),
            era("openai", "gone", "existence", "\"present\"".into(), 1_000),
            era("openai", "gone", "existence", "\"absent\"".into(), 2_000),
            era(
                "anthropic",
                "claude-sonnet-5-6",
                "existence",
                "\"present\"".into(),
                1_000,
            ),
        ])
        .unwrap();

    assert_eq!(
        f.store
            .current_model_keys(SourceId::ModelsDev, None)
            .unwrap(),
        vec![
            CurrentModelKey {
                provider_id: "anthropic".into(),
                model_id: "claude-sonnet-5-6".into(),
                canonical_id: None,
            },
            CurrentModelKey {
                provider_id: "openai".into(),
                model_id: "gpt-6.2-sol".into(),
                canonical_id: Some("openai/gpt-6.2-sol".into()),
            },
        ]
    );
    assert_eq!(
        f.store
            .current_model_keys(SourceId::ModelsDev, Some("openai"))
            .unwrap(),
        vec![CurrentModelKey {
            provider_id: "openai".into(),
            model_id: "gpt-6.2-sol".into(),
            canonical_id: Some("openai/gpt-6.2-sol".into()),
        }]
    );
}
