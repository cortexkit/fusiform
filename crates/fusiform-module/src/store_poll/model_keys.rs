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
    check_release_signer_bound, history_day_name, sha256, validate_history_files,
    verify_checkpoint_state, verify_history_attestation, Hash, HistoryAttestation, Jumps,
    ReleaseEnvelope, Signatures, VerifyingKey,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    history_day, keep_copy,
    local_record::{at, last, through, Identity},
    state, step, Current, FileKind, PackedSnapshot, Progress, ProgressEvent, ReleaseKeys,
    ReplayError, StorePoller, FIRST_RELEASE_PATH, HISTORY_BASE_PATH,
};

const PURPOSE: Purpose = Purpose::ModelsRelease;

/// Where the history of a closed key ends, as the key list names it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Checkpoint {
    pub(super) release: u64,
    state_hash: Hash,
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
    listed: ReleaseKeys,
    pub(super) jumps: Arc<Jumps>,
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
        let mut listed = ReleaseKeys::new();
        for entry in entries.keys {
            if entry.purpose == PURPOSE.as_str() {
                let public_key = step(
                    "read verified model key",
                    VerifyingKey::from_bytes(entry.public_key.as_bytes()),
                )?;
                listed.insert(entry.key_id.clone(), public_key);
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
            list,
            cutoffs,
            listed,
            unknown_signer: AtomicBool::new(false),
        })
    }

    fn active(&self, kid: &str) -> Result<ReleaseKeys, String> {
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

    /// Every model release key in the list, whatever its state. Use this only to
    /// tell who signed something, never to authorize it.
    pub(super) fn listed(&self) -> &ReleaseKeys {
        &self.listed
    }

    /// A model release key that may have signed releases it was not allowed to:
    /// it is compromised, or closed without a cutoff.
    pub(super) fn suspect(&self) -> Option<&str> {
        self.listed
            .keys()
            .map(String::as_str)
            .find(|kid| self.is_compromised(kid) || !(self.is_active(kid) || self.has_cutoff(kid)))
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

    pub(super) fn has_cutoff(&self, kid: &str) -> bool {
        self.cutoffs.contains_key(kid)
    }

    pub(super) fn is_active(&self, kid: &str) -> bool {
        self.list.for_new(&PURPOSE, kid).is_ok()
    }

    /// Why this key may not have signed an applied release, if it may not.
    pub(super) fn refusal(&self, kid: &str, release: u64) -> Option<String> {
        self.bounded(kid, release).err().map(|_| {
            let seq = self.sequence();
            let next = if self.has_cutoff(kid) {
                "it is replaced from the approved history"
            } else {
                "separately approved recovery is needed"
            };
            format!("applied release {release}: its signer is no longer authorized at that release under key-list sequence {seq}; {next}")
        })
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
    /// The bytes as downloaded, to keep once they are verified.
    pub(super) unsaved: Option<Vec<u8>>,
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
        Ok(Self {
            snapshot,
            digests,
            unsaved: None,
        })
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

pub(super) struct ModelPolicy {
    keys: Arc<ModelKeys>,
    /// The history that the cutoffs approve, up to the last of them.
    prefix: Vec<Identity>,
}

impl ModelPolicy {
    /// The policy of another key list whose cutoffs were all proven before, as
    /// part of `releases`. `None` if one of them still needs its own proof.
    pub(super) fn known(
        keys: &Arc<ModelKeys>,
        releases: &[Identity],
        proven: &[Checkpoint],
    ) -> Option<Self> {
        let cutoffs = keys.cutoffs();
        if !cutoffs.iter().all(|cutoff| proven.contains(cutoff)) {
            return None;
        }
        let prefix = match cutoffs.last() {
            Some(cutoff) => through(releases, cutoff.release)?,
            None => &[],
        };
        prefix
            .iter()
            .all(|release| release.authorized(keys))
            .then(|| Self {
                keys: Arc::clone(keys),
                prefix: prefix.to_vec(),
            })
    }

    /// The same for a list that follows this one.
    pub(super) fn renewed(&self, keys: &Arc<ModelKeys>) -> Option<Self> {
        Self::known(keys, &self.prefix, &self.keys.cutoffs())
    }

    pub(super) fn keys(&self) -> &Arc<ModelKeys> {
        &self.keys
    }

    /// The releases whose snapshots prove a closed key's cutoff.
    pub(super) fn cutoffs(&self) -> std::collections::BTreeSet<u64> {
        let cutoffs = self.keys.cutoffs.values();
        cutoffs.map(|cutoff| cutoff.release).collect()
    }

    pub(super) fn list(&self) -> &VerifiedKeyList {
        &self.keys.list
    }

    /// Whether a signer unknown to the list was met since the last call.
    pub(super) fn take_unknown_signer(&self) -> bool {
        self.keys.unknown_signer.swap(false, Ordering::Relaxed)
    }

    /// The last release of the history that the cutoffs in the list approve.
    pub(super) fn approved_through(&self) -> u64 {
        last(&self.prefix)
    }

    /// Whether numbers may be missing between these two releases, because every
    /// release past the cutoff of a compromised key was dropped.
    pub(super) fn may_skip_between(&self, from: u64, to: u64) -> bool {
        let mut cutoffs = self.keys.cutoffs.iter();
        cutoffs.any(|(kid, cutoff)| {
            (from..to).contains(&cutoff.release)
                && cutoff.release + 1 < to
                && self.keys.is_compromised(kid)
        })
    }

    pub(super) fn jumps(&self) -> &Arc<Jumps> {
        &self.keys.jumps
    }

    /// Whether the list allows an applied release: it is in the approved history,
    /// or an active key signed it after that.
    fn permits(&self, applied: &Identity) -> bool {
        let (release, kid) = (applied.envelope.release, &applied.signature.kid);
        match self.proven(release) {
            // No history file names the first release, so its document cannot be
            // compared with an approved one.
            Some(_) if release == 1 => applied.authorized(&self.keys),
            Some(approved) => approved.envelope == applied.envelope,
            None => release > self.approved_through() && self.keys.is_active(kid),
        }
    }

    /// How many of the applied releases the list approves, and why not the next
    /// one. What follows a refused release builds on it, so it does not count.
    pub(super) fn approved<'a>(&self, applied: &'a [Identity]) -> (&'a [Identity], Option<String>) {
        let mut previous = None;
        for (index, identity) in applied.iter().enumerate() {
            let release = identity.envelope.release;
            let why = if !self.permits(identity) {
                Some(self.keys.refusal(&identity.signature.kid, release).unwrap_or_else(|| {
                    let seq = self.list().seq();
                    format!("applied release {release} is not the one that key-list sequence {seq} approves; it is replaced from the approved history")
                }))
            } else {
                let follows = self.jumps().check_follows(&identity.envelope, previous);
                follows.err().map(|why| format!("applied {why}"))
            };
            if why.is_some() {
                return (&applied[..index], why);
            }
            previous = Some(&identity.envelope);
        }
        (applied, None)
    }

    /// Whether an active key signed this list of history files for `release`.
    pub(super) fn permits_history(
        &self,
        attestation: &HistoryAttestation,
        release: &ReleaseEnvelope,
    ) -> bool {
        self.keys
            .active(&attestation.signatures.kid)
            .is_ok_and(|keys| verify_history_attestation(attestation, release, &keys).is_ok())
    }

    fn proven(&self, release: u64) -> Option<&Identity> {
        at(&self.prefix, release)
    }

    pub(super) fn release(
        &self,
        document: &ReleaseEnvelope,
        sig: &Signatures,
        current: bool,
    ) -> Result<ReleaseKeys, String> {
        let release = document.release;
        // A same-number alternative is not part of the prefix, whoever signed it.
        if let Some(known) = self.proven(release) {
            if *document != known.envelope {
                return Err(format!(
                    "release {release} does not match the proven model history"
                ));
            }
        } else if release <= self.approved_through() {
            return Err(format!(
                "release {release} is not in the proven model history"
            ));
        } else {
            return self.keys.active(&sig.kid);
        }
        // An active key signs the head itself. The release it names needs one too,
        // unless it ends the approved history: after a key was closed, the store
        // names that release until the next key publishes one.
        if current && release != self.approved_through() {
            self.keys.active(&sig.kid)
        } else {
            self.keys.bounded(&sig.kid, release)
        }
    }
}

pub(super) enum ReleasePolicy {
    Pinned(Arc<ReleaseKeys>),
    Fleet(Arc<ModelPolicy>),
}

impl ReleasePolicy {
    pub(super) fn head(&self, kid: &str) -> Result<Cow<'_, ReleaseKeys>, String> {
        match self {
            Self::Pinned(keys) => Ok(Cow::Borrowed(keys)),
            Self::Fleet(policy) => Ok(Cow::Owned(policy.keys.active(kid)?)),
        }
    }

    pub(super) fn release(
        &self,
        envelope: &ReleaseEnvelope,
        sig: &Signatures,
        head: u64,
    ) -> Result<Cow<'_, ReleaseKeys>, String> {
        match self {
            Self::Pinned(keys) => Ok(Cow::Borrowed(keys)),
            Self::Fleet(policy) => policy
                .release(envelope, sig, envelope.release == head)
                .map(Cow::Owned),
        }
    }

    pub(super) fn attestation(
        &self,
        file: &SnapshotFile,
        kid: &str,
    ) -> Result<Cow<'_, ReleaseKeys>, String> {
        match self {
            Self::Pinned(keys) => Ok(Cow::Borrowed(keys)),
            Self::Fleet(policy) => Ok(Cow::Owned(policy.keys.attestation(file, kid)?)),
        }
    }
}

impl StorePoller {
    pub(super) async fn prepare_model_policy(
        &mut self,
        keys: Arc<ModelKeys>,
        progress: &Progress,
    ) -> Result<(), ReplayError> {
        let mut checkpoints: BTreeMap<u64, Vec<(&str, Checkpoint)>> = BTreeMap::new();
        for (kid, cutoff) in &keys.cutoffs {
            checkpoints
                .entry(cutoff.release)
                .or_default()
                .push((kid, *cutoff));
        }
        let mut prefix = Vec::new();
        // The keys are provisional and confined to checkpoint replay. Only a fully
        // verified prefix can authorize release ingestion or retained state.
        for (release, bounds) in checkpoints {
            let file = self.snapshot(release, true, progress).await?;
            let actual = file.checkpoint().map_err(ReplayError::Verification)?;
            for (kid, expected) in &bounds {
                if actual.snapshot_sha256 != expected.snapshot_sha256 {
                    return Err(ReplayError::Verification(format!(
                        "model checkpoint {release} snapshot_sha256 mismatch for {kid:?}"
                    )));
                }
                if actual.history_sha256 != expected.history_sha256 {
                    return Err(ReplayError::Verification(format!(
                        "model checkpoint {release} history_sha256 mismatch for {kid:?}"
                    )));
                }
            }
            let (current, releases) = self
                .prove_checkpoint(file, Arc::clone(&keys), progress)
                .await?;
            for (kid, expected) in bounds {
                step(
                    "model checkpoint",
                    verify_checkpoint_state(
                        release,
                        kid,
                        expected.state_hash,
                        current.envelope().state_hash,
                    ),
                )
                .map_err(ReplayError::Verification)?;
            }
            let extends = releases.len() >= prefix.len()
                && std::iter::zip(&prefix, &releases)
                    .all(|(before, now): (&Identity, &Identity)| before.envelope == now.envelope);
            if !extends {
                return Err(ReplayError::Verification(format!(
                    "model checkpoint {release} does not extend the earlier proven prefix"
                )));
            }
            prefix = releases;
        }
        self.model_policy = Some(Arc::new(ModelPolicy { keys, prefix }));
        Ok(())
    }

    async fn prove_checkpoint(
        &self,
        mut file: SnapshotFile,
        keys: Arc<ModelKeys>,
        progress: &Progress,
    ) -> Result<(Current, Vec<Identity>), ReplayError> {
        let check_keys = Arc::clone(&keys);
        let archive = self.archive.clone();
        let (envelope, history) = self
            .worker
            .run("verify checkpoint snapshot", move || {
                let attestation = file.snapshot.history_attestation.as_ref().ok_or_else(|| {
                    ReplayError::Verification("missing history_attestation".into())
                })?;
                let attestation_keys = check_keys
                    .attestation(&file, &attestation.signatures.kid)
                    .map_err(ReplayError::Verification)?;
                let signature = &file.snapshot.signatures;
                let envelope = &file.snapshot.envelope;
                let release_keys = check_keys
                    .bounded(&signature.kid, envelope.release)
                    .map_err(ReplayError::Verification)?;
                step(
                    "checkpoint history attestation",
                    verify_history_attestation(attestation, envelope, &attestation_keys),
                )
                .map_err(ReplayError::Verification)?;
                state::verify_snapshot(&mut file.snapshot, &release_keys, &check_keys.jumps)
                    .map_err(ReplayError::Verification)?;
                if let Some(bytes) = file.unsaved.take() {
                    let path = format!("v1/snapshots/{}", file.snapshot.envelope.release);
                    keep_copy(archive.as_ref(), &path, bytes.as_slice());
                }
                let history = file
                    .snapshot
                    .history_attestation
                    .take()
                    .expect("checked above")
                    .body
                    .history;
                Ok::<_, ReplayError>((file.snapshot.envelope, history))
            })
            .await?;
        let (base, days) = validate_history_files(&history).map_err(ReplayError::Verification)?;
        self.attested_file(HISTORY_BASE_PATH, base, FileKind::HistoryBase, progress)
            .await?;
        let (first, first_bytes) = self.first_release(progress).await?;
        let mut releases = vec![Identity::new(&first.envelope, &first.signatures)];
        let rules = self.rules.with_jumps(&keys.jumps);
        let first_rules = rules.clone();
        let archive = self.archive.clone();
        let first_keys = keys
            .bounded(&first.signatures.kid, 1)
            .map_err(ReplayError::Verification)?;
        let mut current = self
            .worker
            .run("verify checkpoint genesis", move || {
                let current = Current::first(first, &first_keys, &first_rules, true)
                    .map_err(ReplayError::Verification)?;
                if let Some(bytes) = first_bytes {
                    keep_copy(archive.as_ref(), FIRST_RELEASE_PATH, bytes.as_slice());
                }
                Ok::<_, ReplayError>(current)
            })
            .await?;
        progress(ProgressEvent::Verified);
        for day in days {
            let path = format!("v1/history/{}", day.file);
            let date = history_day_name(&day.file)
                .ok_or_else(|| ReplayError::Verification("history day path is invalid".into()))?
                .to_owned();
            let input = self
                .attested_file(&path, day, FileKind::HistoryDay, progress)
                .await?;
            let keys = Arc::clone(&keys);
            let progress = Arc::clone(progress);
            let rules = rules.clone();
            let history_path = path.clone();
            (current, releases) = self
                .worker
                .run(&path, move || {
                    history_day::read(input, &date, |release| {
                        let (envelope, signature) = (&release.envelope, &release.signatures);
                        let release_keys = keys.bounded(&signature.kid, envelope.release)?;
                        current.advance(&release, &release_keys, &rules)?;
                        current.finish_release()?;
                        releases.push(Identity::new(current.envelope(), &release.signatures));
                        progress(ProgressEvent::Verified);
                        Ok(())
                    })
                    .map_err(|error| {
                        let detail = format!("{history_path}: {error}");
                        if error.is_io() {
                            ReplayError::Disk(detail)
                        } else {
                            ReplayError::Verification(detail)
                        }
                    })?;
                    Ok::<_, ReplayError>((current, releases))
                })
                .await?;
        }
        if current.envelope() != &envelope {
            return Err(ReplayError::Verification(
                "verified checkpoint history does not reproduce the signed snapshot envelope"
                    .into(),
            ));
        }
        Ok((current, releases))
    }
}
