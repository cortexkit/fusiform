//! Adapt signed curation for the store and, with the `test-support` feature, load the
//! repository's documents as fixtures. The merge itself only sees the parsed tables.

#[cfg(feature = "test-support")]
use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "test-support")]
use fusiform_curate::CurationSet;
#[cfg(feature = "test-support")]
use serde_json::Value;

mod published;
#[cfg(feature = "test-support")]
pub(crate) use published::document_rows;
pub(crate) use published::{
    curated_holds, has_curated_holds_history, holds_provider, received_document_rows,
    record_curated_holds, recorded_curated_holds, PublishedCuration,
};

/// Record the bundled documents in a fixture store without a release cursor.
#[cfg(feature = "test-support")]
pub fn load_snapshot_curation(
    store: &fusiform_store::CatalogStore,
    boot_at_ms: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut docs = BTreeMap::<String, Value>::new();
    macro_rules! embed {
        ($($name:literal),+ $(,)?) => {$({
            docs.insert($name.to_owned(), serde_json::from_str(include_str!(concat!("../data/", $name, ".json")))?);
        })+};
    }
    embed!(
        "attachment-limits",
        "billing-planes",
        "canonical-links",
        "charge-basis",
        "credit-billing",
        "fact-overrides",
        "input-audio-per-token",
        "login-methods",
        "model-aliases",
        "model-creators",
        "model-lineage",
        "plan-prices",
        "quota-pools",
        "speed-twins",
        "temperature-ranges",
        "time-windows",
        "wire-corrections",
        "wire-families",
    );
    // Membership checks only need the set of seed providers and (provider, model)
    // pairs, not a fresh normalization of the snapshot per fixture store. Build
    // the sets once from the shared parsed catalog and look them up by key rather
    // than scanning every seed model for each referenced model.
    let catalog = crate::seed::cached_catalog()?;
    type SeedMembership = (BTreeSet<String>, BTreeSet<(String, String)>);
    static SEED_MEMBERSHIP: std::sync::OnceLock<SeedMembership> = std::sync::OnceLock::new();
    let (seed_providers, seed_models) = SEED_MEMBERSHIP.get_or_init(|| {
        let mut providers = BTreeSet::new();
        let mut models = BTreeSet::new();
        for provider in &catalog.providers {
            providers.insert(provider.provider_id.clone());
            for model in &provider.models {
                models.insert((model.key.provider_id.clone(), model.key.model_id.clone()));
            }
        }
        (providers, models)
    });
    let known_provider = |id: &str| {
        seed_providers.contains(id)
            || crate::curated_models::table()
                .models
                .keys()
                .any(|(provider, _)| provider == id)
    };
    let (_, rejects) = fusiform_curate::charge_basis::load_where(
        &docs["charge-basis"].to_string(),
        known_provider,
        fusiform_curate::plan_prices::known_keys(docs.get("plan-prices")),
    );
    if !rejects.is_empty() {
        return Err(format!("charge-basis: {}", rejects.join("; ")).into());
    }
    let (_, rejects) = fusiform_curate::credit_billing::load_where(
        &docs["credit-billing"].to_string(),
        known_provider,
    );
    if !rejects.is_empty() {
        return Err(format!("credit-billing: {}", rejects.join("; ")).into());
    }
    fusiform_release::validate_plan_model_membership(&docs, |provider, model| {
        seed_models.contains(&(provider.to_owned(), model.to_owned()))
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

#[cfg(feature = "test-support")]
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
    let rule_date = if name == "speed-twins" {
        doc["fireworks_rule"]["established_at_ms"].as_i64()
    } else {
        None
    };
    let dates: BTreeSet<_> = dated_fields
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(row_at))
        .chain(rule_date)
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
            if rule_date.is_some_and(|start| at < start) {
                snapshot.as_object_mut().unwrap().remove("fireworks_rule");
            }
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
#[cfg(feature = "test-support")]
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

/// The repository's documents as one curation set, for tests and benchmarks.
#[cfg(feature = "test-support")]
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
        fireworks_rule: crate::speed_twins::embedded_rule(),
        temperature_ranges: crate::temperature_ranges::ranges(),
        time_windows: crate::time_windows::rows(),
        wire_corrections: crate::wire_corrections::corrections(),
        wire_families: crate::wire_families::families(),
    }
}
