//! What this computer has proven about the releases it holds, and which releases
//! may take their place.
//!
//! An [`Entry`] describes a chain of signed releases by digests. That is enough to
//! judge it again under a later key list, and to recognize it in another replay.

use std::collections::BTreeMap;

use fusiform_release::{sha256, Hash, ReleaseEnvelope, Signatures};
use fusiform_store::{SignedFingerprint, SignedRows, STORAGE_VERSION};
use serde::{Deserialize, Serialize};

use super::model_keys::{Checkpoint, ModelKeys};

/// One signed release document.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Identity {
    pub(super) envelope: ReleaseEnvelope,
    pub(super) signature: Signatures,
}

impl Identity {
    pub(super) fn new(envelope: &ReleaseEnvelope, signature: &Signatures) -> Self {
        Self {
            envelope: envelope.clone(),
            signature: signature.clone(),
        }
    }

    fn permitted(&self, keys: &ModelKeys) -> bool {
        keys.bounded(&self.signature.kid, self.envelope.release)
            .is_ok()
    }
}

/// Binds the order and content of signed documents, but not who signed them: a
/// document signed again by another key is the same one.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
struct Documents(Hash);

impl Documents {
    const NONE: Self = Self(Hash::from_bytes([0; 32]));

    fn then(self, next: &ReleaseEnvelope) -> Self {
        let mut bytes = self.0.as_bytes().to_vec();
        serde_json::to_writer(&mut bytes, next).expect("a release document is JSON");
        Self(sha256(&bytes))
    }
}

/// The last release that a key signed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Last {
    release: u64,
    state_hash: Hash,
}

/// A release whose number does not follow the one before it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Jump {
    parent: u64,
    state_hash: Hash,
    release: u64,
}

/// How far a signed history named these documents, and who signed it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Attested {
    release: u64,
    documents: Documents,
    kid: String,
}

/// One version of the releases up to a number. A signed history or the key list can
/// refute it, which is final under one root.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Version {
    release: u64,
    documents: Documents,
}

impl Version {
    /// Only the root outranks a signed history: a cutoff at or after the release
    /// approves the version that the chain has, whatever was said before.
    fn is_overruled(&self, cutoffs: &[Checkpoint]) -> bool {
        cutoffs.iter().any(|cutoff| cutoff.release >= self.release)
    }
}

/// A chain of verified releases, without its documents.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Summary {
    pub(super) last: Identity,
    documents: Documents,
    signers: BTreeMap<String, Last>,
    jumps: Vec<Jump>,
    /// Cutoffs that the chain was found to agree with.
    cutoffs: Vec<Checkpoint>,
    attested: Option<Attested>,
}

impl Summary {
    pub(super) fn release(&self) -> u64 {
        self.last.envelope.release
    }

    pub(super) fn signers_after(&self, release: u64) -> impl Iterator<Item = &String> {
        self.signers
            .iter()
            .filter(move |(_, last)| last.release > release)
            .map(|(kid, _)| kid)
    }

    pub(super) fn has_jumps(&self) -> bool {
        !self.jumps.is_empty()
    }

    pub(super) fn version(&self) -> Version {
        Version {
            release: self.release(),
            documents: self.documents,
        }
    }
}

/// Stored rows that were proven to be those of a chain.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Entry {
    pub(super) chain: Summary,
    pub(super) fingerprint: String,
    pub(super) rows: SignedRows,
    /// How the build that wrote the rows stored releases.
    pub(super) storage_version: u32,
}

impl Entry {
    pub(super) fn new(chain: Summary, fingerprint: &SignedFingerprint) -> Self {
        Self {
            chain,
            fingerprint: fingerprint.hex(),
            rows: fingerprint.rows(),
            storage_version: STORAGE_VERSION,
        }
    }
}

/// One replayed release.
#[derive(Clone)]
struct Step {
    envelope: ReleaseEnvelope,
    /// The digest up to here.
    documents: Documents,
}

/// A chain while its releases are replayed.
#[derive(Clone)]
pub(super) struct Chain {
    /// `None` before the first release.
    summary: Option<Summary>,
    steps: Vec<Step>,
    /// The document at the watched release, or the last one before it.
    seen: Option<Identity>,
    watched: u64,
}

impl Chain {
    /// `watched` is the release last used here. Its new document is kept.
    pub(super) fn new(watched: u64) -> Self {
        Self {
            summary: None,
            steps: Vec::new(),
            watched,
            seen: None,
        }
    }

    pub(super) fn after(proven: &Summary) -> Self {
        Self {
            summary: Some(proven.clone()),
            steps: vec![Step {
                envelope: proven.last.envelope.clone(),
                documents: proven.documents,
            }],
            watched: 0,
            seen: None,
        }
    }

    /// Add the next release. One that is part of the chain already has to be the
    /// same document, and a later one has to follow the last. The caller has
    /// verified the release and what it follows in the replay, which can have begun
    /// before the end of this chain.
    pub(super) fn add(&mut self, next: Identity) -> Result<(), Box<Identity>> {
        let release = next.envelope.release;
        if let Some(known) = &self.summary {
            if release < known.release() {
                return Ok(());
            }
            if release == known.release() {
                let same = known.last.envelope == next.envelope;
                return if same { Ok(()) } else { Err(Box::new(next)) };
            }
            if next.envelope.parent != Some(known.release()) {
                return Err(Box::new(next));
            }
        }
        if release <= self.watched {
            self.seen = Some(next.clone());
        }
        let last = Last {
            release,
            state_hash: next.envelope.state_hash,
        };
        let kid = next.signature.kid.clone();
        let envelope = next.envelope.clone();
        let documents = match &self.summary {
            Some(known) => known.documents.then(&next.envelope),
            None => Documents::NONE.then(&next.envelope),
        };
        match &mut self.summary {
            Some(known) => {
                if known.release() + 1 != release {
                    known.jumps.push(Jump {
                        parent: known.release(),
                        state_hash: known.last.envelope.state_hash,
                        release,
                    });
                }
                known.documents = documents;
                known.signers.insert(kid, last);
                known.last = next;
            }
            None => {
                self.summary = Some(Summary {
                    last: next,
                    documents,
                    signers: BTreeMap::from([(kid, last)]),
                    jumps: Vec::new(),
                    cutoffs: Vec::new(),
                    attested: None,
                });
            }
        }
        self.steps.push(Step {
            envelope,
            documents,
        });
        Ok(())
    }

    /// The history that `kid` signed names everything up to here, and the chain
    /// agrees with `cutoffs`.
    pub(super) fn attest(&mut self, kid: String, cutoffs: Vec<Checkpoint>) {
        if let Some(chain) = &mut self.summary {
            chain.attested = Some(Attested {
                release: chain.release(),
                documents: chain.documents,
                kid,
            });
            chain.cutoffs = cutoffs;
        }
    }

    pub(super) fn summary(&self) -> Option<&Summary> {
        self.summary.as_ref()
    }

    pub(super) fn into_summary(self) -> Result<Summary, String> {
        self.summary
            .ok_or_else(|| "no release was replayed".to_owned())
    }

    /// A version in this chain that was refuted before.
    pub(super) fn refuted(&self, refuted: &[Version]) -> Option<u64> {
        let chain = self.summary.as_ref()?;
        let mut found = refuted.iter().filter(|version| {
            self.agrees_at(version.release, version.documents)
                && !version.is_overruled(&chain.cutoffs)
        });
        found.next().map(|version| version.release)
    }

    fn agrees_at(&self, release: u64, documents: Documents) -> bool {
        self.steps
            .binary_search_by_key(&release, |step| step.envelope.release)
            .is_ok_and(|index| self.steps[index].documents == documents)
    }

    /// The documents that were replayed. [`Self::after`] begins with the one it
    /// continues.
    pub(super) fn envelopes(&self) -> impl Iterator<Item = &ReleaseEnvelope> {
        self.steps.iter().map(|step| &step.envelope)
    }

    /// The last release that a signed history names.
    pub(super) fn attested_release(&self) -> Option<u64> {
        let attested = self.summary.as_ref()?.attested.as_ref()?;
        Some(attested.release)
    }

    /// The version that `other` would be in the place of this chain's release with
    /// its number.
    pub(super) fn with_instead(&self, other: &ReleaseEnvelope) -> Version {
        let before = self
            .steps
            .iter()
            .rfind(|step| step.envelope.release < other.release);
        let before = before.map_or(Documents::NONE, |step| step.documents);
        Version {
            release: other.release,
            documents: before.then(other),
        }
    }
}

/// What a key list says about a chain that was verified before.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Verdict {
    Permitted,
    /// It may be used, but it has to be compared with the cutoff of a retired key
    /// before anything new is added.
    Unchecked(String),
    /// The cutoff of a compromised key was never compared with it. Whoever has the
    /// key can sign a second version of an old release.
    Suspect(String),
    /// The approved history is another one, and can be installed instead.
    Refused(String),
    /// A key was closed without a cutoff, so no history is approved.
    Closed(String),
}

impl Verdict {
    /// Why other programs must stop using the catalog, if they must.
    pub(super) fn withdrawal(&self) -> Option<&str> {
        match self {
            Self::Permitted | Self::Unchecked(_) => None,
            Self::Suspect(why) | Self::Refused(why) | Self::Closed(why) => Some(why),
        }
    }

    pub(super) fn worst(verdicts: impl Iterator<Item = Self>) -> Self {
        verdicts.max_by_key(Self::weight).unwrap_or(Self::Permitted)
    }

    fn weight(&self) -> u8 {
        match self {
            Self::Permitted => 0,
            Self::Unchecked(_) => 1,
            Self::Suspect(_) => 2,
            Self::Refused(_) => 3,
            Self::Closed(_) => 4,
        }
    }
}

pub(super) fn judge(chain: &Summary, keys: &ModelKeys, refuted: &[Version]) -> Verdict {
    let seq = keys.sequence();
    let cutoffs = keys.cutoffs();
    let signers = chain.signers.iter().map(|(kid, last)| {
        let release = last.release;
        let why = |what: &str| {
            format!(
                "applied release {release}: {what} in key-list sequence {seq}; the approved history is installed instead"
            )
        };
        let mut named = cutoffs.iter().filter(|cutoff| cutoff.release == release);
        if named.any(|cutoff| cutoff.state_hash != last.state_hash) {
            return Verdict::Refused(why("it is not the one that a cutoff names"));
        }
        if keys.is_active(kid) {
            return Verdict::Permitted;
        }
        let Some(cutoff) = keys.cutoff(kid) else {
            return Verdict::Closed(format!(
                "applied release {release}: its signer {kid:?} is closed without a cutoff in key-list sequence {seq}; waiting for a newer list"
            ));
        };
        if release > cutoff.release {
            Verdict::Refused(why("it is past the cutoff of its signer"))
        } else if chain.cutoffs.contains(cutoff) {
            Verdict::Permitted
        } else if keys.is_compromised(kid) {
            Verdict::Suspect(why("its signer is compromised, and it was not compared with the cutoff"))
        } else if release == cutoff.release {
            Verdict::Permitted
        } else {
            Verdict::Unchecked(format!("the cutoff of the retired key {kid:?} was not checked yet"))
        }
    });
    let jumps = chain.jumps.iter().map(|jump| {
        if keys.permits_jump(jump.parent, jump.state_hash, jump.release) {
            Verdict::Permitted
        } else {
            Verdict::Refused(format!(
                "applied release {}: key-list sequence {seq} does not permit the missing numbers after release {}",
                jump.release, jump.parent
            ))
        }
    });
    let version = chain.version();
    let known = refuted.contains(&version) && !version.is_overruled(&chain.cutoffs);
    let known = known.then(|| {
        Verdict::Refused(format!(
            "the releases used here up to {} are not the ones that the signed history approves",
            version.release
        ))
    });
    Verdict::worst(known.into_iter().chain(signers).chain(jumps))
}

/// Why verified releases may not take the place of the ones used here.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Blocked {
    /// They end earlier: the store sent an old copy.
    Older(String),
    /// Two permitted keys, or one, signed different releases, and nothing says
    /// which ones are approved.
    TwoVersions(Box<Conflict>),
}

/// Whether `new` contains the releases last used here (`true`), or may replace
/// them (`false`). `new` was verified under `keys`.
pub(super) fn acceptable(new: &Chain, bound: &Summary, keys: &ModelKeys) -> Result<bool, Blocked> {
    let release = bound.release();
    let end = new.steps.last().map_or(0, |step| step.envelope.release);
    if new.agrees_at(release, bound.documents) {
        return Ok(true);
    }
    let verdict = judge(bound, keys, &[]);
    if matches!(verdict, Verdict::Refused(_) | Verdict::Closed(_)) {
        return Ok(false);
    }
    // Everything past the cutoff of a compromised key was dropped, whoever signed
    // it, if the approved history goes on from that cutoff.
    let dropped = new
        .summary
        .iter()
        .flat_map(|new| &new.jumps)
        .any(|jump| (jump.parent + 1..jump.release).contains(&release));
    if dropped {
        return Ok(false);
    }
    if end < release {
        return Err(Blocked::Older(format!(
            "the model store ends at release {end}, and this computer already used release {release}; waiting for its newer releases"
        )));
    }
    // The new releases were compared with every cutoff. That decides, whatever
    // another signed history said before.
    if matches!(verdict, Verdict::Suspect(_) | Verdict::Unchecked(_)) {
        return Ok(false);
    }
    // Only a signed history says which of two versions was approved, and only if
    // no other one that still counts says something else.
    let attested = new.summary.as_ref().and_then(|new| new.attested.as_ref());
    let decided = attested.is_some_and(|new| new.release >= release)
        && bound.attested.as_ref().is_none_or(|known| {
            !keys.is_active(&known.kid) || new.agrees_at(known.release, known.documents)
        });
    if decided {
        return Ok(false);
    }
    Err(Blocked::TwoVersions(Box::new(Conflict {
        applied: bound.last.clone(),
        published: new.seen.as_ref().unwrap_or(&bound.last).clone(),
        reason: if attested.is_some_and(|new| new.release >= release) {
            format!("the releases up to {release} have two signed versions, and two signed histories disagree; waiting for a key list that settles it")
        } else {
            format!("the releases up to {release} have two signed versions; waiting for a signed history that covers them")
        },
    })))
}

/// Two signed versions of the catalog in use. Kept until something settles it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Conflict {
    pub(super) applied: Identity,
    pub(super) published: Identity,
    pub(super) reason: String,
}

impl Conflict {
    pub(super) fn new(applied: Identity, published: Identity) -> Self {
        let release = applied.envelope.release;
        let end = if release == 1 {
            "no signed history covers the first release, so only a key list can settle it"
        } else {
            "waiting for a signed history that covers it"
        };
        Self {
            applied,
            published,
            reason: format!("release {release} has two signed versions; {end}"),
        }
    }

    /// A version that the list refuses is no second one.
    pub(super) fn counts(&self, keys: &ModelKeys) -> bool {
        self.applied.permitted(keys) && self.published.permitted(keys)
    }

    pub(super) fn is_about(&self, chain: &Summary) -> bool {
        self.applied.envelope == chain.last.envelope
    }

    /// Whether the signed history of a snapshot can say which one is right. It
    /// lists files from release 2 on.
    pub(super) fn covered_by(&self, snapshot: u64) -> bool {
        (2..=snapshot).contains(&self.applied.envelope.release)
    }
}
