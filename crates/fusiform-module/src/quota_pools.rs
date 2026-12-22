//! Resolve quota pool memberships from catalog history.

use fusiform_protocol::QuotaPoolWire;
use fusiform_store::{CatalogError, CatalogStore};

pub(crate) fn at(
    store: &CatalogStore,
    at: i64,
    provider: Option<&str>,
) -> Result<Vec<QuotaPoolWire>, CatalogError> {
    let matches = |row: &QuotaPoolWire| provider.is_none_or(|id| row.provider_id == id);
    let Some(doc) = store.store_document_at("quota-pools", at)? else {
        return Ok(Vec::new());
    };
    let (rows, rejects) = fusiform_curate::quota_pools::load_stored_reporting_rejects(&doc);
    report(rejects);
    Ok(rows.into_iter().filter(matches).collect())
}

fn report(rejects: Vec<String>) {
    for reject in rejects {
        tracing::warn!(reject = %reject, "quota-pools:");
    }
}
