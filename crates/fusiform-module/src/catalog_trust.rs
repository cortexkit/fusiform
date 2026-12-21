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
    catalog_trust_path, CatalogTrust, CatalogTrustEvent, CatalogTrustFormat, CatalogTrustState,
    CatalogTrustStatus,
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
    events: Mutex<VecDeque<CatalogTrustEvent>>,
    changed: Notify,
    error: arc_swap::ArcSwapOption<String>,
}

#[derive(Debug)]
struct Active {
    file: PathBuf,
    record: PathBuf,
    status: CatalogTrustStatus,
    // A failed operation may have published the file without finishing the record
    // or change cursor. Rechecking completes the same transition, not a new one.
    notify_pending: bool,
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
        if !dir.is_dir() {
            create_private_dir(dir)?;
        }
        let record = dir.join(RECORD_NAME);
        let public: Option<CatalogTrust> = match read_json(&file) {
            Ok(trust) => Some(trust),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        let saved: Option<CatalogTrustStatus> = match read_json(&record) {
            Ok(status) => {
                verify_private(&record).map_err(io::Error::other)?;
                Some(status)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let has_catalog = store
            .latest_store_release()
            .map_err(io::Error::other)?
            .is_some();
        let rollout = saved.is_none() && public.is_none() && has_catalog;
        let previous = saved.as_ref().map(|saved| saved.trust.clone());
        let mut status = match saved {
            Some(status) => status,
            None => CatalogTrustStatus {
                trust: CatalogTrust {
                    format: CatalogTrustFormat::V1,
                    state: if has_catalog {
                        Verified
                    } else {
                        FirstReleasePending
                    },
                    id: random_id()?,
                    since_ms: if rollout { 0 } else { at_ms.max(1) },
                    key_list_seq: 0,
                    reason: String::new(),
                },
                proof_pending: false,
            },
        };

        // A withdrawal reaches the public file before the record. An interrupted
        // withdrawal or restored record must not re-enable a catalog readers have
        // already been told to stop using. Only recovery can make it verified.
        if let Some(withdrawn) = public
            .as_ref()
            .filter(|trust| trust.state == Withdrawn && status.trust.state != Withdrawn)
        {
            status.trust = withdrawn.clone();
            status.proof_pending = false;
        } else if status.trust.state == FirstReleasePending && has_catalog {
            status = next_status(Verified, at_ms, status.trust.key_list_seq, "")?;
        } else if previous.is_some() && public.as_ref() != Some(&status.trust) {
            status.trust.id = random_id()?;
            status.trust.since_ms = at_ms.max(1);
        }

        if public.as_ref() != Some(&status.trust) || verify_private(&file).is_err() {
            write_json(&file, &status.trust)?;
        }
        write_json(&record, &status)?;
        let changed_at_boot = [previous, public]
            .into_iter()
            .flatten()
            .any(|old| old.id != status.trust.id);
        if changed_at_boot {
            store
                .advance_catalog_version_for_trust(Timestamp(at_ms))
                .map_err(io::Error::other)?;
            self.enqueue(&status.trust);
        }
        *active = Some(Active {
            file,
            record,
            status,
            notify_pending: false,
        });
        Ok(())
    }

    pub(crate) fn snapshot(&self) -> Option<CatalogTrustStatus> {
        self.active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|a| a.status.clone())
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
        write_json(&active.record, &active.status)?;
        store
            .advance_catalog_version_for_trust(Timestamp(crate::route::now_ms()))
            .map_err(io::Error::other)?;
        active.notify_pending = false;
        self.enqueue(&active.status.trust);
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
        write_json(&active.file, &status.trust)?;
        active.status = status;
        active.notify_pending = true;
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
        commit_key_list: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if active.status.trust.state == Withdrawn {
            return Ok(());
        }
        let status = next_status(Withdrawn, crate::route::now_ms(), key_list_seq, reason)?;
        let written = write_json(&active.file, &status.trust);
        // A flush failure can occur after the name has changed. Do not serve
        // catalog data or allow the minute check to restore verified in that case.
        active.status = status;
        written?;
        commit_key_list()?;
        active.notify_pending = true;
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
        if active.status.trust.state == Verified && active.status.proof_pending != pending {
            let mut status = active.status.clone();
            status.proof_pending = pending;
            write_json(&active.record, &status)?;
            active.status = status;
        }
        Ok(())
    }

    fn recheck(&self, store: &CatalogStore) -> io::Result<()> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let active = active
            .as_mut()
            .ok_or_else(|| io::Error::other("catalog trust is not initialized"))?;
        if read_public(&active.file).as_ref() != Some(&active.status.trust) {
            write_json(&active.file, &active.status.trust)?;
        }
        if active.notify_pending {
            self.finish_transition(active, store)?;
        }
        Ok(())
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
    let trust: CatalogTrust = read_json(path).ok()?;
    verify_private(path).ok()?;
    Some(trust)
}

#[cfg(test)]
mod tests;

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_slice(&retry_sharing(|| fs::read(path))?)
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
        retry_sharing(|| durable_replace(&temp, path))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

#[cfg(not(windows))]
fn retry_sharing<T>(mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    work()
}

#[cfg(windows)]
fn retry_sharing<T>(mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = std::time::Instant::now();
    loop {
        match work() {
            // Windows can briefly report sharing violation or access denied
            // while a replacement is in flight. Do not retry malformed bytes.
            Err(error)
                if matches!(error.raw_os_error(), Some(5 | 32))
                    && start.elapsed() < Duration::from_millis(100) =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => return result,
        }
    }
}
