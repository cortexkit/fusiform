//! Model Catalog owns the durable record and its reader-facing projection.

use std::{
    collections::VecDeque,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use cortexkit_lease::{create_private_dir, create_private_file, durable_replace, verify_private};
use fusiform_core::Timestamp;
use fusiform_protocol::{
    catalog_trust_path, read_catalog_trust, CatalogTrust, CatalogTrustEvent, CatalogTrustFormat,
    CatalogTrustState, CatalogTrustStatus,
};
use fusiform_store::CatalogStore;
use serde::{de::DeserializeOwned, Serialize};
use tokio::sync::Notify;

use CatalogTrustState::{FirstReleasePending, Verified, Withdrawn};

const RECORD_NAME: &str = "catalog-trust-record.json";
const RECHECK: Duration = Duration::from_secs(60);

pub fn installed_path() -> Result<PathBuf, cortexkit_paths::PathsError> {
    cortexkit_paths::cortexkit_data_dir().map(|dir| catalog_trust_path(&dir))
}

#[derive(Debug, Default)]
pub struct TrustManager {
    active: Mutex<Option<Active>>,
    // Readers see the last published status even while a writer commits a catalog.
    current: arc_swap::ArcSwapOption<CatalogTrustStatus>,
    events: Mutex<VecDeque<CatalogTrustEvent>>,
    changed: Notify,
    error: arc_swap::ArcSwapOption<String>,
    #[cfg(test)]
    denied_write: Mutex<Option<PathBuf>>,
}

#[derive(Debug)]
struct Active {
    file: PathBuf,
    record: PathBuf,
    status: CatalogTrustStatus,
    // Retry from the first unfinished write without changing the trust id.
    file_pending: bool,
    record_pending: bool,
    notify_pending: Option<Timestamp>,
}

impl TrustManager {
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

    pub fn initialize(&self, file: PathBuf, store: &CatalogStore, at_ms: i64) -> io::Result<()> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let dir = file
            .parent()
            .ok_or_else(|| io::Error::other("trust path has no parent"))?;
        let record = dir.join(RECORD_NAME);
        let public = classify_read(read_catalog_trust(&file))?;
        let saved: Disk<CatalogTrustStatus> = classify_read(read_json(&record))?;
        let previous = saved.value.filter(|_| verify_private(&record).is_ok());
        let has_catalog = store
            .latest_store_release()
            .map_err(io::Error::other)?
            .is_some();
        let rollout = !saved.present && !public.present && has_catalog;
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
            trust.state == Withdrawn && previous.as_ref().is_none_or(|s| s.trust.state != Withdrawn)
        }) {
            status.trust = withdrawn.clone();
            status.proof_pending = false;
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
        // A computed trust state can be served even when disk space or permissions
        // prevent the projection from being written. Status is the fallback.
        self.publish_status(&status);
        let active = active.insert(Active {
            file_pending: public.value.as_ref() != Some(&status.trust)
                || verify_private(&file).is_err(),
            record_pending: previous.as_ref() != Some(&status),
            notify_pending: changed_at_boot.then_some(Timestamp(at_ms)),
            file,
            record,
            status,
        });
        self.synchronize(active, store)
    }

    fn write(&self, path: &Path, body: &impl Serialize) -> io::Result<()> {
        #[cfg(test)]
        if self.denied_write.lock().unwrap().as_deref() == Some(path) {
            return Err(io::Error::other("injected trust write failure"));
        }
        write_json(path, body)
    }

    pub(crate) fn snapshot(&self) -> Option<CatalogTrustStatus> {
        self.current.load().as_deref().cloned()
    }

    fn publish_status(&self, status: &CatalogTrustStatus) {
        self.current.store(Some(Arc::new(status.clone())));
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

    fn synchronize(&self, active: &mut Active, store: &CatalogStore) -> io::Result<()> {
        if active.file_pending {
            let dir = active
                .file
                .parent()
                .expect("initialized trust path has a parent");
            if !dir.is_dir() {
                create_private_dir(dir)?;
            }
            self.write(&active.file, &active.status.trust)?;
            active.file_pending = false;
        }
        if active.record_pending {
            self.write(&active.record, &active.status)?;
            active.record_pending = false;
        }
        if let Some(at) = active.notify_pending {
            store
                .advance_catalog_version_for_trust(at)
                .map_err(io::Error::other)?;
            active.notify_pending = None;
            self.enqueue(&active.status.trust);
        }
        Ok(())
    }

    pub fn first_release_committed(&self, store: &CatalogStore) -> io::Result<()> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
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
        self.publish_status(&active.status);
        self.finish_transition(active, store)
    }

    // The accepted key-list reader will supply the durable commit; production
    // polling never calls this path without that authorization.
    #[allow(dead_code)]
    pub(crate) fn withdraw(
        &self,
        store: &CatalogStore,
        key_list_seq: u64,
        reason: &str,
        proof_pending: bool,
        commit_key_list: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if active.status.trust.state == Withdrawn {
            return Ok(());
        }
        active.status = next_status(Withdrawn, crate::route::now_ms(), key_list_seq, reason)?;
        active.status.proof_pending = proof_pending;
        active.file_pending = true;
        // A flush failure can occur after the name has changed. Refuse reads
        // as soon as the write is attempted; a pending verified repair must
        // not restore that state or commit a withdrawal before the key list.
        active.record_pending = false;
        active.notify_pending = None;
        self.publish_status(&active.status);
        self.write(&active.file, &active.status.trust)?;
        active.file_pending = false;
        commit_key_list()?;
        self.finish_transition(active, store)
    }

    #[allow(dead_code)]
    pub(crate) fn recover(
        &self,
        store: &CatalogStore,
        key_list_seq: u64,
        commit_verified_catalog: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if active.status.trust.state != Withdrawn {
            return Ok(());
        }
        commit_verified_catalog()?;
        let status = next_status(Verified, crate::route::now_ms(), key_list_seq, "")?;
        self.publish_verified(active, store, status)
    }

    #[allow(dead_code)]
    pub(crate) fn set_proof_pending(&self, pending: bool) -> io::Result<()> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if active.status.trust.state != FirstReleasePending
            && active.status.proof_pending != pending
        {
            let mut status = active.status.clone();
            status.proof_pending = pending;
            self.write(&active.record, &status)?;
            active.status = status;
            active.record_pending = false;
            self.publish_status(&active.status);
        }
        Ok(())
    }

    fn recheck(&self, store: &CatalogStore) -> io::Result<()> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        active.file_pending |= read_public(&active.file).as_ref() != Some(&active.status.trust);
        self.synchronize(active, store)
    }
}

pub async fn run_recheck(
    file: PathBuf,
    store: Arc<CatalogStore>,
    signals: Arc<crate::signals::Signals>,
) {
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + RECHECK, RECHECK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let (file, store, signals) = (file.clone(), Arc::clone(&store), Arc::clone(&signals));
        if let Err(error) = tokio::task::spawn_blocking(move || {
            let manager = &signals.catalog_trust;
            let result = if manager.snapshot().is_none() {
                manager.initialize(file, &store, crate::route::now_ms())
            } else {
                manager.recheck(&store).and_then(|()| {
                    if signals.store_applied_release().is_some() {
                        manager.first_release_committed(&store)?;
                    }
                    Ok(())
                })
            };
            manager.record_result(result);
        })
        .await
        {
            eprintln!("fusiform: trust file check task did not complete: {error}");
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

fn random_id() -> io::Result<String> {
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

fn write_json(path: &Path, body: &impl Serialize) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("trust path has no file name"))?;
    let temp = path.with_file_name(format!(".{}.{}.tmp", name.to_string_lossy(), random_id()?));
    let result = (|| {
        let mut file = create_private_file(&temp)?;
        serde_json::to_writer(&mut file, body)?;
        file.write_all(b"\n")?;
        drop(file);
        replace_with_sharing_retry(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

#[cfg(not(windows))]
fn replace_with_sharing_retry(temp: &Path, path: &Path) -> io::Result<()> {
    durable_replace(temp, path)
}

/// How long to wait for a moment with no reader. Windows refuses to replace a
/// file that any program has open, and every CortexKit program reads this one
/// before each model request. A withdrawal must not wait for the next recheck.
#[cfg(windows)]
const REPLACE_WAIT: Duration = Duration::from_secs(2);

#[cfg(windows)]
fn replace_with_sharing_retry(temp: &Path, path: &Path) -> io::Result<()> {
    let start = std::time::Instant::now();
    loop {
        match durable_replace(temp, path) {
            // A reader may still have the destination open as the writer
            // attempts to replace it.
            Err(error)
                if matches!(error.raw_os_error(), Some(5 | 32))
                    && start.elapsed() < REPLACE_WAIT =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            result => return result,
        }
    }
}
