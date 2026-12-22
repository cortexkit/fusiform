//! How a restarted module shows that the stored catalog is the one it proved.
//!
//! The quick way compares the rows with the record in the vault. Without a
//! matching record, the whole signed history is replayed, from the local copies
//! of the signed files when they are there, so that neither way needs a network.

use std::sync::Arc;

use cortexkit_trust::VerifiedKeyList;
use fusiform_store::{CatalogStore, StoreRelease, STORAGE_VERSION};

use super::{
    applied_proof::last,
    applied_record::{store_id, AppliedRecord, RecordKeeper, StartRecord, VaultRoute, PATIENCE},
    key_trust::TrustLink,
    model_keys::{signed_prefix, ModelPolicy},
    step, Identity, ModelKeys, PollError, Progress, StorePoller, StoredCatalog, Target,
};
use crate::signals::Signals;

/// What the record in the vault says about the stored rows.
enum Comparison {
    Match(fusiform_store::SignedFingerprint),
    /// The record is about something else, for an ordinary reason.
    Different(String),
    /// The record is about exactly these releases, and the rows are not theirs.
    Fault(String),
}

fn compare(
    store: &CatalogStore,
    record: &AppliedRecord,
    cursor: &StoreRelease,
    identities: &[Identity],
) -> Result<Comparison, String> {
    let id = step("read store id", store_id(store))?;
    let different = if record.store_id != id {
        "another copy of the database"
    } else if record.storage_version != STORAGE_VERSION {
        "a build that stores releases differently"
    } else if (record.release, &record.state_hash) != (cursor.release, &cursor.state_hash) {
        "another release"
    } else {
        ""
    };
    if !different.is_empty() {
        return Ok(Comparison::Different(different.into()));
    }
    let rows = step("read stored releases", store.store_releases())?;
    if rows.len() != identities.len()
        || rows
            .iter()
            .zip(identities)
            .any(|(row, signed)| !signed.matches(row))
    {
        return Ok(Comparison::Fault(
            "a stored release is not the one its signer signed".into(),
        ));
    }
    Ok(
        match step(
            "digest stored catalog",
            store.signed_fingerprint(record.signed_rows),
        )? {
            Err(reason) => Comparison::Fault(reason),
            Ok(found) if found.hex() != record.fingerprint => {
                Comparison::Fault("the signed rows changed since they were last proven".into())
            }
            Ok(found) => Comparison::Match(found),
        },
    )
}

impl StorePoller {
    /// Keep the record of the proven catalog in this vault. Without a key list
    /// there is nothing to record, and the vault is never called.
    pub fn use_vault(&mut self, vault: Arc<dyn VaultRoute>) {
        if self.key_list.is_some() {
            self.record = Some(RecordKeeper::new(vault, PATIENCE));
        }
    }

    #[cfg(test)]
    pub(super) fn use_vault_with_patience(
        &mut self,
        vault: Arc<dyn VaultRoute>,
        patience: std::time::Duration,
    ) {
        self.record = Some(RecordKeeper::new(vault, patience));
    }

    /// Prove the stored rows after a restart without waiting for the network.
    /// The caller has already judged their signers under `list`.
    pub(super) async fn prove_stored_catalog(
        &mut self,
        list: VerifiedKeyList,
        stored: &StoredCatalog,
        link: &TrustLink,
        signals: Option<&Arc<Signals>>,
        progress: &Progress,
    ) -> Result<(), PollError> {
        if self.recovery.is_some() || std::mem::replace(&mut self.start_checked, true) {
            return Ok(());
        }
        if !self.matches_record(&list, stored, signals).await
            && !self
                .matches_local_files(list, stored, link, progress)
                .await?
        {
            return Ok(());
        }
        if let Some(signals) = signals {
            signals.set_catalog_read_refusal(None);
        }
        Ok(())
    }

    /// The vault record that a restarted module finds, read once.
    pub(super) async fn start_record(&mut self) -> StartRecord {
        if let Some(known) = &self.start_record {
            return known.clone();
        }
        let loaded = match &mut self.record {
            Some(keeper) => keeper.load().await.unwrap_or_else(|why| {
                eprintln!("fusiform: vault record not available ({why}); running the full check");
                StartRecord::Unknown
            }),
            None => StartRecord::Unknown,
        };
        self.start_record = Some(loaded.clone());
        loaded
    }

    async fn matches_record(
        &mut self,
        list: &VerifiedKeyList,
        stored: &StoredCatalog,
        signals: Option<&Arc<Signals>>,
    ) -> bool {
        let StartRecord::Known(record) = self.start_record().await else {
            return false;
        };
        let Ok(keys) = ModelKeys::new(list.clone()) else {
            return false;
        };
        let Some(cursor) = stored.cursor.clone() else {
            return false;
        };
        let applied = cursor.release;
        let known = super::applied_proof::known_signers(&stored.identities, &keys, applied);
        // Refused releases are replaced, so there is nothing to compare.
        if last(&known) < applied
            || known
                .iter()
                .any(|known| known.unauthorized(&keys).is_some())
        {
            return false;
        }
        let known = Arc::new(known);
        let identities = Arc::clone(&known);
        let (compared, store) = (record.clone(), Arc::clone(&stored.store));
        let comparison = self
            .worker
            .run("compare the vault record", move || {
                compare(&store, &compared, &cursor, &identities)
            })
            .await
            .unwrap_or_else(Comparison::Different);
        match comparison {
            Comparison::Different(why) => {
                eprintln!("fusiform: the vault record describes {why}; running the full check");
                false
            }
            Comparison::Fault(why) => {
                let fault = format!("stored catalog differs from its vault record: {why}");
                eprintln!("fusiform: {fault}; running the full check");
                if let Some(signals) = signals {
                    signals.set_catalog_fault(Some(fault));
                }
                false
            }
            Comparison::Match(fingerprint) => {
                self.fingerprint = Some(fingerprint);
                self.verified_prefix = signed_prefix(known.iter());
                // The cutoff proofs held under this exact list when the record
                // was written. Another list still has to prove its own.
                if record.root_id == list.root().key_id
                    && record.list_sha256 == list.document_digest_hex()
                {
                    if let Some(policy) = ModelPolicy::already_proven(keys, &known) {
                        self.verified_list = Some(*list.document_digest());
                        self.model_policy = Some(Arc::new(policy));
                    }
                }
                self.applied_identities = Some(known);
                // A rebuild that failed only in its last step did replace the rows.
                if let Some(signals) = signals {
                    signals.set_catalog_fault(None);
                }
                true
            }
        }
    }

    async fn matches_local_files(
        &mut self,
        list: VerifiedKeyList,
        stored: &StoredCatalog,
        link: &TrustLink,
        progress: &Progress,
    ) -> Result<bool, PollError> {
        let applied = stored.applied();
        let archive = self.archive.clone();
        let snapshot = self
            .worker
            .run("find local signed snapshot", move || {
                Ok::<_, String>(archive.and_then(|archive| archive.newest_snapshot(applied)))
            })
            .await?;
        let Some(snapshot) = snapshot else {
            return Ok(false);
        };
        let result = async {
            let settled = self.settle_key_list(list, stored, link, progress).await?;
            self.check_and_apply(
                Target::Stored { snapshot },
                stored,
                Some(settled),
                link,
                progress,
            )
            .await
        }
        .await;
        match result {
            Ok(_) => Ok(true),
            Err(
                error @ (PollError::Withdrawn(_)
                | PollError::Damaged(_)
                | PollError::TwoVersions(_)
                | PollError::Recheck(_)
                | PollError::Restored(_)
                | PollError::NotRebuilt { .. }),
            ) => Err(error),
            Err(error) => {
                eprintln!(
                    "fusiform: could not check the catalog from local files: {}; downloading them",
                    String::from(error)
                );
                self.archive_trusted = false;
                Ok(false)
            }
        }
    }

    /// Record the catalog the store now holds. A failure costs only the quick
    /// check at the next start, so it is reported and tried again next time.
    pub(super) async fn save_record(&mut self, store: &Arc<CatalogStore>) {
        let (Some(keeper), Some(fingerprint), Some(policy)) =
            (&mut self.record, &self.fingerprint, &self.model_policy)
        else {
            return;
        };
        let list = policy.list();
        let (fingerprint, rows) = (fingerprint.hex(), fingerprint.rows());
        let store = Arc::clone(store);
        let described = self
            .worker
            .run("describe stored catalog", move || {
                let id = step("read store id", store_id(&store))?;
                let cursor = step("read store cursor", store.latest_store_release())?;
                Ok::<_, String>((id, cursor.ok_or("no stored release")?))
            })
            .await;
        let saved = match described {
            Ok((store_id, cursor)) => {
                let record = AppliedRecord {
                    format: AppliedRecord::format(),
                    store_id,
                    root_id: list.root().key_id.clone(),
                    list_seq: list.seq(),
                    list_sha256: list.document_digest_hex().into(),
                    release: cursor.release,
                    state_hash: cursor.state_hash,
                    storage_version: STORAGE_VERSION,
                    fingerprint,
                    signed_rows: rows,
                };
                let saved = keeper.save(&record).await;
                self.start_record = Some(StartRecord::Known(record));
                saved
            }
            Err(error) => Err(error),
        };
        if let Err(error) = saved {
            eprintln!("fusiform: could not save the vault record of the catalog: {error}");
        }
    }
}
