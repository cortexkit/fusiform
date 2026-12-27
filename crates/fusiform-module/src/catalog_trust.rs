//! Model Catalog owns the durable trust record and the public trust file that other
//! programs read.
//!
//! With pinned keys, a small record beside the public file is enough. Under a
//! signing key list, the record also holds the list itself, so that both are always
//! replaced together.

use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Duration,
};

use cortexkit_lease::{create_private_dir, verify_private};
use fusiform_core::Timestamp;
use fusiform_protocol::{
    catalog_trust_path, read_catalog_trust, CatalogTrust, CatalogTrustEvent, CatalogTrustFormat,
    CatalogTrustState, CatalogTrustStatus,
};
use fusiform_store::CatalogStore;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::sync::Notify;

use crate::{
    files,
    store_poll::{Conflict, Version},
};

use CatalogTrustState::{FirstReleasePending, Verified, Withdrawn};

const RECORD_NAME: &str = "catalog-trust-record.json";
/// The record under a signing key list.
const STATE_NAME: &str = "catalog-state.json";
const RECHECK: Duration = Duration::from_secs(60);

pub fn installed_path() -> Result<PathBuf, cortexkit_paths::PathsError> {
    cortexkit_paths::cortexkit_data_dir().map(|dir| catalog_trust_path(&dir))
}

/// The signing key lists in force. Sequences start again at 1 under a new root.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct KeyState {
    pub(crate) root_id: String,
    pub(crate) list_seq: u64,
    /// The signed text.
    pub(crate) list: Option<String>,
    /// Another signed list with the same sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rival: Option<String>,
    /// Releases that were found out not to be the approved ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) refuted: Vec<Version>,
}

/// The durable record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    status: CatalogTrustStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keys: Option<KeyState>,
    /// A sequence that the public file named although its list was never saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    missing_seq: Option<u64>,
    /// The highest sequence under any earlier root. An old copy of the public file can
    /// still name one up to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    old_roots_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conflict: Option<Box<Conflict>>,
    /// The trust period that was announced to other programs. Without a key list,
    /// periods change only in this process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    announced: Option<String>,
}

impl Record {
    fn new(status: CatalogTrustStatus) -> Self {
        Self {
            status,
            keys: None,
            missing_seq: None,
            old_roots_seq: None,
            conflict: None,
            announced: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct TrustManager {
    start: OnceLock<(PathBuf, Option<String>)>,
    active: Mutex<Option<Active>>,
    // Readers see the last published status even while a writer commits a catalog.
    current: arc_swap::ArcSwapOption<CatalogTrustStatus>,
    events: Mutex<VecDeque<CatalogTrustEvent>>,
    /// The last period whose event was published.
    delivered: Mutex<Option<String>>,
    changed: Notify,
    error: arc_swap::ArcSwapOption<RecordedError>,
    /// Why there is no trust state now, although the files can be read.
    unknown: arc_swap::ArcSwapOption<String>,
    #[cfg(test)]
    denied_write: Mutex<Option<PathBuf>>,
}

#[derive(Debug)]
struct RecordedError {
    detail: Arc<String>,
    file_io: bool,
}

#[derive(Debug)]
struct Active {
    file: PathBuf,
    path: PathBuf,
    record: Record,
    /// Why nobody can say whether the catalog may be used. The public file is gone
    /// meanwhile, so that other programs ask the module.
    unknown: Option<String>,
    /// Only a list that arrives now can tell what an interrupted write was about.
    needs_fetch: bool,
    /// This process knows that `verified` holds. Until then the public file and the
    /// announcements wait, because a start proves nothing.
    proven: bool,
    // Retry from the first unfinished write without changing the trust id.
    file_pending: bool,
    record_pending: bool,
    notify_pending: Option<Timestamp>,
    /// What the public file says.
    public: Option<CatalogTrust>,
    /// At the start, a trust file named a withdrawal, or could not be understood.
    found_withdrawal: bool,
    /// The public file agrees with the pinned reader's own record.
    pinned_start: bool,
}

impl TrustManager {
    pub fn record_result(&self, result: io::Result<()>) {
        self.error.store(result.err().map(|error| {
            tracing::warn!(error = %error, "catalog trust file");
            // Trust initialization can fail before it reaches a file. Only a
            // filesystem error identifies a file as the problem.
            let file_io = error.raw_os_error().is_some()
                || matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::ReadOnlyFilesystem
                        | io::ErrorKind::StorageFull
                        | io::ErrorKind::IsADirectory
                        | io::ErrorKind::NotADirectory
                );
            Arc::new(RecordedError {
                detail: Arc::new(format!("catalog trust file: {error}")),
                file_io,
            })
        }));
    }

    pub(crate) fn error(&self) -> Option<Arc<String>> {
        self.unknown
            .load_full()
            .or_else(|| self.error.load().as_ref().map(|error| error.detail.clone()))
    }

    /// What failed during trust processing, and whether it was a file operation.
    pub(crate) fn file_error(&self) -> Option<(Arc<String>, bool)> {
        self.error
            .load()
            .as_ref()
            .map(|error| (error.detail.clone(), error.file_io))
    }

    fn lock(&self) -> MutexGuard<'_, Option<Active>> {
        self.active.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Publish the trust state found on disk. `root` signs the key lists, if this
    /// build uses them. A failed start is retried with the same values.
    pub fn start(
        &self,
        file: PathBuf,
        root: Option<String>,
        store: &CatalogStore,
        at_ms: i64,
    ) -> io::Result<()> {
        let _ = self.start.set((file, root));
        self.ensure_started(store, at_ms)
    }

    pub(crate) fn ensure_started(&self, store: &CatalogStore, at_ms: i64) -> io::Result<()> {
        let mut active = self.lock();
        if active.is_some() {
            return Ok(());
        }
        let (file, root) = self
            .start
            .get()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        let result = match root {
            Some(root) => self.initialize_fleet(&mut active, file.clone(), root, store, at_ms),
            None => self.initialize(&mut active, file.clone(), store, at_ms),
        };
        self.record_result(match &result {
            Ok(()) => Ok(()),
            Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
        });
        result
    }

    pub(crate) fn is_started(&self) -> bool {
        self.lock().is_some()
    }

    fn initialize(
        &self,
        active: &mut Option<Active>,
        file: PathBuf,
        store: &CatalogStore,
        at_ms: i64,
    ) -> io::Result<()> {
        let path = beside(&file, RECORD_NAME)?;
        let public = classify_read(read_catalog_trust(&file))?;
        let saved: Disk<CatalogTrustStatus> = classify_read(read_json(&path))?;
        let previous = saved.value.filter(|_| verify_private(&path).is_ok());
        let has_catalog = has_catalog(store)?;
        let rollout = !saved.present && !public.present && has_catalog;
        let mut status = if let Some(previous) = &previous {
            previous.clone()
        } else if let Some(trust) = &public.value {
            status_of(trust)
        } else {
            let state = if has_catalog {
                Verified
            } else {
                FirstReleasePending
            };
            let mut initial = next_status(state, at_ms, 0, "")?;
            if rollout {
                initial.trust.since_ms = 0;
            }
            initial
        };

        // A withdrawal by a build with a key list must not be undone here.
        if let Some(withdrawn) = public.value.as_ref().filter(|trust| {
            trust.state == Withdrawn && previous.as_ref().is_none_or(|s| s.trust.state != Withdrawn)
        }) {
            status = status_of(withdrawn);
        } else if status.trust.state == FirstReleasePending && has_catalog {
            status = next_status(Verified, at_ms, status.trust.key_list_seq, "")?;
        } else if previous.as_ref().map(|s| &s.trust) != public.value.as_ref() {
            status.trust.id = random_id()?;
            status.trust.since_ms = at_ms.max(1);
        }

        let changed_at_boot = [previous.as_ref().map(|s| &s.trust), public.value.as_ref()]
            .into_iter()
            .flatten()
            .any(|old| old.id != status.trust.id || old.state != status.trust.state)
            || (previous.is_none() && public.value.is_none() && (saved.present || public.present));
        let active = active.insert(Active {
            file_pending: public.value.as_ref() != Some(&status.trust)
                || verify_private(&file).is_err(),
            record_pending: previous.as_ref() != Some(&status),
            notify_pending: changed_at_boot.then_some(Timestamp(at_ms)),
            public: public.value,
            file,
            path,
            record: Record::new(status),
            unknown: None,
            needs_fetch: false,
            proven: true,
            found_withdrawal: false,
            pinned_start: false,
        });
        // A computed trust state can be served even when disk space or permissions
        // prevent the projection from being written. Status is the fallback.
        self.publish_status(active);
        self.synchronize(active, store)
    }

    /// Under a key list, a start never says `verified` anew. It repeats what was
    /// said before, or nothing.
    fn initialize_fleet(
        &self,
        active: &mut Option<Active>,
        file: PathBuf,
        root: &str,
        store: &CatalogStore,
        at_ms: i64,
    ) -> io::Result<()> {
        let path = beside(&file, STATE_NAME)?;
        let public = classify_read(read_catalog_trust(&file))?;
        let saved: Disk<Record> = classify_read(read_json(&path))?;
        let saved_present = saved.present;
        let saved = saved.value.filter(|_| verify_private(&path).is_ok());
        let saved_state = saved.as_ref().map(|saved| saved.status.trust.state);
        let public_state = public.value.as_ref().map(|public| public.state);
        let found_withdrawal = [(saved_present, saved_state), (public.present, public_state)]
            .into_iter()
            .any(|(present, state)| present && state.is_none_or(|state| state == Withdrawn));
        let known = saved.is_some();
        let pinned = beside(&file, RECORD_NAME)?;
        let pinned = read_json::<CatalogTrustStatus>(&pinned)
            .ok()
            .filter(|_| verify_private(&pinned).is_ok());
        let pinned_start = !found_withdrawal
            && public.value.as_ref().is_some_and(|trust| {
                trust.state == Verified
                    && trust.key_list_seq == 0
                    && pinned.as_ref().is_some_and(|pinned| &pinned.trust == trust)
            })
            && saved.as_ref().is_none_or(|saved| {
                saved.status.trust.key_list_seq == 0
                    && saved.conflict.is_none()
                    && saved
                        .keys
                        .as_ref()
                        .is_none_or(|keys| keys.refuted.is_empty())
            });
        let mut unknown = None;
        let mut needs_fetch = false;
        let mut record = match (saved, &public.value) {
            (Some(saved), _) => saved,
            (None, Some(trust)) => Record {
                announced: Some(trust.id.clone()),
                ..Record::new(status_of(trust))
            },
            (None, None) => {
                // Nothing here can tell whether a newer list was used.
                if has_catalog(store)? {
                    needs_fetch = true;
                    unknown = Some("both catalog trust files are missing".to_owned());
                }
                Record::new(next_status(FirstReleasePending, at_ms, 0, "")?)
            }
        };
        let saved_seq = match &record.keys {
            Some(keys) if keys.root_id == root => keys.list_seq,
            Some(keys) => {
                let public = public.value.as_ref().map(|public| public.key_list_seq);
                let old = [record.old_roots_seq, record.missing_seq, public];
                record.old_roots_seq = old.into_iter().flatten().chain([keys.list_seq]).max();
                record.missing_seq = None;
                0
            }
            None => 0,
        };
        let trust = &record.status.trust;
        // After a change of the root, the public file still counts for the old one.
        let same_root = saved_seq > 0 || !known;
        let same_id = public.value.as_ref().map(|public| &public.id) == Some(&trust.id);
        match &public.value {
            Some(public) if pinned_start => record.status = status_of(public),
            // The public file is written before the record. What it says about a
            // newer list, or about a withdrawal, was not finished.
            Some(public) if public.key_list_seq > saved_seq && same_root => {
                // Without the record, or up to the sequences of an earlier root, that
                // list can also be one of that root. Then any fresh list will do.
                let seq = Some(public.key_list_seq);
                if known && seq > record.old_roots_seq {
                    record.missing_seq = seq;
                }
                needs_fetch = true;
                record.status = status_of(public);
                if public.state != Withdrawn {
                    unknown = Some(format!(
                        "the catalog trust file names signing key list {}, which is not here",
                        public.key_list_seq
                    ));
                }
            }
            Some(public) if public.state == Withdrawn && trust.state != Withdrawn => {
                needs_fetch = true;
                record.status = status_of(public);
            }
            None if known && trust.state == Verified => {
                needs_fetch = true;
                unknown = Some(
                    "the catalog trust file is missing; waiting for a signing key list".to_owned(),
                );
            }
            // It may name copies that other programs were told to throw away.
            Some(public) if public.state == Verified && trust.state == Verified && !same_id => {
                unknown = Some("the catalog trust file is from another time".to_owned());
            }
            _ => {}
        }
        if record.status.trust.state == Verified && unknown.is_some() {
            // Other programs may have thrown away the copies that this id stands for.
            record.status.trust.id = random_id()?;
            record.status.trust.since_ms = at_ms.max(1);
        }
        // A stop can have come between the files and the announcement.
        let trust = &record.status.trust;
        let announced = record.announced.as_ref() == Some(&trust.id);
        let active = active.insert(Active {
            file_pending: public.value.as_ref() != Some(&record.status.trust)
                || verify_private(&file).is_err(),
            // The proof decides later whether there is anything to save.
            record_pending: known,
            notify_pending: (known && !announced && trust.state != FirstReleasePending)
                .then_some(Timestamp(at_ms)),
            public: public.value,
            file,
            path,
            record,
            unknown,
            needs_fetch,
            proven: false,
            found_withdrawal,
            pinned_start,
        });
        self.publish_status(active);
        self.synchronize(active, store)
    }

    fn write(&self, path: &Path, body: &impl Serialize) -> io::Result<()> {
        #[cfg(test)]
        if self.denied_write.lock().unwrap().as_deref() == Some(path) {
            return Err(io::Error::other("injected trust write failure"));
        }
        files::replace_json(path, body)
    }

    pub(crate) fn snapshot(&self) -> Option<CatalogTrustStatus> {
        self.current.load().as_deref().cloned()
    }

    fn publish_status(&self, active: &Active) {
        let known = active.unknown.is_none();
        let mut status = active.record.status.clone();
        if let Some(public) = active.public.as_ref().filter(|_| active.waits_for_proof()) {
            status.trust = public.clone();
        }
        self.current.store(known.then(|| Arc::new(status)));
        self.unknown.store(active.unknown.clone().map(Arc::new));
    }

    fn enqueue(&self, trust: &CatalogTrust) {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(CatalogTrustEvent {
                state: trust.state,
                id: trust.id.clone(),
            });
        self.changed.notify_one();
    }

    pub(crate) fn next_event(&self) -> Option<CatalogTrustEvent> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .front()
            .cloned()
    }

    pub(crate) fn event_published(&self) {
        let sent = self
            .events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front();
        // The next write of the record includes it.
        *self.delivered.lock().unwrap_or_else(|p| p.into_inner()) = sent.map(|event| event.id);
    }

    pub(crate) async fn changed(&self) {
        self.changed.notified().await;
    }

    /// Bring both files and the announcement up to date.
    fn synchronize(&self, active: &mut Active, store: &CatalogStore) -> io::Result<()> {
        if active.record.keys.is_some() {
            let delivered = self.delivered.lock().unwrap_or_else(|p| p.into_inner());
            if delivered.is_some() && active.record.announced != *delivered {
                active.record.announced = delivered.clone();
                active.record_pending = true;
            }
        }
        // The public file goes first when it says something new, so that a stop in
        // between never leaves it with the state from before. A new sequence alone
        // goes the other way: a sequence in the public file has to be explained.
        let public = active.public.as_ref().filter(|_| active.unknown.is_none());
        let same_period = public.map(|trust| &trust.id) == Some(&active.record.status.trust.id);
        if same_period && active.record_pending && active.record.keys.is_some() {
            self.write_record(active)?;
        }
        let mut unwritten = Ok(());
        if active.unknown.is_some() {
            files::remove(&active.file)?;
            active.public = None;
        } else if active.file_pending && !active.waits_for_proof() {
            match self.write_public(active) {
                Ok(()) => {
                    active.file_pending = false;
                    active.public = Some(active.record.status.trust.clone());
                }
                // Programs that read only this file must not go on with the state
                // before the withdrawal. Without the file they ask the module.
                Err(error) if active.record.status.trust.state == Withdrawn => {
                    unwritten = Err(match files::remove(&active.file) {
                        Ok(()) => error,
                        Err(kept) => io::Error::new(
                            error.kind(),
                            format!("{error}; the old file still says otherwise: {kept}"),
                        ),
                    });
                }
                Err(error) => return Err(error),
            }
        }
        if active.record_pending {
            self.write_record(active)?;
        }
        let silent = active.unknown.is_some() || active.waits_for_proof();
        if let Some(at) = active.notify_pending.filter(|_| !silent) {
            files::point(store.path(), "catalog version")?;
            store
                .advance_catalog_version_for_trust(at)
                .map_err(io::Error::other)?;
            active.notify_pending = None;
            self.enqueue(&active.record.status.trust);
        }
        unwritten
    }

    fn write_public(&self, active: &Active) -> io::Result<()> {
        let dir = active
            .file
            .parent()
            .expect("initialized trust path has a parent");
        if !dir.is_dir() {
            create_private_dir(dir)?;
        }
        self.write(&active.file, &active.record.status.trust)
    }

    fn write_record(&self, active: &mut Active) -> io::Result<()> {
        self.write(&active.path, &active.record)?;
        active.record_pending = false;
        Ok(())
    }

    /// A pinned key verified the first release. Under a key list, only
    /// [`Self::verified`] may say so.
    pub fn first_release_committed(&self, store: &CatalogStore) -> io::Result<()> {
        let mut active = self.lock();
        if let Some(active) = active.as_mut().filter(|active| {
            active.record.keys.is_none()
                && self.start.get().is_none_or(|(_, root)| root.is_none())
                && active.record.status.trust.state == FirstReleasePending
        }) {
            let seq = active.record.status.trust.key_list_seq;
            let status = next_status(Verified, crate::route::now_ms(), seq, "")?;
            self.write(&active.file, &status.trust)?;
            active.record.status = status;
            active.file_pending = false;
            active.record_pending = true;
            active.notify_pending = Some(Timestamp(crate::route::now_ms()));
            self.publish_status(active);
            self.synchronize(active, store)?;
        }
        Ok(())
    }

    fn change(
        &self,
        store: &CatalogStore,
        change: impl FnOnce(&mut Active) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut active = self.lock();
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        let before = (active.record.clone(), active.unknown.clone());
        change(active)?;
        let trust = &active.record.status.trust;
        active.record_pending |= active.record != before.0;
        active.file_pending |= *trust != before.0.status.trust || before.1.is_some();
        if trust.id != before.0.status.trust.id {
            active.notify_pending = Some(Timestamp(crate::route::now_ms()));
        }
        self.publish_status(active);
        self.synchronize(active, store)
    }

    fn read<T>(&self, read: impl FnOnce(&Active) -> T) -> Option<T> {
        self.lock().as_ref().map(read)
    }

    /// The saved key lists.
    pub(crate) fn keys(&self) -> KeyState {
        let keys = self.read(|active| active.record.keys.clone());
        keys.flatten().unwrap_or_default()
    }

    pub(crate) fn id(&self) -> String {
        let id = self.read(|active| active.record.status.trust.id.clone());
        id.unwrap_or_default()
    }

    /// The durable record holds everything that was decided.
    pub(crate) fn is_saved(&self) -> bool {
        self.read(|active| !active.record_pending) == Some(true)
    }

    /// What a key list has to reach before it counts, and whether only one that
    /// arrives now does.
    pub(crate) fn needed_list(&self) -> (u64, bool) {
        let needed = |active: &Active| (active.record.missing_seq.unwrap_or(0), active.needs_fetch);
        self.read(needed).unwrap_or_default()
    }

    pub(crate) fn conflict(&self) -> Option<Box<Conflict>> {
        self.read(|active| active.record.conflict.clone()).flatten()
    }

    /// Save the key lists in force. This says nothing about the catalog.
    pub(crate) fn save_keys(&self, store: &CatalogStore, keys: KeyState) -> io::Result<()> {
        self.change(store, |active| {
            self.leave_root(active, &keys)?;
            accept_keys(active, keys);
            Ok(())
        })
    }

    /// The sequence in the public file belongs to the old root. A stop after the new
    /// root was saved must not turn it into one of the new root.
    fn leave_root(&self, active: &mut Active, keys: &KeyState) -> io::Result<()> {
        let old = active.record.keys.as_ref();
        if old.is_none_or(|old| old.root_id == keys.root_id) {
            return Ok(());
        }
        if let Some(public) = &mut active.public {
            public.key_list_seq = 0;
            self.write(&active.file, public)?;
        }
        active.record.status.trust.key_list_seq = 0;
        Ok(())
    }

    pub(crate) fn save_conflict(
        &self,
        store: &CatalogStore,
        conflict: Option<Box<Conflict>>,
    ) -> io::Result<()> {
        self.change(store, |active| {
            active.record.conflict = conflict;
            Ok(())
        })
    }

    /// Say that nobody can tell now whether the catalog may be used.
    pub(crate) fn unknown(&self, store: &CatalogStore, why: String) -> io::Result<()> {
        self.change(store, |active| {
            // A withdrawal stays one until a proof ends it.
            if active.record.status.trust.state == Verified {
                active.unknown = Some(why);
            }
            Ok(())
        })
    }

    /// Both trust files were readable or missing at the start, neither named a
    /// withdrawal, and there is none now.
    pub(crate) fn never_withdrawn(&self) -> bool {
        self.read(|active| {
            !active.found_withdrawal && active.record.status.trust.state != Withdrawn
        }) == Some(true)
    }

    pub(crate) fn pinned_start(&self) -> bool {
        self.read(|active| {
            active.pinned_start
                && active.unknown.is_none()
                && active.record.status.trust.state == Verified
                && active.record.status.trust.key_list_seq == 0
        }) == Some(true)
    }

    /// Publish that replay is pending without changing the public pinned trust file.
    pub(crate) fn pinned_proof_pending(&self, store: &CatalogStore) -> io::Result<()> {
        self.change(store, |active| {
            active.record.status.proof_pending = true;
            Ok(())
        })
    }

    /// Whether other programs may have copies of a catalog from here.
    pub(crate) fn is_used(&self) -> bool {
        let state = |active: &Active| (active.unknown.is_none(), active.record.status.trust.state);
        self.read(state)
            .is_some_and(|state| state != (true, FirstReleasePending))
    }

    /// Nobody can show that the next proven catalog contains the copies that other
    /// programs made under this id, so it gets a new one. The public file stays as it
    /// is until then.
    pub(crate) fn renew(&self, store: &CatalogStore) -> io::Result<()> {
        self.change(store, |active| {
            if active.record.status.trust.state == Verified {
                active.record.status.trust.id = random_id()?;
                active.record.status.trust.since_ms = crate::route::now_ms();
                active.proven = false;
            }
            Ok(())
        })
    }

    /// The list in force refuses the stored catalog. `proof_pending` means that
    /// another installation can end it.
    pub(crate) fn withdraw(
        &self,
        store: &CatalogStore,
        keys: KeyState,
        reason: &str,
        proof_pending: bool,
    ) -> io::Result<()> {
        self.change(store, |active| {
            if active.record.status.trust.state == Withdrawn {
                self.leave_root(active, &keys)?;
            }
            let seq = keys.list_seq;
            accept_keys(active, keys);
            active.unknown = None;
            let status = &mut active.record.status;
            if status.trust.state != Withdrawn {
                *status = next_status(Withdrawn, crate::route::now_ms(), seq, reason)?;
            }
            status.trust.key_list_seq = seq;
            status.trust.reason = reason.into();
            status.proof_pending = proof_pending;
            Ok(())
        })
    }

    /// The stored rows are proven, or a new computer got them from active keys alone, and
    /// the list `seq` permits them. This is the only way to `verified` under a key list.
    /// `proof_pending` means that a retired
    /// key's cutoff has to be checked yet.
    pub(crate) fn verified(
        &self,
        store: &CatalogStore,
        seq: u64,
        proof_pending: bool,
    ) -> io::Result<()> {
        self.verified_with_id(store, seq, proof_pending, None)
    }

    pub(crate) fn verified_with_id(
        &self,
        store: &CatalogStore,
        seq: u64,
        proof_pending: bool,
        replacement_id: Option<String>,
    ) -> io::Result<()> {
        self.change(store, |active| {
            active.unknown = None;
            active.proven = true;
            active.record.conflict = None;
            let status = &mut active.record.status;
            if status.trust.state != Verified {
                *status = next_status(Verified, crate::route::now_ms(), seq, "")?;
            }
            if let Some(id) = replacement_id.filter(|id| *id != status.trust.id) {
                status.trust.id = id;
                status.trust.since_ms = crate::route::now_ms().max(1);
            }
            status.trust.key_list_seq = seq;
            status.proof_pending = proof_pending;
            Ok(())
        })
    }

    /// The catalog is withdrawn, without any file that says so.
    #[cfg(test)]
    pub(crate) fn withdrawn_for_tests(&self) {
        let status = CatalogTrustStatus {
            trust: CatalogTrust {
                format: CatalogTrustFormat::V1,
                state: Withdrawn,
                id: "00000000000000000000000000000001".into(),
                since_ms: 1,
                key_list_seq: 1,
                reason: "a test".into(),
            },
            proof_pending: false,
        };
        self.current.store(Some(Arc::new(status)));
    }

    /// From now on, writing the trust file at `path` fails.
    #[cfg(test)]
    pub(crate) fn deny_write_for_tests(&self, path: Option<PathBuf>) {
        *self.denied_write.lock().unwrap() = path;
    }

    #[cfg(test)]
    pub(crate) fn recheck_for_tests(&self, store: &CatalogStore) {
        self.recheck(store).unwrap();
    }

    fn recheck(&self, store: &CatalogStore) -> io::Result<()> {
        let mut active = self.lock();
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if active.unknown.is_none() {
            active.file_pending |=
                read_public(&active.file).as_ref() != Some(&active.record.status.trust);
        }
        self.synchronize(active, store)
    }
}

impl Active {
    fn waits_for_proof(&self) -> bool {
        self.record.status.trust.state == Verified && !self.proven
    }
}

fn accept_keys(active: &mut Active, keys: KeyState) {
    active.record.missing_seq = None;
    active.needs_fetch = false;
    active.record.keys = Some(keys);
}

fn beside(file: &Path, name: &str) -> io::Result<PathBuf> {
    let dir = file
        .parent()
        .ok_or_else(|| io::Error::other("trust path has no parent"))?;
    Ok(dir.join(name))
}

fn has_catalog(store: &CatalogStore) -> io::Result<bool> {
    let cursor = store.latest_store_release().map_err(io::Error::other)?;
    Ok(cursor.is_some())
}

fn status_of(trust: &CatalogTrust) -> CatalogTrustStatus {
    CatalogTrustStatus {
        trust: trust.clone(),
        proof_pending: false,
    }
}

pub async fn run_recheck(store: Arc<CatalogStore>, signals: Arc<crate::signals::Signals>) {
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + RECHECK, RECHECK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let (store, signals) = (Arc::clone(&store), Arc::clone(&signals));
        if let Err(error) = tokio::task::spawn_blocking(move || {
            let manager = &signals.catalog_trust;
            if !manager.is_started() {
                let _ = manager.ensure_started(&store, crate::route::now_ms());
                return;
            }
            manager.record_result(manager.recheck(&store).and_then(|()| {
                if signals.store_applied_release().is_some() {
                    manager.first_release_committed(&store)?;
                }
                Ok(())
            }));
        })
        .await
        {
            tracing::warn!(error = %error, "trust file check task did not complete");
        }
    }
}

fn next_status(
    state: CatalogTrustState,
    at_ms: i64,
    key_list_seq: u64,
    reason: &str,
) -> io::Result<CatalogTrustStatus> {
    Ok(CatalogTrustStatus {
        trust: CatalogTrust {
            format: CatalogTrustFormat::V1,
            state,
            id: random_id()?,
            since_ms: at_ms.max(1),
            key_list_seq,
            reason: reason.into(),
        },
        proof_pending: false,
    })
}

pub(crate) fn random_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("could not generate a catalog trust id"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn read_public(path: &Path) -> Option<CatalogTrust> {
    let trust = read_catalog_trust(path).ok()?;
    verify_private(path).ok()?;
    Some(trust)
}

struct Disk<T> {
    value: Option<T>,
    present: bool,
}

fn classify_read<T>(result: io::Result<T>) -> io::Result<Disk<T>> {
    match result {
        Ok(value) => Ok(Disk {
            value: Some(value),
            present: true,
        }),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(Disk {
            value: None,
            present: true,
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Disk {
            value: None,
            present: false,
        }),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
