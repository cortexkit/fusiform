use std::{
    fs,
    io::{self, Read, Seek},
    path::Path,
    sync::OnceLock,
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_release::{verify_envelope, Hash, HistoryAttestation, ReleaseEnvelope, Signatures};
use fusiform_store::{CatalogStore, HistoryRows, SignedFingerprint, StoreRelease};
use serde::{Deserialize, Serialize};

use super::{signed_prefix, step, ModelKeys, ModelPolicy, PollError};

const FILE: &str = "applied-model-releases.json";
const TWO_VERSIONS_FILE: &str = "two-signed-versions.json";
const APPROVED_FILE: &str = "approved-history.json";
const LABEL: &str = "applied catalog proof";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Identity {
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

    pub(super) fn matches(&self, row: &StoreRelease) -> bool {
        self.envelope.release == row.release
            && self.envelope.state_hash.to_string() == row.state_hash
            && self.envelope.curation_hash.to_string() == row.curation_hash
    }

    /// The list names this signer, and the key signed this envelope. Whether
    /// the key was allowed to sign it is a separate question.
    fn genuine(&self, keys: &ModelKeys) -> bool {
        verify_envelope(&self.envelope, &self.signature, keys.listed()).is_ok()
    }

    pub(super) fn unauthorized(&self, keys: &ModelKeys) -> Option<String> {
        let release = self.envelope.release;
        keys.bounded(&self.signature.kid, release)
            .and_then(|eligible| verify_envelope(&self.envelope, &self.signature, &eligible).map_err(|error| error.to_string()))
            .err().map(|_| {
            let seq = keys.sequence();
            let next = if keys.has_cutoff(&self.signature.kid) {
                "it is replaced from the approved history"
            } else {
                "separately approved recovery is needed"
            };
            format!("applied release {release}: its signer is no longer authorized at that release under key-list sequence {seq}; {next}")
        })
    }
}

/// The entry of one release. The list is ordered, but numbers can be missing.
pub(super) fn at(releases: &[Identity], number: u64) -> Option<&Identity> {
    let index = releases.binary_search_by_key(&number, |known| known.envelope.release);
    releases.get(index.ok()?)
}

/// The entries up to and including this release, or `None` if it isn't there.
pub(super) fn through(releases: &[Identity], number: u64) -> Option<&[Identity]> {
    let index = releases.binary_search_by_key(&number, |known| known.envelope.release);
    releases.get(..=index.ok()?)
}

/// The number of the last release, or zero.
pub(super) fn last(releases: &[Identity]) -> u64 {
    releases.last().map_or(0, |known| known.envelope.release)
}

fn directory(store: &CatalogStore) -> Result<&Path, String> {
    store
        .path()
        .parent()
        .ok_or_else(|| format!("{LABEL}: store has no data directory"))
}

/// The recorded signers. A missing or unreadable record means that nobody on
/// this computer knows who signed the applied releases.
pub(super) fn load(store: &CatalogStore) -> Vec<Identity> {
    read(store).unwrap_or_else(|error| {
        eprintln!("fusiform: {error}; treating the applied signers as unknown");
        Vec::new()
    })
}

/// The leading applied releases with a trustworthy signer record. Anything
/// after the first gap or damaged entry has an unknown signer.
pub(super) fn known_signers(
    recorded: &[Identity],
    keys: &ModelKeys,
    applied: u64,
) -> Vec<Identity> {
    recorded
        .iter()
        .take_while(|identity| identity.envelope.release <= applied && identity.genuine(keys))
        .cloned()
        .collect()
}

/// Learns from the signed archive that a stored release has a refused signer,
/// when the local record could not name the signers.
pub(super) struct SignerProbe {
    rows: Vec<StoreRelease>,
    refused: OnceLock<Refusal>,
}

#[derive(Clone)]
pub(super) struct Refusal {
    pub(super) reason: String,
    /// The signer has a cutoff, so there is an approved history to return to.
    pub(super) recoverable: bool,
}

impl SignerProbe {
    pub(super) fn new(rows: Vec<StoreRelease>) -> Self {
        Self {
            rows,
            refused: OnceLock::new(),
        }
    }

    /// Only a genuine signature over the stored release identifies its signer.
    /// Any other refused file says nothing about the data on this computer.
    pub(super) fn check(
        &self,
        keys: &ModelKeys,
        envelope: &ReleaseEnvelope,
        signature: &Signatures,
    ) {
        let identity = Identity::new(envelope, signature);
        if self.rows.iter().any(|row| identity.matches(row)) && identity.genuine(keys) {
            if let Some(reason) = identity.unauthorized(keys) {
                let recoverable = keys.has_cutoff(&signature.kid);
                let _ = self.refused.set(Refusal {
                    reason,
                    recoverable,
                });
            }
        }
    }

    pub(super) fn refused(&self) -> Option<&Refusal> {
        self.refused.get()
    }
}

fn read(store: &CatalogStore) -> Result<Vec<Identity>, String> {
    let file = match fs::File::open(directory(store)?.join(FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return step(LABEL, Err(error)),
    };
    let proof: Vec<Identity> = step(LABEL, serde_json::from_reader(io::BufReader::new(file)))?;
    // Whether a gap is permitted depends on the key list. Here the records only
    // have to form one chain.
    let mut previous = None;
    for identity in &proof {
        if identity.envelope.parent != previous {
            return Err(format!("{LABEL}: nonconsecutive release records"));
        }
        previous = Some(identity.envelope.release);
    }
    Ok(proof)
}

pub(super) fn save(store: &CatalogStore, proof: &[Identity]) -> Result<(), String> {
    write_private(store, FILE, proof)
}

fn write_private(
    store: &CatalogStore,
    name: &str,
    content: &(impl Serialize + ?Sized),
) -> Result<(), String> {
    let dir = directory(store)?;
    let file = step(LABEL, tempfile::NamedTempFile::new_in(dir))?;
    step(LABEL, serde_json::to_writer(file.as_file(), content))?;
    step(LABEL, crate::enrollment::set_private(file.path()))?;
    step(LABEL, file.as_file().sync_all())?;
    step(LABEL, file.persist(dir.join(name)))?;
    crate::enrollment::sync_directory(dir);
    Ok(())
}

/// The last signed list of history files that named the releases applied here.
/// It is what a later list has to agree with.
#[derive(Deserialize, Serialize)]
pub(super) struct ApprovedHistory {
    attestation: HistoryAttestation,
    /// The applied releases it covers, as a digest of their signed documents.
    documents: Hash,
}

impl ApprovedHistory {
    fn load(store: &CatalogStore) -> Option<Self> {
        let bytes = fs::read(directory(store).ok()?.join(APPROVED_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// The last release it covers, if it is about exactly these releases.
    fn covers(&self, applied: &[Identity]) -> Option<u64> {
        let last = self.attestation.body.release.get();
        let covered = through(applied, last)?;
        (signed_prefix(covered) == Some(self.documents)).then_some(last)
    }

    /// The last applied release that a list signed by an active key names.
    fn permitted_through(store: &CatalogStore, applied: &[Identity], policy: &ModelPolicy) -> u64 {
        Self::load(store)
            .and_then(|known| {
                let last = known.covers(applied)?;
                let release = at(applied, last)?;
                policy
                    .permits_history(&known.attestation, &release.envelope)
                    .then_some(last)
            })
            .unwrap_or(0)
    }

    /// Remember a verified list whose history was just replayed into `applied`.
    pub(super) fn note(
        store: &CatalogStore,
        attestation: HistoryAttestation,
        applied: &[Identity],
    ) -> Result<(), String> {
        let last = attestation.body.release.get();
        let known = Self::load(store).and_then(|known| known.covers(applied));
        if known.is_some_and(|known| known > last) {
            return Ok(());
        }
        let covered = through(applied, last);
        let Some(documents) = covered.and_then(signed_prefix) else {
            return Ok(());
        };
        let approved = Self {
            attestation,
            documents,
        };
        write_private(store, APPROVED_FILE, &approved)
    }
}

/// Two validly signed versions of one release. Nothing on this computer can tell
/// which one was approved, only a signed history that names the document.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct TwoVersions {
    applied: Identity,
    published: Identity,
    /// Each version is named by a list of history files with a permitted signer.
    #[serde(default)]
    disputed: bool,
}

impl TwoVersions {
    pub(super) fn release(&self) -> u64 {
        self.applied.envelope.release
    }

    pub(super) fn reason(&self) -> String {
        let release = self.release();
        let conflict = two_versions(release);
        if release == 1 {
            format!("{conflict}, and no signed history covers the first release")
        } else if self.disputed {
            format!("{conflict}, and two signed histories disagree; waiting for a key list that settles it")
        } else {
            format!("{conflict}; waiting for a signed history that covers it")
        }
    }

    /// Whether the signed history of `snapshot`, or a cutoff in the key list that
    /// approves the releases through `cutoff`, says which version is right.
    pub(super) fn settled_by(&self, snapshot: u64, cutoff: u64) -> bool {
        history_covers(cutoff, self.release())
            || (!self.disputed && history_covers(snapshot, self.release()))
    }

    /// Both versions, so that a restart neither forgets the conflict nor loses
    /// one of them.
    fn save(&self, store: &CatalogStore) -> Result<(), String> {
        write_private(store, TWO_VERSIONS_FILE, self)
    }

    /// A conflict that an earlier process found, if both signatures are genuine.
    pub(super) fn load(store: &CatalogStore, keys: &ModelKeys, applied: u64) -> Option<Self> {
        let bytes = fs::read(directory(store).ok()?.join(TWO_VERSIONS_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok().filter(|found: &Self| {
            let (applied_here, published) = (&found.applied, &found.published);
            applied_here.envelope.release == published.envelope.release
                && applied_here.envelope != published.envelope
                && found.release() <= applied
                && applied_here.genuine(keys)
                && published.genuine(keys)
        })
    }

    pub(super) fn forget(store: &CatalogStore) {
        if let Ok(dir) = directory(store) {
            let _ = fs::remove_file(dir.join(TWO_VERSIONS_FILE));
        }
    }
}

pub(super) fn two_versions(release: u64) -> String {
    format!("release {release} has two signed versions")
}

/// Whether the signed history of `snapshot` names the document of this release.
/// It lists day files by hash, and those start with release 2.
pub(super) fn history_covers(snapshot: u64, release: u64) -> bool {
    (2..=snapshot).contains(&release)
}

const SCRATCH_PREFIX: &str = "catalog-proof-";

/// A folder for the replay. A process that stopped during a check left its own
/// behind, and the store lease shows that nobody uses it any more.
fn scratch_folder(parent: &Path) -> Result<tempfile::TempDir, String> {
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(SCRATCH_PREFIX))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    step(
        LABEL,
        tempfile::Builder::new()
            .prefix(SCRATCH_PREFIX)
            .tempdir_in(parent),
    )
}

pub(super) enum Checked {
    /// The stored rows are exactly those of the signed releases.
    Same(SignedFingerprint),
    Different(Box<Difference>),
}

/// Stored rows that are not those of the verified releases, with the scratch
/// store that holds the right ones.
pub(super) struct Difference {
    pub(super) reason: String,
    /// The applied version of a release was never approved.
    pub(super) lost: bool,
    pub(super) provenance: HistoryRows,
    // Dropped in this order: Windows can't remove the folder of an open file.
    pub(super) rebuilt: CatalogStore,
    _folder: tempfile::TempDir,
}

/// Which releases a comparison is about.
#[derive(Clone, Copy)]
pub(super) struct Extent {
    /// The last one in the store.
    pub(super) applied: u64,
    /// The last one replayed for the comparison. Any stored after it are refused.
    pub(super) compared: u64,
    /// The last one whose document a verified signed history names.
    pub(super) snapshot: u64,
}

/// Compare the store with the replayed releases.
pub(super) fn verify_store(
    store: &CatalogStore,
    recorded: &[Identity],
    replayed: &[Identity],
    extent: Extent,
    policy: &ModelPolicy,
    base: impl Read + Seek,
    spool: impl Read,
) -> Result<Checked, PollError> {
    // Compare the documents only: the same one can be signed twice.
    let Extent {
        applied: last,
        compared: cursor,
        snapshot,
    } = extent;
    let mut conflicts = recorded
        .iter()
        .filter_map(|applied| Some((applied, at(replayed, applied.envelope.release)?)))
        // A release that the list refuses is no second version of an approved one.
        .take_while(|(applied, _)| applied.envelope.release <= cursor && policy.permits(applied))
        .filter(|(applied, published)| applied.envelope != published.envelope)
        .peekable();
    let approved_here = conflicts.peek().map_or(0, |_| {
        ApprovedHistory::permitted_through(store, recorded, policy)
    });
    let mut settled = None;
    for (applied, published) in conflicts {
        let release = applied.envelope.release;
        let found = TwoVersions {
            applied: applied.clone(),
            published: published.clone(),
            disputed: release <= approved_here && history_covers(snapshot, release),
        };
        if !found.settled_by(snapshot, policy.approved_through()) {
            found.save(store)?;
            return Err(PollError::TwoVersions(Box::new(found)));
        }
        settled.get_or_insert(found);
    }
    let difference = match store.store_releases() {
        Ok(rows) => {
            if rows.last().is_some_and(|row| row.release > last) {
                return Err(
                    format!("{LABEL}: store advanced during the replay of release {last}").into(),
                );
            }
            let published = replayed
                .iter()
                .take_while(|known| known.envelope.release <= cursor);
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
    let folder = scratch_folder(directory(store)?)?;
    let path = folder.path().join("replay.db");
    let rebuilt = step(
        LABEL,
        CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "catalog-proof".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: path
                    .to_str()
                    .ok_or_else(|| format!("{LABEL}: scratch path is not UTF-8"))?
                    .into(),
            },
        }),
    )?;
    let provenance = step(
        LABEL,
        rebuilt.replay_history_for_comparison(base, spool, cursor),
    )?;
    let reason = match difference {
        Some(reason) => reason,
        None => match store.compare_signed_history(&rebuilt, &provenance, cursor) {
            Ok(Ok(fingerprint)) => return Ok(Checked::Same(fingerprint)),
            Ok(Err(reason)) => reason,
            Err(error) => format!("stored history is not readable: {error}"),
        },
    };
    let lost = settled.is_some();
    let reason = match settled {
        Some(found) => {
            // A restart before the rows are replaced must not trust them again.
            found.save(store)?;
            format!(
                "{}, and the signed history names the other one",
                two_versions(found.release())
            )
        }
        None => reason,
    };
    Ok(Checked::Different(Box::new(Difference {
        reason,
        lost,
        provenance,
        rebuilt,
        _folder: folder,
    })))
}
