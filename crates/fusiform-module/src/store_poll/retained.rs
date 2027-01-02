use std::{collections::BTreeMap, fmt, io::Write, sync::Arc};

use flate2::{write::DeflateEncoder, Compression, Decompress, FlushDecompress, Status};
use fusiform_release::{
    sha256, ChangeOp, Hash, ProviderFacts, ProviderHashInput, ReceivedCuration, ReleaseEnvelope,
    Signatures, Snapshot, Upstream, UpstreamHasher,
};
use fusiform_store::StoreRelease;
use serde::{de, Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::{
    state::{
        apply_provider_ops, provider_groups, verify_snapshot, ReaderRules, Refused, ReplayUpstream,
        SignedRelease, Verified,
    },
    step,
    translate::ArrivalState,
    ReleaseKeys,
};

// Replays share unchanged bytes with the last committed anchor. A failed or
// cancelled replay drops its speculative changes without disturbing it.
#[derive(Clone)]
struct Blob {
    bytes: Arc<[u8]>,
    json_len: usize,
    digest: Hash,
}

impl Blob {
    fn encode(value: &impl Serialize) -> Result<Self, String> {
        let json = step("encode verified store state", serde_json::to_vec(value))?;
        // Raw DEFLATE needs no second checksum: the compressed bytes are
        // checked against SHA-256 before they are passed to the inflater.
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        step("compress verified store state", encoder.write_all(&json))?;
        let bytes = step("compress verified store state", encoder.finish())?;
        let digest = sha256(&bytes);
        Ok(Self {
            bytes: bytes.into(),
            json_len: json.len(),
            digest,
        })
    }

    fn decode<T: de::DeserializeOwned>(&self) -> Result<T, String> {
        // Check the compressed bytes before decoding. A release can overwrite
        // a corrupted fact before the signed state hash would notice it.
        if sha256(&self.bytes) != self.digest {
            return Err("decode verified store state: retained blob digest mismatch".into());
        }
        // The size is known, so inflate directly into the JSON buffer in one
        // pass rather than staging the output through a streaming reader.
        let mut json = Vec::with_capacity(self.json_len);
        let status = step(
            "decompress verified store state",
            Decompress::new(false).decompress_vec(&self.bytes, &mut json, FlushDecompress::Finish),
        )?;
        if status != Status::StreamEnd || json.len() != self.json_len {
            return Err("decompress verified store state: invalid retained blob length".into());
        }
        step("decode verified store state", serde_json::from_slice(&json))
    }
}

pub(super) struct Retained {
    pub(super) envelope: ReleaseEnvelope,
    pub(super) signatures: Signatures,
    providers: BTreeMap<String, Blob>,
    curation: Blob,
}

impl Retained {
    pub(super) fn matches_cursor(&self, cursor: &StoreRelease) -> bool {
        self.envelope.release == cursor.release
            && self.envelope.state_hash.to_string() == cursor.state_hash
            && self.envelope.curation_hash.to_string() == cursor.curation_hash
    }

    pub(super) fn start_replay(&self) -> Result<Current, String> {
        Ok(Current {
            verified: Verified {
                envelope: self.envelope.clone(),
                upstream: Partitioned {
                    providers: self.providers.clone(),
                    ..Partitioned::default()
                },
                curation: self.curation.decode()?,
            },
            curation_blob: Some(self.curation.clone()),
            signatures: self.signatures.clone(),
        })
    }
}

#[cfg(test)]
impl Retained {
    pub(super) fn encoded_len(&self) -> usize {
        self.curation.bytes.len()
            + self
                .providers
                .values()
                .map(|blob| blob.bytes.len())
                .sum::<usize>()
    }

    pub(super) fn tamper_provider(&mut self, id: &str, change: impl FnOnce(&mut ProviderFacts)) {
        let blob = self.providers.get_mut(id).unwrap();
        let mut row = blob.decode().unwrap();
        change(&mut row);
        let replacement = Blob::encode(&row).unwrap();
        blob.bytes = replacement.bytes;
        blob.json_len = replacement.json_len;
    }

    pub(super) fn decode_for_test(&self) -> Verified {
        Verified {
            envelope: self.envelope.clone(),
            upstream: self
                .providers
                .iter()
                .map(|(id, blob)| (id.clone(), blob.decode().unwrap()))
                .collect(),
            curation: self.curation.decode().unwrap(),
        }
    }
}

pub(super) type PackedSnapshot = Snapshot<Value, Partitioned>;

#[derive(Default)]
pub(super) struct Partitioned {
    providers: BTreeMap<String, Blob>,
    touched: Upstream,
    // Only multi-release replays keep canonical bytes between state checks.
    // A single update hashes one provider at a time to bound peak allocations.
    hash_inputs: Option<BTreeMap<String, ProviderHashInput>>,
}

impl<'de> Deserialize<'de> for Partitioned {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Providers;

        impl<'de> de::Visitor<'de> for Providers {
            type Value = Partitioned;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object of upstream providers")
            }

            fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut upstream = Partitioned::default();
                // Use the ordinary ProviderFacts decoder, but retain only its
                // encoded blob. The map sorts arbitrary input into hash order.
                while let Some((id, row)) = map.next_entry::<String, ProviderFacts>()? {
                    upstream.insert(id, row).map_err(de::Error::custom)?;
                }
                Ok(upstream)
            }
        }

        deserializer.deserialize_map(Providers)
    }
}

impl Partitioned {
    fn insert(&mut self, id: String, row: ProviderFacts) -> Result<(), String> {
        self.providers.insert(id, Blob::encode(&row)?);
        Ok(())
    }

    fn insert_genesis(
        &mut self,
        digest: &mut UpstreamHasher,
        id: String,
        row: ProviderFacts,
    ) -> Result<(), String> {
        if let Some(inputs) = &mut self.hash_inputs {
            let input = ProviderHashInput::new(&id, &row);
            digest.add_provider_input(&input);
            inputs.insert(id.clone(), input);
        } else {
            digest.add_provider(&id, &row);
        }
        self.insert(id, row)
    }

    fn finish_release(&mut self) -> Result<(), String> {
        for (id, row) in std::mem::take(&mut self.touched) {
            self.providers.insert(id, Blob::encode(&row)?);
        }
        Ok(())
    }

    fn hash_streaming(&self) -> Result<Hash, String> {
        let mut digest = UpstreamHasher::default();
        let mut touched = self.touched.iter().peekable();
        // Changed providers have been removed from the packed map, so both
        // maps can be merged in key order without building a third map.
        for (id, blob) in &self.providers {
            while let Some((id, row)) = touched.next_if(|(changed, _)| *changed < id) {
                digest.add_provider(id, row);
            }
            let row = blob.decode::<ProviderFacts>()?;
            digest.add_provider(id, &row);
        }
        for (id, row) in touched {
            digest.add_provider(id, row);
        }
        Ok(digest.finish())
    }
}

impl ReplayUpstream for Partitioned {
    fn apply(&mut self, ops: &[ChangeOp]) -> Result<(), String> {
        for (provider, group) in provider_groups(ops) {
            if let Some(inputs) = &mut self.hash_inputs {
                inputs.remove(provider);
            }
            let existing = self
                .providers
                .remove(provider)
                .map(|blob| blob.decode())
                .transpose()?;
            if let Some(row) = apply_provider_ops(provider, existing, group)? {
                self.touched.insert(provider.to_owned(), row);
            }
        }
        Ok(())
    }

    fn hash(&mut self) -> Result<Hash, String> {
        let Some(inputs) = &mut self.hash_inputs else {
            return self.hash_streaming();
        };
        // A replay from packed state has no cached inputs yet. Check each
        // packed blob on first use; subsequent releases only refill omissions.
        for (id, blob) in &self.providers {
            if !inputs.contains_key(id) {
                let row = blob.decode::<ProviderFacts>()?;
                inputs.insert(id.clone(), ProviderHashInput::new(id, &row));
            }
        }
        for (id, row) in &self.touched {
            inputs
                .entry(id.clone())
                .or_insert_with(|| ProviderHashInput::new(id, row));
        }
        let mut digest = UpstreamHasher::default();
        for input in inputs.values() {
            digest.add_provider_input(input);
        }
        Ok(digest.finish())
    }

    fn has_model(&self, provider: &str, model: &str) -> Result<bool, String> {
        if let Some(row) = self.touched.get(provider) {
            return Ok(row.models.contains_key(model));
        }
        match self.providers.get(provider) {
            Some(blob) => Ok(blob.decode::<ProviderFacts>()?.models.contains_key(model)),
            None => Ok(false),
        }
    }

    fn arriving_providers(&self) -> &Upstream {
        &self.touched
    }
}

pub(super) struct Current {
    verified: Verified<Partitioned>,
    curation_blob: Option<Blob>,
    signatures: Signatures,
}

impl Current {
    pub(super) fn from_snapshot(
        mut snapshot: PackedSnapshot,
        keys: &ReleaseKeys,
        rules: &ReaderRules,
    ) -> Result<Self, String> {
        verify_snapshot(&mut snapshot, keys, &rules.jumps)?;
        Ok(Self {
            verified: Verified {
                envelope: snapshot.envelope,
                upstream: snapshot.state.upstream,
                curation: rules.project(&snapshot.state.curation_set)?,
            },
            curation_blob: None,
            signatures: snapshot.signatures,
        })
    }

    pub(super) fn first(
        release: SignedRelease,
        keys: &ReleaseKeys,
        rules: &ReaderRules,
        cache_hash_inputs: bool,
    ) -> Result<Self, String> {
        let signatures = release.signatures.clone();
        Ok(Self {
            verified: Verified::first_with(
                release,
                keys,
                rules,
                Partitioned {
                    hash_inputs: cache_hash_inputs.then(BTreeMap::new),
                    ..Partitioned::default()
                },
                Partitioned::insert_genesis,
            )?,
            curation_blob: None,
            signatures,
        })
    }

    pub(super) fn enable_hash_cache(&mut self) {
        self.verified
            .upstream
            .hash_inputs
            .get_or_insert_with(BTreeMap::new);
    }

    pub(super) fn arrival_state(&self) -> ArrivalState<'_> {
        (&self.verified).into()
    }

    /// The whole state. Only the provider at hand is decoded, because decoded facts
    /// need several times the memory of the encoded ones.
    pub(super) fn providers(
        &self,
    ) -> impl Iterator<Item = Result<(String, ProviderFacts), String>> + '_ {
        let packed = &self.verified.upstream.providers;
        packed
            .iter()
            .map(|(id, blob)| Ok((id.clone(), blob.decode()?)))
    }

    pub(super) fn envelope(&self) -> &ReleaseEnvelope {
        &self.verified.envelope
    }

    pub(super) fn signatures(&self) -> &Signatures {
        &self.signatures
    }

    pub(super) fn advance(
        &mut self,
        release: &SignedRelease,
        keys: &ReleaseKeys,
        rules: &ReaderRules,
    ) -> Result<Option<ReceivedCuration>, Refused> {
        let before = self.verified.advance(release, keys, rules)?;
        self.signatures.clone_from(&release.signatures);
        if before.is_some() {
            self.curation_blob = None;
        }
        Ok(before)
    }

    pub(super) fn finish_release(&mut self) -> Result<(), String> {
        self.verified.upstream.finish_release()
    }

    pub(super) fn into_retained(self) -> Result<Retained, String> {
        Ok(Retained {
            envelope: self.verified.envelope,
            signatures: self.signatures,
            providers: self.verified.upstream.providers,
            curation: match self.curation_blob {
                Some(blob) => blob,
                None => Blob::encode(&self.verified.curation)?,
            },
        })
    }
}
