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
    let dir = directory(store)?;
    let file = step(LABEL, tempfile::NamedTempFile::new_in(dir))?;
    step(LABEL, serde_json::to_writer(file.as_file(), proof))?;
    step(LABEL, crate::enrollment::set_private(file.path()))?;
    step(LABEL, file.as_file().sync_all())?;
    step(LABEL, file.persist(dir.join(FILE)))?;
    crate::enrollment::sync_directory(dir);
    Ok(())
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

pub(super) fn verify_store(
    store: &CatalogStore,
    recorded: &[Identity],
    replayed: &[Identity],
    cursor: u64,
    base: impl Read + Seek,
    spool: impl Read,
) -> Result<Checked, PollError> {
    // Two signed versions of one release are no damage to the stored rows, and
    // nothing here can tell which one is right.
    for (release, (prior, archived)) in (1..).zip(recorded.iter().zip(replayed)) {
        if release <= cursor && prior != archived {
            return Err(mismatch(format!("release {release}: signed replay differs from the previously applied envelope or signature")));
        }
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
    Ok(Checked::Different(Box::new(Difference {
        reason,
        provenance,
        rebuilt,
        _folder: folder,
    })))
}

fn mismatch(reason: String) -> PollError {
    PollError::Damaged(format!("{reason}; separately approved recovery is needed"))
}
