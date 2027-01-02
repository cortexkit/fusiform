use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_core::{
    normalize_models_dev_with, BoundaryKind, ChargeUnitEvidence, ObservationOutcome,
};
use fusiform_publish::{publish_step, snapshot_bytes_from_state, FactIndex};
use fusiform_release::{
    canonical_json, sha256, sign_envelope, sign_history_attestation, verify_envelope,
    verify_history_attestation, HistoryAttestationBody, HistoryFile, ReleaseEnvelope, SigningKey,
    Snapshot,
};
use fusiform_store::{
    ingest::plan_ingest, ImportedTables, NewEra, NewObservation, QualityGrade, ReleaseArrival,
    StoreRelease,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};

use super::{
    serve_catalog_get_with_limits, CatalogStore, FactKey, SourceId, Timestamp, TEST_CLOCK,
};

#[path = "../../../fusiform-publish/examples/import_release/build.rs"]
mod build;

const KID: &str = "release-format-v1-test-key";
const PUBLIC_KEY: &[u8] = br#"{"kid":"release-format-v1-test-key","public_key":"GX9rI-FshTLGq8g4-s1ep4m-DHaykgM0A5v6iz02jWE"}"#;
fn descriptor(path: &Path) -> StorageDescriptor {
    StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: path.to_string_lossy().into_owned(),
        },
    }
}

fn open(path: &Path) -> CatalogStore {
    CatalogStore::open(&descriptor(path)).unwrap()
}

fn data_for_small_catalog(dir: &Path) -> PathBuf {
    // The synthetic catalog does not have both of the providers named in the
    // credit document. This optional document is not part of these imports.
    let data = dir.join("data");
    fs::create_dir(&data).unwrap();
    for entry in fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("data")).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("json")
            && entry.file_name() != "credit-billing.json"
        {
            fs::copy(path, data.join(entry.file_name())).unwrap();
        }
    }
    data
}

fn wire(value: impl serde::Serialize) -> Vec<u8> {
    canonical_json(&serde_json::to_value(value).unwrap())
}

// Build the pre-store tables that the importer must preserve, without routing
// the fixture through a live user-override write.
fn published_grade(
    store: &CatalogStore,
    model: &str,
    kind: Option<&str>,
    grade: QualityGrade,
    reason: &str,
    at: i64,
    effort: Option<&str>,
) {
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.execute(
        "INSERT INTO quality_grade_era (model,kind,elo,eq,grade,withdrawn,graded_by,reason,recorded_at_ms,graded_effort)
         VALUES (?1,?2,?3,?4,?5,0,'operator',?6,?7,?8)",
        rusqlite::params![model,kind,grade.elo().map(ToString::to_string),grade.eq().map(ToString::to_string),grade.grade().map(ToString::to_string),reason,at,effort],
    ).unwrap();
    store
        .advance_catalog_version_at_start(Timestamp(at))
        .unwrap();
}

fn backup(original: &Path, copy: &Path) {
    let conn = Connection::open_with_flags(original, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.backup(rusqlite::MAIN_DB, copy, rusqlite::backup::NO_PROGRESS)
        .unwrap();
}

fn observe(store: &CatalogStore, body: &[u8], at: i64, seeded: bool) -> i64 {
    let id = store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: Timestamp(at),
            outcome: if seeded {
                ObservationOutcome::Seeded
            } else {
                ObservationOutcome::Changed { snapshot_seq: 1 }
            },
            normalized_hash: None,
            raw_hash: None,
            etag: None,
            duration_ms: None,
            detail: None,
        })
        .unwrap();
    let catalog = normalize_models_dev_with(body, &ChargeUnitEvidence::default(), Timestamp(at))
        .unwrap()
        .catalog;
    let plan = plan_ingest(
        store,
        &catalog,
        Timestamp(at),
        if seeded {
            BoundaryKind::Seed
        } else {
            BoundaryKind::Observed
        },
        (!seeded).then_some(id),
    )
    .unwrap();
    assert!(store.append_eras(&plan.eras).unwrap() > 0);
    id
}

fn sign_snapshot(out: &Path, base: &[u8]) -> Snapshot {
    let unsigned: Value =
        serde_json::from_slice(&fs::read(out.join("release-1.json")).unwrap()).unwrap();
    assert_eq!(unsigned.as_object().unwrap().len(), 2);
    let envelope: ReleaseEnvelope = serde_json::from_value(unsigned["envelope"].clone()).unwrap();
    assert_eq!(envelope.release, 1);
    assert_eq!(envelope.parent, None);
    let key = SigningKey::from_bytes(&[42; 32]);
    let signatures = sign_envelope(&envelope, KID, &key).unwrap();
    let body = HistoryAttestationBody {
        release: 1.try_into().unwrap(),
        state_hash: envelope.state_hash,
        history: vec![HistoryFile {
            file: "base.json".into(),
            sha256: sha256(base),
        }],
    };
    let state = fs::read(out.join("state.json")).unwrap();
    let signed = snapshot_bytes_from_state(
        &state,
        &wire(&envelope),
        &wire(&signatures),
        &wire(&body.history),
        &wire(sign_history_attestation(&body, KID, &key)),
        PUBLIC_KEY,
    )
    .unwrap();
    println!(
        "test-signed snapshot: {} bytes, sha256 {}",
        signed.len(),
        sha256(&signed)
    );
    let snapshot: Snapshot = serde_json::from_slice(&signed).unwrap();
    let pinned = BTreeMap::from([(KID.to_owned(), key.verifying_key())]);
    verify_envelope(&snapshot.envelope, &snapshot.signatures, &pinned).unwrap();
    let attestation = snapshot.history_attestation.as_ref().unwrap();
    verify_history_attestation(attestation, &snapshot.envelope, &pinned).unwrap();
    let [file] = attestation.body.history.as_slice() else {
        panic!("one base file")
    };
    assert_eq!(file.file, "base.json");
    file.verify_bytes(base).unwrap();
    snapshot
}

fn assert_catalog_bytes(source: &CatalogStore, destination: &CatalogStore, at: [i64; 3], now: i64) {
    // The clock makes the current reads of both stores serve the same instant.
    TEST_CLOCK.set(Some(Timestamp(now)));
    for request in at
        .map(|t| wire(json!({"at_ms": t})))
        .into_iter()
        .chain([b"{}".to_vec()])
    {
        let read = |store| {
            let mut response =
                serve_catalog_get_with_limits(store, &request, usize::MAX, usize::MAX).unwrap();
            // The producer and consumer have separate watermarks and source labels.
            response.catalog_version = 0;
            response.source.clear();
            assert!(!response.models.is_empty());
            serde_json::to_vec(&response).unwrap()
        };
        let a = read(source);
        let b = read(destination);
        assert_eq!(
            sha256(&a),
            sha256(&b),
            "catalog.get {}",
            String::from_utf8_lossy(&request)
        );
        assert!(a == b);
        println!(
            "catalog.get {}: {} bytes, sha256 {}",
            String::from_utf8_lossy(&request),
            a.len(),
            sha256(&a)
        );
    }
    TEST_CLOCK.set(None);
}

fn load_and_compare(
    source: &CatalogStore,
    out: &Path,
    data: &Path,
    instants: [i64; 3],
    current: i64,
) -> (Value, Snapshot) {
    let base = fs::read(out.join("history/base.json")).unwrap();
    let snapshot = sign_snapshot(out, &base);
    let rows: Value = serde_json::from_slice(&base).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("consumer.db");
    let destination = CatalogStore::open_for_store(&descriptor(&path)).unwrap();
    let mut documents = ImportedTables::new();
    let envelope = &snapshot.envelope;
    // The store's first release (the one-time import of an existing
    // computer's history) takes its upstream and judgment eras from the history
    // base file, and installs the snapshot's vendor documents through the same
    // writer store polling uses.
    crate::curation::document_rows(
        &mut documents,
        None,
        &snapshot.state.curation_set.vendor_facts,
        envelope.published_at_ms,
    )
    .unwrap();
    destination
        .apply_streamed_store_releases(
            Cursor::new(base),
            &[ReleaseArrival {
                published_at_ms: envelope.published_at_ms,
                release: StoreRelease {
                    release: envelope.release,
                    state_hash: envelope.state_hash.to_string(),
                    curation_hash: envelope.curation_hash.to_string(),
                    applied_at_ms: current,
                },
                rows: documents,
                upstream: None,
            }],
        )
        .unwrap();
    let conn = Connection::open(&path).unwrap();
    let (observed_at, loaded_state) = build::read_state(&conn, data).unwrap();
    assert_eq!(observed_at, snapshot.envelope.upstream_observed_at_ms);
    assert_eq!(loaded_state, snapshot.state);
    assert_catalog_bytes(source, &destination, instants, current);
    (rows, snapshot)
}

#[test]
fn removed_image_addition_still_prices_a_dated_store_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let source = open(&path);
    let historical: Value =
        serde_json::from_str(include_str!("../../fixtures/retired-fact-overrides.json")).unwrap();
    let (claims, rejects) = crate::fact_overrides::load_reporting_rejects(&historical.to_string());
    assert!(rejects.is_empty());
    let established = claims.values().next().unwrap().established_at_ms;
    const MODEL: &str = "gemini-3.1-flash-image";
    const ID: &str = "google/gemini-3.1-flash-image";
    observe(
        &source,
        &wire(json!({"google":{"models":{MODEL: {
            "type":"image", "api":{}, "capabilities":{}, "cost":{"text":{"output":{"price":3}}}
        }}}})),
        established - 1,
        true,
    );
    crate::fact_overrides::apply_to_store(&source, &claims, established).unwrap();
    let initial = 1_795_700_000_000;
    let removed = initial + 1;
    let copy = dir.path().join("backup.db");
    backup(&path, &copy);
    let data = data_for_small_catalog(dir.path());
    let out = dir.path().join("import");
    build::import(&copy, &data, &out, initial).unwrap();
    let base: Value =
        serde_json::from_slice(&fs::read(out.join("history/base.json")).unwrap()).unwrap();
    let base: ImportedTables = serde_json::from_value(base["tables"].clone()).unwrap();
    let before = BTreeMap::from([("fact-overrides".into(), historical)]);
    let after = BTreeMap::from([("fact-overrides".into(), json!({"overrides":[]}))]);
    let mut removal = ImportedTables::new();
    crate::curation::document_rows(&mut removal, Some(&before), &after, removed).unwrap();
    assert_eq!(removal["fact_override_era"].len(), 1);
    assert!(removal["fact_override_era"][0]["value_json"].is_null());

    let consumer = CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "consumer".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir
                .path()
                .join("consumer.db")
                .to_string_lossy()
                .into_owned(),
        },
    })
    .unwrap();
    let arrival = |number, at, rows| ReleaseArrival {
        published_at_ms: at,
        release: StoreRelease {
            release: number,
            state_hash: format!("{number:064x}"),
            curation_hash: format!("{number:064x}"),
            applied_at_ms: at,
        },
        rows,
        upstream: None,
    };
    consumer
        .apply_store_releases(
            Some(&base),
            &[
                arrival(1, initial, ImportedTables::new()),
                arrival(2, removed, removal),
            ],
        )
        .unwrap();
    let read = |at| {
        serve_catalog_get_with_limits(
            &consumer,
            &wire(json!({
                "at_ms":at, "provider_id":"google", "model_id":MODEL
            })),
            usize::MAX,
            usize::MAX,
        )
        .unwrap()
    };
    let dated = read(1_794_440_193_000_i64);
    assert_eq!(dated.models[ID]["rate.output"]["units"], 3_000_000_000_i64);
    assert_eq!(
        dated.models[ID]["rate.output_image"]["units"],
        60_000_000_000_i64
    );
    assert!(dated
        .fact_overrides
        .iter()
        .any(|row| row.model == ID && row.fact_key == "rate.output_image"));
    let latest = read(removed);
    assert!(latest.fact_overrides.is_empty());
    assert!(!latest.models[ID].contains_key("rate.output_image"));
}

#[test]
fn dated_store_release_keeps_era_facts_but_not_current_layers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let source = open(&path);
    let published_at = 1_798_848_000_000_i64; // 2027-01-02, after Carbon's override was established.
    const CARBON: &str = "google/gemini-4-carbon";
    const ALIAS: &str = "google/antigravity-gemini-4-carbon";
    const SONNET: &str = "anthropic/claude-sonnet-5-5";
    observe(
        &source,
        &wire(json!({
            "google": {"name": "Google", "models": {
                "gemini-4-carbon": {"name": "Gemini 4 Carbon", "family": "gemini",
                    "type": "chat", "capabilities": {},
                    "api": {"generate-content": {"sdk": {"aisdk": "@ai-sdk/google"}}},
                    "limit": {"output": 32768},
                    "cost": {"text": {"input": {"price": 2}, "output": {"price": 8}}}}
            }},
            "anthropic": {"name": "Anthropic", "models": {
                "claude-sonnet-5-5": {"name": "Claude Sonnet 5.5", "family": "claude-sonnet",
                    "type": "chat", "capabilities": {},
                    "api": {"messages": {"sdk": {"aisdk": "@ai-sdk/anthropic"}}},
                    "cost": {"text": {"input": {"price": 3, "cache": {"write": 3.75}},
                                     "output": {"price": 15}}}}
            }}
        })),
        published_at - 10,
        true,
    );
    let tables = crate::curation::embedded();
    crate::curated_models::apply_to_store(&source, tables.curated_models, published_at).unwrap();
    crate::fact_overrides::apply_to_store(&source, tables.fact_overrides, published_at).unwrap();
    source
        .append_cache_lifetimes(
            &crate::cache_lifetimes::stored_rules(tables.cache_lifetimes),
            published_at,
        )
        .unwrap();
    published_grade(
        &source,
        CARBON,
        None,
        QualityGrade::Chat {
            elo: 1012.into(),
            eq: 780.into(),
        },
        "fixture chat grade",
        published_at - 1,
        None,
    );

    let copy = dir.path().join("backup.db");
    backup(&path, &copy);
    let data = data_for_small_catalog(dir.path());
    let out = dir.path().join("import");
    build::import(&copy, &data, &out, published_at).unwrap();
    let base: Value =
        serde_json::from_slice(&fs::read(out.join("history/base.json")).unwrap()).unwrap();
    let base: ImportedTables = serde_json::from_value(base["tables"].clone()).unwrap();
    let documents = ["model-aliases", "model-lineage", "wire-families"]
        .into_iter()
        .map(|name| {
            let bytes = fs::read(data.join(format!("{name}.json"))).unwrap();
            (name.to_owned(), serde_json::from_slice(&bytes).unwrap())
        })
        .collect();
    let mut rows = ImportedTables::new();
    crate::curation::document_rows(&mut rows, None, &documents, published_at).unwrap();
    let consumer = CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "consumer".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir
                .path()
                .join("consumer.db")
                .to_string_lossy()
                .into_owned(),
        },
    })
    .unwrap();
    consumer
        .apply_store_releases(
            Some(&base),
            &[ReleaseArrival {
                published_at_ms: published_at,
                release: StoreRelease {
                    release: 1,
                    state_hash: "a".repeat(64),
                    curation_hash: "b".repeat(64),
                    applied_at_ms: published_at,
                },
                rows,
                upstream: None,
            }],
        )
        .unwrap();

    let read = |store, args| {
        serve_catalog_get_with_limits(store, &wire(args), usize::MAX, usize::MAX).unwrap()
    };
    let current = read(&consumer, json!({}));
    assert_eq!(current.models[ALIAS]["limit.output"], 65_536);
    let alias_output: Vec<_> = current
        .fact_overrides
        .iter()
        .filter(|row| row.model == ALIAS && row.fact_key == "limit.output")
        .collect();
    assert_eq!(alias_output.len(), 1);
    assert_eq!(alias_output[0].provider_id, "google");
    assert_eq!(alias_output[0].model_id, "gemini-4-carbon");
    assert_eq!(alias_output[0].replaces, 32_768);
    assert_eq!(alias_output[0].value, 65_536);
    assert_eq!(current.models[CARBON]["model.lineage"], "gemini");
    assert_eq!(
        current.models[CARBON]["wire.family"],
        "google.generate_content"
    );

    let at = published_at + 1;
    let args = json!({"at_ms": at});
    let dated = read(&consumer, args.clone());
    let expected = read(&source, args);
    assert!(
        !dated.models.contains_key(ALIAS),
        "dated catalog has an alias row"
    );
    assert!(dated.aliased.is_empty());
    assert!(!dated.models[CARBON].contains_key("model.lineage"));
    assert!(!dated.models[CARBON].contains_key("wire.family"));
    assert_eq!(dated.models[CARBON]["quality.elo"], 1012);
    assert_eq!(dated.models[CARBON]["limit.output"], 65536);
    assert!(!dated.fact_overrides.is_empty());
    assert_eq!(
        dated.models[SONNET]["rate.cache_write.ttl.1h"]["units"],
        6_000_000_000_i64
    );
    assert!(!dated.curated.is_empty());
    assert_eq!(dated.models, expected.models);
    assert_eq!(dated.curated, expected.curated);
    assert_eq!(dated.fact_overrides, expected.fact_overrides);

    let alias_at = wire(
        json!({"provider_id":"google", "model_id":"antigravity-gemini-4-carbon", "at_ms": at}),
    );
    let refusal =
        serve_catalog_get_with_limits(&consumer, &alias_at, usize::MAX, usize::MAX).unwrap_err();
    assert_eq!(refusal.code, "no_coverage");
    assert!(refusal.message.contains("current reads only"));
}

#[test]
fn release_import_preserves_catalog_get_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let store = open(&path);
    let models = |price| {
        let mut first = json!({
            "name": "First", "type": "chat", "api": {},
            "capabilities": {"reasoning": {"supported": true, "effort": ["low", "high"]}},
            "cost": {"text": {"input": {"price": price}}}
        });
        if price == 2 {
            first["capabilities"]["structured_output"] = json!(true);
            first["cost"]["text"]["output"] = json!({"price": 4});
        }
        wire(json!({"fixture": {"name": "Fixture Labs", "models": {
            "first": first,
            "steady": {"name": "Steady", "type": "chat", "api": {}, "capabilities": {},
                "cost": {"text": {"input": {"price": 5}, "output": {"price": 6}}}}
        }}}))
    };
    let first = models(2);
    let last = models(3);
    let seed = 1_800_000_000_000;
    let end = seed + 400;
    observe(&store, &first, seed, true);
    let marked = observe(&store, &last, end, false);
    let tables = crate::curation::embedded();
    // The producer records its embedded curated models at boot. Store mode
    // serves those models from the restored eras instead of the embedded file.
    crate::curated_models::apply_to_store(&store, tables.curated_models, seed).unwrap();
    let mut rate: Value = serde_json::from_str(
        &store.current_values(SourceId::ModelsDev).unwrap()[&("fixture".into(), "steady".into())]
            [&FactKey::from_stored("rate.input".into())],
    )
    .unwrap();
    rate["unit_provenance"] = json!("producer annotation");
    store
        .append_eras(&[NewEra {
            source: SourceId::ModelsDev,
            provider_id: "fixture".into(),
            model_id: "steady".into(),
            fact_key: FactKey::from_stored("rate.input".into()),
            value_json: rate.to_string(),
            boundary_at: Timestamp(end),
            boundary_kind: BoundaryKind::Observed,
            observation_id: Some(marked),
        }])
        .unwrap();
    store
        .mark_observation_artifact(marked, "historical producer annotation", Timestamp(end + 1))
        .unwrap();
    assert_eq!(store.same_claim_era_fraction(marked).unwrap(), (1, 4));
    published_grade(
        &store,
        "fixture/first",
        None,
        QualityGrade::Chat {
            elo: serde_json::from_str("1012.30").unwrap(),
            eq: 780.into(),
        },
        "fixture chat grade",
        end + 2,
        Some("high"),
    );
    published_grade(
        &store,
        "fixture/steady",
        None,
        QualityGrade::Chat {
            elo: 980.into(),
            eq: 750.into(),
        },
        "fixture chat grade without a graded effort",
        end + 2,
        None,
    );
    published_grade(
        &store,
        "fixture/first",
        Some("search"),
        QualityGrade::NonChat { grade: 91.into() },
        "fixture kind grade",
        end + 3,
        None,
    );
    published_grade(
        &store,
        "local:fixture/transcriber",
        Some("transcription"),
        QualityGrade::NonChat { grade: 78.into() },
        "fixture on-device grade",
        end + 3,
        None,
    );
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.execute("INSERT INTO model_mark_era (model,decommissioned,marked_by,reason,recorded_at_ms) VALUES ('fixture/steady',1,'operator','fixture mark',?1)", [end + 4]).unwrap();
    for (effort, elo, eq, at) in [
        ("low", Some("980"), Some("750"), end + 5),
        ("high", Some("1012"), Some("780"), end + 5),
        ("high", None, None, end + 6),
    ] {
        db.execute("INSERT INTO effort_grade_era (model,effort,elo,eq,withdrawn,graded_by,reason,recorded_at_ms) VALUES ('fixture/first',?1,?2,?3,?4,'operator','fixture effort grade',?5)", rusqlite::params![effort,elo,eq,elo.is_none(),at]).unwrap();
    }
    for (workload, default, minimum, excluded, at) in [
        ("code", Some("high"), Some("low"), false, end + 5),
        ("quick", Some("low"), None, false, end + 5),
        ("quick", None, None, true, end + 6),
        ("reason", Some("high"), None, false, end + 5),
        ("reason", None, None, false, end + 6),
    ] {
        db.execute("INSERT INTO workload_effort_era (model,workload,effort_default,effort_minimum,excluded,withdrawn,set_by,reason,recorded_at_ms) VALUES ('fixture/first',?1,?2,?3,?4,?5,'operator','fixture workload effort',?6)", rusqlite::params![workload,default,minimum,excluded,!excluded && default.is_none(),at]).unwrap();
    }
    drop(db);
    store
        .advance_catalog_version_at_start(Timestamp(end + 6))
        .unwrap();
    crate::curation::load_snapshot_curation(&store, seed).unwrap();

    let copy = dir.path().join("backup.db");
    backup(&path, &copy);
    let input_before = sha256(&fs::read(&copy).unwrap());
    let data = data_for_small_catalog(dir.path());
    let out = dir.path().join("import");
    let published_at = end + 7;
    let counts = build::import(&copy, &data, &out, published_at).unwrap();
    assert_eq!(sha256(&fs::read(&copy).unwrap()), input_before);
    assert_eq!(counts["observation"], 2);
    assert_eq!(counts["observation_artifact_event"], 1);
    assert_eq!(counts.get("effort_grade_era"), Some(&3));
    assert_eq!(counts.get("workload_effort_era"), Some(&5));
    let (rows, snapshot) =
        load_and_compare(&store, &out, &data, [seed, seed + 200, end], published_at);
    TEST_CLOCK.set(Some(Timestamp(published_at)));
    let current = serve_catalog_get_with_limits(&store, b"{}", usize::MAX, usize::MAX).unwrap();
    TEST_CLOCK.set(None);
    let facts = &current.models["fixture/first"];
    assert_eq!(facts["quality.graded_effort"], "high");
    assert_eq!(facts["quality.elo.effort.low"], 980);
    assert_eq!(facts["quality.eq.effort.low"], 750);
    assert_eq!(facts["workload.code.effort_default"], "high");
    assert_eq!(facts["workload.code.effort_minimum"], "low");
    assert_eq!(facts["workload.quick.excluded"], true);
    assert!(!facts.contains_key("quality.elo.effort.high"));
    assert!(!facts.contains_key("workload.reason.effort_default"));
    assert_eq!(
        fs::read(out.join("history/base.json")).unwrap(),
        wire(&rows)
    );
    let imported: Vec<_> = rows["tables"]["era"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["observation_id"] == marked)
        .collect();
    assert_eq!(
        imported.len(),
        4,
        "base keeps the artifact restatement, genuine change, and withdrawals"
    );
    assert_eq!(imported[0]["model_id"], "first");
    assert_eq!(imported[3]["model_id"], "steady");
    let empty = FactIndex::from_snapshot_upstream(&BTreeMap::new()).unwrap();
    let published = publish_step(
        &last,
        &empty,
        &ChargeUnitEvidence::default(),
        snapshot.envelope.upstream_observed_at_ms,
    )
    .unwrap();
    assert_eq!(published.upstream_hash, snapshot.envelope.upstream_hash);
    let curation = snapshot.state.curation_set;
    assert_eq!(curation.approved_at_ms, Some(end + 6));
    assert_eq!(curation.approved_drafts, ["import-2026-11"]);
    assert_eq!(curation.grades["fixture/first"].elo.to_string(), "1012.30");
    assert_eq!(
        curation.grades["fixture/first"].graded_effort.as_deref(),
        Some("high")
    );
    let json = serde_json::to_value(&curation).unwrap();
    assert!(json["grades"]["fixture/steady"]
        .get("graded_effort")
        .is_none());
    assert_eq!(
        json["effort_grades"]["fixture/first"],
        json!({"low": {"elo": 980, "eq": 750}})
    );
    assert_eq!(
        json["workload_efforts"]["fixture/first"],
        json!({"code": {"default": "high", "minimum": "low"}, "quick": {"excluded": true}})
    );
    assert_eq!(
        curation.kind_grades["fixture/first"]["search"].as_i64(),
        Some(91)
    );
    assert_eq!(
        curation.kind_grades["local:fixture/transcriber"]["transcription"].as_i64(),
        Some(78)
    );
    assert_eq!(
        curation.decommissioned["fixture/steady"].reason,
        "fixture mark"
    );
    assert!(curation.vendor_facts.contains_key("plan-prices"));
    assert!(!curation.vendor_facts.contains_key("models-dev-seed"));
    assert!(!curation.vendor_facts.contains_key("engram-catalog"));
}

#[test]
fn release_import_classifies_every_store_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let store = open(&path);
    let at = 1_800_000_000_000;
    observe(
        &store,
        br#"{"fixture":{"models":{"test":{"type":"chat","api":{},"capabilities":{}}}}}"#,
        at,
        true,
    );
    let copy = dir.path().join("backup.db");
    backup(&path, &copy);
    let data = data_for_small_catalog(dir.path());
    let counts = build::import(&copy, &data, &dir.path().join("import"), at).unwrap();
    let excluded = BTreeSet::from([
        // SQLite sequences are regenerated as the original ids are inserted.
        "sqlite_sequence",
        // Each database keeps its own copy of these: the schema versions, the
        // epoch that refuses writes from a superseded writer, the owning
        // module's identity, and the catalog version.
        "cortexkit_schema_version",
        "cortexkit_fence",
        "cortexkit_owner",
        "catalog_version",
        // These operator overrides apply only on the computer that set them.
        "override_grade_era",
        "override_mark_era",
        "override_effort_grade_era",
        "override_workload_effort_era",
        // Private provider and model eras never leave this computer's store.
        "own_model_era",
        // Consumers track applied releases and install documents from snapshots.
        "store_release",
        "store_document_era",
    ]);
    let exported: BTreeSet<_> = counts.keys().copied().collect();
    assert!(exported.is_disjoint(&excluded));
    let conn = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")
        .unwrap();
    let actual = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<BTreeSet<_>>>()
        .unwrap();
    assert_eq!(
        actual.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        exported.union(&excluded).copied().collect(),
        "each store table must be exported or explicitly excluded"
    );
}

#[test]
fn release_import_refuses_home_paths_in_buried_history_values() {
    let at = 1_800_000_000_000;
    for detail in [
        "/Users/example/store.db",
        "file:///home/example/store.db",
        "open ~/private/store.db",
        r#"{"nested":{"file":"C:\\Users\\Example\\store.db"}}"#,
        "open /root/private/store.db",
        r#"{"nested":"\u002fhome\u002fexample\u002fprivate"}"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let store = open(&path);
        observe(
            &store,
            br#"{"fixture":{"models":{"test":{"type":"chat","api":{},"capabilities":{}}}}}"#,
            at,
            true,
        );
        store
            .record_observation(&NewObservation {
                source: SourceId::ModelsDev,
                observed_at: Timestamp(at + 1),
                outcome: ObservationOutcome::Unchanged,
                normalized_hash: None,
                raw_hash: None,
                etag: None,
                duration_ms: None,
                detail: Some(detail.into()),
            })
            .unwrap();
        let copy = dir.path().join("backup.db");
        backup(&path, &copy);
        let data = data_for_small_catalog(dir.path());
        let out = dir.path().join("import");
        let err = build::import(&copy, &data, &out, at + 2)
            .unwrap_err()
            .to_string();
        assert!(err.contains("home path in observation.detail"), "{err}");
        assert!(
            !err.contains(detail),
            "diagnostics must not repeat the path"
        );
        assert!(
            !out.exists(),
            "refused exports must not leave partial output"
        );
    }
}

#[test]
fn credit_billing_import_refuses_a_provider_missing_from_its_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let store = open(&path);
    let at = 1_798_243_200_000;
    observe(
        &store,
        br#"{"fixture":{"models":{"test":{"type":"chat","api":{},"capabilities":{}}}}}"#,
        at,
        true,
    );
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let doc_path = data.join("credit-billing.json");
    let mut doc = json!({"schema":"credit-billing/v1", "entries":[{
        "provider_id":"fixture", "auth_method":"oauth", "basis":"list_price",
        "established_at_ms":1_798_790_400_000_i64, "review_by_ms":1_803_427_200_000_i64,
        "source":{"ref":"https://example.test/credits", "quote":"Fixture credit billing."},
    }]});
    fs::write(&doc_path, doc.to_string()).unwrap();
    let db = Connection::open(&path).unwrap();
    build::read_state(&db, &data).unwrap();
    doc["entries"][0]["provider_id"] = json!("missing");
    fs::write(doc_path, doc.to_string()).unwrap();
    let error = build::read_state(&db, &data).unwrap_err().to_string();
    assert!(
        error.contains("missing/oauth: unknown catalog provider"),
        "{error}"
    );
}

#[test]
#[ignore = "requires the operator's store backup-API copy and import-release output"]
fn release_import_real_backup_preserves_catalog_get_bytes() {
    let input =
        std::env::var_os("FUSIFORM_IMPORT_PROOF_BACKUP").expect("set FUSIFORM_IMPORT_PROOF_BACKUP");
    let out =
        std::env::var_os("FUSIFORM_IMPORT_PROOF_OUTPUT").expect("set FUSIFORM_IMPORT_PROOF_OUTPUT");
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("source.db");
    backup(Path::new(&input), &copy);
    let source = open(&copy);
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
    let at = 1_795_043_632_000;
    let (rows, _) = load_and_compare(
        &source,
        Path::new(&out),
        &data,
        [1_786_529_249_396, 1_786_865_960_643, 1_793_491_200_000],
        at,
    );
    assert_eq!(
        source.same_claim_era_fraction(203).unwrap(),
        (17_454, 17_455)
    );
    let archived = rows["tables"]["era"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["observation_id"] == 203)
        .count();
    assert_eq!(archived, 17_455);
    println!("observation 203: 17454 restatements and 1 genuine change, all retained");
}
