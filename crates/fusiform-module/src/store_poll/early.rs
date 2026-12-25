//! The current catalog under a signing key list, before its history has proven it.
//!
//! An active key may authorize new data by itself, so a new computer need not wait for
//! the full proof, which replays the whole history. [`Conditions`] says when that is
//! allowed, and [`Early`] what ends it. The full proof takes the place of both.

use std::collections::{BTreeMap, BTreeSet};

use fusiform_release::ReleaseEnvelope;

use super::{
    bound::{judge, Chain, Summary, Verdict, Version},
    model_keys::ModelKeys,
};

/// What a contradiction means.
pub(super) const MISUSED: &str = "either the signing key was misused, or the publisher is broken";

/// Everything that the quick way needs. The numbers are those of the list in
/// docs/backup-and-restore.md, section 5. They cover, one by one, what the key list
/// contract asks for before "a new computer may serve the current catalog before the
/// full proof is done".
pub(super) struct Conditions<'a> {
    /// 1. The computer is new. The store holds no release except those of an earlier
    ///    quick start, the vault said that it has no record, and no trust file names a
    ///    withdrawal.
    pub(super) store_is_new: bool,
    pub(super) vault_has_no_record: bool,
    pub(super) never_withdrawn: bool,
    /// 2. The accepted key list, or why there is none.
    pub(super) keys: Result<&'a ModelKeys, &'a str>,
    /// 3. Who signed the head, the snapshot, its history attestation and each release
    ///    after it, as far as they were downloaded.
    pub(super) signers: &'a BTreeSet<String>,
    /// 4. The model store sent or confirmed the list in this poll, before the head.
    pub(super) list_is_fresh: bool,
    /// 5. That list is saved.
    pub(super) list_is_saved: bool,
    /// 6. The snapshot's release, and whether a release after it leaves out numbers.
    pub(super) snapshot: u64,
    pub(super) has_jumps: bool,
    /// 7. How the history contradicts what is served here already.
    pub(super) contradiction: Option<&'a str>,
}

impl Conditions<'_> {
    /// The only place that allows the quick way. The error says which condition is
    /// missing.
    pub(super) fn check(&self) -> Result<(), String> {
        // 1
        if !self.store_is_new {
            return Err("the store holds releases already".into());
        }
        if !self.vault_has_no_record {
            return Err("the vault did not say that it has no record of a catalog".into());
        }
        if !self.never_withdrawn {
            return Err("a catalog was withdrawn on this computer".into());
        }
        // 2
        let keys = self.keys.map_err(str::to_owned)?;
        // 3
        if let Some(kid) = self.signers.iter().find(|kid| !keys.is_active(kid)) {
            return Err(format!("the signer {kid:?} is not active in the key list"));
        }
        // 4
        if !self.list_is_fresh {
            return Err("the model store did not confirm the key list in this poll".into());
        }
        // 5
        if !self.list_is_saved {
            return Err("the key list could not be saved".into());
        }
        // 6
        if let Some((kid, cutoff)) = keys.closed_from(self.snapshot).next() {
            return Err(format!(
                "the snapshot at release {} is not past the cutoff of {kid:?} at release {cutoff}",
                self.snapshot
            ));
        }
        if self.has_jumps {
            return Err("a release after the snapshot does not follow the one before it".into());
        }
        // 7
        match self.contradiction {
            Some(why) => Err(why.into()),
            None => Ok(()),
        }
    }
}

/// How the history has to repeat a release that is served early.
enum Served {
    /// Of the snapshot, only the state was served.
    State(ReleaseEnvelope),
    Document(ReleaseEnvelope),
}

impl Served {
    fn envelope(&self) -> &ReleaseEnvelope {
        let (Self::State(envelope) | Self::Document(envelope)) = self;
        envelope
    }

    fn is_repeated_by(&self, other: &ReleaseEnvelope) -> bool {
        match self {
            Self::State(served) => served.state_hash == other.state_hash,
            Self::Document(served) => served == other,
        }
    }
}

/// A history that does not contain what was served.
pub(super) struct Contradiction {
    pub(super) reason: String,
    /// What was served in the place of that history's release.
    pub(super) version: Version,
    /// The last release that differs.
    last: u64,
}

/// What this computer serves until the full proof. A stop forgets it, and the next
/// start begins again without it.
pub(super) struct Early {
    /// The first snapshot.
    pub(super) snapshot: u64,
    /// Everybody who signed something that was served, or the head that named it.
    pub(super) signers: BTreeSet<String>,
    /// The releases since the newest snapshot that was served.
    pub(super) chain: Summary,
    /// Everything that was served, since the first snapshot.
    served: BTreeMap<u64, Served>,
    /// How a history contradicted it.
    pub(super) contradiction: Option<String>,
}

impl Early {
    /// `chain` begins with the snapshot, or with the end of `earlier`.
    pub(super) fn new(
        earlier: Option<Self>,
        chain: Chain,
        continues: bool,
        mut signers: BTreeSet<String>,
    ) -> Result<Self, String> {
        let mut served = BTreeMap::new();
        let mut snapshot = None;
        if let Some(earlier) = earlier {
            snapshot = Some(earlier.snapshot);
            signers.extend(earlier.signers);
            served = earlier.served;
        }
        for (index, envelope) in chain.envelopes().enumerate() {
            let is_first = index == 0;
            let served_as = if is_first && !continues {
                Served::State
            } else {
                Served::Document
            };
            // What the other programs have is what was served first.
            served
                .entry(envelope.release)
                .or_insert_with(|| served_as(envelope.clone()));
        }
        let first = served.keys().next().copied();
        Ok(Self {
            snapshot: snapshot.or(first).ok_or("no release was replayed")?,
            signers,
            chain: chain.into_summary()?,
            served,
            contradiction: None,
        })
    }

    pub(super) fn release(&self) -> u64 {
        self.chain.release()
    }

    /// What the key list says about it. Anything but [`Verdict::Permitted`] ends reads,
    /// because only the history can prove what a closed key signed.
    pub(super) fn judge_signers(&self, keys: &ModelKeys) -> Verdict {
        let seq = keys.sequence();
        let closed = |kid: &str, what: String| {
            let why = format!(
                "{what} in key-list sequence {seq}; the history has to prove the catalog first"
            );
            if keys.is_compromised(kid) || keys.cutoff(kid).is_none() {
                Verdict::Suspect(why)
            } else {
                Verdict::Unchecked(why)
            }
        };
        let signers = self.signers.iter().filter(|kid| !keys.is_active(kid));
        let signers = signers.map(|kid| {
            let what = format!(
                "applied release {}: its signer {kid:?} is not active any more",
                self.release()
            );
            closed(kid, what)
        });
        let outdated = keys.closed_from(self.snapshot).map(|(kid, cutoff)| {
            let what = format!(
                "applied release {}: {kid:?} has a cutoff at release {cutoff}",
                self.release()
            );
            closed(kid, what)
        });
        let chain = judge(&self.chain, keys, &[]);
        Verdict::worst([chain].into_iter().chain(outdated).chain(signers))
    }

    pub(super) fn judge(&self, keys: &ModelKeys) -> Verdict {
        let contradiction = self.contradiction.clone().map(Verdict::Refused);
        Verdict::worst(contradiction.into_iter().chain([self.judge_signers(keys)]))
    }

    /// Compare the replayed releases up to `end` with what was served.
    pub(super) fn contradiction_in(&self, history: &Chain, end: u64) -> Option<Contradiction> {
        let releases: BTreeMap<u64, &ReleaseEnvelope> = history
            .envelopes()
            .map(|envelope| (envelope.release, envelope))
            .collect();
        let mut differing = self.served.range(..=end).filter(|(release, served)| {
            let other = releases.get(release);
            other.is_none_or(|other| !served.is_repeated_by(other))
        });
        let (release, served) = differing.next()?;
        let last = differing.next_back().map_or(*release, |(last, _)| *last);
        let what = match (releases.get(release), served) {
            (None, _) => "leaves it out",
            (Some(_), Served::State(_)) => "leads to another state there",
            (Some(_), Served::Document(_)) => "has another document for it",
        };
        Some(Contradiction {
            reason: format!(
                "release {release} was served before its history was here, and the published history {what}; {MISUSED}"
            ),
            version: history.with_instead(served.envelope()),
            last,
        })
    }

    /// Whether a history that contradicts this may take its place. For two versions of
    /// one release, that needs a signed history that covers it, or a key list that
    /// speaks against what was served.
    pub(super) fn gives_way_to(
        &self,
        history: &Chain,
        found: &Contradiction,
        keys: &ModelKeys,
    ) -> bool {
        self.judge_signers(keys) != Verdict::Permitted
            || history.attested_release() >= Some(found.last)
    }
}
