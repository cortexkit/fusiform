//! Serve the current catalog on a new computer while its history is loading.
//!
//! An empty store gets the newest snapshot and the releases after it, which takes a
//! few seconds. The history is then built in a database beside the store, and takes
//! the place of that content in one transaction. So the store always holds one of the
//! two, and a stop at any point needs no repair.
//!
//! This is for a build whose release keys are compiled in. A build that gets them from a
//! signed key list serves nothing before the whole installation is there.

use std::{fs::File, io::BufReader, sync::Arc};

use fusiform_release::HeadBody;
use fusiform_store::{CatalogError, CatalogStore, ReplaceOptions, SignedRows};
use serde_json::json;

use super::{
    adopt_release, step, translate, Current, Progress, ProgressEvent, Replay, Scratch, StorePoller,
    HEAD_PATH,
};
use crate::{files, signals::Signals};

/// Both contents, their write-ahead logs and the downloads need about 800 MB for a
/// short time. A disk with less than this gets the history alone, which needs less.
const ROOM: u64 = 1 << 30;

impl StorePoller {
    /// Give an empty store the current catalog, or bring such a catalog up to date.
    /// Returns whether this store serves one now. It does nothing once the history is
    /// there, and a failure leaves the installation of the history to do everything.
    pub(super) async fn serve_current_first(
        &mut self,
        store: &Arc<CatalogStore>,
        signals: &Arc<Signals>,
    ) -> bool {
        if self.fleet.is_some() {
            return false;
        }
        match self.update_current(store, signals).await {
            Ok(Some(release)) => {
                if signals.store_applied_release() != Some(release) {
                    signals.set_curation_skipped(self.last_skips.clone());
                    // Whoever sees the release must also see that its history is missing.
                    signals.set_history_loading(true);
                    adopt_release(store, signals, release).await;
                }
                signals.store_head_checked(crate::route::now_ms());
                true
            }
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(error = %error, "no current catalog before its history");
                false
            }
        }
    }

    async fn update_current(
        &mut self,
        store: &Arc<CatalogStore>,
        signals: &Arc<Signals>,
    ) -> Result<Option<u64>, String> {
        let stored = self.read_stored(store).await?;
        let empty = stored.cursor.is_none();
        let room = || (self.machine.free_space)(store.path()).is_none_or(|free| free >= ROOM);
        if (stored.complete && !empty) || (empty && !room()) {
            return Ok(None);
        }
        // This poll commits on its own, so it also counts on its own.
        signals.attempted(crate::route::now_ms());
        let stamps = Arc::clone(signals);
        let progress: Progress =
            Arc::new(move |_| stamps.store_replay_progress(crate::route::now_ms()));
        let progress = &progress;
        let head = self.head(progress).await?;
        // A store with release 1 is complete, so there is nothing to serve first.
        if head.latest_snapshot <= 1 {
            return Ok(None);
        }
        let (applied, release) = (stored.applied(), head.release.get());
        if applied > release {
            return Err(format!("{HEAD_PATH}: store head moved backwards"));
        }
        if applied == release {
            return Ok(Some(applied));
        }
        let continued = self
            .resume(&stored, &head, None, usize::MAX, progress)
            .await?;
        let appends = continued.is_some();
        let replay = match continued {
            Some(replay) => replay,
            None => self.replay_snapshot(&head, progress).await?,
        };
        let (store, snapshot) = (Arc::clone(store), head.latest_snapshot);
        let (machine, stamp) = (self.machine.clone(), Arc::clone(progress));
        let done = self
            .worker
            .run("store the current catalog", move || {
                let mut done = replay.finish()?;
                let mut fill = |store: &CatalogStore| {
                    store.apply_current_catalog(&mut done.spool, snapshot, release)
                };
                step("current catalog", files::point(store.path(), "current"))?;
                let stored = if appends {
                    store
                        .apply_spooled_store_releases(
                            None::<BufReader<File>>,
                            &mut done.spool,
                            release,
                            None,
                        )
                        .map(drop)
                } else if empty {
                    fill(&store).map(drop)
                } else {
                    let free_space = (machine.free_space)(store.path());
                    replace(&store, free_space, &stamp, fill)
                };
                step("current catalog", stored)?;
                step(
                    "current catalog",
                    files::point(store.path(), "after current"),
                )?;
                Ok::<_, String>(done)
            })
            .await?;
        self.adopt_replay(done.retained, done.skip_warnings, done.last_skips, None);
        Ok(Some(release))
    }

    /// The newest snapshot as the first arrival, and the releases after it.
    async fn replay_snapshot(
        &self,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<Replay, String> {
        let number = head.latest_snapshot;
        let cache_from = (head.release.get() > number + 1).then_some(number + 1);
        let snapshot = self.snapshot(number, progress).await?.snapshot;
        let policy = self.policy()?;
        let rules = self.reader_rules(&policy);
        let stamp = Arc::clone(progress);
        let replay = self
            .worker
            .run("start from the snapshot", move || {
                let keys = policy
                    .release(&snapshot.signatures.kid, number)?
                    .into_owned();
                let current = Current::from_snapshot(snapshot, &keys, &rules)?;
                let nothing = rules.project(&json!({
                    "version": 0, "approved_at_ms": null, "approved_drafts": [],
                    "grades": {}, "effort_grades": {}, "kind_grades": {},
                    "workload_efforts": {}, "decommissioned": {}, "vendor_facts": {},
                }))?;
                let first = translate::snapshot_arrival(
                    current.arrival_state(),
                    current.providers(),
                    &nothing,
                )?;
                let spool = step("open release replay spool", tempfile::tempfile())?;
                let mut replay = Replay {
                    cursor: None,
                    chain: None,
                    rebuild_from: None,
                    cache_from,
                    current,
                    // The snapshot is the first observation of this store.
                    last_observation: 1,
                    arrivals: std::io::BufWriter::new(spool),
                    rules,
                    skip_warnings: Vec::new(),
                    last_skips: None,
                };
                replay.spool(first, true, None)?;
                stamp(ProgressEvent::Verified);
                Ok::<_, String>(replay)
            })
            .await?;
        self.suffix(replay, head, usize::MAX, progress)
            .await?
            .ok_or_else(|| "a release after the snapshot is missing".into())
    }

    /// Put the whole history in the place of the current catalog.
    pub(super) async fn install_history(
        &mut self,
        store: &Arc<CatalogStore>,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<u64, String> {
        // The replay needs as much memory as the current catalog did. Free that first.
        self.verified = None;
        crate::allocator::trim();
        let (replay, base) = self
            .history(head, store, None, progress, None, None)
            .await?;
        let base = base.ok_or("the history base is missing")?;
        let replay = self
            .suffix(replay, head, usize::MAX, progress)
            .await?
            .ok_or("release beyond the snapshot is missing")?;
        // Some releases touch most of the catalog, and the replay is over now.
        crate::allocator::trim();
        let (store, release) = (Arc::clone(store), head.release.get());
        let (machine, stamp) = (self.machine.clone(), Arc::clone(progress));
        let done = self
            .worker
            .run("replace the current catalog", move || {
                let mut done = replay.finish()?;
                let free_space = (machine.free_space)(store.path());
                let replaced = replace(&store, free_space, &stamp, |scratch| {
                    scratch
                        .apply_spooled_store_releases(Some(base), &mut done.spool, release, None)?
                        .ok_or_else(|| {
                            CatalogError::Invariant("the history base is missing".into())
                        })
                });
                step("history", replaced)?;
                crate::allocator::trim();
                Ok::<_, String>(done)
            })
            .await?;
        self.adopt_replay(done.retained, done.skip_warnings, done.last_skips, None);
        Ok(release)
    }
}

/// Fill a database beside the store, and put its content in the place of the old one.
fn replace(
    store: &CatalogStore,
    free_space: Option<u64>,
    progress: &Progress,
    fill: impl FnOnce(&CatalogStore) -> Result<SignedRows, CatalogError>,
) -> Result<(), CatalogError> {
    let scratch = Scratch::beside(store.path())?;
    let rows = fill(&scratch.store)?;
    progress(ProgressEvent::Verified);
    let options = ReplaceOptions {
        keep_old: false,
        free_space,
        progress: &|step| {
            tracing::debug!(?step, "replacement step");
            progress(ProgressEvent::Verified);
        },
    };
    store.replace_with(&scratch.store, rows, &options, &mut |_| {
        files::point(store.path(), "commit").map_err(|error| error.to_string())
    })?;
    files::point(store.path(), "after commit")
        .map_err(|error| CatalogError::Invariant(error.to_string()))
}
