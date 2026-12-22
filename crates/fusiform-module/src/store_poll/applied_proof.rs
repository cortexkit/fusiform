use std::{
    fs,
    io::{self, Read, Seek},
    path::Path,
    sync::OnceLock,
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_release::{verify_envelope, ReleaseEnvelope, Signatures};
use fusiform_store::{CatalogStore, HistoryRows, SignedFingerprint, StoreRelease};
use serde::{Deserialize, Serialize};

use super::{step, ModelKeys, PollError};

const FILE: &str = "applied-model-releases.json";
const TWO_VERSIONS_FILE: &str = "two-signed-versions.json";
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
            format!("applied release {release}: its signer is no longer authorized at that release under key-list sequence {}; separately approved recovery is needed", keys.sequence())
        })
    }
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
    refused: OnceLock<String>,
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
                let _ = self.refused.set(reason);
            }
        }
    }

    pub(super) fn refused(&self) -> Option<&String> {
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
    if proof
        .iter()
        .zip(1..)
        .any(|(identity, number)| identity.envelope.release != number)
    {
        return Err(format!("{LABEL}: nonconsecutive release records"));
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

/// Two validly signed versions of one release. Nothing on this computer can tell
/// which one was approved, only a signed history that names the document.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct TwoVersions {
    applied: Identity,
    published: Identity,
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
        } else {
            format!("{conflict}; waiting for a signed history that covers it")
        }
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
    pub(super) provenance: HistoryRows,
    // Dropped in this order: Windows can't remove the folder of an open file.
    pub(super) rebuilt: CatalogStore,
    _folder: tempfile::TempDir,
}

/// Compare the store with the releases replayed up to `cursor`. The signed
/// history of `snapshot` names the documents of those it covers.
pub(super) fn verify_store(
    store: &CatalogStore,
    recorded: &[Identity],
    replayed: &[Identity],
    (cursor, snapshot): (u64, u64),
    base: impl Read + Seek,
    spool: impl Read,
) -> Result<Checked, PollError> {
    // Compare the documents only: the same one can be signed twice.
    let mut settled = None;
    for (applied, published) in recorded.iter().zip(replayed) {
        let release = applied.envelope.release;
        if release > cursor || applied.envelope == published.envelope {
            continue;
        }
        if !history_covers(snapshot, release) {
            let found = TwoVersions {
                applied: applied.clone(),
                published: published.clone(),
            };
            found.save(store)?;
            return Err(PollError::TwoVersions(Box::new(found)));
        }
        settled.get_or_insert(release);
    }
    let difference = match store.store_releases() {
        Ok(rows) => {
            if rows.last().is_some_and(|row| row.release > cursor) {
                return Err(format!(
                    "{LABEL}: store advanced during the replay of release {cursor}"
                )
                .into());
            }
            let mut rows = rows.iter().peekable();
            let mut replayed = replayed.iter();
            (1..=cursor).find_map(|release| {
                let row = rows.next_if(|row| row.release == release);
                let signed = replayed.next();
                (!signed
                    .zip(row)
                    .is_some_and(|(signed, row)| signed.matches(row)))
                .then(|| {
                    format!("release {release}: stored release identity differs from signed replay")
                })
            })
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
    let reason = match settled {
        Some(release) => format!(
            "{}, and the signed history names the other one",
            two_versions(release)
        ),
        None => reason,
    };
    Ok(Checked::Different(Box::new(Difference {
        reason,
        provenance,
        rebuilt,
        _folder: folder,
    })))
}
