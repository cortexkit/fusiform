//! The local checkpoint that keeps the rates cursor across plain restarts.
//! Backups copy the database, not this file: a restore must invalidate cached rates.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use fusiform_core::Timestamp;
use fusiform_store::{CatalogError, CatalogStore};
use serde::{Deserialize, Serialize};

use crate::{doctor::open_regular, files};

pub const FILE_NAME: &str = "rates-version.json";

#[derive(Deserialize, Serialize)]
struct Checkpoint {
    build_revision: String,
    catalog_version: i64,
    rates_version: u64,
}

fn is_revision(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn read(path: &Path) -> io::Result<Checkpoint> {
    let mut bytes = Vec::new();
    open_regular(path)?.take(1024).read_to_end(&mut bytes)?;
    let saved: Checkpoint = serde_json::from_slice(&bytes)?;
    if bytes.len() == 1024
        || !is_revision(&saved.build_revision)
        || saved.rates_version == 0
        || saved.catalog_version == i64::MAX
        || !i64::try_from(saved.rates_version).is_ok_and(|rates| rates <= saved.catalog_version)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(saved)
}

pub(crate) fn check(path: &Path) -> io::Result<()> {
    read(path).map(|_| ())
}

pub struct Writer {
    path: PathBuf,
    revision: &'static str,
    attempted: Option<(i64, u64)>,
    warned: bool,
}

impl Writer {
    pub fn for_build(db: &Path, revision: &'static str) -> Option<Self> {
        is_revision(revision).then(|| Self {
            path: db.with_file_name(FILE_NAME),
            revision,
            attempted: None,
            warned: false,
        })
    }

    /// Do not reuse the checkpoint on an explicit restore or archive, even if
    /// the versions happened to match. A surviving cursor can still set a floor
    /// for the new version if the database and the wall clock both went back.
    pub fn advance_at_start(
        writer: Option<&Self>,
        store: &mut CatalogStore,
        at_ms: i64,
        same_database: bool,
    ) -> Result<i64, CatalogError> {
        let saved = read(&store.path().with_file_name(FILE_NAME)).ok();
        let at_ms = saved.as_ref().map_or(at_ms, |saved| {
            at_ms.max((saved.rates_version as i64).saturating_add(1))
        });
        let keep = saved
            .filter(|saved| {
                same_database && writer.is_some_and(|w| w.revision == saved.build_revision)
            })
            .map(|saved| (saved.catalog_version, saved.rates_version));
        store.start_with_checkpoint(Timestamp(at_ms), keep)
    }

    fn write(&mut self, versions: (i64, u64)) {
        self.attempted = Some(versions);
        let (catalog_version, rates_version) = versions;
        let body = Checkpoint {
            build_revision: self.revision.to_owned(),
            catalog_version,
            rates_version,
        };
        if let Err(error) = files::replace_json(&self.path, &body) {
            if !self.warned {
                self.warned = true;
                tracing::warn!(error = %error, "could not save the rates version for the next start");
            }
        }
    }

    pub async fn run(mut self, store: Arc<CatalogStore>) {
        loop {
            if let Some(versions) = store
                .checkpoint_versions()
                .filter(|v| Some(*v) != self.attempted)
            {
                let result = tokio::task::spawn_blocking(move || {
                    self.write(versions);
                    self
                })
                .await;
                let Ok(writer) = result else { return };
                self = writer;
            }
            store.checkpoint_changed().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
    use fusiform_store::{ImportedTables, ReleaseArrival, StoreRelease};

    const BUILD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER_BUILD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn descriptor(dir: &Path) -> StorageDescriptor {
        StorageDescriptor {
            module_id: crate::MODULE_ID.into(),
            storage_namespace: crate::MODULE_ID.into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.join("store.db").to_str().unwrap().into(),
            },
        }
    }

    fn start(
        descriptor: &StorageDescriptor,
        rev: &'static str,
        same_database: bool,
    ) -> (CatalogStore, Option<Writer>) {
        let mut store = CatalogStore::open_for_store(descriptor).unwrap();
        let writer = Writer::for_build(store.path(), rev);
        Writer::advance_at_start(writer.as_ref(), &mut store, 1000, same_database).unwrap();
        (store, writer)
    }

    fn fixture() -> (tempfile::TempDir, StorageDescriptor) {
        let dir = tempfile::tempdir_in(files::test_root()).unwrap();
        let descriptor = descriptor(dir.path());
        (dir, descriptor)
    }

    fn save(store: &CatalogStore, writer: &mut Writer) {
        writer.write(store.checkpoint_versions().unwrap());
    }

    #[test]
    fn same_build_keeps_rates_across_plain_restarts() {
        let (_dir, descriptor) = fixture();
        for expected_catalog in [1000, 1001, 1002] {
            let (store, writer) = start(&descriptor, BUILD, true);
            assert_eq!(store.rates_version(), 1000);
            assert_eq!(store.catalog_version().unwrap(), expected_catalog);
            let mut writer = writer.unwrap();
            save(&store, &mut writer);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = writer.path.metadata().unwrap().permissions().mode();
                assert_eq!(mode & 0o077, 0, "checkpoint is private");
            }
        }
    }

    #[test]
    fn unverified_checkpoints_advance_rates() {
        for reason in [
            "missing",
            "malformed",
            "directory",
            "other build",
            "unknown",
            "restore",
            "replaced",
        ] {
            let (dir, descriptor) = fixture();
            let (store, writer) = start(&descriptor, BUILD, true);
            let mut writer = writer.unwrap();
            if reason != "missing" {
                save(&store, &mut writer);
            }
            let db = store.path().to_owned();
            drop(store);
            match reason {
                "malformed" => std::fs::write(&writer.path, b"{").unwrap(),
                "directory" => {
                    std::fs::remove_file(&writer.path).unwrap();
                    std::fs::create_dir(&writer.path).unwrap();
                }
                "replaced" => std::fs::rename(db, dir.path().join("old.db")).unwrap(),
                _ => {}
            }
            let revision = match reason {
                "unknown" => "unknown",
                "other build" => OTHER_BUILD,
                _ => BUILD,
            };
            let (store, writer) = start(&descriptor, revision, reason != "restore");
            assert_eq!(store.rates_version(), 1001, "{reason}");
            assert_eq!(store.catalog_version().unwrap(), 1001, "{reason}");
            assert_eq!(writer.is_none(), revision == "unknown");
        }
    }

    fn apply_release(store: &CatalogStore) {
        store
            .apply_store_releases(
                Some(&ImportedTables::new()),
                &[ReleaseArrival {
                    published_at_ms: 1010,
                    release: StoreRelease {
                        release: 1,
                        state_hash: "a".repeat(64),
                        curation_hash: "b".repeat(64),
                        applied_at_ms: 1010,
                    },
                    rows: ImportedTables::new(),
                    upstream: None,
                }],
            )
            .unwrap();
    }

    #[test]
    fn release_committed_just_before_stop_invalidates_the_old_checkpoint() {
        let (_dir, descriptor) = fixture();
        let (store, writer) = start(&descriptor, BUILD, true);
        save(&store, &mut writer.unwrap());
        apply_release(&store);
        assert_eq!(store.rates_version(), 1010);
        drop(store);

        let (store, _) = start(&descriptor, BUILD, true);
        assert_eq!(store.rates_version(), 1011);
        assert_eq!(store.catalog_version().unwrap(), 1011);
    }

    #[tokio::test]
    async fn worker_checkpoints_release_and_local_and_trust_versions() {
        let (_dir, descriptor) = fixture();
        let (store, writer) = start(&descriptor, BUILD, true);
        let store = Arc::new(store);
        let writer = writer.unwrap();
        let path = writer.path.clone();
        let worker = tokio::spawn(writer.run(Arc::clone(&store)));
        let path = &path;
        let wait_for = |catalog, rates| async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Ok(saved) = read(path) {
                        if saved.catalog_version == catalog {
                            assert_eq!(saved.rates_version, rates);
                            break;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        };
        wait_for(1000, 1000).await;
        apply_release(&store);
        wait_for(1010, 1010).await;
        store
            .append_override_mark("p/m", Some(true), "test", 1020)
            .unwrap();
        wait_for(1020, 1010).await;
        store
            .advance_catalog_version_for_trust(Timestamp(1030))
            .unwrap();
        wait_for(1030, 1010).await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        drop(store);
        let (store, _) = start(&descriptor, BUILD, true);
        assert_eq!(store.rates_version(), 1010);
        assert_eq!(store.catalog_version().unwrap(), 1031);
    }
}
