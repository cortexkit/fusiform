//! Model Catalog owns the durable record and its reader-facing projection.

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
    store_poll::{Approval, Floor, StartCheck},
};

use CatalogTrustState::{FirstReleasePending, Verified, Withdrawn};

const RECORD_NAME: &str = "catalog-trust-record.json";
const RECHECK: Duration = Duration::from_secs(60);

pub fn installed_path() -> Result<PathBuf, cortexkit_paths::PathsError> {
    cortexkit_paths::cortexkit_data_dir().map(|dir| catalog_trust_path(&dir))
}

/// What a signing-key list says about the catalog in use.
#[derive(Debug)]
pub(crate) struct KeyListJudgment {
    pub(crate) key_list_seq: u64,
    /// Whether this list was saved by an earlier run, not just bundled.
    pub(crate) list_saved: bool,
    /// The daemon or the model store gave this list to this process.
    pub(crate) list_fetched: bool,
    /// Why the catalog may not be used, if the list withdraws it.
    pub(crate) withdrawal: Option<String>,
    /// A retired or compromised key has a cutoff whose snapshot has not been
    /// checked yet.
    pub(crate) proof_pending: bool,
}

#[derive(Debug, Default)]
pub struct TrustManager {
    start: OnceLock<(PathBuf, StartCheck)>,
    active: Mutex<Option<Active>>,
    // Readers see the last published status even while a writer commits a catalog.
    current: arc_swap::ArcSwapOption<Record>,
    events: Mutex<VecDeque<CatalogTrustEvent>>,
    changed: Notify,
    error: arc_swap::ArcSwapOption<String>,
    #[cfg(test)]
    denied_write: Mutex<Option<PathBuf>>,
}

/// The durable record. Key list sequences start again at 1 under a new root, so
/// the sequence in the status means nothing without the root it belongs to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    status: CatalogTrustStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_list_root: Option<String>,
    /// The releases last reported verified under that root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    floor: Option<Floor>,
}

#[derive(Debug)]
struct Active {
    file: PathBuf,
    record: PathBuf,
    status: CatalogTrustStatus,
    key_list_root: Option<String>,
    floor: Option<Floor>,
    // Retry from the first unfinished write without changing the trust id.
    file_pending: bool,
    record_pending: bool,
    // The public file already says withdrawn, but the key list that caused it is
    // not saved. The record and the event must wait for it.
    commit_pending: bool,
    notify_pending: Option<Timestamp>,
}

impl Active {
    fn durable(&self) -> Record {
        Record {
            status: self.status.clone(),
            key_list_root: self.key_list_root.clone(),
            floor: self.floor.clone(),
        }
    }
}

impl TrustManager {
    /// The root of this build. It cannot change while the module runs.
    fn root(&self) -> Option<String> {
        let (_, check) = self.start.get()?;
        check.root_id().map(str::to_owned)
    }

    /// The last sequence accepted under this build's root, or zero.
    fn accepted_seq(&self, active: &Active) -> u64 {
        if active.key_list_root == self.root() {
            active.status.trust.key_list_seq
        } else {
            0
        }
    }

    /// The newest key list sequence accepted here, or zero if none is known.
    pub(crate) fn newest_accepted_seq(&self) -> u64 {
        let current = self.current.load();
        current
            .as_ref()
            .filter(|current| current.key_list_root == self.root())
            .map_or(0, |current| current.status.trust.key_list_seq)
    }

    /// The releases last reported verified under this build's root.
    pub(crate) fn floor(&self) -> Option<Floor> {
        let current = self.current.load();
        let current = current.as_ref()?;
        (current.key_list_root == self.root())
            .then(|| current.floor.clone())
            .flatten()
    }

    pub fn record_result(&self, result: io::Result<()>) {
        self.error.store(result.err().map(|error| {
            let detail = format!("catalog trust file: {error}");
            eprintln!("fusiform: {detail}");
            Arc::new(detail)
        }));
    }

    pub(crate) fn error(&self) -> Option<Arc<String>> {
        self.error.load_full()
    }

    fn lock(&self) -> MutexGuard<'_, Option<Active>> {
        self.active.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Compare the stored catalog with the key list on disk, then publish its
    /// trust state. A failed start is retried with the same check.
    pub fn start(
        &self,
        file: PathBuf,
        check: StartCheck,
        store: &CatalogStore,
        at_ms: i64,
    ) -> io::Result<()> {
        let _ = self.start.set((file, check));
        self.ensure_started(store, at_ms)
    }

    pub(crate) fn ensure_started(&self, store: &CatalogStore, at_ms: i64) -> io::Result<()> {
        let mut active = self.lock();
        if active.is_some() {
            return Ok(());
        }
        let (file, check) = self
            .start
            .get()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        let result = self.initialize_locked(
            &mut active,
            file.clone(),
            |floor| check.judge_stored(store, floor),
            store,
            at_ms,
        );
        self.record_result(
            result
                .as_ref()
                .copied()
                .map_err(|error| io::Error::new(error.kind(), error.to_string())),
        );
        result
    }

    fn initialize_locked(
        &self,
        active: &mut Option<Active>,
        file: PathBuf,
        judge: impl FnOnce(Option<&Floor>) -> Result<Option<KeyListJudgment>, String>,
        store: &CatalogStore,
        at_ms: i64,
    ) -> io::Result<()> {
        let dir = file
            .parent()
            .ok_or_else(|| io::Error::other("trust path has no parent"))?;
        let record = dir.join(RECORD_NAME);
        let public = classify_read(read_catalog_trust(&file))?;
        let saved: Disk<Record> = classify_read(read_json(&record))?;
        let recorded = saved.value.filter(|_| verify_private(&record).is_ok());
        let root = self.root();
        // Without a record, assume that the file's sequence belongs to this root.
        // That can only keep a withdrawal, never end one.
        let previous_root = recorded
            .as_ref()
            .map_or_else(|| root.clone(), |saved| saved.key_list_root.clone());
        let same_root = previous_root == root;
        let previous = recorded.as_ref().map(|saved| saved.status.clone());
        let floor = recorded
            .as_ref()
            .filter(|_| same_root)
            .and_then(|saved| saved.floor.clone());
        let judgment = judge(floor.as_ref());
        // The highest sequence that either file names under this root.
        let accepted = [previous.as_ref().map(|s| &s.trust), public.value.as_ref()]
            .into_iter()
            .flatten()
            .filter(|_| same_root)
            .map(|trust| trust.key_list_seq)
            .max()
            .unwrap_or(0);
        // A withdrawal that could not be written removes the public file and then
        // saves its key list. If it stopped between the two, only a list fetched
        // now can tell what it was about.
        let fetched = matches!(&judgment, Ok(Some(list))
            if list.list_fetched && list.key_list_seq >= accepted);
        if root.is_some()
            && !public.present
            && !fetched
            && previous
                .as_ref()
                .is_some_and(|saved| saved.trust.state != Withdrawn)
        {
            return Err(io::Error::other(
                "the catalog trust file is missing; waiting for a signing key list from the daemon or the model store",
            ));
        }
        let has_catalog = store
            .latest_store_release()
            .map_err(io::Error::other)?
            .is_some();
        // The trust file exists before a key list is saved. If one was saved,
        // missing trust files were deleted, and this is not an upgrade.
        let known_list = match &judgment {
            Ok(judgment) => judgment.as_ref().is_some_and(|list| list.list_saved),
            Err(_) => true,
        };
        let rollout = !saved.present && !public.present && has_catalog && !known_list;
        let mut status = if let Some(previous) = &previous {
            previous.clone()
        } else if let Some(trust) = &public.value {
            CatalogTrustStatus {
                trust: trust.clone(),
                proof_pending: false,
            }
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

        // A withdrawal reaches the public file before the record. An interrupted
        // withdrawal or restored record must not re-enable a catalog readers have
        // already been told to stop using. Only recovery can make it verified.
        if let Some(withdrawn) = public.value.as_ref().filter(|trust| {
            trust.state == Withdrawn
                && previous.as_ref().is_none_or(|s| {
                    s.trust.state != Withdrawn || s.trust.key_list_seq < trust.key_list_seq
                })
        }) {
            status.trust = withdrawn.clone();
            status.proof_pending = false;
        } else if status.trust.state == FirstReleasePending && has_catalog && root.is_none() {
            status = next_status(Verified, at_ms, status.trust.key_list_seq, "")?;
        } else if previous.as_ref().map(|s| &s.trust) != public.value.as_ref() {
            status.trust.id = random_id()?;
            status.trust.since_ms = at_ms.max(1);
        }

        let mut key_list_root = previous_root;
        let unjudged = match judgment {
            Ok(None) => None,
            Ok(Some(judgment)) => {
                // An older list than the one accepted says nothing new. The poller
                // waits for the missing one.
                if judgment.key_list_seq >= accepted {
                    judge_start(&mut status, same_root, judgment, at_ms)?;
                    key_list_root = root;
                }
                None
            }
            // Without the comparison, only an intact file can be repeated.
            Err(reason) if public.value.as_ref() == Some(&status.trust) => Some(reason),
            Err(reason) => return Err(io::Error::other(reason)),
        };

        let changed_at_boot = [previous.as_ref().map(|s| &s.trust), public.value.as_ref()]
            .into_iter()
            .flatten()
            .any(|old| old.id != status.trust.id || old.state != status.trust.state)
            || (previous.is_none()
                && public.value.is_none()
                && (saved.present || public.present || (known_list && has_catalog)));
        // A computed trust state can be served even when disk space or permissions
        // prevent the projection from being written. Status is the fallback.
        let durable = Record {
            status: status.clone(),
            key_list_root: key_list_root.clone(),
            floor: floor.clone(),
        };
        self.current.store(Some(Arc::new(durable.clone())));
        let active = active.insert(Active {
            file_pending: public.value.as_ref() != Some(&status.trust)
                || verify_private(&file).is_err(),
            record_pending: recorded.as_ref() != Some(&durable),
            commit_pending: false,
            notify_pending: changed_at_boot.then_some(Timestamp(at_ms)),
            file,
            record,
            status,
            key_list_root,
            floor,
        });
        self.synchronize(active, store)?;
        unjudged.map_or(Ok(()), |reason| Err(io::Error::other(reason)))
    }

    #[cfg(test)]
    pub(crate) fn deny_write(&self, path: Option<PathBuf>) {
        *self.denied_write.lock().unwrap() = path;
    }

    fn write(&self, path: &Path, body: &impl Serialize) -> io::Result<()> {
        #[cfg(test)]
        if self.denied_write.lock().unwrap().as_deref() == Some(path) {
            return Err(io::Error::other("injected trust write failure"));
        }
        files::replace_json(path, body)
    }

    pub(crate) fn snapshot(&self) -> Option<CatalogTrustStatus> {
        self.current
            .load()
            .as_ref()
            .map(|current| current.status.clone())
    }

    fn publish_status(&self, active: &Active) {
        self.current.store(Some(Arc::new(active.durable())));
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
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front();
    }

    pub(crate) async fn changed(&self) {
        self.changed.notified().await;
    }

    fn finish_transition(&self, active: &mut Active, store: &CatalogStore) -> io::Result<()> {
        active.record_pending = true;
        active.notify_pending = Some(Timestamp(crate::route::now_ms()));
        self.synchronize(active, store)
    }

    fn write_public(&self, active: &Active) -> io::Result<()> {
        let dir = active
            .file
            .parent()
            .expect("initialized trust path has a parent");
        if !dir.is_dir() {
            create_private_dir(dir)?;
        }
        self.write(&active.file, &active.status.trust)
    }

    fn synchronize(&self, active: &mut Active, store: &CatalogStore) -> io::Result<()> {
        let mut unwritten = Ok(());
        if active.file_pending {
            match self.write_public(active) {
                Ok(()) => active.file_pending = false,
                // Programs that read only this file must not go on with the state
                // before the withdrawal. Without the file they ask the module.
                Err(error) if active.status.trust.state == Withdrawn => {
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
        if active.commit_pending {
            return unwritten;
        }
        if active.record_pending {
            self.write(&active.record, &active.durable())?;
            active.record_pending = false;
        }
        if let Some(at) = active.notify_pending {
            store
                .advance_catalog_version_for_trust(at)
                .map_err(io::Error::other)?;
            active.notify_pending = None;
            self.enqueue(&active.status.trust);
        }
        unwritten
    }

    /// A pinned key verified the first release. Under a key list, only
    /// [`Self::catalog_verified`] may say so.
    pub fn first_release_committed(&self, store: &CatalogStore) -> io::Result<()> {
        if self.root().is_some() {
            return Ok(());
        }
        let mut active = self.lock();
        if let Some(active) = active
            .as_mut()
            .filter(|a| a.status.trust.state == FirstReleasePending)
        {
            let status = next_status(
                Verified,
                crate::route::now_ms(),
                active.status.trust.key_list_seq,
                "",
            )?;
            self.publish_verified(active, store, status)?;
        }
        Ok(())
    }

    fn publish_verified(
        &self,
        active: &mut Active,
        store: &CatalogStore,
        status: CatalogTrustStatus,
    ) -> io::Result<()> {
        self.write(&active.file, &status.trust)?;
        active.status = status;
        active.file_pending = false;
        active.commit_pending = false;
        self.publish_status(active);
        self.finish_transition(active, store)
    }

    /// Publish the withdrawal, save the key list that caused it, then notify. If
    /// the public file cannot be written, the list is saved all the same, so that
    /// the next start derives the withdrawal from it.
    ///
    /// Repeating this for a withdrawal that did not finish completes it under
    /// the same id, so `commit_key_list` must be safe to repeat.
    pub(crate) fn withdraw(
        &self,
        store: &CatalogStore,
        key_list_seq: u64,
        reason: &str,
        proof_pending: bool,
        commit_key_list: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut active = self.lock();
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if active.status.trust.state != Withdrawn {
            let at_ms = crate::route::now_ms();
            // An older list can still show that an applied release is refused for
            // good. Only a list at or above the accepted one may end that.
            let seq = key_list_seq.max(self.accepted_seq(active));
            active.status = next_status(Withdrawn, at_ms, seq, reason)?;
            active.status.proof_pending = proof_pending;
            active.file_pending = true;
            active.record_pending = true;
            active.notify_pending = Some(Timestamp(at_ms));
            active.key_list_root = self.root();
        } else {
            let accepted = self.accepted_seq(active);
            if revise_withdrawal(
                &mut active.status,
                accepted,
                key_list_seq,
                reason,
                proof_pending,
            ) {
                active.file_pending = true;
                active.record_pending = true;
                active.key_list_root = self.root();
            }
        }
        // A flush failure can occur after the name has changed. Refuse reads
        // as soon as the write is attempted.
        active.commit_pending = true;
        self.publish_status(active);
        // Tried again, and reported, once the list is saved.
        let _ = self.synchronize(active, store);
        commit_key_list()?;
        active.commit_pending = false;
        self.synchronize(active, store)
    }

    /// The stored catalog holds exactly the approved releases. This is the only
    /// way to `verified` under a key list, and the only one out of a withdrawal.
    /// A list older than the one that withdrew the catalog cannot approve it.
    pub(crate) fn catalog_verified(
        &self,
        store: &CatalogStore,
        approval: Approval,
    ) -> io::Result<()> {
        let (key_list_seq, floor) = approval.into_parts();
        let mut active = self.lock();
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if key_list_seq < self.accepted_seq(active) {
            return Err(io::Error::other(
                "a newer signing key list than the approving one was accepted",
            ));
        }
        if active.status.trust.state == Verified {
            return self.update(active, store, key_list_seq, false, Some(floor));
        }
        active.floor = Some(floor);
        active.key_list_root = self.root();
        let status = next_status(Verified, crate::route::now_ms(), key_list_seq, "")?;
        self.publish_verified(active, store, status)
    }

    /// Record a saved key list that does not change whether the catalog may be
    /// used. The id stays, because readers' copies are as valid as before.
    pub(crate) fn key_list_accepted(
        &self,
        store: &CatalogStore,
        key_list_seq: u64,
        proof_pending: bool,
    ) -> io::Result<()> {
        let mut active = self.lock();
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if active.commit_pending || key_list_seq < self.accepted_seq(active) {
            return Ok(());
        }
        let floor = active.floor.clone();
        self.update(active, store, key_list_seq, proof_pending, floor)
    }

    /// Change what does not concern readers' copies. The id stays, and the public
    /// file is written only if its content differs.
    fn update(
        &self,
        active: &mut Active,
        store: &CatalogStore,
        key_list_seq: u64,
        proof_pending: bool,
        floor: Option<Floor>,
    ) -> io::Result<()> {
        let root = self.root();
        let mut status = active.status.clone();
        status.trust.key_list_seq = key_list_seq;
        if status.trust.state != FirstReleasePending {
            status.proof_pending = proof_pending;
        }
        if status != active.status || root != active.key_list_root || floor != active.floor {
            active.record_pending = true;
        }
        active.file_pending |= status.trust != active.status.trust;
        active.status = status;
        active.key_list_root = root;
        active.floor = floor;
        self.publish_status(active);
        self.synchronize(active, store)
    }

    fn recheck(&self, store: &CatalogStore) -> io::Result<()> {
        let mut active = self.lock();
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        active.file_pending |= read_public(&active.file).as_ref() != Some(&active.status.trust);
        self.synchronize(active, store)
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
            if manager.snapshot().is_none() {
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
            eprintln!("fusiform: trust file check task did not complete: {error}");
        }
    }
}

/// Update why the catalog is withdrawn within the same withdrawal.
fn revise_withdrawal(
    status: &mut CatalogTrustStatus,
    accepted_seq: u64,
    key_list_seq: u64,
    reason: &str,
    proof_pending: bool,
) -> bool {
    let known = (accepted_seq, status.proof_pending);
    if key_list_seq < known.0 || known == (key_list_seq, proof_pending) {
        return false;
    }
    // Under one list, a proven refusal is not reopened by a later start that no
    // longer knows the signers. Only the same finding may add the proof flag,
    // which an interrupted withdrawal did not get to record.
    if key_list_seq == known.0 && proof_pending && status.trust.reason != reason {
        return false;
    }
    status.trust.key_list_seq = key_list_seq;
    status.trust.reason = reason.into();
    status.proof_pending = proof_pending;
    true
}

fn judge_start(
    status: &mut CatalogTrustStatus,
    same_root: bool,
    judgment: KeyListJudgment,
    at_ms: i64,
) -> io::Result<()> {
    let KeyListJudgment {
        key_list_seq,
        withdrawal,
        proof_pending,
        ..
    } = judgment;
    let accepted = if same_root {
        status.trust.key_list_seq
    } else {
        0
    };
    match (status.trust.state, withdrawal) {
        (Withdrawn, Some(reason)) => {
            revise_withdrawal(status, accepted, key_list_seq, &reason, proof_pending);
        }
        (Verified, Some(reason)) => {
            *status = next_status(Withdrawn, at_ms, key_list_seq, &reason)?;
            status.proof_pending = proof_pending;
        }
        // Only a verified proof can end a withdrawal. Under a new root, the
        // sequence it must reach is the new list's.
        (Withdrawn, None) => {
            if !same_root {
                status.trust.key_list_seq = key_list_seq;
            }
        }
        (Verified | FirstReleasePending, _) => {
            status.trust.key_list_seq = accepted.max(key_list_seq);
            status.proof_pending = proof_pending && status.trust.state == Verified;
        }
    }
    Ok(())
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
