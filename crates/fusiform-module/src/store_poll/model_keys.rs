//! The model release keys in a signing key list, and what each may have signed.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use cortexkit_trust::{HistoryEvidence, Purpose, RefusalKind, VerifiedKeyList};
use fusiform_release::{
    check_release_signer_bound, sha256, Hash, HistoryAttestation, HistoryFile, Jumps,
    ReleaseEnvelope, VerifyingKey,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{step, PackedSnapshot, ReleaseKeys};

const PURPOSE: Purpose = Purpose::ModelsRelease;

/// Where the history of a closed key ends, as the key list names it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Checkpoint {
    pub(super) release: u64,
    pub(super) state_hash: Hash,
    snapshot_sha256: Hash,
    history_sha256: Hash,
}

impl Checkpoint {
    fn evidence(self) -> HistoryEvidence {
        HistoryEvidence::ModelCheckpoint {
            release: self.release,
            state_hash: *self.state_hash.as_bytes(),
            snapshot_sha256: *self.snapshot_sha256.as_bytes(),
            history_sha256: *self.history_sha256.as_bytes(),
        }
    }
}

pub(super) struct ModelKeys {
    list: VerifiedKeyList,
    cutoffs: BTreeMap<String, Checkpoint>,
    active_public: ReleaseKeys,
    pub(super) jumps: Arc<Jumps>,
    /// Some model key is compromised, or closed without a cutoff.
    pub(super) suspects: bool,
    /// A signer was looked up that the list does not name.
    unknown_signer: AtomicBool,
}

impl ModelKeys {
    pub(super) fn new(list: VerifiedKeyList) -> Result<Self, String> {
        // The verifier owns the list grammar. Read only the public keys and
        // checkpoint locators from authenticated bytes; the library still
        // decides key eligibility.
        #[derive(Deserialize)]
        struct Entries<'a> {
            #[serde(borrow)]
            keys: Vec<Entry<'a>>,
        }
        #[derive(Deserialize)]
        struct Entry<'a> {
            purpose: String,
            key_id: String,
            public_key: Hash,
            #[serde(borrow)]
            cutoff: Option<&'a RawValue>,
        }
        let entries: Entries<'_> = step(
            "read verified model cutoffs",
            serde_json::from_slice(list.document_bytes()),
        )?;
        let mut cutoffs = BTreeMap::<String, Checkpoint>::new();
        let mut active_public = ReleaseKeys::new();
        let mut suspects = false;
        for entry in entries.keys {
            if entry.purpose == PURPOSE.as_str() {
                step(
                    "read verified model key",
                    VerifyingKey::from_bytes(entry.public_key.as_bytes()),
                )?;
                suspects |= list.for_new(&PURPOSE, &entry.key_id).is_err_and(|why| {
                    entry.cutoff.is_none() || why.kind == RefusalKind::Compromised
                });
                if entry.cutoff.is_none() {
                    if let Ok(key) = list.for_new(&PURPOSE, &entry.key_id) {
                        active_public.insert(entry.key_id.clone(), key);
                    }
                }
                if let Some(raw) = entry.cutoff {
                    cutoffs.insert(
                        entry.key_id,
                        step(
                            "read verified model cutoff",
                            serde_json::from_str(raw.get()),
                        )?,
                    );
                }
            }
        }
        let closed = |compromised: bool| {
            let list = &list;
            cutoffs.iter().filter(move |(kid, _)| {
                let refusal = list.for_new(&PURPOSE, kid).err();
                refusal.is_some_and(|why| (why.kind == RefusalKind::Compromised) == compromised)
            })
        };
        let jumps = Jumps::new(
            closed(true).map(|(kid, cutoff)| (kid.clone(), cutoff.release, cutoff.state_hash)),
        )
        .with_retired(closed(false).map(|(kid, cutoff)| (kid.clone(), cutoff.release)));
        Ok(Self {
            jumps: Arc::new(jumps),
            suspects,
            list,
            cutoffs,
            active_public,
            unknown_signer: AtomicBool::new(false),
        })
    }

    pub(super) fn active(&self, kid: &str) -> Result<ReleaseKeys, String> {
        self.list
            .for_new(&PURPOSE, kid)
            .map(|key| ReleaseKeys::from([(kid.to_owned(), key)]))
            .map_err(|why| {
                if why.kind == RefusalKind::UnknownKey {
                    self.unknown_signer.store(true, Ordering::Relaxed);
                }
                format!("model signer {kid:?} is not active: {why}")
            })
    }

    /// Whether a signer unknown to the list was met since the last call.
    pub(super) fn take_unknown_signer(&self) -> bool {
        self.unknown_signer.swap(false, Ordering::Relaxed)
    }

    pub(super) fn list(&self) -> &VerifiedKeyList {
        &self.list
    }

    pub(super) fn sequence(&self) -> u64 {
        self.list.seq()
    }

    /// The cutoffs in the list, in a fixed order.
    pub(super) fn cutoffs(&self) -> Vec<Checkpoint> {
        let mut cutoffs: Vec<_> = self.cutoffs.values().copied().collect();
        cutoffs.sort_by_key(|cutoff| (cutoff.release, *cutoff.snapshot_sha256.as_bytes()));
        cutoffs.dedup();
        cutoffs
    }

    pub(super) fn cutoff(&self, kid: &str) -> Option<&Checkpoint> {
        self.cutoffs.get(kid)
    }

    /// The closed keys whose cutoff is at this release or later.
    pub(super) fn closed_from(&self, release: u64) -> impl Iterator<Item = (&String, u64)> {
        let cutoffs = self.cutoffs.iter();
        cutoffs
            .map(|(kid, cutoff)| (kid, cutoff.release))
            .filter(move |(_, cutoff)| *cutoff >= release)
    }

    pub(super) fn is_active(&self, kid: &str) -> bool {
        self.list.for_new(&PURPOSE, kid).is_ok()
    }

    pub(super) fn includes_pinned(&self, pinned: &VerifyingKey) -> bool {
        self.active_public
            .values()
            .any(|key| key.as_bytes() == pinned.as_bytes())
    }

    /// Whether numbers may be missing between these two releases, because every
    /// release past the cutoff of a compromised key was dropped.
    pub(super) fn may_skip_between(&self, from: u64, to: u64) -> bool {
        self.compromised()
            .any(|cutoff| (from..to).contains(&cutoff.release) && cutoff.release + 1 < to)
    }

    /// [`Jumps::check_follows`] for a jump that was verified under another list.
    pub(super) fn permits_jump(&self, parent: u64, state_hash: Hash, release: u64) -> bool {
        let mut parents = self.compromised().filter(|cutoff| cutoff.release == parent);
        parents.clone().next().is_some()
            && parents.all(|cutoff| cutoff.state_hash == state_hash)
            && !self
                .compromised()
                .any(|cutoff| (parent + 1..release).contains(&cutoff.release))
    }

    fn compromised(&self) -> impl Iterator<Item = &Checkpoint> + Clone {
        let of_compromised = self
            .cutoffs
            .iter()
            .filter(|(kid, _)| self.is_compromised(kid));
        of_compromised.map(|(_, cutoff)| cutoff)
    }

    pub(super) fn is_compromised(&self, kid: &str) -> bool {
        self.list
            .for_new(&PURPOSE, kid)
            .is_err_and(|refusal| refusal.kind == RefusalKind::Compromised)
    }

    pub(super) fn bounded(&self, kid: &str, release: u64) -> Result<ReleaseKeys, String> {
        if let Ok(active) = self.active(kid) {
            return Ok(active);
        }
        let cutoff = self.cutoffs.get(kid).ok_or_else(|| {
            format!("model signer {kid:?} has no history exception at release {release}")
        })?;
        check_release_signer_bound(kid, release, cutoff.release).map_err(|why| why.to_string())?;
        self.list
            .for_history(&PURPOSE, kid, &cutoff.evidence())
            .map(|key| ReleaseKeys::from([(kid.to_owned(), key)]))
            .map_err(|why| format!("model signer {kid:?} lacks history authority: {why}"))
    }

    fn attestation(&self, file: &SnapshotFile, kid: &str) -> Result<ReleaseKeys, String> {
        if let Ok(active) = self.active(kid) {
            return Ok(active);
        }
        let actual = file.checkpoint()?;
        self.list
            .for_history(&PURPOSE, kid, &actual.evidence())
            .map(|key| ReleaseKeys::from([(kid.to_owned(), key)]))
            .map_err(|why| {
                format!(
                    "model snapshot attestation signer {kid:?} has no matching checkpoint: {why}"
                )
            })
    }
}

pub(super) struct SnapshotFile {
    pub(super) snapshot: PackedSnapshot,
    digests: Option<(Hash, Hash)>,
}

impl SnapshotFile {
    pub(super) fn decode(bytes: &[u8], needs_proof: bool) -> Result<Self, serde_json::Error> {
        let snapshot = serde_json::from_slice(bytes)?;
        let digests = if needs_proof {
            #[derive(Deserialize)]
            struct RawHistory<'a> {
                #[serde(borrow)]
                history_attestation: Option<&'a RawValue>,
            }
            let raw: RawHistory<'_> = serde_json::from_slice(bytes)?;
            raw.history_attestation
                .map(|history| (sha256(bytes), sha256(history.get().as_bytes())))
        } else {
            None
        };
        Ok(Self { snapshot, digests })
    }

    fn checkpoint(&self) -> Result<Checkpoint, String> {
        let (snapshot_sha256, history_sha256) =
            self.digests.ok_or("missing history_attestation bytes")?;
        Ok(Checkpoint {
            release: self.snapshot.envelope.release,
            state_hash: self.snapshot.envelope.state_hash,
            snapshot_sha256,
            history_sha256,
        })
    }
}

/// What the snapshot at a cutoff says about the approved history. The key list
/// names the bytes, so they need no other proof.
pub(super) struct ApprovedEnd {
    pub(super) envelope: ReleaseEnvelope,
    pub(super) files: Vec<HistoryFile>,
}

impl ApprovedEnd {
    /// Several closed keys can have the same cutoff.
    pub(super) fn read(bytes: &[u8], cutoff: &Checkpoint) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Raw<'a> {
            envelope: ReleaseEnvelope,
            #[serde(borrow)]
            history_attestation: &'a RawValue,
        }
        let release = cutoff.release;
        let name = format!("snapshot of the cutoff at release {release}");
        let raw: Raw<'_> = step(&name, serde_json::from_slice(bytes))?;
        let history = raw.history_attestation.get();
        let checks = [
            ("snapshot_sha256", sha256(bytes) == cutoff.snapshot_sha256),
            (
                "history_sha256",
                sha256(history.as_bytes()) == cutoff.history_sha256,
            ),
            ("release", raw.envelope.release == release),
            ("state_hash", raw.envelope.state_hash == cutoff.state_hash),
        ];
        if let Some((field, _)) = checks.iter().find(|(_, same)| !same) {
            return Err(format!(
                "{name}: it is not the one in the key list ({field})"
            ));
        }
        let attestation: HistoryAttestation = step(&name, serde_json::from_str(history))?;
        Ok(Self {
            envelope: raw.envelope,
            files: attestation.body.history,
        })
    }
}

/// Who may sign what a replay reads.
#[derive(Clone)]
pub(super) enum ReleasePolicy {
    Pinned(Arc<ReleaseKeys>),
    /// A closed key counts up to its cutoff. An installation compares everything up
    /// to there with the approved history.
    Fleet(Arc<ModelKeys>),
}

impl ReleasePolicy {
    pub(super) fn head(&self, kid: &str) -> Result<Cow<'_, ReleaseKeys>, String> {
        match self {
            Self::Pinned(keys) => Ok(Cow::Borrowed(keys)),
            Self::Fleet(keys) => Ok(Cow::Owned(keys.active(kid)?)),
        }
    }

    pub(super) fn release(&self, kid: &str, release: u64) -> Result<Cow<'_, ReleaseKeys>, String> {
        match self {
            Self::Pinned(keys) => Ok(Cow::Borrowed(keys)),
            Self::Fleet(keys) => Ok(Cow::Owned(keys.bounded(kid, release)?)),
        }
    }

    pub(super) fn attestation(
        &self,
        file: &SnapshotFile,
        kid: &str,
    ) -> Result<Cow<'_, ReleaseKeys>, String> {
        match self {
            Self::Pinned(keys) => Ok(Cow::Borrowed(keys)),
            Self::Fleet(keys) => Ok(Cow::Owned(keys.attestation(file, kid)?)),
        }
    }

    pub(super) fn fleet(&self) -> Option<&Arc<ModelKeys>> {
        match self {
            Self::Pinned(_) => None,
            Self::Fleet(keys) => Some(keys),
        }
    }
}
