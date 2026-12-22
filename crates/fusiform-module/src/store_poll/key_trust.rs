//! Turn what a signing key list says about the applied releases into the trust
//! state that other programs read.
//!
//! The start check uses the lists already on this computer: the module's own saved
//! one, and the daemon's if its answer has arrived by then.

use std::{fmt, io, sync::Arc};

use cortexkit_trust::VerifiedKeyList;
use fusiform_protocol::{CatalogTrustState, CatalogTrustStatus};
use fusiform_store::CatalogStore;

use super::{
    applied_proof::{self, Refusal},
    key_list, step, Identity, ModelKeys, PollError, StorePoller,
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

    /// `None` means that there is no key list on this computer.
    pub(crate) fn judge_stored(
        &self,
        store: &CatalogStore,
    ) -> Result<Option<KeyListJudgment>, String> {
        let Some(local) = &self.0 else {
            return Ok(None);
        };
        let Some((list, unsaved)) = local.newest()? else {
            return Ok(None);
        };
        let applied = step("read store cursor", store.latest_store_release())?
            .map_or(0, |cursor| cursor.release);
        let recorded = if applied > 0 {
            applied_proof::load(store)
        } else {
            Vec::new()
        };
        let keys = ModelKeys::new(list)?;
        let known = applied_proof::known_signers(&recorded, &keys, applied);
        Ok(Some(KeyListJudgment {
            list_saved: !unsaved,
            ..judge(&keys, &known, applied)
        }))
    }
}

fn in_use(identities: &[Identity], applied: u64) -> impl Iterator<Item = &Identity> + Clone {
    identities
        .iter()
        .take_while(move |identity| identity.envelope.release <= applied)
}

fn signers_known(identities: &[Identity], applied: u64) -> bool {
    applied_proof::last(identities) >= applied
}

/// Judge the applied releases from the list alone, without its cutoff proofs.
/// `identities` holds only the releases whose signers are known.
fn judge(keys: &ModelKeys, identities: &[Identity], applied: u64) -> KeyListJudgment {
    let refused = |recoverable: bool| {
        in_use(identities, applied)
            .filter(move |identity| keys.has_cutoff(&identity.signature.kid) == recoverable)
            .find_map(|identity| identity.unauthorized(keys))
    };
    // Without a cutoff there is no approved history to return to.
    let lost = refused(false);
    let suspect = keys
        .suspect()
        .filter(|_| !signers_known(identities, applied));
    let proof_pending = lost.is_none() && (keys.has_cutoffs() || suspect.is_some());
    // A valid signature from a compromised key does not identify which version
    // of a release the cutoff authorizes, so even a release below it must wait.
    let withdrawal = lost.or_else(|| refused(true)).or_else(|| {
        in_use(identities, applied)
            .find(|identity| {
                keys.has_cutoff(&identity.signature.kid)
                    && keys.is_compromised(&identity.signature.kid)
            })
            .map(|identity| {
                format!(
                    "applied release {}: compromised signer, waiting for cutoff proof under key-list sequence {}",
                    identity.envelope.release,
                    keys.sequence(),
                )
            })
            // Any release with an unknown signer may be the suspect key's.
            .or_else(|| {
                suspect.map(|kid| {
                    format!(
                        "applied releases after {}: unknown signer, which may be the closed key {kid:?} in key-list sequence {}; waiting for proof of stored catalog history",
                        applied_proof::last(identities),
                        keys.sequence(),
                    )
                })
            })
    });
    KeyListJudgment {
        key_list_seq: keys.sequence(),
        list_saved: false,
        withdrawal,
        proof_pending,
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

    fn status(&self) -> Option<CatalogTrustStatus> {
        self.signals.as_ref()?.catalog_trust.snapshot()
    }

    pub(super) fn withdrawn(&self) -> bool {
        self.status()
            .is_some_and(|status| status.trust.state == CatalogTrustState::Withdrawn)
    }

    /// The catalog was already found valid under this exact list, with any
    /// cutoff proof checked. A process start loses the proof but not this fact,
    /// so a later mismatch is damage to local files and not a withdrawal.
    pub(super) fn holds_under(&self, key_list_seq: u64) -> bool {
        self.signals
            .as_ref()
            .is_some_and(|signals| signals.catalog_trust.holds_under(key_list_seq))
    }

    /// The full check ended with the right rows in the store. `rebuilt` is set
    /// if they had to be replaced, with what health has to say about that.
    pub(super) fn full_check_done(&self, rebuilt: Option<Option<String>>) {
        let Some(signals) = &self.signals else {
            return;
        };
        if rebuilt.is_some() {
            let (at, started) = (crate::route::now_ms(), std::time::Instant::now());
            let result = self.store.quick_check();
            let took = started.elapsed().as_millis() as u64;
            signals.replace_store_quick_check(result, at, took);
        }
        signals.set_catalog_fault(rebuilt.flatten());
    }

    pub(super) fn accepted_seq(&self) -> u64 {
        self.signals
            .as_ref()
            .map_or(0, |signals| signals.catalog_trust.newest_accepted_seq())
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

    /// The applied releases are valid under this list. End a withdrawal, or
    /// record that no proof is outstanding.
    fn catalog_holds(
        &self,
        key_list_seq: u64,
        commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        match self.signals.as_ref().filter(|_| self.withdrawn()) {
            Some(signals) => signals
                .catalog_trust
                .recover(&self.store, key_list_seq, commit),
            None => self.key_list_accepted(key_list_seq, false),
        }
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

    pub(super) async fn ensure_trust_started(&self, link: &TrustLink) -> Result<(), PollError> {
        let link = link.clone();
        self.write_trust(move || link.ensure_started()).await
    }

    /// Write the withdrawal, and only then save the key list that caused it.
    pub(super) async fn withdraw(
        &mut self,
        link: &TrustLink,
        key_list_seq: u64,
        reason: String,
        proof_pending: bool,
        list: Option<&VerifiedKeyList>,
    ) -> Result<(), PollError> {
        self.withdrawn = true;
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
            .map(|(reader, list)| (reader.local(), list.envelope_bytes().to_vec()));
        move || {
            save.map_or(Ok(()), |(local, envelope)| local.accept(&envelope))
                .map_err(io::Error::other)
        }
    }

    /// Judge the applied releases under `keys`, then save the list. Returns
    /// whether the releases in use still depend on a cutoff proof.
    pub(super) async fn accept_key_list(
        &mut self,
        keys: &ModelKeys,
        identities: &[Identity],
        applied: u64,
        link: &TrustLink,
    ) -> Result<bool, PollError> {
        let KeyListJudgment {
            key_list_seq,
            withdrawal,
            proof_pending,
            ..
        } = judge(keys, identities, applied);
        let known_valid = link.holds_under(key_list_seq);
        // A verified cutoff settles the proof only for releases with known signers.
        let proven = signers_known(identities, applied) && self.has_model_policy(keys.list());
        self.proof_pending = proof_pending && !known_valid && !proven;
        match withdrawal {
            Some(reason) if !proof_pending => {
                if known_valid {
                    return Err(PollError::Damaged(reason));
                }
                self.withdraw(link, key_list_seq, reason.clone(), false, Some(keys.list()))
                    .await?;
                return Err(PollError::Withdrawn(reason));
            }
            Some(reason) if self.proof_pending => {
                self.withdraw(link, key_list_seq, reason, true, Some(keys.list()))
                    .await?;
            }
            _ => {
                let commit = self.save_key_list(Some(keys.list()));
                let (link, proof_pending) = (link.clone(), self.proof_pending);
                self.write_trust(move || {
                    commit()?;
                    link.key_list_accepted(key_list_seq, proof_pending)
                })
                .await?;
            }
        }
        Ok(in_use(identities, applied).any(|identity| keys.has_cutoff(&identity.signature.kid)))
    }

    /// Save a list that needs no new judgment, which also checks the saved copy.
    pub(super) async fn save_judged_key_list(
        &self,
        list: &VerifiedKeyList,
    ) -> Result<(), PollError> {
        self.write_trust(self.save_key_list(Some(list))).await
    }

    /// Every cutoff proof in the list holds and no applied signer is refused.
    pub(super) async fn applied_releases_hold(
        &mut self,
        link: &TrustLink,
        key_list_seq: u64,
        identities: Arc<Vec<Identity>>,
        applied: u64,
    ) -> Result<(), PollError> {
        let trust = link.clone();
        // Without a signer record for every applied release, a withdrawal can
        // only end after the stored rows are compared with the signed archive.
        let signers_known = signers_known(&identities, applied);
        // Valid signers do not show which of two versions was approved.
        let conflict = self.conflict;
        self.proof_pending &= !signers_known;
        let proof_pending = self.proof_pending;
        self.write_trust(move || {
            if signers_known && !conflict && applied > 0 {
                trust.catalog_holds(key_list_seq, || {
                    applied_proof::save(&trust.store, &identities).map_err(io::Error::other)
                })
            } else {
                trust.key_list_accepted(key_list_seq, proof_pending)
            }
        })
        .await?;
        self.withdrawn = link.withdrawn();
        Ok(())
    }

    /// A poll finished: the store holds only releases the list authorizes.
    pub(super) async fn stored_catalog_holds(
        &mut self,
        link: &TrustLink,
        key_list_seq: u64,
    ) -> Result<(), PollError> {
        let trust = link.clone();
        self.write_trust(move || trust.catalog_holds(key_list_seq, || Ok(())))
            .await?;
        self.proof_pending = false;
        self.withdrawn = link.withdrawn();
        Ok(())
    }

    /// Withdraw if the signed archive just showed that a stored release with an
    /// unknown signer comes from a key the list refuses. Returns whether the
    /// approved history can replace it.
    pub(super) async fn withdraw_refused_signer(
        &mut self,
        link: &TrustLink,
        key_list_seq: u64,
    ) -> Result<bool, PollError> {
        let refused = self
            .signer_probe
            .take()
            .and_then(|probe| probe.refused().cloned());
        let Some(Refusal {
            reason,
            recoverable,
        }) = refused
        else {
            return Ok(false);
        };
        let policy = self.model_policy.as_ref();
        let proven = policy.is_some_and(|policy| policy.list().seq() == key_list_seq);
        let proof_pending = recoverable && !proven;
        self.withdraw(link, key_list_seq, reason.clone(), proof_pending, None)
            .await?;
        if !recoverable {
            return Err(PollError::Withdrawn(reason));
        }
        self.refused_rows = Some(reason);
        Ok(true)
    }
}
