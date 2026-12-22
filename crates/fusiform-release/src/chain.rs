use std::fmt;

use crate::{Hash, InvalidParent, ReleaseEnvelope};

/// The gaps in release numbers that a signing key list permits.
///
/// Releases normally follow each other without a gap. When a signing key is
/// stolen, the key list marks it compromised and names the last good release
/// as its cutoff. Every later release is dropped, and their numbers are never
/// used again, so the first release of the replacement key has the cutoff as
/// its parent and a number above every one ever served.
///
/// Decoding an envelope or checking its signature does not judge a gap. Every
/// caller that puts one release after another must ask this type.
#[derive(Debug, Clone, Default)]
pub struct Jumps {
    compromised: Vec<Cutoff>,
    retired: Vec<(String, u64)>,
}

#[derive(Debug, Clone)]
struct Cutoff {
    kid: String,
    release: u64,
    state_hash: Hash,
}

impl Jumps {
    /// Permit no gap at all, as with pinned keys and no key list.
    pub const fn none() -> Self {
        Self {
            compromised: Vec::new(),
            retired: Vec::new(),
        }
    }

    /// Take the key id, cutoff release and state hash of every key that the
    /// current list marks compromised, and of no other key.
    pub fn new(compromised: impl IntoIterator<Item = (String, u64, Hash)>) -> Self {
        Self {
            compromised: compromised
                .into_iter()
                .map(|(kid, release, state_hash)| Cutoff {
                    kid,
                    release,
                    state_hash,
                })
                .collect(),
            retired: Vec::new(),
        }
    }

    /// Name keys that closed at a release without being compromised. They
    /// permit nothing; a refusal at such a release can then say why.
    pub fn with_retired(mut self, retired: impl IntoIterator<Item = (String, u64)>) -> Self {
        self.retired.extend(retired);
        self
    }

    /// Check that `envelope` follows `previous`, the last release the caller
    /// has verified, or that it starts the chain if there is none.
    pub fn check_follows(
        &self,
        envelope: &ReleaseEnvelope,
        previous: Option<&ReleaseEnvelope>,
    ) -> Result<(), ParentRefusal> {
        self.check_parent(envelope)?;
        let ReleaseEnvelope {
            release, parent, ..
        } = *envelope;
        if parent != previous.map(|previous| previous.release) {
            return Err(ParentRefusal::NotPrevious {
                release,
                parent,
                previous: previous.map(|previous| previous.release),
            });
        }
        let Some(previous) = previous.filter(|previous| previous.release != release - 1) else {
            return Ok(());
        };
        let other_state = self.compromised.iter().find(|cutoff| {
            cutoff.release == previous.release && cutoff.state_hash != previous.state_hash
        });
        match other_state {
            Some(cutoff) => Err(ParentRefusal::OtherState {
                release,
                parent: previous.release,
                kid: cutoff.kid.clone(),
                expected: cutoff.state_hash,
                actual: previous.state_hash,
            }),
            None => Ok(()),
        }
    }

    /// The part of [`Self::check_follows`] that one envelope can decide, for a
    /// caller that does not have the parent, such as the reader of a snapshot.
    /// It cannot tell whether the parent is really the release before this one,
    /// nor whether the parent had the state that the cutoff names.
    pub fn check_parent(&self, envelope: &ReleaseEnvelope) -> Result<(), ParentRefusal> {
        envelope
            .validate_parent_shape()
            .map_err(ParentRefusal::Shape)?;
        let release = envelope.release;
        let Some(parent) = envelope.parent.filter(|parent| *parent != release - 1) else {
            return Ok(());
        };
        if !self.compromised.iter().any(|key| key.release == parent) {
            let retired = self.retired.iter().find(|(_, end)| *end == parent);
            return Err(ParentRefusal::NoCutoff {
                release,
                parent,
                retired: retired.map(|(kid, _)| kid.clone()),
            });
        }
        // A cutoff at `release` itself is fine: a second key may have been
        // compromised after signing the release that made the first jump.
        let between = |key: &&Cutoff| parent < key.release && key.release < release;
        match self.compromised.iter().find(between) {
            Some(cutoff) => Err(ParentRefusal::CutoffBetween {
                release,
                parent,
                kid: cutoff.kid.clone(),
                cutoff: cutoff.release,
            }),
            None => Ok(()),
        }
    }
}

/// Why a release does not follow the one before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentRefusal {
    /// No chain could contain this pair of numbers.
    Shape(InvalidParent),
    /// The parent is not the release that the caller has verified last.
    NotPrevious {
        release: u64,
        parent: Option<u64>,
        previous: Option<u64>,
    },
    /// There is a gap, but no compromised key has its cutoff at the parent.
    NoCutoff {
        release: u64,
        parent: u64,
        /// A key that did close there, but was only retired.
        retired: Option<String>,
    },
    /// The parent has another state than the cutoff names.
    OtherState {
        release: u64,
        parent: u64,
        kid: String,
        expected: Hash,
        actual: Hash,
    },
    /// The gap would also drop releases up to another key's cutoff, which are good.
    CutoffBetween {
        release: u64,
        parent: u64,
        kid: String,
        cutoff: u64,
    },
}

impl fmt::Display for ParentRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shape(err) => err.fmt(f),
            Self::NotPrevious {
                release,
                parent,
                previous,
            } => {
                match parent {
                    Some(parent) => write!(f, "release {release} has parent {parent}, but ")?,
                    None => write!(f, "release {release} has no parent, but ")?,
                }
                match previous {
                    Some(previous) => write!(f, "the last verified release is {previous}"),
                    None => f.write_str("no release was verified before it"),
                }
            }
            Self::NoCutoff {
                release,
                parent,
                retired,
            } => {
                write!(
                    f,
                    "release {release} cannot follow parent {parent} across a gap: "
                )?;
                match retired {
                    Some(kid) => write!(
                        f,
                        "key {kid:?} closed at release {parent} but is not marked compromised"
                    ),
                    None => write!(f, "no compromised key has its cutoff at release {parent}"),
                }
            }
            Self::OtherState {
                release,
                parent,
                kid,
                expected,
                actual,
            } => write!(
                f,
                "release {release} cannot follow parent {parent} across a gap: \
                 the parent's state hash is {actual}, but the cutoff of key {kid:?} names {expected}"
            ),
            Self::CutoffBetween {
                release,
                parent,
                kid,
                cutoff,
            } => write!(
                f,
                "release {release} cannot follow parent {parent} across a gap: \
                 the cutoff of compromised key {kid:?} at release {cutoff} lies between them"
            ),
        }
    }
}

impl std::error::Error for ParentRefusal {}
