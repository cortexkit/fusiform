//! Put a signing key list in force: judge the applied releases under it, save
//! it, and turn the result into the trust state that other programs read.
//!
//! The start check uses the lists already on this computer: the module's own saved
//! one, and the daemon's if its answer has arrived by then.

use std::{fmt, io, sync::Arc};

use cortexkit_trust::VerifiedKeyList;
use fusiform_store::CatalogStore;

use super::{
    applied_proof::{Approval, Floor},
    key_list,
    local_record::{last, LocalRecord, RecordFile},
    model_keys::{Checkpoint, ModelPolicy},
    rebuild::Retry,
    step, Identity, ModelKeys, PollError, Progress, ReplayError, StorePoller, StoredCatalog,
    Target,
};
use crate::{catalog_trust::KeyListJudgment, signals::Signals};

/// The offline comparison of the applied releases with the key list on disk.
/// Startup runs it before the trust file may say anything about the catalog.
#[derive(Clone, Default)]
pub struct StartCheck(Option<key_list::Local>);

impl fmt::Debug for StartCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StartCheck")
            .field(&self.0.is_some())
            .finish()
    }
}

impl StartCheck {
    /// The root that signs the key lists, if this build uses one.
    pub(crate) fn root_id(&self) -> Option<&str> {
        self.0.as_ref().map(key_list::Local::root_id)
    }

    /// `None` means that there is no key list on this computer. `floor` is what
    /// the trust record says about the releases last reported verified.
    pub(crate) fn judge_stored(
        &self,
        store: &CatalogStore,
        floor: Option<&Floor>,
    ) -> Result<Option<KeyListJudgment>, String> {
        let Some(local) = &self.0 else {
            return Ok(None);
        };
        let Some(newest) = local.newest()? else {
            return Ok(None);
        };
        let applied = step("read store cursor", store.latest_store_release())?
            .map_or(0, |cursor| cursor.release);
        let keys = ModelKeys::new(newest.list)?;
        let record = RecordFile::beside(store.path());
        let applied = Applied::of(
            record.known(),
            &keys,
            applied,
            floor.map_or(&[], std::slice::from_ref),
        );
        Ok(Some(KeyListJudgment {
            list_saved: newest.saved,
            list_fetched: newest.fetched,
            ..applied.judge(&keys)
        }))
    }
}

/// What is known about the applied releases before the stored rows are proven.
struct Applied<'a> {
    release: u64,
    /// The releases with a trustworthy signature.
    known: Vec<Identity>,
    /// The cutoffs already proven for them.
    proven: &'a [Checkpoint],
    /// Names the signers if the local record does not.
    floor: Option<&'a Floor>,
}

impl<'a> Applied<'a> {
    fn of(record: &'a LocalRecord, keys: &ModelKeys, release: u64, floors: &'a [Floor]) -> Self {
        Self {
            release,
            known: record.known_through(keys, release),
            proven: &record.cutoffs,
            floor: floors
                .iter()
                .find(|floor| release > 0 && floor.release == release),
        }
    }

    fn signers_known(&self) -> bool {
        last(&self.known) >= self.release
    }

    /// Why the list refuses an applied release, and whether there is an approved
    /// history to return to.
    fn refused(&self, keys: &ModelKeys) -> Option<(String, bool)> {
        let refused = |recoverable: bool| {
            let mut known = self.known.iter();
            known.find_map(|known| {
                let kid = &known.signature.kid;
                (keys.has_cutoff(kid) == recoverable)
                    .then(|| keys.refusal(kid, known.envelope.release))
                    .flatten()
            })
        };
        // Without a cutoff there is no approved history to return to.
        let by_floor = || {
            let floor = self.floor.filter(|_| !self.signers_known())?;
            let refusal = floor.refusal(keys)?;
            Some((refusal.reason, refusal.recoverable))
        };
        refused(false)
            .map(|reason| (reason, false))
            .or_else(by_floor)
            .or_else(|| refused(true).map(|reason| (reason, true)))
    }

    /// Judge the applied releases from the list alone, without its cutoff proofs.
    fn judge(&self, keys: &ModelKeys) -> KeyListJudgment {
        let refused = self.refused(keys);
        let suspect = keys.suspect().filter(|_| !self.signers_known());
        let unproven = keys
            .cutoffs()
            .iter()
            .any(|cutoff| !self.proven.contains(cutoff));
        let lost = matches!(refused, Some((_, false)));
        // A valid signature from a compromised key does not identify which version
        // of a release the cutoff authorizes, so even a release below it must wait.
        let waiting = || {
            let compromised = self.known.iter().find(|known| {
                let kid = &known.signature.kid;
                let cutoff = keys.cutoff(kid).filter(|_| keys.is_compromised(kid));
                cutoff.is_some_and(|cutoff| !self.proven.contains(cutoff))
            });
            compromised.map(|known| {
                format!(
                    "applied release {}: compromised signer, waiting for cutoff proof under key-list sequence {}",
                    known.envelope.release,
                    keys.sequence(),
                )
            })
        };
        // Any release with an unknown signer may be the suspect key's.
        let unknown = || {
            suspect.map(|kid| {
                format!(
                    "applied releases after {}: unknown signer, which may be the closed key {kid:?} in key-list sequence {}; waiting for proof of stored catalog history",
                    last(&self.known),
                    keys.sequence(),
                )
            })
        };
        KeyListJudgment {
            key_list_seq: keys.sequence(),
            list_saved: false,
            list_fetched: false,
            proof_pending: !lost && (unproven || suspect.is_some()),
            withdrawal: refused
                .map(|(reason, _)| reason)
                .or_else(waiting)
                .or_else(unknown),
        }
    }
}

/// The trust file and the store behind it. A poller without signals, as used by
/// tooling, follows the same order but has no trust file to write.
#[derive(Clone)]
pub(super) struct TrustLink {
    signals: Option<Arc<Signals>>,
    store: Arc<CatalogStore>,
}

impl TrustLink {
    pub(super) fn new(signals: Option<&Arc<Signals>>, store: &Arc<CatalogStore>) -> Self {
        Self {
            signals: signals.cloned(),
            store: Arc::clone(store),
        }
    }

    pub(super) fn floor(&self) -> Option<Floor> {
        self.signals.as_ref()?.catalog_trust.floor()
    }

    pub(super) fn accepted_seq(&self) -> u64 {
        self.signals
            .as_ref()
            .map_or(0, |signals| signals.catalog_trust.newest_accepted_seq())
    }

    /// Health shows the last check of the database file, which was replaced.
    pub(super) fn check_replaced_store(&self) {
        if let Some(signals) = &self.signals {
            let (at, started) = (crate::route::now_ms(), std::time::Instant::now());
            let result = self.store.quick_check();
            let took = started.elapsed().as_millis() as u64;
            signals.replace_store_quick_check(result, at, took);
        }
    }

    fn ensure_started(&self) -> io::Result<()> {
        self.signals.as_ref().map_or(Ok(()), |signals| {
            signals
                .catalog_trust
                .ensure_started(&self.store, crate::route::now_ms())
        })
    }

    pub(super) fn withdraw(
        &self,
        key_list_seq: u64,
        reason: &str,
        proof_pending: bool,
        commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        match &self.signals {
            Some(signals) => signals.catalog_trust.withdraw(
                &self.store,
                key_list_seq,
                reason,
                proof_pending,
                commit,
            ),
            None => commit(),
        }
    }

    fn key_list_accepted(&self, key_list_seq: u64, proof_pending: bool) -> io::Result<()> {
        self.signals.as_ref().map_or(Ok(()), |signals| {
            signals
                .catalog_trust
                .key_list_accepted(&self.store, key_list_seq, proof_pending)
        })
    }

    fn verified(&self, approval: Approval) -> io::Result<()> {
        self.signals.as_ref().map_or(Ok(()), |signals| {
            signals
                .catalog_trust
                .catalog_verified(&self.store, approval)
        })
    }
}

impl StorePoller {
    pub fn start_check(&self) -> StartCheck {
        StartCheck(self.key_list.as_ref().map(key_list::Reader::local))
    }

    async fn write_trust(
        &self,
        work: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) -> Result<(), PollError> {
        self.worker
            .run("update catalog trust", move || {
                step("catalog trust file", work())
            })
            .await
            .map_err(PollError::Trust)
    }

    /// Start the trust manager if it did not start with the module. It may wait
    /// for a list that is fetched now.
    pub(super) async fn ensure_trust_started(
        &self,
        link: &TrustLink,
        progress: &Progress,
    ) -> Result<(), PollError> {
        let start = || {
            let link = link.clone();
            self.write_trust(move || link.ensure_started())
        };
        if start().await.is_ok() {
            return Ok(());
        }
        if let Some(reader) = &self.key_list {
            let fetched = reader.fetch(&self.worker, progress).await;
            fetched.map_err(PollError::Trust)?;
        }
        start().await
    }

    /// Write the withdrawal, and only then save the key list that caused it.
    async fn withdraw(
        &mut self,
        link: &TrustLink,
        key_list_seq: u64,
        reason: String,
        proof_pending: bool,
        list: Option<&VerifiedKeyList>,
    ) -> Result<(), PollError> {
        let commit = self.save_key_list(list);
        let link = link.clone();
        self.write_trust(move || link.withdraw(key_list_seq, &reason, proof_pending, commit))
            .await
    }

    fn save_key_list(
        &self,
        list: Option<&VerifiedKeyList>,
    ) -> impl FnOnce() -> io::Result<()> + Send + 'static {
        let save = self
            .key_list
            .as_ref()
            .zip(list)
            .map(|(reader, list)| (reader.local(), list.clone()));
        move || {
            save.map_or(Ok(()), |(local, list)| local.save(&list))
                .map_err(io::Error::other)
        }
    }

    /// The one way a key list gets into force. Afterwards the applied releases
    /// are approved under it, if they are proven, or `check_and_apply` has to
    /// compare the stored rows with the signed history.
    pub(super) async fn settle_key_list(
        &mut self,
        list: VerifiedKeyList,
        stored: &StoredCatalog,
        link: &TrustLink,
        progress: &Progress,
    ) -> Result<(), PollError> {
        if self.settled == Some(*list.document_digest()) {
            // This also checks the saved copy.
            self.write_trust(self.save_key_list(Some(&list))).await?;
            return self.publish(stored, link).await;
        }
        let seq = list.seq();
        if self.judged.replace(*list.document_digest()) != Some(*list.document_digest()) {
            // What another list left waiting can be settled by this one.
            self.waiting = None;
            self.retry = Retry::default();
        }
        let keys = Arc::new(ModelKeys::new(list.clone()).map_err(PollError::Trust)?);
        let record = match &self.proof {
            Some(proof) => LocalRecord {
                releases: Arc::clone(&proof.releases),
                cutoffs: proof.cutoffs.clone(),
                ..LocalRecord::default()
            },
            None => self.local.lock().known().clone(),
        };
        if self.proof.is_none() && self.conflict.is_none() {
            let known = record.conflict.clone();
            self.conflict = known.filter(|found| found.counts(&keys, &record.releases));
        }
        let mut accepted = link.accepted_seq();
        let mut floors: Vec<_> = link.floor().into_iter().collect();
        for with_vault in [false, true] {
            if with_vault {
                let vault = self.start_record(stored).await;
                let vault = vault.known();
                if let Some(vault) = vault.filter(|vault| vault.root_id == list.root().key_id) {
                    accepted = accepted.max(vault.list_seq);
                    floors.push(vault.floor.clone());
                }
            }
            // No later list can take this back, so it does not matter whether
            // this one is the newest.
            let applied = Applied::of(&record, &keys, stored.applied(), &floors);
            if let Some((reason, false)) = applied.refused(&keys) {
                self.withdraw(link, seq, reason.clone(), false, Some(&list))
                    .await?;
                return Err(PollError::Withdrawn(reason));
            }
        }
        if seq < accepted {
            return Err(PollError::Unproven(format!(
                "the signing key list has sequence {seq}, and this computer accepted {accepted}; waiting for list {accepted} or a newer one"
            )));
        }
        let applied = Applied::of(&record, &keys, stored.applied(), &floors);
        let refused = applied.refused(&keys).map(|(reason, _)| reason);
        if self.proof.is_none()
            && self.conflict.is_none()
            && refused.is_none()
            && !std::mem::replace(&mut self.record_compared, true)
        {
            self.prove_by_record(&keys, stored).await;
        }
        let KeyListJudgment {
            withdrawal,
            proof_pending,
            ..
        } = applied.judge(&keys);
        let needs_proof = applied.known.iter().any(|known| {
            let cutoff = keys.cutoff(&known.signature.kid);
            cutoff.is_some_and(|cutoff| !record.cutoffs.contains(cutoff))
        });
        match withdrawal {
            Some(reason) => {
                self.withdraw(link, seq, reason, proof_pending, Some(&list))
                    .await?;
            }
            None => {
                let commit = self.save_key_list(Some(&list));
                let link = link.clone();
                self.write_trust(move || {
                    commit()?;
                    link.key_list_accepted(seq, proof_pending)
                })
                .await?;
            }
        }
        if let Err(error) = self.prove_cutoffs(&keys, progress).await {
            let invalid = matches!(error, ReplayError::Verification(_));
            let error = PollError::from(error);
            if invalid && needs_proof {
                let reason = format!(
                    "applied release {}: cutoff proof failed: {}",
                    stored.applied(),
                    String::from(error.clone())
                );
                // A later download may still prove the cutoff.
                self.withdraw(link, seq, reason, true, None).await?;
            }
            return Err(match error {
                PollError::Store(detail) => PollError::Trust(detail),
                error => error,
            });
        }
        let policy = self.model_policy.as_ref().expect("the cutoffs are proven");
        self.conflict
            .take_if(|found| !found.counts(&keys, &record.releases));
        if let Some(reason) = policy.approved(&applied.known).1.or(refused) {
            return self
                .return_to_approved(reason, seq, stored, link, progress)
                .await;
        }
        self.settled = Some(*list.document_digest());
        self.publish(stored, link).await
    }

    /// Read what the cutoffs in the list approve, unless it is known.
    async fn prove_cutoffs(
        &mut self,
        keys: &Arc<ModelKeys>,
        progress: &Progress,
    ) -> Result<(), ReplayError> {
        let policy = self.model_policy.as_ref();
        let known = policy
            .and_then(|policy| policy.renewed(keys))
            .or_else(|| match &self.proof {
                Some(proof) => ModelPolicy::known(keys, &proof.releases, &proof.cutoffs),
                None => ModelPolicy::known(keys, &[], &[]),
            });
        if let Some(known) = known {
            self.model_policy = Some(Arc::new(known));
            return Ok(());
        }
        let mut proven = self.prepare_model_policy(Arc::clone(keys), progress).await;
        if self.archive_trusted && matches!(proven, Err(ReplayError::Verification(_))) {
            // Only the published files can show that a proof is invalid.
            self.archive_trusted = false;
            proven = self.prepare_model_policy(Arc::clone(keys), progress).await;
        }
        if proven.is_ok() {
            // Its files are verified copies now, and reach far enough for a check
            // of the stored rows that failed before.
            self.archive_trusted = true;
            self.retry = Retry::default();
        }
        proven
    }

    /// Withdraw the applied releases, and replace them with the end of the
    /// history that the list approves. If permitted releases follow that, only the
    /// published history can lead back to them.
    async fn return_to_approved(
        &mut self,
        reason: String,
        seq: u64,
        stored: &StoredCatalog,
        link: &TrustLink,
        progress: &Progress,
    ) -> Result<(), PollError> {
        self.withdraw(link, seq, reason, false, None).await?;
        self.proof = None;
        // A failed rebuild is tried again on its own schedule.
        if let Some(error) = &self.waiting {
            return Err(error.clone());
        }
        let policy = self.model_policy.as_ref();
        let approved = policy.map_or(0, |policy| policy.approved_through());
        let bound = self.bound(stored, link).await;
        if approved == 0 || bound.is_some_and(|known| known.bound.release > approved) {
            return Ok(());
        }
        let target = Target::Approved { snapshot: approved };
        let release = self.check_and_apply(target, stored, link, progress).await?;
        Err(PollError::Restored(release))
    }

    /// The one way to `verified`. It does nothing without a proof of the stored
    /// rows, and while a release has two signed versions.
    pub(super) async fn publish(
        &mut self,
        stored: &StoredCatalog,
        link: &TrustLink,
    ) -> Result<(), PollError> {
        let Some(proof) = self.proof.as_mut().filter(|_| self.conflict.is_none()) else {
            return Ok(());
        };
        let policy = self.model_policy.as_ref();
        let policy = policy.expect("a proof is approved under a key list");
        let approval = proof.approval(policy).map_err(PollError::Trust)?;
        let (releases, cutoffs) = (Arc::clone(&proof.releases), proof.cutoffs.clone());
        let (local, verified) = (self.local.clone(), approval.clone());
        let link = link.clone();
        self.write_trust(move || {
            let mut local = local.lock();
            let record = local.known().with(releases, cutoffs, None);
            local.save(record).map_err(io::Error::other)?;
            link.verified(verified)
        })
        .await?;
        self.save_record(&stored.store, approval).await;
        Ok(())
    }
}
