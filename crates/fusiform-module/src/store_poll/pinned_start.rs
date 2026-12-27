//! Evidence needed to keep serving a catalog installed by the fixed-key reader.

use fusiform_release::{
    fact_hash, state_hash, verify_envelope, verify_head, Hash, Head, ReleaseEnvelope, Signatures,
    UpstreamHasher, VerifyingKey,
};
use fusiform_store::CatalogStore;
use reqwest::StatusCode;
use serde::de::DeserializeOwned;

use super::{
    bound::{Chain, Identity, Summary},
    download::Download,
    step, FileKind, Progress, ReleaseKeys, StorePoller, HEAD_PATH,
};

/// Hash the actual upstream claims, not the digest stored on the observation.
/// The pinned reader only stored projected curation rows and the raw document's
/// digest; replay will check those rows against the signed curation.
pub(super) fn stored_state(store: &CatalogStore) -> Result<Option<(u64, Hash, bool)>, String> {
    let mut upstream = UpstreamHasher::default();
    let cursor = step(
        "read pinned catalog state",
        store.visit_stored_upstream(|provider, model, key, value| {
            upstream.add_sorted((provider, model, key), fact_hash(&value));
        }),
    )?;
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    let held = step("read pinned state hash", cursor.state_hash.parse::<Hash>())?;
    let curation = step(
        "read pinned curation hash",
        cursor.curation_hash.parse::<Hash>(),
    )?;
    Ok(Some((
        cursor.release,
        held,
        state_hash(curation, upstream.finish()) == held,
    )))
}

pub(super) enum Document {
    /// The release or its head confirms the state. Only the release provides a
    /// full envelope to use as an anchor if another release arrives first.
    Signed(Option<Box<Summary>>),
    Unanswered,
    Refused(String),
}

#[derive(serde::Deserialize)]
struct SignedRelease {
    envelope: ReleaseEnvelope,
    signatures: Signatures,
}

impl StorePoller {
    pub(super) async fn pinned_document(
        &self,
        release: u64,
        held: Hash,
        public: VerifyingKey,
        progress: &Progress,
    ) -> Document {
        let path = format!("v1/releases/{release}");
        let Ok(download) = self.download(&path, FileKind::Release).await else {
            return Document::Unanswered;
        };
        if !download.missing() {
            return self
                .read_pinned_document(
                    download,
                    progress,
                    move |SignedRelease {
                              envelope,
                              signatures,
                          }| {
                        if envelope.release != release {
                            return Ok(Document::Unanswered);
                        }
                        if envelope.state_hash != held {
                            return Ok(Document::Refused(format!(
                                "the signed release {release} does not name the stored state hash"
                            )));
                        }
                        let keys = ReleaseKeys::from([(signatures.kid.clone(), public)]);
                        if let Err(why) = verify_envelope(&envelope, &signatures, &keys) {
                            return Ok(Document::Refused(format!(
                                "check the fixed-key release signature: {why}"
                            )));
                        }
                        let mut chain = Chain::new(0);
                        chain
                            .add(Identity::new(&envelope, &signatures))
                            .expect("the first document is an anchor");
                        Ok(Document::Signed(Some(Box::new(chain.into_summary()?))))
                    },
                )
                .await;
        }
        let Ok(download) = self.download(HEAD_PATH, FileKind::Head).await else {
            return Document::Unanswered;
        };
        self.read_pinned_document(download, progress, move |Head { head, signatures }| {
            if head.release.get() != release {
                return Ok(Document::Unanswered);
            }
            if head.state_hash != held {
                return Ok(Document::Refused(format!(
                    "the signed head does not name the stored state hash of release {release}"
                )));
            }
            let keys = ReleaseKeys::from([(signatures.kid.clone(), public)]);
            Ok(match verify_head(&head, &signatures, &keys) {
                Ok(()) => Document::Signed(None),
                Err(why) => Document::Refused(format!("check the fixed-key head signature: {why}")),
            })
        })
        .await
    }

    /// Only a complete, parseable document can contradict a stored release.
    async fn read_pinned_document<T: DeserializeOwned>(
        &self,
        download: Download<'_>,
        progress: &Progress,
        check: impl FnOnce(T) -> Result<Document, String> + Send + 'static,
    ) -> Document {
        if download.status() != StatusCode::OK {
            return Document::Unanswered;
        }
        let Ok(bytes) = download.bytes(progress).await else {
            return Document::Unanswered;
        };
        self.worker
            .run("check the pinned release document", move || {
                check(step(
                    "read the signed document",
                    serde_json::from_slice(&bytes),
                )?)
            })
            .await
            .unwrap_or(Document::Unanswered)
    }
}
