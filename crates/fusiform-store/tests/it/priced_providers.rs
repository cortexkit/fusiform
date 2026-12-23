//! When each provider published a price above zero for a present model.

use std::sync::Arc;

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{BoundaryKind, FieldId, SourceId, Timestamp, TokenClass};
use fusiform_store::{CatalogStore, FactKey, NewEra, PricedSpan, PROVIDER_PRICES_SQL};

const PRICED: &str = r#"{"state":"priced","units":5,"exponent":9,"currency":"USD"}"#;
const ZERO: &str = r#"{"state":"stated_zero"}"#;
const PRESENT: &str = r#""present""#;
const ABSENT: &str = r#""absent""#;

fn store(dir: &tempfile::TempDir) -> CatalogStore {
    CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("store.db").to_str().unwrap().into(),
        },
    })
    .unwrap()
}

fn write(store: &CatalogStore, rows: &[(&str, &str, &str, &str, i64)]) {
    let eras: Vec<_> = rows
        .iter()
        .map(|&(provider, model, fact, value, at)| NewEra {
            source: SourceId::ModelsDev,
            provider_id: provider.into(),
            model_id: model.into(),
            fact_key: FactKey::from_stored(fact.into()),
            value_json: value.into(),
            boundary_at: Timestamp(at),
            boundary_kind: BoundaryKind::Seed,
            observation_id: None,
        })
        .collect();
    store.append_eras(&eras).unwrap();
}

fn span(from_ms: i64, until_ms: impl Into<Option<i64>>) -> PricedSpan {
    PricedSpan {
        from_ms,
        until_ms: until_ms.into(),
    }
}

#[test]
fn spans_join_the_times_in_which_any_present_model_had_a_price() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    write(
        &store,
        &[
            // Priced since before the time asked about, and still.
            ("always", "a", "existence", PRESENT, 10),
            ("always", "a", "rate.input", PRICED, 10),
            ("always", "b", "existence", PRESENT, 150),
            ("always", "b", "rate.input", PRICED, 150),
            // A new value of the same price is no interruption.
            ("repriced", "a", "existence", PRESENT, 10),
            ("repriced", "a", "rate.input", PRICED, 10),
            (
                "repriced",
                "a",
                "rate.input",
                r#"{"state":"priced","units":6}"#,
                200,
            ),
            // One model takes over from another without a gap.
            ("handover", "a", "existence", PRESENT, 10),
            ("handover", "a", "rate.output.mode.fast", PRICED, 120),
            ("handover", "a", "existence", ABSENT, 200),
            ("handover", "b", "existence", PRESENT, 180),
            ("handover", "b", "rate.input", PRICED, 180),
            // Free from 200 to 300.
            ("gap", "a", "existence", PRESENT, 10),
            ("gap", "a", "rate.input", PRICED, 10),
            ("gap", "a", "rate.input", ZERO, 200),
            ("gap", "a", "rate.input", PRICED, 300),
            // Over before the time asked about.
            ("before", "a", "existence", PRESENT, 10),
            ("before", "a", "rate.input", PRICED, 10),
            ("before", "a", "rate.input", ZERO, 100),
            // No price above zero, and a price for a model that is not there.
            ("zero", "a", "existence", PRESENT, 10),
            ("zero", "a", "rate.input", ZERO, 10),
            (
                "zero",
                "a",
                "rate.output",
                r#"{"state":"priced","units":0}"#,
                10,
            ),
            (
                "zero",
                "a",
                "rate.x",
                r#"{"state":"unpriced","reason":"missing_rate"}"#,
                10,
            ),
            ("absent", "a", "rate.input", PRICED, 10),
        ],
    );
    let providers = store.priced_providers(SourceId::ModelsDev, 100).unwrap();
    let expected = [
        ("always", vec![span(100, None)]),
        ("gap", vec![span(100, 200), span(300, None)]),
        ("handover", vec![span(120, None)]),
        ("repriced", vec![span(100, None)]),
    ];
    assert_eq!(
        *providers,
        expected
            .into_iter()
            .map(|(provider, spans)| (provider.to_owned(), spans))
            .collect()
    );
}

#[test]
fn the_answer_is_kept_until_the_catalog_changes() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    write(
        &store,
        &[
            ("p", "a", "existence", PRESENT, 10),
            ("p", "a", "rate.input", PRICED, 10),
        ],
    );
    let read = || store.priced_providers(SourceId::ModelsDev, 0).unwrap();
    let first = read();
    assert!(
        Arc::ptr_eq(&first, &read()),
        "an unchanged catalog is read once"
    );
    // This write doesn't advance the catalog version.
    write(&store, &[("p", "a", "existence", ABSENT, 20)]);
    assert_eq!(read()["p"], [span(10, 20)]);
}

#[test]
fn a_correction_on_this_computer_does_not_move_the_dates() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    write(
        &store,
        &[
            ("p", "a", "existence", PRESENT, 10),
            ("p", "a", "rate.input", PRICED, 10),
        ],
    );
    let before = store.priced_providers(SourceId::ModelsDev, 0).unwrap();
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "p".into(),
            model_id: "a".into(),
            fact_key: FactKey::from_stored("rate.input".into()),
            value_json: PRICED.into(),
            boundary_at: Timestamp(50),
            boundary_kind: BoundaryKind::Corrected(fusiform_core::Correction {
                fields: vec![FieldId::Rate {
                    class: TokenClass::Input,
                }],
                affected_from: Timestamp(20),
                affected_until: Timestamp(40),
                reason: "a misread price".into(),
            }),
            observation_id: None,
        }])
        .unwrap();
    assert_eq!(
        store.priced_providers(SourceId::ModelsDev, 0).unwrap(),
        before
    );
}

/// Reading a provider's prices must not sort them or visit other providers.
#[test]
fn the_price_query_seeks_in_the_index() {
    let dir = tempfile::tempdir().unwrap();
    drop(store(&dir));
    let conn = rusqlite::Connection::open(dir.path().join("store.db")).unwrap();
    let steps: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {PROVIDER_PRICES_SQL}"))
        .unwrap()
        .query_map(["models.dev", "p"], |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert!(
        steps[0].starts_with("SEARCH era USING INDEX") && steps[0].contains("provider_id=?"),
        "{steps:?}"
    );
}
