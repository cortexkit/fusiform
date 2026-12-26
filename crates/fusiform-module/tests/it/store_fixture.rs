use cortexkit_store_types::StorageDescriptor;
use fusiform_store::{CatalogError, CatalogStore};

/// A disposable catalog with the bundled curation materialized before serving.
pub(super) fn open_with_curation(
    descriptor: &StorageDescriptor,
) -> Result<CatalogStore, CatalogError> {
    open_with_curation_at(descriptor, i64::MAX)
}

pub(super) fn open_with_curation_at(
    descriptor: &StorageDescriptor,
    boot_at_ms: i64,
) -> Result<CatalogStore, CatalogError> {
    // Fixture stores in these tests are discarded after each test; power-loss
    // durability is covered by fusiform-store's own tests. Skip fsync barriers
    // for these disposable files so Windows runs do not flush on every commit.
    if let cortexkit_store_types::StorageBackend::Sqlite { path } = &descriptor.backend {
        if let Some(parent) = std::path::Path::new(path).parent() {
            fusiform_store::test_support::skip_fsync_in(parent);
        }
    }
    let store = CatalogStore::open(descriptor)?;
    fusiform_module::curation::load_snapshot_curation(&store, boot_at_ms).unwrap();
    Ok(store)
}
