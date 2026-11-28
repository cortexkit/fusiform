use cortexkit_store_types::StorageDescriptor;
use fusiform_store::{CatalogError, CatalogStore};

/// A disposable catalog with the bundled curation materialized before serving.
pub(super) fn open_with_curation(
    descriptor: &StorageDescriptor,
) -> Result<CatalogStore, CatalogError> {
    let store = CatalogStore::open(descriptor)?;
    fusiform_module::curation::load_snapshot_curation(&store, i64::MAX).unwrap();
    Ok(store)
}
