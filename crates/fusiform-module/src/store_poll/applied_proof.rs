use std::{
    fs,
    io::{self, Read, Seek},
    path::Path,
};

use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_release::{verify_envelope, ReleaseEnvelope, Signatures};
use fusiform_store::{CatalogStore, StoreRelease};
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

pub(super) fn load(store: &CatalogStore) -> Result<Vec<Identity>, String> {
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

pub(super) fn verify_store(
    store: &CatalogStore,
    recorded: &[Identity],
    replayed: &[Identity],
    cursor: u64,
    base: impl Read + Seek,
    spool: impl Read,
) -> Result<(), PollError> {
    let rows = step(LABEL, store.store_releases())?;
    let mut stored = rows.iter();
    let mut prior = recorded.iter();
    let mut archive = replayed.iter();
    for release in 1..=cursor {
        let row = stored.next().filter(|row| row.release == release);
        let identity = archive
            .next()
            .filter(|entry| entry.envelope.release == release);
        if !identity
            .zip(row)
            .is_some_and(|(entry, row)| entry.matches(row))
        {
            return Err(mismatch(format!(
                "release {release}: stored release identity differs from signed replay"
            )));
        }
        if prior.next().is_some_and(|entry| Some(entry) != identity) {
            return Err(mismatch(format!("release {release}: signed replay differs from the previously applied envelope or signature")));
        }
    }
    if stored.next().is_some() {
        return Err(
            format!("{LABEL}: store advanced during the replay of release {cursor}").into(),
        );
    }
    let dir = step(LABEL, tempfile::tempdir_in(directory(store)?))?;
    let path = dir.path().join("replay.db");
    let scratch = step(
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
        scratch.replay_history_for_comparison(base, spool, cursor),
    )?;
    if let Some(reason) = step(
        LABEL,
        store.compare_signed_history(&scratch, &provenance, cursor),
    )? {
        return Err(mismatch(reason));
    }
    Ok(())
}

fn mismatch(reason: String) -> PollError {
    PollError::Recovery(format!("{reason}; separately approved recovery is needed"))
}
