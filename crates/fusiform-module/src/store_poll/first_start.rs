//! Serve the current catalog on a new computer while its history is loading.
//!
//! An empty store gets the newest snapshot and the releases after it, which takes a
//! few seconds. The history is then built in a database beside the store, and takes
//! the place of that content in one transaction. So the store always holds one of the
//! two, and a stop at any point needs no repair.
//!
//! A build whose release keys are compiled in does this on every new computer. A build
//! that gets them from a signed key list does it only if nothing about the current
//! catalog has to be proven by the history ([`Conditions`](super::early::Conditions)).

use std::{collections::BTreeSet, sync::Arc};

use fusiform_release::HeadBody;
use fusiform_store::{CatalogError, CatalogStore, ReplaceOptions, SignedRows};
use serde_json::{json, Value};

use super::{
    adopt_applied, check_head, count_models, step, translate, verify_attestation, Chain, Current,
    Packer, PollError, PollFailure, Progress, ProgressEvent, Replay, Scratch, Spool, StorePoller,
    HEAD_PATH,
};
use crate::{files, signals::Signals};

/// Both contents, the write-ahead log and the downloads need about 650 MB for a short
/// time. A disk with less than this gets the history alone, which needs less.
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
        let pinned = self.checks_pinned_start();
        if pinned {
            let first = !self.serving_pinned();
            let stamps = Arc::clone(signals);
            let progress: Progress =
                Arc::new(move |_| stamps.store_replay_progress(crate::route::now_ms()));
            self.keys_for_quick_way(store, &progress).await;
            if !self.serving_pinned() {
                return false;
            }
            if first {
                return self.serve_early(store).await;
            }
        }
        match self.update_current(store, signals).await {
            Ok(Some((release, is_new))) => {
                self.current_failures.clear();
                let adopts = is_new || signals.store_applied_release() != Some(release);
                if adopts {
                    signals.set_curation_skipped(self.last_skips.clone());
                    // Whoever sees the release must also see that its history is missing.
                    if !pinned {
                        signals.set_history_loading(true);
                    }
                    adopt_applied(store, signals, release, Signals::adopt_records).await;
                }
                let serves = self.fleet.is_none() || self.serve_early(store).await;
                if adopts {
                    // Neither the first models nor the notice about them wait for this.
                    tokio::spawn(count_models(store, signals));
                }
                if !serves {
                    return false;
                }
                if self.fleet.is_some() && is_new {
                    // What failed before was that there was no catalog.
                    signals.store_poll_result(None);
                }
                signals.store_head_checked(crate::route::now_ms());
                true
            }
            Ok(None) => pinned && self.serve_early(store).await,
            Err(error) => {
                if self.current_failures.is_new(PollFailure::of(&error, false)) {
                    tracing::warn!(error = %error, "no current catalog before its history");
                }
                pinned && self.serve_early(store).await
            }
        }
    }

    /// Returns the release that the store has then, and whether it was stored now.
    async fn update_current(
        &mut self,
        store: &Arc<CatalogStore>,
        signals: &Arc<Signals>,
    ) -> Result<Option<(u64, bool)>, String> {
        let mut stored = self.read_stored(store).await?;
        let empty = stored.cursor.is_none();
        let room = || (self.machine.free_space)(store.path()).is_none_or(|free| free >= ROOM);
        let pinned = self.serving_pinned();
        if (stored.complete && !empty && !pinned) || (empty && !room()) {
            return Ok(None);
        }
        // This poll commits on its own, so it also counts on its own.
        signals.attempted(crate::route::now_ms());
        let stamps = Arc::clone(signals);
        let progress: Progress =
            Arc::new(move |_| stamps.store_replay_progress(crate::route::now_ms()));
        let progress = &progress;
        let has_key_list = self.fleet.is_some();
        let mut list_is_fresh = false;
        if has_key_list {
            match self.keys_for_quick_way(store, progress).await {
                Some(is_fresh) => list_is_fresh = is_fresh,
                None => return Ok(None),
            }
        }
        if pinned && (!list_is_fresh || !self.can_extend_pinned()) {
            return Ok(None);
        }
        let (head, head_signer) = self.signed_head(progress).await?;
        // A store with release 1 is complete, so there is nothing to serve first.
        if !pinned && head.latest_snapshot <= 1 {
            return Ok(None);
        }
        let (applied, release) = (stored.applied(), head.release.get());
        if applied > release {
            return Err(format!("{HEAD_PATH}: store head moved backwards"));
        }
        let mut signers = BTreeSet::from([head_signer]);
        if has_key_list {
            // Ask before the downloads, and again when it is known who signed them.
            self.allows_quick_way(&stored, list_is_fresh, head.latest_snapshot, &signers, None)
                .await?;
        }
        let early = self.early_catalog().cloned();
        match &early {
            Some(early) if applied == release => check_head(&early.last.envelope, &head)?,
            // Nobody knows any more who signed what an earlier start left here.
            None if has_key_list && !pinned => stored.cursor = None,
            _ => {}
        }
        if stored.applied() == release {
            return Ok(Some((release, false)));
        }
        let chain = early
            .as_ref()
            .map(Chain::after)
            .or_else(|| pinned.then(|| Chain::new(0)));
        let continued = self
            .resume(&stored, &head, chain, usize::MAX, progress)
            .await?;
        let appends = continued.is_some();
        let replay = match continued {
            Some(replay) => replay,
            // A snapshot would discard the answers of the older reader. If
            // releases cannot extend those rows, the full proof takes over.
            None if pinned => return Ok(None),
            None if early.is_some_and(|early| head.latest_snapshot <= early.release()) => {
                return Err("the published releases do not continue the ones in use".into());
            }
            None => {
                let (replay, attester) = self.replay_snapshot(&head, progress).await?;
                signers.extend(attester);
                replay
            }
        };
        signers.extend(replay.early_snapshot_signers.iter().flatten().cloned());
        let chain = replay.chain.clone();
        if has_key_list {
            let snapshot = head.latest_snapshot;
            self.allows_quick_way(&stored, list_is_fresh, snapshot, &signers, chain.as_ref())
                .await?;
        }
        let served = Arc::clone(store);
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
                        .apply_spooled_store_releases(None::<Spool>, &mut done.spool, release, None)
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
        if let Some(chain) = chain {
            self.keep_early(&served, chain, appends, signers).await?;
        }
        Ok(Some((release, true)))
    }

    /// The newest snapshot as the first arrival, and the releases after it. Under a key
    /// list, also who signed the snapshot's list of history files.
    async fn replay_snapshot(
        &self,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<(Replay, Option<String>), String> {
        let number = head.latest_snapshot;
        let cache_from = (head.release.get() > number + 1).then_some(number + 1);
        let file = self.snapshot(number, progress).await?;
        let policy = self.policy()?;
        let rules = self.reader_rules(&policy);
        let stamp = Arc::clone(progress);
        let (replay, attester) = self
            .worker
            .run("start from the snapshot", move || {
                let attester = policy
                    .fleet()
                    .map(|_| verify_attestation(&file, &policy, "snapshot"))
                    .transpose()?;
                let snapshot = file.snapshot;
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
                let spool = step("open release replay spool", Packer::new())?;
                let mut replay = Replay {
                    cursor: None,
                    chain: policy.fleet().map(|_| Chain::new(0)),
                    early_snapshot_signers: None,
                    rebuild_from: None,
                    cache_from,
                    current,
                    // The snapshot is the first observation of this store.
                    last_observation: 1,
                    holds: Some(Value::Null),
                    arrivals: spool,
                    rules,
                    skip_warnings: Vec::new(),
                    last_skips: None,
                };
                replay.note_document()?;
                replay.spool(first, true, None)?;
                stamp(ProgressEvent::Verified);
                Ok::<_, String>((replay, attester))
            })
            .await?;
        let replay = self
            .suffix(replay, head, usize::MAX, progress)
            .await?
            .ok_or("a release after the snapshot is missing")?;
        Ok((replay, attester))
    }

    /// Put the whole history in the place of the current catalog.
    pub(super) async fn install_history(
        &mut self,
        store: &Arc<CatalogStore>,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        // The replay needs as much memory as the current catalog did. Free that first.
        self.verified = None;
        crate::allocator::trim();
        let (replay, base) = self
            .history(head, store, None, progress, None, None)
            .await?;
        let base = base.ok_or_else(|| "the history base is missing".to_owned())?;
        let replay = self
            .suffix(replay, head, usize::MAX, progress)
            .await?
            .ok_or_else(|| "release beyond the snapshot is missing".to_owned())?;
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
                PollError::store_step("history", replaced)?;
                crate::allocator::trim();
                Ok::<_, PollError>(done)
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
