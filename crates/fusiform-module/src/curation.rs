//! The daemon embeds the reviewed documents; the merge itself only sees the
//! parsed tables, so a publisher can supply tables from another source.

use fusiform_curate::CurationSet;

mod published;
pub use fusiform_release::validate_published;
pub(crate) use published::document_rows;
pub(crate) use published::PublishedCuration;

/// Record the bundled documents so an offline snapshot uses the same readers
/// as a signed release. The snapshot database has no verified release cursor.
pub fn load_snapshot_curation(
    store: &fusiform_store::CatalogStore,
    boot_at_ms: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut docs = std::collections::BTreeMap::new();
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
    append_snapshot_documents(store, &docs)?;
    crate::curated_models::apply_to_store(store, crate::curated_models::table(), boot_at_ms)?;
    crate::fact_overrides::apply_to_store(store, crate::fact_overrides::overrides(), boot_at_ms)?;
    store.append_cache_lifetimes(
        &crate::cache_lifetimes::stored_rules(crate::cache_lifetimes::rules()),
        boot_at_ms,
    )?;
    Ok(())
}

#[doc(hidden)]
pub fn append_snapshot_documents(
    store: &fusiform_store::CatalogStore,
    docs: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut rows = fusiform_store::ImportedTables::new();
    // These documents apply throughout the built-in record. Plan rows retain
    // their individual vendor dates.
    document_rows(&mut rows, None, docs, i64::MIN)?;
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
