use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use fusiform_release::{
    ArtifactRefusal, Hash, HistoryAttestation, ReleaseEnvelope, Signatures, VerifyingKey,
    decode_release_public_key, verify_envelope, verify_history_attestation,
};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;

const INVALID_KEY: &str = "invalid_release_public_key";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseKey {
    kid: String,
    public_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyList<'a> {
    #[serde(borrow)]
    keys: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListedKey<'a> {
    kid: String,
    public_key: String,
    #[serde(borrow)]
    until: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointInput<'a> {
    #[serde(borrow)]
    release: &'a RawValue,
    #[serde(borrow)]
    state_hash: &'a RawValue,
}

/// A state that must be reproduced when a bounded key signs its closing release.
pub struct SnapshotCheckpoint {
    release: NonZeroU64,
    state_hash: Hash,
}

impl SnapshotCheckpoint {
    fn decode(raw: &RawValue) -> Result<Self, ArtifactRefusal> {
        let input: CheckpointInput<'_> = decode_object(raw.get().as_bytes(), "until")?;
        let release = serde_json::from_str(input.release.get()).map_err(|err| {
            ArtifactRefusal::new(INVALID_KEY, format_args!("until.release: {err}"))
        })?;
        let hash: String = serde_json::from_str(input.state_hash.get()).map_err(|err| {
            ArtifactRefusal::new(INVALID_KEY, format_args!("until.state_hash: {err}"))
        })?;
        let state_hash = hash.to_ascii_lowercase().parse().map_err(|_| {
            ArtifactRefusal::new(
                INVALID_KEY,
                "until.state_hash: expected 64 hexadecimal digits",
            )
        })?;
        Ok(Self {
            release,
            state_hash,
        })
    }

    /// Compare the hash of the reconstructed state, not just the signed envelope.
    pub fn verify_state(&self, actual: Hash) -> Result<(), ArtifactRefusal> {
        if actual != self.state_hash {
            return Err(ArtifactRefusal::new(
                "checkpoint_mismatch",
                format_args!(
                    "release {} state hashes to {actual}, expected {}",
                    self.release, self.state_hash
                ),
            ));
        }
        Ok(())
    }
}

/// Trusted release signing keys for the snapshot builders and replay.
/// The host, not the snapshot builders, checks `snapshot_sha256` and
/// `history_sha256` against the checkpoint snapshot.
pub struct SnapshotKeys {
    pinned: BTreeMap<String, VerifyingKey>,
    checkpoints: BTreeMap<String, SnapshotCheckpoint>,
}

impl SnapshotKeys {
    /// Decode a legacy unbounded key or a nonempty list of keys with optional bounds.
    pub fn decode(bytes: &[u8]) -> Result<Self, ArtifactRefusal> {
        // Detect the list form without discarding the strict decoder's error detail.
        #[derive(Deserialize)]
        struct ListShape {
            #[serde(rename = "keys")]
            _keys: IgnoredAny,
        }

        let mut keys = Self {
            pinned: BTreeMap::new(),
            checkpoints: BTreeMap::new(),
        };
        if serde_json::from_slice::<ListShape>(bytes).is_err() {
            let key: ReleaseKey = decode_object(bytes, "release key")?;
            let public_key = decode_release_public_key(&key.public_key)
                .map_err(|err| ArtifactRefusal::new(INVALID_KEY, err))?;
            keys.pinned.insert(key.kid, public_key);
            return Ok(keys);
        }

        let list: KeyList<'_> = decode_object(bytes, "release key list")?;
        if list.keys.is_empty() {
            return Err(ArtifactRefusal::new(INVALID_KEY, "keys list is empty"));
        }
        let mut seen = BTreeSet::new();
        for raw in list.keys {
            let key: ListedKey<'_> = decode_object(raw.get().as_bytes(), "keys entry")?;
            if keys.pinned.contains_key(&key.kid) {
                return Err(ArtifactRefusal::new(
                    INVALID_KEY,
                    format_args!("duplicate kid {:?}", key.kid),
                ));
            }
            let public_key = decode_release_public_key(&key.public_key).map_err(|err| {
                ArtifactRefusal::new(INVALID_KEY, format_args!("key {:?}: {err}", key.kid))
            })?;
            if !seen.insert(public_key.to_bytes()) {
                return Err(ArtifactRefusal::new(
                    INVALID_KEY,
                    format_args!("duplicate public key for kid {:?}", key.kid),
                ));
            }
            if let Some(raw) = key.until {
                keys.checkpoints
                    .insert(key.kid.clone(), SnapshotCheckpoint::decode(raw)?);
            }
            keys.pinned.insert(key.kid, public_key);
        }
        Ok(keys)
    }

    /// Verify the signed envelope and return the checkpoint, if any, that the
    /// caller must check against the reconstructed state for this release.
    pub fn verify_release(
        &self,
        envelope: &ReleaseEnvelope,
        signatures: &Signatures,
    ) -> Result<Option<&SnapshotCheckpoint>, ArtifactRefusal> {
        verify_envelope(envelope, signatures, &self.pinned)
            .map_err(|err| ArtifactRefusal::new("invalid_release_signature", err))?;
        self.checkpoint(&signatures.kid, envelope.release)
    }

    /// Verify the history signature using its own key and bound at this release.
    pub fn verify_history(
        &self,
        attestation: &HistoryAttestation,
        envelope: &ReleaseEnvelope,
    ) -> Result<(), ArtifactRefusal> {
        verify_history_attestation(attestation, envelope, &self.pinned)
            .map_err(|err| ArtifactRefusal::new("invalid_history_signature", err))?;
        self.checkpoint(&attestation.signatures.kid, attestation.body.release.get())
            .map(|_| ())
    }

    fn checkpoint(
        &self,
        kid: &str,
        release: u64,
    ) -> Result<Option<&SnapshotCheckpoint>, ArtifactRefusal> {
        let Some(checkpoint) = self.checkpoints.get(kid) else {
            return Ok(None);
        };
        let end = checkpoint.release.get();
        if release > end {
            return Err(ArtifactRefusal::new(
                "signer_closed",
                format_args!(
                    "key {kid:?} closed at release {end} and cannot sign release {release}"
                ),
            ));
        }
        Ok((release == end).then_some(checkpoint))
    }
}

fn decode_object<'a, T: Deserialize<'a>>(
    bytes: &'a [u8],
    name: &str,
) -> Result<T, ArtifactRefusal> {
    // Serde also accepts positional arrays for structs; the key grammar does not.
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(ArtifactRefusal::new(
            INVALID_KEY,
            format_args!("expected {name} to be a JSON object"),
        ));
    }
    serde_json::from_slice(bytes).map_err(|err| ArtifactRefusal::new(INVALID_KEY, err))
}
