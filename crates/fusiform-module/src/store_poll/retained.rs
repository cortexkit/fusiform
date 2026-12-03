use std::{collections::BTreeMap, sync::Arc};

use fusiform_release::{
    sha256, ChangeOp, Hash, ProviderFacts, ReceivedCuration, ReleaseEnvelope, Upstream,
    UpstreamHasher,
};
use fusiform_store::StoreRelease;
use serde::{de::DeserializeOwned, Serialize};

use super::{
    state::{
        apply_provider_ops, provider_groups, ReaderRules, ReplayUpstream, SignedRelease, Verified,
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
    digest: Hash,
}

impl Blob {
    fn encode(value: &impl Serialize) -> Result<Self, String> {
        let bytes = step("encode verified store state", serde_json::to_vec(value))?;
        let digest = sha256(&bytes);
        Ok(Self {
            bytes: bytes.into(),
            digest,
        })
    }

    fn decode<T: DeserializeOwned>(&self) -> Result<T, String> {
        // Check the bytes before a changed provider or curation can replace
        // them. The projected curation cannot be hashed as signed raw JSON.
        if sha256(&self.bytes) != self.digest {
            return Err("decode verified store state: retained blob digest mismatch".into());
        }
        step(
            "decode verified store state",
            serde_json::from_slice(&self.bytes),
        )
    }
}

pub(super) struct Retained {
    pub(super) envelope: ReleaseEnvelope,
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
        Ok(Current::Warm(Warm {
            verified: Verified {
                envelope: self.envelope.clone(),
                upstream: Partitioned {
                    providers: self.providers.clone(),
                    touched: Upstream::new(),
                },
                curation: self.curation.decode()?,
            },
            curation_blob: Some(self.curation.clone()),
        }))
    }

    pub(super) fn encode(full: Verified) -> Result<Self, String> {
        Ok(Self {
            envelope: full.envelope,
            providers: full
                .upstream
                .into_iter()
                .map(|(id, row)| Ok((id, Blob::encode(&row)?)))
                .collect::<Result<_, String>>()?,
            curation: Blob::encode(&full.curation)?,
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
        blob.bytes = serde_json::to_vec(&row).unwrap().into();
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

struct Partitioned {
    providers: BTreeMap<String, Blob>,
    touched: Upstream,
}

impl Partitioned {
    fn finish_release(&mut self) -> Result<(), String> {
        for (id, row) in std::mem::take(&mut self.touched) {
            self.providers.insert(id, Blob::encode(&row)?);
        }
        Ok(())
    }
}

impl ReplayUpstream for Partitioned {
    fn apply(&mut self, ops: &[ChangeOp]) -> Result<(), String> {
        for (provider, group) in provider_groups(ops) {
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

    fn hash(&self) -> Result<Hash, String> {
        let mut digest = UpstreamHasher::default();
        let mut touched = self.touched.iter().peekable();
        // Touched providers have been removed from the encoded map, so merge
        // the disjoint streams in key order without building a third map.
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

pub(super) enum Current {
    Full(Verified),
    Warm(Warm),
}

pub(super) struct Warm {
    verified: Verified<Partitioned>,
    curation_blob: Option<Blob>,
}

impl Current {
    pub(super) fn arrival_state(&self) -> ArrivalState<'_> {
        match self {
            Self::Full(verified) => verified.into(),
            Self::Warm(warm) => (&warm.verified).into(),
        }
    }

    pub(super) fn envelope(&self) -> &ReleaseEnvelope {
        self.arrival_state().envelope
    }

    pub(super) fn advance(
        &mut self,
        release: &SignedRelease,
        keys: &ReleaseKeys,
        rules: ReaderRules,
    ) -> Result<Option<ReceivedCuration>, String> {
        match self {
            Self::Full(verified) => verified.advance(release, keys, rules),
            Self::Warm(warm) => {
                let before = warm.verified.advance(release, keys, rules)?;
                if before.is_some() {
                    warm.curation_blob = None;
                }
                Ok(before)
            }
        }
    }

    pub(super) fn finish_release(&mut self) -> Result<(), String> {
        if let Self::Warm(warm) = self {
            warm.verified.upstream.finish_release()?;
        }
        Ok(())
    }

    pub(super) fn into_retained(self) -> Result<Retained, String> {
        match self {
            Self::Full(verified) => Retained::encode(verified),
            Self::Warm(warm) => Ok(Retained {
                envelope: warm.verified.envelope,
                providers: warm.verified.upstream.providers,
                curation: match warm.curation_blob {
                    Some(blob) => blob,
                    None => Blob::encode(&warm.verified.curation)?,
                },
            }),
        }
    }
}
