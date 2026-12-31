//! Write verified releases into the store: a whole catalog that was built beside the
//! old one, or new releases on top of proven rows.
//!
//! The vault record is written inside the database transaction, right before its
//! commit. A stop in between leaves the old rows, which the record still describes.

use std::{
    fs,
    io::{Read, Seek},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_store::{
    CatalogError, CatalogStore, ProvenRows, ReplaceOptions, Replaced, SignedFingerprint,
};
use tokio::{runtime::Handle, sync::Mutex};

use super::{
    bound::{Entry, Summary},
    vault::{Record, Vault},
    Progress, ProgressEvent,
};
use crate::{doctor::open_regular, files};

pub(super) const READER_REVISION_FILE: &str = "catalog-reader-revision";

pub(super) fn written_reader_revision(store: &Path) -> Option<u32> {
    // A u32 and the newline fit comfortably. Don't read an arbitrary file into memory.
    let mut bytes = Vec::new();
    open_regular(&store.with_file_name(READER_REVISION_FILE))
        .ok()?
        .take(16)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() == 16 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn write_reader_revision(store: &Path, revision: u32) {
    // An unavailable hint must not prevent a catalog write, including a repair.
    let _ = files::replace_json(&store.with_file_name(READER_REVISION_FILE), &revision);
}

fn raise_reader_revision(store: &Path, revision: u32) {
    if written_reader_revision(store).is_none_or(|written| revision > written) {
        write_reader_revision(store, revision);
    }
}

/// Free space that an installation needs in the data folder at its peak, for each byte
/// of the stored database. In December 2026 it was 460 MB for a database of 158 MB,
/// so half of this is a reserve.
const ROOM_FACTOR: u64 = 6;
/// Free space that an installation needs if the database is too small to hold a catalog.
const FIRST_ROOM: u64 = 900_000_000;
const SMALLEST_CATALOG: u64 = 10_000_000;

/// Minutes until an installation that failed is tried again.
const WAITS: [u64; 5] = [1, 2, 5, 10, 30];

type FreeSpace = dyn Fn(&Path) -> Option<u64> + Send + Sync;

/// The clock and the disk, which tests replace.
#[derive(Clone)]
pub(super) struct Machine {
    pub(super) now: Arc<dyn Fn() -> Instant + Send + Sync>,
    pub(super) free_space: Arc<FreeSpace>,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            now: Arc::new(Instant::now),
            free_space: Arc::new(|store| fs2::available_space(store.parent()?).ok()),
        }
    }
}

/// When an installation is tried again. Each one downloads and replays the whole
/// signed history.
#[derive(Default)]
pub(super) struct Schedule {
    failures: usize,
    due: Option<Instant>,
    /// Free bytes to wait for, because a try with less ended with a full disk. At most
    /// twice the estimate, so that a disk which another program filled for a moment
    /// doesn't stop installations for good.
    pub(super) room: u64,
    /// What the last try was about: the key list and the head.
    tried: Option<([u8; 32], u64)>,
}

impl Schedule {
    /// Earlier failures were about a store that did not answer. The disk is still the
    /// one that was full.
    pub(super) fn answered_again(&mut self) {
        *self = Self {
            room: self.room,
            ..Self::default()
        };
    }

    pub(super) fn ready(&self, about: ([u8; 32], u64), now: Instant) -> bool {
        self.tried != Some(about) || self.due.is_none_or(|due| now >= due)
    }

    /// Returns how long the next try waits.
    pub(super) fn failed(&mut self, about: ([u8; 32], u64), now: Instant) -> Duration {
        let minutes = WAITS[self.failures.min(WAITS.len() - 1)];
        let wait = Duration::from_secs(minutes * 60);
        self.failures += 1;
        self.due = Some(now + wait);
        self.tried = Some(about);
        wait
    }
}

/// What one write to the store is about.
pub(super) struct Commit {
    pub(super) store: Arc<CatalogStore>,
    pub(super) reader_revision: u32,
    pub(super) vault: Arc<Mutex<Vault>>,
    /// The record of the rows that are stored now.
    pub(super) record: Record,
    pub(super) chain: Summary,
    pub(super) runtime: Handle,
}

/// The vault record is known also if the commit after it failed.
pub(super) struct Committed<T> {
    pub(super) record: Option<Record>,
    pub(super) result: Result<(SignedFingerprint, T), CatalogError>,
}

impl Commit {
    fn write<T>(
        self,
        commit: impl FnOnce(
            &CatalogStore,
            &mut dyn FnMut(&SignedFingerprint, Option<String>) -> Result<(), String>,
        ) -> Result<(SignedFingerprint, T), CatalogError>,
    ) -> Committed<T> {
        let mut record = None;
        let result = commit(&self.store, &mut |fingerprint, replacement_id| {
            let mut new = self.record.clone();
            if let Some(id) = replacement_id {
                new.trust_id = id;
            }
            new.next = Some(Entry::new(self.chain.clone(), fingerprint));
            // The caller waits for this thread, so the runtime goes on meanwhile.
            let saved = self
                .runtime
                .block_on(async { self.vault.lock().await.save(&new).await });
            saved.map_err(|why| format!("the vault did not take the record: {why}"))?;
            record = Some(new);
            files::point(self.store.path(), "commit").map_err(|error| error.to_string())
        });
        let result = result.and_then(|done| {
            files::point(self.store.path(), "after commit")
                .map_err(|error| CatalogError::Invariant(error.to_string()))?;
            Ok(done)
        });
        Committed { record, result }
    }

    /// Add releases to the proven rows.
    pub(super) fn append(self, spool: impl Read, proven: SignedFingerprint) -> Committed<()> {
        let head = self.chain.release();
        let revision = self.reader_revision;
        self.write(|store, confirm| {
            raise_reader_revision(store.path(), revision);
            let proven = ProvenRows {
                fingerprint: proven,
                confirm: &mut |fingerprint| confirm(fingerprint, None),
            };
            let fingerprint = store.append_to_proven_releases(spool, head, proven)?;
            Ok((fingerprint, ()))
        })
    }

    /// Build the catalog in a new database, and then put its pages in the place of
    /// the old ones. Rows made on this computer are carried over.
    pub(super) fn install(
        self,
        base: impl Read + Seek,
        spool: impl Read,
        machine: &Machine,
        keep_old: bool,
        progress: &Progress,
        compare_through: Option<(usize, u64)>,
    ) -> Committed<(Replaced, Vec<fusiform_store::AnswerDifference>)> {
        let head = self.chain.release();
        let revision = self.reader_revision;
        self.write(|store, confirm| {
            let scratch = Scratch::beside(store.path())?;
            let (rows, differences) = match compare_through {
                Some((count, at)) => scratch.store.inspect_spooled_store_releases(
                    base,
                    spool,
                    (count, at, head),
                    || store.replay_answer_differences(&scratch.store),
                )?,
                None => (
                    scratch
                        .store
                        .apply_spooled_store_releases(Some(base), spool, head, None)?
                        .ok_or_else(|| {
                            CatalogError::Invariant("the history base is missing".into())
                        })?,
                    Vec::new(),
                ),
            };
            let replacement_id = if differences.is_empty() {
                None
            } else {
                Some(
                    crate::catalog_trust::random_id()
                        .map_err(|why| CatalogError::Invariant(why.to_string()))?,
                )
            };
            progress(ProgressEvent::Verified);
            let options = ReplaceOptions {
                keep_old,
                free_space: (machine.free_space)(store.path()),
                progress: &|_| progress(ProgressEvent::Verified),
            };
            raise_reader_revision(store.path(), revision);
            let (replaced, fingerprint) =
                store.replace_with(&scratch.store, rows, &options, &mut |fingerprint| {
                    confirm(fingerprint, replacement_id.clone())
                })?;
            // An append can leave rows from a newer reader. A full install replaces them.
            if written_reader_revision(store.path()) != Some(revision) {
                write_reader_revision(store.path(), revision);
            }
            Ok((fingerprint, (replaced, differences)))
        })
    }
}

const SCRATCH_PREFIX: &str = "catalog-install-";

/// A database beside the store, for one installation.
pub(super) struct Scratch {
    // Dropped in this order: Windows can't remove the folder of an open file.
    pub(super) store: CatalogStore,
    _folder: tempfile::TempDir,
}

impl Scratch {
    /// A process that stopped during an installation left its own behind, and the
    /// store lease shows that nobody uses it any more.
    pub(super) fn remove_leftovers(store: &Path) {
        let parent = store.parent().expect("the store is in a folder");
        for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(SCRATCH_PREFIX) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    pub(super) fn beside(store: &Path) -> Result<Self, CatalogError> {
        let failed = |error: std::io::Error| CatalogError::Invariant(error.to_string());
        files::point(store, "scratch").map_err(failed)?;
        let parent = store.parent().expect("the store is in a folder");
        Self::remove_leftovers(store);
        let folder = tempfile::Builder::new()
            .prefix(SCRATCH_PREFIX)
            .tempdir_in(parent)
            .map_err(failed)?;
        let path = folder.path().join("new.db");
        let path = path.to_str().ok_or_else(|| {
            CatalogError::Invariant("the path of the catalog folder is not UTF-8".into())
        })?;
        let store = CatalogStore::open_scratch(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "catalog-install".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite { path: path.into() },
        })?;
        Ok(Self {
            store,
            _folder: folder,
        })
    }
}

/// The free space that an installation needs. The current catalog alone says little
/// about the size of the history.
pub(super) fn needed_room(store: &CatalogStore) -> u64 {
    let size = fs::metadata(store.path()).map_or(0, |stored| stored.len());
    if size < SMALLEST_CATALOG || store.has_complete_history().is_ok_and(|complete| !complete) {
        FIRST_ROOM
    } else {
        size * ROOM_FACTOR
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With a write-ahead log, an installation writes its database twice.
    #[test]
    fn an_installation_fills_a_database_without_a_write_ahead_log() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = Scratch::beside(&dir.path().join("store.db")).unwrap();
        let other = rusqlite::Connection::open(scratch.store.path()).unwrap();
        let mode = other.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0));
        assert_eq!(mode.unwrap(), "delete");
    }
}
