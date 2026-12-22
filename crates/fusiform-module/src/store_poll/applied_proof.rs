//! What this process has proven about the stored catalog, and how it compares a
//! replay of the signed releases with the stored rows and the known ones.

use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Seek},
    path::Path,
    sync::Arc,
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_release::{sha256, Hash, HistoryAttestation};
use fusiform_store::{CatalogStore, HistoryRows, SignedFingerprint};
use serde::{Deserialize, Serialize};

use super::{
    local_record::{
        at, history_covers, last, through, two_versions, Documents, Identity, LocalRecord,
        TwoVersions,
    },
    model_keys::{Checkpoint, ModelKeys, ModelPolicy},
    PollError,
};
use crate::files;

const LABEL: &str = "applied catalog proof";

/// The releases last reported verified, kept where a restored catalog folder
/// cannot take them back. Later checks have to end with these releases or with
/// what the key list and the signed history put in their place.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Floor {
    pub(super) release: u64,
    pub(super) documents: Documents,
    /// The last release that each key signed. Together with a key list this says
    /// which releases it still permits, also without the documents.
    signers: BTreeMap<String, u64>,
    /// Digest of the cutoffs that were proven for these releases.
    cutoffs: Hash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    covered: Option<Covered>,
}

/// How far a signed history named these documents, and who signed it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Covered {
    release: u64,
    documents: Documents,
    signer: String,
}

fn cutoffs_digest(cutoffs: &[Checkpoint]) -> Hash {
    sha256(&serde_json::to_vec(cutoffs).expect("cutoffs are JSON"))
}

/// Why the list refuses releases that only a floor describes.
pub(super) struct Refusal {
    pub(super) reason: String,
    /// There is a cutoff, and so an approved history to return to.
    pub(super) recoverable: bool,
    /// The last release that is still permitted.
    through: u64,
}

impl Floor {
    /// Whether these are the cutoffs that were proven for the releases.
    pub(super) fn proves(&self, cutoffs: &[Checkpoint]) -> bool {
        self.cutoffs == cutoffs_digest(cutoffs)
    }

    /// The key that costs the most releases decides.
    pub(super) fn refusal(&self, keys: &ModelKeys) -> Option<Refusal> {
        let refused = self.signers.iter().filter_map(|(kid, &last)| {
            let reason = keys.refusal(kid, last)?;
            let cutoff = keys.cutoff(kid);
            Some(Refusal {
                reason,
                recoverable: cutoff.is_some(),
                through: cutoff.map_or(0, |cutoff| cutoff.release),
            })
        });
        refused.min_by_key(|refusal| refusal.through)
    }
}

/// Permission to report the stored catalog as verified. Only a [`Proof`] gives
/// it, for exactly the stored rows, under the key list in force.
#[derive(Clone)]
pub(crate) struct Approval {
    pub(super) list_seq: u64,
    pub(super) root_id: String,
    pub(super) list_sha256: String,
    pub(super) floor: Floor,
}

impl Approval {
    pub(crate) fn into_parts(self) -> (u64, Floor) {
        (self.list_seq, self.floor)
    }

    /// For tests of the trust file alone, which have no key list.
    #[cfg(test)]
    pub(crate) fn for_tests(list_seq: u64) -> Self {
        Self {
            list_seq,
            root_id: String::new(),
            list_sha256: String::new(),
            floor: Floor::of(&[], None, &[]),
        }
    }
}

impl Floor {
    fn of(
        releases: &[Identity],
        history: Option<&HistoryAttestation>,
        cutoffs: &[Checkpoint],
    ) -> Self {
        let mut floor = Self {
            release: 0,
            documents: Documents::of(&[]),
            signers: BTreeMap::new(),
            cutoffs: cutoffs_digest(cutoffs),
            covered: None,
        };
        let covered = history.map_or(0, |history| history.body.release.get());
        for release in releases {
            floor.add(release);
            if floor.release <= covered {
                floor.covered = Some(Covered {
                    release: floor.release,
                    documents: floor.documents,
                    signer: history.map_or(String::new(), |by| by.signatures.kid.clone()),
                });
            }
        }
        floor
    }

    fn add(&mut self, release: &Identity) {
        self.release = release.envelope.release;
        self.documents = self.documents.then(release);
        self.signers
            .insert(release.signature.kid.clone(), self.release);
    }
}

/// The stored rows are exactly those of these signed releases. A process that
/// has no proof serves nothing.
#[derive(Clone)]
pub(super) struct Proof {
    pub(super) releases: Arc<Vec<Identity>>,
    /// Cutoffs whose approved history these releases do not contradict.
    pub(super) cutoffs: Vec<Checkpoint>,
    pub(super) fingerprint: SignedFingerprint,
    floor: Floor,
    /// The key list that was found to permit all of them.
    approved_under: Option<[u8; 32]>,
}

impl Proof {
    /// `fingerprint` comes from a comparison with these releases, or from the
    /// commit that wrote them.
    pub(super) fn new(record: &LocalRecord, fingerprint: SignedFingerprint) -> Self {
        Self {
            releases: Arc::clone(&record.releases),
            cutoffs: record.cutoffs.clone(),
            fingerprint,
            floor: Floor::of(&record.releases, record.history.as_ref(), &record.cutoffs),
            approved_under: None,
        }
    }

    /// The same with the releases that a commit added.
    pub(super) fn extended(
        &self,
        releases: &Arc<Vec<Identity>>,
        fingerprint: SignedFingerprint,
    ) -> Self {
        let mut floor = self.floor.clone();
        for added in &releases[self.releases.len()..] {
            floor.add(added);
        }
        Self {
            releases: Arc::clone(releases),
            cutoffs: self.cutoffs.clone(),
            fingerprint,
            floor,
            // The replay checked the added ones under the same list.
            approved_under: self.approved_under,
        }
    }

    pub(super) fn matches(&self, floor: &Floor) -> bool {
        (self.floor.release, self.floor.documents) == (floor.release, floor.documents)
    }

    /// Judge the releases under the key list in force, unless that was done.
    pub(super) fn approval(&mut self, policy: &ModelPolicy) -> Result<Approval, String> {
        let list = policy.list();
        if self.approved_under != Some(*list.document_digest()) {
            if let (_, Some(why)) = policy.approved(&self.releases) {
                return Err(why);
            }
            self.approved_under = Some(*list.document_digest());
            self.cutoffs = policy.keys().cutoffs();
            self.floor.cutoffs = cutoffs_digest(&self.cutoffs);
        }
        Ok(Approval {
            list_seq: list.seq(),
            root_id: list.root().key_id.clone(),
            list_sha256: list.document_digest_hex().into(),
            floor: self.floor.clone(),
        })
    }
}

/// The release that a full check has to contain, as far as the key list permits
/// what this computer had.
#[derive(Clone)]
pub(super) struct Bound {
    pub(super) release: u64,
    /// Set if only their digest says which documents they were.
    unnamed: Option<Floor>,
}

impl Bound {
    pub(super) fn is_unnamed(&self) -> bool {
        self.unnamed.is_some()
    }

    /// The releases that are stored here and have a known, permitted signer.
    pub(super) fn stored(policy: &ModelPolicy, stored: &[Identity]) -> Self {
        Self {
            release: last(policy.approved(stored).0),
            unnamed: None,
        }
    }

    pub(super) fn recorded(policy: &ModelPolicy, floor: &Floor, known: &[Identity]) -> Self {
        let named =
            through(known, floor.release).filter(|named| Documents::of(named) == floor.documents);
        if let Some(named) = named {
            return Self::stored(policy, named);
        }
        match floor.refusal(policy.keys()) {
            // The approved history up to the cutoff takes their place.
            Some(refusal) => Self {
                release: refusal.through,
                unnamed: None,
            },
            None => Self {
                release: floor.release,
                unnamed: Some(floor.clone()),
            },
        }
    }
}

/// The verified releases of a full check.
pub(super) struct Replayed<'a> {
    pub(super) releases: &'a [Identity],
    /// The last one whose document a verified signed history names.
    pub(super) snapshot: u64,
}

/// Releases that were reported verified here and were never approved.
pub(super) struct Lost {
    /// The first of them, as far as it is known.
    pub(super) release: u64,
    pub(super) reason: String,
}

/// Compare the replayed documents with the ones this computer had. Returns which
/// of its own were never approved, if any.
pub(super) fn settle_versions(
    known: &LocalRecord,
    recorded: &[Identity],
    replayed: &Replayed<'_>,
    bound: &Bound,
    policy: &ModelPolicy,
) -> Result<Option<Lost>, PollError> {
    let Replayed { releases, snapshot } = *replayed;
    let cutoff = policy.approved_through();
    // Compare the documents only: the same one can be signed twice. A release
    // that the list refuses is no second version of an approved one.
    let mut conflicts = policy
        .approved(recorded)
        .0
        .iter()
        .filter_map(|applied| Some((applied, at(releases, applied.envelope.release)?)))
        .filter(|(applied, published)| applied.envelope != published.envelope)
        .peekable();
    let approved_here = conflicts.peek().and_then(|_| {
        let history = known.history.as_ref()?;
        let release = at(&known.releases, history.body.release.get())?;
        policy
            .permits_history(history, &release.envelope)
            .then_some(release.envelope.release)
    });
    let mut lost = None;
    for (applied, published) in conflicts {
        let release = applied.envelope.release;
        let found = TwoVersions {
            applied: applied.clone(),
            published: published.clone(),
            disputed: approved_here.is_some_and(|here| release <= here)
                && history_covers(snapshot, release),
        };
        if !found.settled_by(snapshot, cutoff) {
            return Err(PollError::TwoVersions(Box::new(found)));
        }
        lost.get_or_insert_with(|| Lost {
            release,
            reason: format!(
                "{}, and the signed history names the other one",
                two_versions(release)
            ),
        });
    }
    if bound.release > 0 {
        let Some(same) = through(releases, bound.release) else {
            return Err(
                format!("published archive omits applied release {}", bound.release).into(),
            );
        };
        let other = bound
            .unnamed
            .as_ref()
            .filter(|floor| lost.is_none() && Documents::of(same) != floor.documents);
        if let Some(floor) = other {
            other_chain(floor, replayed, policy)?;
            lost = Some(Lost {
                release: floor.release,
                reason: format!(
                    "the releases up to {} have two signed versions, and the signed history names other ones than were applied here",
                    floor.release
                ),
            });
        }
    }
    Ok(lost)
}

/// Only a digest is left of what was applied here, and the published releases
/// are not those. Decide whether the published ones replace them.
fn other_chain(
    floor: &Floor,
    replayed: &Replayed<'_>,
    policy: &ModelPolicy,
) -> Result<(), PollError> {
    let (keys, cutoff) = (policy.keys(), policy.approved_through());
    // A key that signed some of them was closed later. Its cutoff says which
    // versions are right.
    let closed_since =
        !floor.proves(&keys.cutoffs()) && floor.signers.keys().any(|kid| keys.has_cutoff(kid));
    let disputed = floor.covered.as_ref().is_some_and(|covered| {
        keys.is_active(&covered.signer)
            && covered.release > cutoff
            && !closed_since
            && through(replayed.releases, covered.release)
                .is_none_or(|same| Documents::of(same) != covered.documents)
    });
    let release = floor.release;
    let conflict = format!("the releases up to {release} have two signed versions");
    if disputed {
        return Err(PollError::Undecided(format!(
            "{conflict}, and two signed histories disagree; waiting for a key list that settles it"
        )));
    }
    if release > replayed.snapshot.max(cutoff) {
        return Err(PollError::Undecided(format!(
            "{conflict}; waiting for a signed history that covers them"
        )));
    }
    Ok(())
}

const SCRATCH_PREFIX: &str = "catalog-proof-";

/// A folder for the replay. A process that stopped during a check left its own
/// behind, and the store lease shows that nobody uses it any more.
fn scratch_folder(parent: &Path) -> std::io::Result<tempfile::TempDir> {
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(SCRATCH_PREFIX))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    tempfile::Builder::new()
        .prefix(SCRATCH_PREFIX)
        .tempdir_in(parent)
}

pub(super) enum Rows {
    /// The stored rows are exactly those of the signed releases.
    Same(SignedFingerprint),
    Different(Box<Difference>),
}

/// Stored rows that are not those of the verified releases, with the scratch
/// store that holds the right ones.
pub(super) struct Difference {
    pub(super) reason: String,
    pub(super) provenance: HistoryRows,
    // Dropped in this order: Windows can't remove the folder of an open file.
    pub(super) rebuilt: CatalogStore,
    _folder: tempfile::TempDir,
}

/// Compare the stored rows with those of the replayed releases up to `compared`.
/// Any stored after `compared` are refused or unknown.
pub(super) fn compare_rows(
    store: &CatalogStore,
    replayed: &[Identity],
    (applied, compared): (u64, u64),
    base: impl Read + Seek,
    spool: impl Read,
) -> Result<Rows, PollError> {
    let difference = match store.store_releases() {
        Ok(rows) => {
            if rows.last().is_some_and(|row| row.release > applied) {
                return Err(format!(
                    "{LABEL}: store advanced during the replay of release {applied}"
                )
                .into());
            }
            let published = replayed
                .iter()
                .take_while(|known| known.envelope.release <= compared);
            let mut published = published.peekable();
            let first = rows.iter().find_map(|row| {
                let known = published.next_if(|known| known.matches(row));
                known.is_none().then_some(row.release)
            });
            match (first, published.peek()) {
                (Some(release), _) if at(replayed, release).is_none() => {
                    Some(format!("release {release}: not in the approved history"))
                }
                (None, None) => None,
                (first, missing) => {
                    let missing = missing.map(|known| known.envelope.release);
                    let release = first.into_iter().chain(missing).min().unwrap_or(0);
                    Some(format!(
                        "release {release}: stored release identity differs from signed replay"
                    ))
                }
            }
        }
        Err(error) => Some(format!("stored releases are not readable: {error}")),
    };
    // The replayed releases are verified. What fails here is this computer.
    let failed = |error: &dyn std::fmt::Display| {
        PollError::waiting(format!("could not check the stored catalog: {error}"))
    };
    let parent = store
        .path()
        .parent()
        .ok_or_else(|| format!("{LABEL}: store has no data directory"))?;
    let folder = files::point(store.path(), "scratch")
        .and_then(|()| scratch_folder(parent))
        .map_err(|error| failed(&error))?;
    let path = folder.path().join("replay.db");
    let rebuilt = CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "catalog-proof".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: path
                .to_str()
                .ok_or_else(|| format!("{LABEL}: scratch path is not UTF-8"))?
                .into(),
        },
    })
    .map_err(|error| failed(&error))?;
    let provenance = rebuilt
        .replay_history_for_comparison(base, spool, compared)
        .map_err(|error| failed(&error))?;
    let reason = match difference {
        Some(reason) => reason,
        None => match store.compare_signed_history(&rebuilt, &provenance, compared) {
            Ok(Ok(fingerprint)) => return Ok(Rows::Same(fingerprint)),
            Ok(Err(reason)) => reason,
            Err(error) => format!("stored history is not readable: {error}"),
        },
    };
    Ok(Rows::Different(Box::new(Difference {
        reason,
        provenance,
        rebuilt,
        _folder: folder,
    })))
}
