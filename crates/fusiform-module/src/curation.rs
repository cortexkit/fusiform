//! The daemon embeds the reviewed documents; the merge itself only sees the
//! parsed tables, so a publisher can supply tables from another source.

use std::collections::{BTreeMap, BTreeSet};

use fusiform_curate::CurationSet;
use serde_json::Value;

mod published;
pub use fusiform_release::validate_published;
pub(crate) use published::document_rows;
pub(crate) use published::received_document_rows;
pub(crate) use published::PublishedCuration;

/// Record the bundled documents so an offline snapshot uses the same readers
/// as a signed release. The snapshot database has no verified release cursor.
pub fn load_snapshot_curation(
    store: &fusiform_store::CatalogStore,
    boot_at_ms: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut docs = BTreeMap::new();
    macro_rules! embed {
        ($($name:literal),+ $(,)?) => {$({
            docs.insert($name.to_owned(), serde_json::from_str(include_str!(concat!("../data/", $name, ".json")))?);
        })+};
    }
    embed!(
        "attachment-limits",
        "billing-planes",
        "canonical-links",
        "input-audio-per-token",
        "login-methods",
        "model-aliases",
        "model-creators",
        "model-lineage",
        "plan-prices",
        "quota-pools",
        "speed-twins",
        "temperature-ranges",
        "wire-corrections",
        "wire-families",
    );
    let catalog = crate::seed::catalog()?;
    fusiform_release::validate_plan_model_membership(&docs, |provider, model| {
        catalog
            .models()
            .any(|row| row.key.provider_id == provider && row.key.model_id == model)
    })?;
    let capture = crate::seed::meta()?.fetched_at_ms;
    let mut eras = BTreeMap::<i64, BTreeMap<String, Value>>::new();
    for (name, doc) in docs {
        for (at, doc) in snapshot_document_eras(&name, doc, capture) {
            eras.entry(at).or_default().insert(name.clone(), doc);
        }
    }
    let mut rows = fusiform_store::ImportedTables::new();
    for (at, mut docs) in eras {
        if let Some(plan_prices) = docs.remove("plan-prices") {
            published::snapshot_plan_price_rows(&mut rows, &plan_prices, at)?;
        }
        document_rows(&mut rows, None, &docs, at)?;
    }
    store.append_snapshot_documents(&rows)?;
    crate::curated_models::apply_to_store(store, crate::curated_models::table(), boot_at_ms)?;
    crate::fact_overrides::apply_to_store(store, crate::fact_overrides::overrides(), boot_at_ms)?;
    store.append_cache_lifetimes(
        &crate::cache_lifetimes::stored_rules(crate::cache_lifetimes::rules()),
        boot_at_ms,
    )?;
    Ok(())
}

fn snapshot_document_eras(name: &str, doc: Value, capture: i64) -> Vec<(i64, Value)> {
    let fields: &[&str] = match name {
        "attachment-limits" | "input-audio-per-token" => &["providers"],
        "billing-planes" => &["planes"],
        "login-methods" => &["models"],
        "model-aliases" => &["aliases", "retired"],
        "model-creators" => &["creators"],
        "quota-pools" => &["entries"],
        "speed-twins" => &["speed_twins"],
        "temperature-ranges" => &["ranges"],
        "wire-corrections" => &["corrections"],
        // Undated documents start at capture. Plan prices are expanded into
        // dedicated rows whose vendor boundaries replace that document date.
        _ => return vec![(capture, doc)],
    };
    let row_at = |row: &Value| {
        row["established_at_ms"]
            .as_i64()
            .or_else(|| row["retired_at_ms"].as_i64())
            .or_else(|| {
                row["recorded"]
                    .as_str()
                    .and_then(fusiform_release::history_day_start_ms)
            })
            .unwrap_or(capture)
    };
    let dated_fields: Vec<_> = fields
        .iter()
        .filter_map(|&field| doc[field].as_array().map(|rows| (field, rows)))
        .collect();
    let dates: BTreeSet<_> = dated_fields
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(row_at))
        .collect();
    if dates.is_empty() {
        return vec![(capture, doc)];
    }
    // This bundle has no signed publication history. Rebuild the document at
    // each established boundary using only rows whose dates have arrived.
    dates
        .into_iter()
        .map(|at| {
            let mut snapshot = doc.clone();
            for &(field, rows) in &dated_fields {
                snapshot[field] = Value::Array(
                    rows.iter()
                        .filter(|row| row_at(row) <= at)
                        .cloned()
                        .collect(),
                );
            }
            (at, snapshot)
        })
        .collect()
}

/// Plant fixture documents at a chosen time; a date after capture lets a synthetic override win.
#[doc(hidden)]
pub fn append_snapshot_documents(
    store: &fusiform_store::CatalogStore,
    docs: &BTreeMap<String, Value>,
    at_ms: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut rows = fusiform_store::ImportedTables::new();
    document_rows(&mut rows, None, docs, at_ms)?;
    store.append_snapshot_documents(&rows)?;
    Ok(())
}

pub fn embedded() -> CurationSet<'static> {
    CurationSet {
        aliases: crate::aliases::aliases(),
        retired_aliases: crate::aliases::retired_aliases(),
        attachment_limits: crate::attachment_limits::sources(),
        billing_planes: crate::billing_planes::planes(),
        cache_lifetimes: crate::cache_lifetimes::rules(),
        canonical_links: crate::canonical_links::links(),
        creators: crate::creators::creators(),
        curated_models: crate::curated_models::table(),
        fact_overrides: crate::fact_overrides::overrides(),
        input_audio: crate::input_audio::sources(),
        login_methods: crate::login_methods::rows(),
        model_lineage: crate::model_lineage::classifications(),
        speed_twins: crate::speed_twins::rows(),
        temperature_ranges: crate::temperature_ranges::ranges(),
        wire_corrections: crate::wire_corrections::corrections(),
        wire_families: crate::wire_families::families(),
    }
}
