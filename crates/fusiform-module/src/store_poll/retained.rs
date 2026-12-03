use std::{collections::BTreeMap, fmt, sync::Arc};

use fusiform_release::{
    sha256, ChangeOp, Hash, ProviderFacts, ReceivedCuration, ReleaseEnvelope, Snapshot, Upstream,
    UpstreamHasher,
};
use fusiform_store::StoreRelease;
use serde::{de, Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::{
    state::{
        apply_provider_ops, provider_groups, verify_snapshot, ReaderRules, ReplayUpstream,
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

    fn decode<T: de::DeserializeOwned>(&self) -> Result<T, String> {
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
        Ok(Current {
            verified: Verified {
                envelope: self.envelope.clone(),
                upstream: Partitioned {
                    providers: self.providers.clone(),
                    touched: Upstream::new(),
                },
                curation: self.curation.decode()?,
            },
            curation_blob: Some(self.curation.clone()),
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

pub(super) type PackedSnapshot = Snapshot<Value, Partitioned>;

#[derive(Default)]
pub(super) struct Partitioned {
    providers: BTreeMap<String, Blob>,
    touched: Upstream,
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

pub(super) struct Current {
    verified: Verified<Partitioned>,
    curation_blob: Option<Blob>,
}

impl Current {
    pub(super) fn from_snapshot(
        snapshot: PackedSnapshot,
        keys: &ReleaseKeys,
        rules: ReaderRules,
    ) -> Result<Self, String> {
        verify_snapshot(&snapshot, keys)?;
        Ok(Self {
            verified: Verified {
                envelope: snapshot.envelope,
                upstream: snapshot.state.upstream,
                curation: rules.project(&snapshot.state.curation_set)?,
            },
            curation_blob: None,
        })
    }

    pub(super) fn first(
        release: SignedRelease,
        keys: &ReleaseKeys,
        rules: ReaderRules,
    ) -> Result<Self, String> {
        Ok(Self {
            verified: Verified::first_with(
                release,
                keys,
                rules,
                Partitioned::default(),
                Partitioned::insert,
            )?,
            curation_blob: None,
        })
    }

    pub(super) fn arrival_state(&self) -> ArrivalState<'_> {
        (&self.verified).into()
    }

    pub(super) fn envelope(&self) -> &ReleaseEnvelope {
        &self.verified.envelope
    }

    pub(super) fn advance(
        &mut self,
        release: &SignedRelease,
        keys: &ReleaseKeys,
        rules: ReaderRules,
    ) -> Result<Option<ReceivedCuration>, String> {
        let before = self.verified.advance(release, keys, rules)?;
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
            providers: self.verified.upstream.providers,
            curation: match self.curation_blob {
                Some(blob) => blob,
                None => Blob::encode(&self.verified.curation)?,
            },
        })
    }
}
