use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use fusiform_release::{
    ArtifactRefusal, Hash, HistoryAttestation, Jumps, ReleaseEnvelope, Signatures, VerifyingKey,
    check_release_signer_bound, decode_release_public_key, verify_checkpoint_state,
    verify_envelope, verify_history_attestation,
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
    state: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointInput<'a> {
    #[serde(borrow)]
    release: &'a RawValue,
    #[serde(borrow)]
    state_hash: &'a RawValue,
}

/// All expected state hashes at a release that closes one or more keys.
pub struct SnapshotCheckpoint {
    release: u64,
    hashes: Vec<(String, Hash)>,
}

fn decode_checkpoint(raw: &RawValue) -> Result<(NonZeroU64, Hash), ArtifactRefusal> {
    let input: CheckpointInput<'_> = decode_object(raw.get().as_bytes(), "until")?;
    let release = serde_json::from_str(input.release.get())
        .map_err(|err| ArtifactRefusal::new(INVALID_KEY, format_args!("until.release: {err}")))?;
    let hash: String = serde_json::from_str(input.state_hash.get()).map_err(|err| {
        ArtifactRefusal::new(INVALID_KEY, format_args!("until.state_hash: {err}"))
    })?;
    let state_hash = hash.to_ascii_lowercase().parse().map_err(|_| {
        ArtifactRefusal::new(
            INVALID_KEY,
            "until.state_hash: expected 64 hexadecimal digits",
        )
    })?;
    Ok((release, state_hash))
}

impl SnapshotCheckpoint {
    /// Compare the hash of the reconstructed state, not just the signed envelope.
    pub fn verify_state(&self, actual: Hash) -> Result<(), ArtifactRefusal> {
        for (kid, expected) in &self.hashes {
            verify_checkpoint_state(self.release, kid, *expected, actual)?;
        }
        Ok(())
    }
}

/// Trusted release signing keys for the snapshot builders and replay.
/// The host, not the snapshot builders, checks `snapshot_sha256` and
/// `history_sha256` against the checkpoint snapshot.
pub struct SnapshotKeys {
    pinned: BTreeMap<String, VerifyingKey>,
    /// The last release each closed key may sign, or 0 for none at all.
    bounds: BTreeMap<String, u64>,
    checkpoints: BTreeMap<u64, SnapshotCheckpoint>,
    jumps: Jumps,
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
            bounds: BTreeMap::new(),
            checkpoints: BTreeMap::new(),
            jumps: Jumps::none(),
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
        let mut compromised = Vec::new();
        let mut retired = Vec::new();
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
            let state = key.state.as_deref();
            match state {
                None | Some("retired" | "compromised") => (),
                Some("active") if key.until.is_none() => (),
                Some("active") => {
                    return Err(ArtifactRefusal::new(
                        INVALID_KEY,
                        format_args!("key {:?} is active, so it cannot have until", key.kid),
                    ));
                }
                Some(other) => {
                    return Err(ArtifactRefusal::new(
                        INVALID_KEY,
                        format_args!(
                            "key {:?} has unknown state {other:?}; expected active, retired or compromised",
                            key.kid
                        ),
                    ));
                }
            }
            if let Some(raw) = key.until {
                let (bound, state_hash) = decode_checkpoint(raw)?;
                let release = bound.get();
                keys.bounds.insert(key.kid.clone(), release);
                if state == Some("compromised") {
                    compromised.push((key.kid.clone(), release, state_hash));
                } else {
                    retired.push((key.kid.clone(), release));
                }
                keys.checkpoints
                    .entry(release)
                    .or_insert_with(|| SnapshotCheckpoint {
                        release,
                        hashes: Vec::new(),
                    })
                    .hashes
                    .push((key.kid.clone(), state_hash));
            } else if matches!(state, Some("retired" | "compromised")) {
                // The key is closed, and nothing says up to which release its
                // signatures were good, so none of them count.
                keys.bounds.insert(key.kid.clone(), 0);
            }
            keys.pinned.insert(key.kid, public_key);
        }
        keys.jumps = Jumps::new(compromised).with_retired(retired);
        Ok(keys)
    }

    /// The gaps in release numbers that this list permits.
    pub fn jumps(&self) -> &Jumps {
        &self.jumps
    }

    /// Verify the signed envelope and the signer's bound, and refuse a gap that
    /// the key list does not permit. A caller that has the release before this
    /// one must also check them together with [`Self::jumps`]. Return the
    /// checkpoint for this release, if any, regardless of which key signed it.
    pub fn verify_release(
        &self,
        envelope: &ReleaseEnvelope,
        signatures: &Signatures,
    ) -> Result<Option<&SnapshotCheckpoint>, ArtifactRefusal> {
        verify_envelope(envelope, signatures, &self.pinned)
            .map_err(|err| ArtifactRefusal::new("invalid_release_signature", err))?;
        self.check_bound(&signatures.kid, envelope.release)?;
        self.jumps
            .check_parent(envelope)
            .map_err(|err| ArtifactRefusal::new("invalid_parent", err))?;
        Ok(self.checkpoints.get(&envelope.release))
    }

    /// Verify the history signature using its own key and bound at this release.
    pub fn verify_history(
        &self,
        attestation: &HistoryAttestation,
        envelope: &ReleaseEnvelope,
    ) -> Result<(), ArtifactRefusal> {
        verify_history_attestation(attestation, envelope, &self.pinned)
            .map_err(|err| ArtifactRefusal::new("invalid_history_signature", err))?;
        self.check_bound(&attestation.signatures.kid, attestation.body.release.get())
    }

    fn check_bound(&self, kid: &str, release: u64) -> Result<(), ArtifactRefusal> {
        let Some(bound) = self.bounds.get(kid) else {
            return Ok(());
        };
        check_release_signer_bound(kid, release, *bound)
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
