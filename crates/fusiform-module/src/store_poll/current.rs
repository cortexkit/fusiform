use std::{collections::BTreeMap, sync::Arc};

use fusiform_release::{
    decode_curation, validate_plan_model_membership, CurationSet, State, Upstream,
};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    check_head, step, FileKind, Progress, SignedRelease, SignedSnapshot, StorePoller, Verified,
};

fn authoring_curation(raw: &serde_json::Value) -> Result<CurationSet, String> {
    let bytes = serde_json::to_vec(raw).expect("signed curation is JSON");
    step(
        "read signed curation for authoring",
        decode_curation(&bytes),
    )
    .map(|(set, _)| set)
}

fn authoring_plan_membership(set: &CurationSet, upstream: &Upstream) -> Result<(), String> {
    validate_plan_model_membership(&set.vendor_facts, |provider, model| {
        upstream
            .get(provider)
            .is_some_and(|row| row.models.contains_key(model))
    })
}

/// Verified upstream facts and curation at the signed head, without importing
/// historical rows into SQLite.
pub struct VerifiedStoreHead {
    pub release: u64,
    pub state: State,
    /// Original document JSON in the public snapshot or release carrying the set.
    pub vendor_documents: BTreeMap<String, Box<RawValue>>,
}

#[derive(Deserialize)]
struct Documents {
    vendor_facts: BTreeMap<String, Box<RawValue>>,
}

impl StorePoller {
    /// Read the signed head, anchored at its latest snapshot, without a local
    /// database. This is for authoring with pinned keys. It neither knows the keys
    /// of a signed key list nor the gaps that one permits.
    pub async fn read_verified_head(&self) -> Result<VerifiedStoreHead, String> {
        if self.key_list.is_some() {
            return Err("the signed head can be read for authoring only with pinned keys".into());
        }
        let progress: Progress = Arc::new(|_| {});
        let head = self.head(&progress).await?;
        let path = format!("v1/snapshots/{}", head.latest_snapshot);
        let bytes = self
            .download(&path, FileKind::Snapshot)
            .await?
            .bytes(&progress)
            .await?;
        let snapshot: SignedSnapshot = step(&path, serde_json::from_slice(&bytes))?;
        if snapshot.envelope.release != head.latest_snapshot {
            return Err(format!("{path}: envelope names a different release"));
        }

        #[derive(Deserialize)]
        struct SnapshotDocuments {
            state: SnapshotCuration,
        }
        #[derive(Deserialize)]
        struct SnapshotCuration {
            curation_set: Documents,
        }
        let raw: SnapshotDocuments = step(&path, serde_json::from_slice(&bytes))?;
        let mut documents = raw.state.curation_set.vendor_facts;
        drop(bytes);
        let signed_curation = snapshot.state.curation_set.clone();
        let mut current = Verified::from_snapshot(snapshot, &self.keys, &self.rules)?;
        let mut curation = authoring_curation(&signed_curation)?;

        // Release 1 is the one anchor whose full change is known without replaying history.
        if head.latest_snapshot == 1 {
            let release: SignedRelease = self
                .json("v1/releases/1", FileKind::Release, &progress)
                .await?;
            let first = Verified::first(release, &self.keys, &self.rules)?;
            if first.envelope != current.envelope {
                return Err("release 1 does not reproduce the snapshot envelope".into());
            }
            authoring_plan_membership(&curation, &first.upstream)?;
            current = first;
        }

        #[derive(Deserialize)]
        struct ReleaseDocuments {
            change: ChangedCuration,
        }
        #[derive(Deserialize)]
        struct ChangedCuration {
            curation_set: Documents,
        }
        for number in head.latest_snapshot + 1..=head.release.get() {
            let path = format!("v1/releases/{number}");
            let bytes = self
                .download(&path, FileKind::Release)
                .await?
                .bytes(&progress)
                .await?;
            let release: SignedRelease = step(&path, serde_json::from_slice(&bytes))?;
            if release.envelope.release != number {
                return Err(format!("{path}: wrong release number"));
            }
            current.advance(&release, &self.keys, &self.rules)?;
            if let Some(raw) = &release.change.curation_set {
                let next = authoring_curation(raw)?;
                if next.vendor_facts.get("plan-prices") != curation.vendor_facts.get("plan-prices")
                {
                    authoring_plan_membership(&next, &current.upstream)?;
                }
                curation = next;
                let raw: ReleaseDocuments = step(&path, serde_json::from_slice(&bytes))?;
                documents = raw.change.curation_set.vendor_facts;
            }
        }
        check_head(&current.envelope, &head)?;
        Ok(VerifiedStoreHead {
            release: head.release.get(),
            state: State {
                upstream: current.upstream,
                curation_set: curation,
            },
            vendor_documents: documents,
        })
    }
}
