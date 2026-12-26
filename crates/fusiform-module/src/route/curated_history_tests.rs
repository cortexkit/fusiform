//! Point-in-time reads of curated model rows, served from the store's history
//! of the curated file.
//!
//! Signed releases bring that history. These tests write it with
//! `curated_models::apply_to_store` instead: they apply versions of the shipped
//! file at chosen instants, called boots here, then read at instants around the
//! eras that this wrote.

use super::*;
use crate::curated_models::{apply_to_store, load_table_reporting_rejects, Table};
use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::upstream_facts::Existence;
use fusiform_core::{BoundaryKind, ObservationOutcome};
use fusiform_store::{ingest::plan_ingest, NewEra, NewObservation};
use serde_json::{json, Value};

const TYPESAFE: &str = "typesafe";
const JEV: &str = "jev-1.13.0";
const JEV_ID: &str = "typesafe/jev-1.13.0";
const CLOUDFLARE: &str = "cloudflare-workers-ai";
const CLEF: &str = "@cf/cloudflare/clef";
const CLEF_ID: &str = "cloudflare-workers-ai/@cf/cloudflare/clef";

/// When the store's record of models.dev begins: long before any curated
/// row, so no read below is refused for predating the record.
const RECORD_BEGINS_AT: i64 = 1_000;

const DAY_MS: i64 = 86_400_000;

fn empty_store() -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::open(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("history.db").to_string_lossy().into(),
        },
    })
    .unwrap();
    (store, dir)
}

/// Seed an ordinary Cloudflare model, then record Clef's listing or withdrawal.
/// The listed Clef's upstream facts differ from the curated row's.
fn ingest(store: &CatalogStore, at: i64, lists_clef: bool) {
    let mut models = serde_json::Map::new();
    models.insert(
        "@cf/meta/ordinary".into(),
        json!({"id":"@cf/meta/ordinary", "type":"chat", "name":"Ordinary", "family":"ordinary",
               "capabilities":{}, "api":{},
               "limit":{"context":4000, "output":1000},
               "cost":{"text":{"input":{"price":1}, "output":{"price":2}}}}),
    );
    if lists_clef {
        models.insert(
            CLEF.into(),
            json!({"id":CLEF, "type":"chat", "name":"Clef (upstream)", "family":"upstream-clef",
                   "capabilities":{}, "api":{},
                   "limit":{"context":1000, "output":500},
                   "cost":{"text":{"input":{"price":9}, "output":{"price":9}}}}),
        );
    }
    let doc =
        json!({CLOUDFLARE: {"id":CLOUDFLARE, "name":"Cloudflare Workers AI", "models":models}});
    let seed = at == RECORD_BEGINS_AT;
    let observation = store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(at),
            outcome: if seed {
                ObservationOutcome::Seeded
            } else {
                ObservationOutcome::Changed { snapshot_seq: 0 }
            },
            normalized_hash: Some(format!("h{at}")),
            raw_hash: Some(format!("r{at}")),
            etag: None,
            duration_ms: Some(10),
            detail: None,
        })
        .unwrap();
    let (kind, era_observation) = if seed {
        (BoundaryKind::Seed, None)
    } else {
        (BoundaryKind::Observed, Some(observation))
    };
    if !seed && !lists_clef {
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: CLOUDFLARE.into(),
                model_id: CLEF.into(),
                fact_key: FactKey::existence(),
                value_json: Existence::Absent.as_json().into(),
                boundary_at: Timestamp(at),
                boundary_kind: kind,
                observation_id: era_observation,
            }])
            .unwrap();
    } else {
        let catalog =
            fusiform_core::normalize::normalize_models_dev(&serde_json::to_vec(&doc).unwrap())
                .unwrap()
                .catalog;
        let plan = plan_ingest(store, &catalog, Timestamp(at), kind, era_observation).unwrap();
        store.append_eras(&plan.eras).unwrap();
    }
    store
        .advance_catalog_version(observation, Timestamp(at))
        .unwrap();
}

/// A store whose models.dev record has begun, with no curated history yet.
fn store() -> (CatalogStore, tempfile::TempDir) {
    let (store, dir) = empty_store();
    ingest(&store, RECORD_BEGINS_AT, false);
    (store, dir)
}

/// The shipped curated file with nothing held, with one edit applied to the
/// parsed document. The edited file must load without rejects, so a test
/// cannot pass on a document that silently lost a row.
fn table(edit: impl FnOnce(&mut Value)) -> Table {
    let mut doc: Value =
        serde_json::from_str(&crate::curated_models::document_without_held()).unwrap();
    edit(&mut doc);
    let (table, rejects) = load_table_reporting_rejects(&doc.to_string());
    assert!(rejects.is_empty(), "{rejects:?}");
    table
}

fn shipped() -> Table {
    table(|_| {})
}

/// The row of that identity in a parsed curated document.
fn row_in<'a>(doc: &'a mut Value, provider: &str, model: &str) -> &'a mut Value {
    doc["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["provider_id"] == provider && row["model_id"] == model)
        .expect("the row is shipped")
}

fn without(provider: &'static str, model: &'static str) -> impl FnOnce(&mut Value) {
    move |doc| {
        doc["models"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row["provider_id"] != provider || row["model_id"] != model);
    }
}

fn holding(provider: &'static str, model: &'static str) -> impl FnOnce(&mut Value) {
    move |doc| {
        doc["held"] = json!([{"provider_id":provider, "model_id":model,
            "held_since_ms":1, "reason":"held by a test"}]);
    }
}

fn established_at(provider: &str, model: &str) -> i64 {
    shipped().models[&(provider.to_string(), model.to_string())].established_at_ms
}

fn jev_established_at() -> i64 {
    established_at(TYPESAFE, JEV)
}

fn try_get(store: &CatalogStore, args: Value) -> Result<CatalogGetResponse, RouteError> {
    serve_catalog_get(store, &serde_json::to_vec(&args).unwrap())
}

fn get(store: &CatalogStore, args: Value) -> CatalogGetResponse {
    try_get(store, args).unwrap()
}

fn named_at(store: &CatalogStore, provider: &str, model: &str, at: i64) -> CatalogGetResponse {
    get(
        store,
        json!({"provider_id":provider, "model_id":model, "at_ms":at}),
    )
}

fn refused_at(store: &CatalogStore, provider: &str, model: &str, at: i64) -> RouteError {
    let refused = try_get(
        store,
        json!({"provider_id":provider, "model_id":model, "at_ms":at}),
    )
    .unwrap_err();
    assert_eq!(refused.code, fusiform_protocol::CODE_NO_COVERAGE);
    assert!(
        !refused.message.contains("check the model id"),
        "a curated id is right, so the refusal must not suggest a typo: {}",
        refused.message
    );
    refused
}

/// Only the published curation says which rows there are. One in the repository's
/// file that no release has brought is as unknown as any other id.
#[test]
fn an_unpublished_row_is_refused_as_an_unknown_model() {
    let _file = crate::curated_models::plant(&crate::curated_models::document_without_held());
    assert!(crate::curated_models::models().contains_key(&(CLOUDFLARE.into(), CLEF.into())));
    let (store, _dir) = store();
    let request = json!({"provider_id":CLOUDFLARE, "model_id":CLEF, "at_ms":RECORD_BEGINS_AT});
    let refused = try_get(&store, request).unwrap_err();
    assert_eq!(refused.code, fusiform_protocol::CODE_NO_COVERAGE);
    assert!(
        refused.message.contains("Model Catalog doesn't know model"),
        "{}",
        refused.message
    );
}

fn jev_input_units(response: &CatalogGetResponse) -> i64 {
    response.models[JEV_ID]["rate.input"]["units"]
        .as_i64()
        .expect("jev's input rate is priced")
}

#[test]
fn live_transcribe_serves_sourced_duration_pricing() {
    let _legacy_claims =
        crate::curated_models::plant(&crate::curated_models::document_without_held());
    let (store, _dir) = store();
    let first = 1_794_528_000_000i64;
    apply_to_store(&store, &shipped(), first + DAY_MS).unwrap();
    let expected = json!({
        "state":"priced", "units":17_000_000, "exponent":9, "currency":"USD",
        "unit_provenance":{"kind":"stated"}, "per":60,
        "increment":{"kind":"unknown"}, "minimum_quantity":{"kind":"unknown"}
    });
    for args in [
        json!({"provider_id":"openai", "model_id":"gpt-live-transcribe"}),
        json!({"provider_id":"openai"}),
        json!({"provider_id":"openai", "model_id":"gpt-live-transcribe", "at_ms":first + 1}),
    ] {
        let response = get(&store, args);
        let facts = &response.models["openai/gpt-live-transcribe"];
        assert_eq!(facts["model.name"], "GPT-Live-Transcribe");
        assert_eq!(facts["model.type"], "transcription");
        assert_eq!(facts["rate.input_audio.per_second"], expected);
        assert_eq!(
            facts.keys().filter(|key| key.starts_with("rate.")).count(),
            1
        );
        assert_eq!(
            facts["wire.api"],
            json!({"value":"https://api.openai.com/v1", "from":"curated"})
        );
        let source = response
            .curated
            .iter()
            .find(|row| row.model == "openai/gpt-live-transcribe")
            .unwrap();
        assert!(source.source_ref.contains("Price | $0.017 | minute"));
        assert!(source
            .source_ref
            .contains("v1/realtime/transcription_sessions"));
        assert_eq!(source.review_by_ms, first + 60 * DAY_MS);
    }
}

#[test]
fn gemini_transcribe_live_serves_sourced_token_pricing_and_conversion() {
    let _legacy_claims =
        crate::curated_models::plant(&crate::curated_models::document_without_held());
    let (store, _dir) = store();
    let first = 1_794_528_000_000i64;
    apply_to_store(&store, &shipped(), first + DAY_MS).unwrap();
    for args in [
        json!({"provider_id":"google", "model_id":"gemini-3.5-transcribe-live"}),
        json!({"provider_id":"google"}),
        json!({"provider_id":"google", "model_id":"gemini-3.5-transcribe-live", "at_ms":first + 1}),
    ] {
        let response = get(&store, args);
        let facts = &response.models["google/gemini-3.5-transcribe-live"];
        assert_eq!(facts["model.name"], "Gemini 3.5 Transcribe Live");
        assert_eq!(facts["model.type"], "transcription");
        for (key, units) in [
            ("rate.input_audio", 3_500_000_000i64),
            ("rate.output", 21_000_000_000),
        ] {
            assert_eq!(
                facts[key],
                json!({"state":"priced", "units":units, "exponent":9,
                "currency":"USD", "unit_provenance":{"kind":"stated"}})
            );
        }
        assert_eq!(facts["limit.audio_tokens_per_second"], 25);
        assert_eq!(
            facts["wire.api"],
            json!({"value":"https://generativelanguage.googleapis.com/v1beta", "from":"curated"})
        );
        let source = response
            .curated
            .iter()
            .find(|row| row.model == "google/gemini-3.5-transcribe-live")
            .unwrap();
        for quote in [
            "$3.50 or $0.005/min* (audio)",
            "$21.00 or $0.004/min* (text)",
            "25 audio tokens per second",
        ] {
            assert!(source.source_ref.contains(quote), "{quote}");
        }
        assert_eq!(source.review_by_ms, first + 60 * DAY_MS);
    }
}

#[test]
fn transcribe_serves_a_unit_rate_and_records_its_denominator_only_in_curated_history() {
    let _legacy_claims =
        crate::curated_models::plant(&crate::curated_models::document_without_held());
    const MODEL: &str = "gpt-transcribe";
    const ID: &str = "openai/gpt-transcribe";
    const KEY: &str = "rate.input_audio.per_second";
    let (store, _dir) = store();
    let first = established_at("openai", MODEL);
    apply_to_store(&store, &shipped(), first + DAY_MS).unwrap();
    let expected = json!({
        "state":"priced", "units":4_500_000, "exponent":9, "currency":"USD",
        "unit_provenance":{"kind":"stated"}, "per":60,
        "increment":{"kind":"unknown"}, "minimum_quantity":{"kind":"unknown"}
    });
    for args in [
        json!({"provider_id":"openai"}),
        json!({"provider_id":"openai", "at_ms":first}),
    ] {
        let response = get(&store, args.clone());
        let facts = &response.models[ID];
        let rates: BTreeMap<_, _> = facts
            .iter()
            .filter(|(key, _)| key.starts_with("rate."))
            .map(|(key, value)| (key.as_str(), value.clone()))
            .collect();
        assert_eq!(rates, BTreeMap::from([(KEY, expected.clone())]), "{args}");
        assert_eq!(facts["model.name"], "GPT Transcribe");
        assert_eq!(
            facts["capability.input_modalities"],
            json!(["audio", "text"])
        );
        assert_eq!(facts["capability.output_modalities"], json!(["text"]));
        assert!(!facts.contains_key("model.kind"));
        assert!(response.curated.iter().any(|row| row.model == ID));
    }
    refused_at(&store, "openai", MODEL, first - 1);
    let eras = store.curated_model_eras("openai", MODEL).unwrap();
    assert_eq!(eras.len(), 1);
    assert_eq!(eras[0].boundary_at_ms, first);
    assert_eq!(eras[0].claim.as_ref().unwrap().facts[KEY], expected);
    for key in [KEY, "rate.input", "rate.output"] {
        assert!(
            store
                .fact_history(
                    SourceId::ModelsDev,
                    "openai",
                    MODEL,
                    &FactKey::from_stored(key.to_string())
                )
                .unwrap()
                .is_empty(),
            "curated prices must not enter upstream history: {key}"
        );
    }

    // A denominator change is a price change even when the money is unchanged.
    let changed = table(|doc| {
        row_in(doc, "openai", MODEL)["facts"][KEY]["per"] = json!(120);
    });
    let boot = first + 2 * DAY_MS;
    assert_eq!(apply_to_store(&store, &changed, boot).unwrap(), 1);
    assert_eq!(
        named_at(&store, "openai", MODEL, boot - 1).models[ID][KEY],
        expected
    );
    let mut repriced = expected;
    repriced["per"] = json!(120);
    assert_eq!(
        named_at(&store, "openai", MODEL, boot).models[ID][KEY],
        repriced
    );
    assert_eq!(store.curated_model_eras("openai", MODEL).unwrap().len(), 2);
}

/// Jev at an instant inside its first era: the shipped rates, its other
/// facts, and the disclosure, exactly as a current read serves them.
#[test]
fn a_read_after_the_first_era_serves_jevs_recorded_rates_and_disclosure() {
    let (store, _dir) = store();
    let boot = jev_established_at() + 5 * DAY_MS;
    let released = shipped();
    let written = apply_to_store(&store, &released, boot).unwrap();
    // The test table releases every curated row, so the first boot writes one
    // era per row.
    assert_eq!(written, released.models.len());

    let file_row = &shipped().models[&(TYPESAFE.to_string(), JEV.to_string())];
    for at in [
        jev_established_at(),
        jev_established_at() + 1,
        boot + DAY_MS,
    ] {
        let response = named_at(&store, TYPESAFE, JEV, at);
        assert_eq!(
            response.resolved_at_ms, at,
            "the instant the read describes"
        );
        let facts = &response.models[JEV_ID];
        assert_eq!(
            facts["rate.input"],
            json!({"state":"priced", "units":42_000_000, "exponent":9, "currency":"USD",
                   "unit_provenance":{"kind":"stated"}}),
            "at {at}"
        );
        assert_eq!(
            facts["rate.output"],
            json!({"state":"stated_zero"}),
            "at {at}"
        );
        assert_eq!(facts, &file_row.facts, "the whole curated row, at {at}");
        assert_eq!(
            response.curated,
            [curated_disclosure(file_row)],
            "the disclosure carries the era's provenance, at {at}"
        );

        // Bulk and provider reads at the same instant carry it too.
        for args in [
            json!({"at_ms":at}),
            json!({"provider_id":TYPESAFE, "at_ms":at}),
        ] {
            let response = get(&store, args.clone());
            assert_eq!(&response.models[JEV_ID], facts, "{args}");
            assert!(response.curated.iter().any(|c| c.model == JEV_ID), "{args}");
        }
    }
}

#[test]
fn a_read_before_the_first_era_is_refused_with_the_reason() {
    let _legacy_claims =
        crate::curated_models::plant(&crate::curated_models::document_without_held());
    let (store, _dir) = store();
    apply_to_store(&store, &shipped(), jev_established_at() + DAY_MS).unwrap();
    let before = jev_established_at() - 1;
    let refused = refused_at(&store, TYPESAFE, JEV, before);
    assert!(
        refused.message.contains(&format!(
            "{JEV_ID} is a curated row, and fusiform's record of it begins at {}",
            jev_established_at()
        )),
        "{}",
        refused.message
    );
    // A bulk read at the instant does not list it.
    let response = get(&store, json!({"at_ms":before}));
    assert!(!response.models.contains_key(JEV_ID));
    assert!(!response.curated.iter().any(|c| c.model == JEV_ID));
    // Control: a wrong id under the provider is still an unknown model.
    let refused = try_get(
        &store,
        json!({"provider_id":TYPESAFE, "model_id":"jev-9.9.9", "at_ms":before}),
    )
    .unwrap_err();
    assert_eq!(refused.code, fusiform_protocol::CODE_NO_COVERAGE);
    assert!(
        refused.message.contains("Model Catalog doesn't know model"),
        "{}",
        refused.message
    );
}

#[test]
fn a_changed_curated_price_opens_an_era_dated_at_the_boot_that_carries_it() {
    let (store, _dir) = store();
    let first_boot = jev_established_at() + DAY_MS;
    apply_to_store(&store, &shipped(), first_boot).unwrap();

    let repriced = table(|doc| {
        row_in(doc, TYPESAFE, JEV)["facts"]["rate.input"]["units"] = json!(50_000_000);
    });
    let boot = jev_established_at() + 10 * DAY_MS;
    assert_eq!(
        apply_to_store(&store, &repriced, boot).unwrap(),
        1,
        "only the repriced row is written"
    );

    // Dated at the boot, not at the row's unchanged curation date: a read
    // between the two still gets the old price.
    assert_eq!(
        jev_input_units(&named_at(&store, TYPESAFE, JEV, boot - 1)),
        42_000_000
    );
    assert_eq!(
        jev_input_units(&named_at(&store, TYPESAFE, JEV, boot)),
        50_000_000
    );
    assert_eq!(
        jev_input_units(&named_at(&store, TYPESAFE, JEV, boot + 1)),
        50_000_000
    );
    let boundaries: Vec<i64> = store
        .curated_model_eras(TYPESAFE, JEV)
        .unwrap()
        .iter()
        .map(|era| era.boundary_at_ms)
        .collect();
    assert_eq!(boundaries, [jev_established_at(), boot]);

    // A boot whose clock is behind the record dates the next change at the
    // newest boundary rather than before it, so the history never runs
    // backwards and the newer claim is the one in force.
    let restored = shipped();
    assert_eq!(apply_to_store(&store, &restored, boot - DAY_MS).unwrap(), 1);
    assert_eq!(
        jev_input_units(&named_at(&store, TYPESAFE, JEV, boot)),
        42_000_000
    );
    assert_eq!(
        jev_input_units(&named_at(&store, TYPESAFE, JEV, boot - 1)),
        42_000_000
    );
}

#[test]
fn re_applying_an_unchanged_or_only_redated_file_writes_nothing() {
    let (store, _dir) = store();
    let boot = jev_established_at() + DAY_MS;
    let released = shipped();
    assert_eq!(
        apply_to_store(&store, &released, boot).unwrap(),
        released.models.len()
    );
    assert_eq!(
        apply_to_store(&store, &shipped(), boot + DAY_MS).unwrap(),
        0
    );

    // A re-verification moves the row's dates and source and changes no
    // served fact. That is a confirmation, not a change, so nothing is
    // written and the stored claim keeps its first provenance.
    let redated = table(|doc| {
        let row = row_in(doc, TYPESAFE, JEV);
        row["established_at_ms"] = json!(jev_established_at() + 30 * DAY_MS);
        row["review_by_ms"] = json!(jev_established_at() + 90 * DAY_MS);
        row["source_ref"] = json!("Re-read 2026-11-20 at https://docs.typesafe.ai/models.");
        row["auth_methods"] = json!(["apikey"]);
    });
    assert_eq!(
        apply_to_store(&store, &redated, boot + 2 * DAY_MS).unwrap(),
        0
    );
    assert_eq!(store.curated_model_eras(TYPESAFE, JEV).unwrap().len(), 1);

    // Control: a fact change on the same row does write, so the zeros above
    // are not an apply that writes nothing at all.
    let renamed = table(|doc| {
        row_in(doc, TYPESAFE, JEV)["facts"]["model.name"] = json!("Jev 1.13 (renamed)");
    });
    assert_eq!(
        apply_to_store(&store, &renamed, boot + 3 * DAY_MS).unwrap(),
        1
    );
}

#[test]
fn a_removed_row_is_tombstoned_and_a_read_after_it_is_refused() {
    let _legacy_claims =
        crate::curated_models::plant(&crate::curated_models::document_without_held());
    let (store, _dir) = store();
    let first_boot = jev_established_at() + DAY_MS;
    apply_to_store(&store, &shipped(), first_boot).unwrap();

    let removed_at = jev_established_at() + 10 * DAY_MS;
    assert_eq!(
        apply_to_store(&store, &table(without(TYPESAFE, JEV)), removed_at).unwrap(),
        1,
        "the removed row, and only it, is tombstoned"
    );
    let refused = refused_at(&store, TYPESAFE, JEV, removed_at + 1);
    assert!(
        refused.message.contains(&format!(
            "{JEV_ID} is a curated row fusiform stopped serving at {removed_at}: from \
             then the published curation no longer carried it"
        )),
        "{}",
        refused.message
    );
    let response = get(&store, json!({"at_ms":removed_at + 1}));
    assert!(!response.models.contains_key(JEV_ID));
    // Before the tombstone, the claim then in force still answers.
    assert_eq!(
        jev_input_units(&named_at(&store, TYPESAFE, JEV, removed_at - 1)),
        42_000_000
    );
    // An ordinary later boot does not tombstone it again.
    assert_eq!(
        apply_to_store(&store, &table(without(TYPESAFE, JEV)), removed_at + DAY_MS).unwrap(),
        0
    );

    // A held row is not in effect either, so it is tombstoned like a removed
    // one.
    let held_at = removed_at + 2 * DAY_MS;
    let holding_clef = table(|doc| {
        without(TYPESAFE, JEV)(doc);
        holding(CLOUDFLARE, CLEF)(doc);
    });
    assert_eq!(apply_to_store(&store, &holding_clef, held_at).unwrap(), 1);
    let refused = refused_at(&store, CLOUDFLARE, CLEF, held_at + 1);
    assert!(
        refused.message.contains("stopped serving at"),
        "{}",
        refused.message
    );

    // Restoring the full file serves both again from that boot on, and the
    // gap stays refused.
    let restored_at = held_at + DAY_MS;
    assert_eq!(apply_to_store(&store, &shipped(), restored_at).unwrap(), 2);
    assert_eq!(
        jev_input_units(&named_at(&store, TYPESAFE, JEV, restored_at)),
        42_000_000
    );
    refused_at(&store, TYPESAFE, JEV, restored_at - 1);
    assert!(named_at(&store, CLOUDFLARE, CLEF, restored_at)
        .models
        .contains_key(CLEF_ID));
}

/// A row held from the first boot that records it is first served when it is
/// released, not from its curation date, since fusiform did not serve it
/// while it was held.
#[test]
fn a_row_held_from_its_first_boot_is_first_served_at_its_release() {
    let (store, _dir) = store();
    let held_boot = jev_established_at() + DAY_MS;
    let held = table(holding(TYPESAFE, JEV));
    assert_eq!(
        apply_to_store(&store, &held, held_boot).unwrap(),
        held.models.len(),
        "one era per curated row, including a tombstone for the held row"
    );
    let released_at = held_boot + DAY_MS;
    assert_eq!(apply_to_store(&store, &shipped(), released_at).unwrap(), 1);
    refused_at(&store, TYPESAFE, JEV, jev_established_at() + 1);
    refused_at(&store, TYPESAFE, JEV, released_at - 1);
    assert_eq!(
        jev_input_units(&named_at(&store, TYPESAFE, JEV, released_at)),
        42_000_000
    );
}

/// The upstream-wins rule is asked at the read's instant: where models.dev
/// had the model present then, its row is served and the curated one is not.
#[test]
fn a_historical_read_where_upstream_had_the_model_serves_the_upstream_row() {
    let (store, _dir) = store();
    let clef_established = established_at(CLOUDFLARE, CLEF);
    apply_to_store(&store, &shipped(), clef_established + DAY_MS).unwrap();
    let listed_at = clef_established + 2 * DAY_MS;
    let withdrawn_at = clef_established + 3 * DAY_MS;
    ingest(&store, listed_at, true);
    // The models.dev v2 parser cannot emit this historical withdrawal inferred from a full snapshot.
    ingest(&store, withdrawn_at, false);

    let file_row = &shipped().models[&(CLOUDFLARE.to_string(), CLEF.to_string())];
    let mut curated_facts = file_row.facts.clone();
    curated_facts.insert(
        "provider.name".to_string(),
        Value::from("Cloudflare Workers AI"),
    );

    // While upstream lists it: the upstream row, on named and bulk reads.
    for args in [
        json!({"provider_id":CLOUDFLARE, "model_id":CLEF, "at_ms":listed_at + 1}),
        json!({"provider_id":CLOUDFLARE, "at_ms":listed_at + 1}),
        json!({"at_ms":listed_at + 1}),
    ] {
        let response = get(&store, args.clone());
        let facts = &response.models[CLEF_ID];
        assert_eq!(facts["limit.context"], 1000, "{args}: the upstream value");
        assert_eq!(facts["model.family"], "upstream-clef", "{args}");
        assert!(!facts.contains_key("model.kind"), "{args}: {facts:?}");
        assert!(
            !response.curated.iter().any(|c| c.model == CLEF_ID),
            "{args}: upstream wins, so clef is not disclosed as curated"
        );
    }
    // Control: jev, which upstream never listed, is curated at that instant.
    assert!(get(&store, json!({"at_ms":listed_at + 1}))
        .curated
        .iter()
        .any(|c| c.model == JEV_ID));

    // Before upstream listed it and after upstream withdrew it, the curated
    // row is served whole, with nothing of the upstream row mixed in.
    for at in [clef_established + 1, withdrawn_at + 1] {
        for args in [
            json!({"provider_id":CLOUDFLARE, "model_id":CLEF, "at_ms":at}),
            json!({"at_ms":at, "include_retired":true}),
        ] {
            let response = get(&store, args.clone());
            assert_eq!(response.models[CLEF_ID], curated_facts, "{args}");
            assert_eq!(
                response
                    .curated
                    .iter()
                    .filter(|c| c.model == CLEF_ID)
                    .collect::<Vec<_>>(),
                [&curated_disclosure(file_row)],
                "{args}"
            );
            assert!(
                !response.retired.iter().any(|r| r.model == CLEF_ID),
                "{args}"
            );
        }
    }
}

/// Record what models.dev lists for Moonshot at `at`: always Kimi K3, and Kimi
/// K3.2 Flash once it has an input price.
fn ingest_moonshot(store: &CatalogStore, at: i64, flash_input: Option<f64>) {
    let model = |id: &str, input: f64| {
        json!({"id":id, "type":"chat", "name":id, "family":"upstream-kimi",
            "capabilities":{}, "api":{}, "limit":{"context":1000, "output":500},
            "cost":{"text":{"input":{"price":input}, "output":{"price":2}}}})
    };
    let mut doc = json!({"moonshotai":{"id":"moonshotai", "name":"Moonshot AI",
        "models":{"kimi-k3":model("kimi-k3", 3.0)}}});
    if let Some(input) = flash_input {
        doc["moonshotai"]["models"]["kimi-k3.2-flash"] = model("kimi-k3.2-flash", input);
    }
    let seed = at == RECORD_BEGINS_AT;
    let observation = store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(at),
            outcome: if seed {
                ObservationOutcome::Seeded
            } else {
                ObservationOutcome::Changed { snapshot_seq: 0 }
            },
            normalized_hash: Some(format!("h{at}")),
            raw_hash: Some(format!("r{at}")),
            etag: None,
            duration_ms: Some(10),
            detail: None,
        })
        .unwrap();
    let (kind, era_observation) = if seed {
        (BoundaryKind::Seed, None)
    } else {
        (BoundaryKind::Observed, Some(observation))
    };
    let catalog =
        fusiform_core::normalize::normalize_models_dev(&serde_json::to_vec(&doc).unwrap())
            .unwrap()
            .catalog;
    let plan = plan_ingest(store, &catalog, Timestamp(at), kind, era_observation).unwrap();
    store.append_eras(&plan.eras).unwrap();
    store
        .advance_catalog_version(observation, Timestamp(at))
        .unwrap();
}

/// Spend on a plan is valued at the target's price at the time of each call, so
/// an announced price must keep answering for the calls made before models.dev
/// published the maker's card, also after the hand-kept row is gone.
#[test]
fn an_announced_price_answers_dated_reads_until_models_dev_publishes_the_model() {
    const PROVIDER: &str = "moonshotai";
    const MODEL: &str = "kimi-k3.2-flash";
    const ID: &str = "moonshotai/kimi-k3.2-flash";
    // 2026-12-22T00:00:00Z, the day on Moonshot's announcement.
    const ANNOUNCED: i64 = 1_797_897_600_000;
    let (store, _dir) = empty_store();
    ingest_moonshot(&store, RECORD_BEGINS_AT, None);
    apply_to_store(&store, &shipped(), ANNOUNCED + DAY_MS).unwrap();
    let overrides = crate::fact_overrides::overrides();
    crate::fact_overrides::apply_to_store(&store, overrides, ANNOUNCED + DAY_MS).unwrap();
    let rules = crate::cache_lifetimes::stored_rules(crate::cache_lifetimes::rules());
    store
        .append_cache_lifetimes(&rules, ANNOUNCED + DAY_MS)
        .unwrap();

    let units =
        |at: i64, key: &str| named_at(&store, PROVIDER, MODEL, at).models[ID][key]["units"].clone();
    let segments = || -> Vec<(i64, Option<i64>, Value, Value)> {
        let body = json!({"name":"catalog.history", "arguments":{"provider_id":PROVIDER,
            "model_id":MODEL, "fact_key":"rate.input", "served":true}});
        let reply = serde_json::to_value(
            serve_tool_call(&store, &serde_json::to_vec(&body).unwrap()).unwrap(),
        )
        .unwrap();
        reply["served"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|segment| segment["state"] == "value")
            .map(|segment| {
                (
                    segment["from_ms"].as_i64().unwrap(),
                    segment["until_ms"].as_i64(),
                    segment["value"]["units"].clone(),
                    segment["source"].clone(),
                )
            })
            .collect()
    };
    let refused = refused_at(&store, PROVIDER, MODEL, ANNOUNCED - 1);
    assert!(refused.message.contains("begins at 1797897600000"));
    let first = named_at(&store, PROVIDER, MODEL, ANNOUNCED);
    let facts = &first.models[ID];
    assert_eq!(facts["model.status"], "announced");
    assert!(
        !facts.keys().any(|key| key.starts_with("wire.")),
        "{facts:?}"
    );
    for (key, amount) in [
        ("rate.input", 300_000_000),
        ("rate.output", 1_200_000_000),
        ("rate.cache_read", 6_000_000),
        ("rate.cache_write", 300_000_000),
        ("rate.cache_write.ttl.5m", 300_000_000),
        ("rate.cache_write.ttl.1h", 600_000_000),
    ] {
        assert_eq!(units(ANNOUNCED, key), amount, "{key}");
    }
    assert_eq!(facts["capability.cache_lifetimes"], json!(["5m", "1h"]));
    assert_eq!(
        facts["rate.reasoning"],
        json!({"state":"billed_as", "key":"rate.output"})
    );
    assert_eq!(
        segments(),
        [(ANNOUNCED, None, json!(300_000_000), json!("curated"))]
    );

    // Current reads list it once, with or without withdrawn models.
    for args in [
        json!({}),
        json!({"include_retired":true}),
        json!({"provider_id":PROVIDER, "model_id":MODEL, "include_retired":true}),
    ] {
        let read = get(&store, args.clone());
        assert_eq!(read.models[ID]["existence"], "present", "{args}");
        assert!(!read.models[ID].keys().any(|key| key.starts_with("wire.")));
        assert_eq!(read.curated.iter().filter(|row| row.model == ID).count(), 1);
        assert!(!read.retired.iter().any(|row| row.model == ID), "{args}");
    }

    let listed = ANNOUNCED + 20 * DAY_MS;
    ingest_moonshot(&store, listed, Some(0.35));
    let both = [
        (
            ANNOUNCED,
            Some(listed),
            json!(300_000_000),
            json!("curated"),
        ),
        (listed, None, json!(350_000_000), json!("upstream")),
    ];
    assert_eq!(segments(), both);
    // The hand-kept row must leave the file once models.dev has the model.
    apply_to_store(&store, &table(without(PROVIDER, MODEL)), listed + DAY_MS).unwrap();
    assert_eq!(segments(), both);
    for (at, amount) in [
        (ANNOUNCED, 300_000_000),
        (listed - 1, 300_000_000),
        (listed, 350_000_000),
        (listed + 2 * DAY_MS, 350_000_000),
    ] {
        assert_eq!(units(at, "rate.input"), amount, "{at}");
    }
    let upstream = named_at(&store, PROVIDER, MODEL, listed);
    assert_eq!(upstream.models[ID]["model.status"], Value::Null);
    assert!(upstream.curated.is_empty());
}
