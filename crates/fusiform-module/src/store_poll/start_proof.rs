//! How a restarted module shows that the stored catalog is the one it proved.
//!
//! The quick way compares the rows with the record in the vault. Without a
//! matching record, the whole signed history is replayed, from the local copies
//! of the signed files when they are there, so that neither way needs a network.

use std::sync::Arc;

use fusiform_store::{CatalogStore, SignedFingerprint, SignedRows, StoreRelease, STORAGE_VERSION};

use super::{
    applied_proof::{Approval, Bound, Floor, Proof},
    applied_record::{store_id, AppliedRecord, RecordKeeper, StartRecord, VaultRoute, PATIENCE},
    key_trust::TrustLink,
    local_record::{last, LocalRecord},
    step, Identity, ModelKeys, PollError, Progress, StorePoller, StoredCatalog, Target,
};

/// What the record in the vault says about the stored rows.
enum Comparison {
    Match(Box<Proof>),
    /// The record is about something else, for an ordinary reason.
    Different(String),
    /// The record is about exactly these releases, and the rows are not theirs.
    Fault(String),
}

/// What this computer had, before a full check of what it stores now.
pub(super) struct Known {
    /// The release that the check has to contain.
    pub(super) bound: Bound,
    /// The releases that were in use here, as far as their signers are known.
    pub(super) releases: Vec<Identity>,
    /// The key list still permits all that was last reported verified.
    pub(super) whole: bool,
    /// It refuses some of it.
    pub(super) refused: bool,
}

/// Whether the stored rows are those of these releases and have this digest.
pub(super) fn same_rows(
    store: &CatalogStore,
    releases: &[Identity],
    rows: SignedRows,
    fingerprint: &str,
) -> Result<Result<SignedFingerprint, String>, String> {
    let stored = step("read stored releases", store.store_releases())?;
    if stored.len() != releases.len()
        || !std::iter::zip(&stored, releases).all(|(row, signed)| signed.matches(row))
    {
        return Ok(Err(
            "a stored release is not the one its signer signed".into()
        ));
    }
    let found = step("digest stored catalog", store.signed_fingerprint(rows))?;
    Ok(found.and_then(|found| {
        if found.hex() == fingerprint {
            Ok(found)
        } else {
            Err("the signed rows changed since they were last proven".into())
        }
    }))
}

/// `known` holds only releases with a trustworthy signature, up to the stored one.
fn compare(
    store: &CatalogStore,
    record: &AppliedRecord,
    cursor: &StoreRelease,
    known: LocalRecord,
) -> Result<Comparison, String> {
    let id = step("read store id", store_id(store))?;
    let different = if record.store_id != id {
        "another copy of the database"
    } else if record.storage_version != STORAGE_VERSION {
        "a build that stores releases differently"
    } else if record.floor.release != cursor.release {
        "another release"
    } else {
        ""
    };
    if !different.is_empty() {
        return Ok(Comparison::Different(different.into()));
    }
    let same = same_rows(
        store,
        &known.releases,
        record.signed_rows,
        &record.fingerprint,
    )?;
    Ok(match same {
        Err(why) => Comparison::Fault(why),
        Ok(fingerprint) => {
            // After a crash before a commit, the local record can name other
            // documents than the rows hold, even with equal hashes in the rows.
            let proof = Proof::new(&known, fingerprint);
            if proof.matches(&record.floor) {
                Comparison::Match(Box::new(proof))
            } else {
                Comparison::Different("other documents than the local record".into())
            }
        }
    })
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

    /// The vault record that a restarted module finds, read once. An installation
    /// that holds nothing yet does not wait for the vault. It asks again later.
    pub(super) async fn start_record(&mut self, stored: &StoredCatalog) -> StartRecord {
        if let Some(known) = &self.start_record {
            return known.clone();
        }
        let loaded = match &mut self.record {
            Some(keeper) => keeper
                .load(stored.applied() > 0)
                .await
                .unwrap_or_else(|why| {
                    eprintln!(
                        "fusiform: vault record not available ({why}); running the full check"
                    );
                    StartRecord::Unknown
                }),
            None => StartRecord::Unknown,
        };
        if stored.applied() > 0 || !matches!(loaded, StartRecord::Unknown) {
            self.start_record = Some(loaded.clone());
        }
        loaded
    }

    /// What this computer reported verified under this root, by the vault and by
    /// the trust record. One of them can be missing or restored.
    async fn floors(&mut self, stored: &StoredCatalog, link: &TrustLink) -> Vec<Floor> {
        let root = self.key_list.as_ref().map(|reader| reader.local());
        let root = root.map_or_else(String::new, |list| list.root_id().to_owned());
        let record = self.start_record(stored).await;
        let vault = record.known().filter(|record| record.root_id == root);
        let vault = vault.map(|record| record.floor.clone());
        vault.into_iter().chain(link.floor()).collect()
    }

    /// What a full check is measured by. Of several recorded releases, the highest
    /// one binds that the key list permits.
    pub(super) async fn bound(
        &mut self,
        stored: &StoredCatalog,
        link: &TrustLink,
    ) -> Option<Known> {
        let floors = self.floors(stored, link).await;
        let policy = self.model_policy.as_ref()?;
        let known = self
            .local
            .lock()
            .known()
            .known_through(policy.keys(), u64::MAX);
        let applied = stored.applied();
        let in_use = |through: u64| {
            let count = known.partition_point(|known| known.envelope.release <= through);
            &known[..count]
        };
        let mut bound = Bound::stored(policy, in_use(applied));
        let mut used = applied;
        let (mut whole, mut refused) = (false, false);
        for floor in floors {
            let candidate = Bound::recorded(policy, &floor, &known);
            if !candidate.is_unnamed() {
                used = used.max(candidate.release);
            }
            whole |= candidate.release == floor.release;
            refused |= candidate.release < floor.release;
            if candidate.release > bound.release {
                bound = candidate;
            }
        }
        Some(Known {
            bound,
            releases: in_use(used).to_vec(),
            whole,
            refused,
        })
    }

    /// Prove the stored rows with the vault record.
    pub(super) async fn prove_by_record(&mut self, keys: &Arc<ModelKeys>, stored: &StoredCatalog) {
        let StartRecord::Known(record) = self.start_record(stored).await else {
            return;
        };
        let Some(cursor) = stored.cursor.clone() else {
            return;
        };
        let (keys, local) = (Arc::clone(keys), self.local.clone());
        let store = Arc::clone(&stored.store);
        let comparison = self
            .worker
            .run("compare the vault record", move || {
                let mut known = local.lock().known().clone();
                let releases = known.known_through(&keys, cursor.release);
                if last(&releases) < cursor.release {
                    return Ok(Comparison::Different(
                        "releases of an unknown signer".into(),
                    ));
                }
                known.releases = Arc::new(releases);
                if !record.floor.proves(&known.cutoffs) {
                    // The rows can still match. Only the cutoffs need a proof.
                    known.cutoffs = Vec::new();
                }
                compare(&store, &record, &cursor, known)
            })
            .await
            .unwrap_or_else(Comparison::Different);
        match comparison {
            Comparison::Different(why) => {
                eprintln!("fusiform: the vault record describes {why}; running the full check");
            }
            Comparison::Fault(why) => {
                let fault = format!("stored catalog differs from its vault record: {why}");
                eprintln!("fusiform: {fault}; running the full check");
                self.fault = Some(fault);
            }
            Comparison::Match(proof) => {
                self.proof = Some(*proof);
                // A rebuild that failed only in its last step did replace the rows.
                self.fault = None;
            }
        }
    }

    /// Prove the stored rows from the local copies of the signed files. They have
    /// to reach what this computer had, also if the database is an older one.
    pub(super) async fn prove_by_files(
        &mut self,
        stored: &StoredCatalog,
        link: &TrustLink,
        progress: &Progress,
    ) -> Result<(), PollError> {
        let Some(Known { bound, .. }) = self.bound(stored, link).await else {
            return Ok(());
        };
        let release = match bound.release {
            0 => stored.applied(),
            release => release,
        };
        if release == 0 {
            return Ok(());
        }
        let policy = self.model_policy.as_ref();
        let approved = policy.map_or(0, |policy| policy.approved_through());
        let archive = self.archive.clone();
        let target = if approved >= release {
            // The files that prove the cutoff are here, and they reach far enough.
            Some(Target::Approved { snapshot: approved })
        } else {
            self.worker
                .run("find local signed snapshot", move || {
                    Ok::<_, String>(archive.and_then(|archive| archive.newest_snapshot(release)))
                })
                .await?
                .map(|snapshot| Target::Stored { snapshot, release })
        };
        let checked = match target {
            Some(target) => self.check_and_apply(target, stored, link, progress).await,
            None => Err("there is no complete local copy".to_owned().into()),
        };
        match checked {
            Ok(_) => Ok(()),
            // These say what is wrong with the catalog, and not with the copies.
            Err(
                error @ (PollError::Withdrawn(_)
                | PollError::TwoVersions(_)
                | PollError::Recheck(_)
                | PollError::Restored(_)
                | PollError::Undecided(_)
                | PollError::Waiting { .. }),
            ) => Err(error),
            Err(error) => {
                eprintln!(
                    "fusiform: could not check the catalog from local files: {}; downloading them",
                    String::from(error)
                );
                self.archive_trusted = false;
                // Tried again later, because the network can stay away.
                self.retry.failed((self.machine.now)(), None);
                if matches!(self.start_record, Some(StartRecord::Unknown)) {
                    self.start_record = None;
                    self.record_compared = false;
                }
                Ok(())
            }
        }
    }

    /// Record the catalog the store now holds. A failure costs only the quick
    /// check at the next start, so it is reported and tried again next time.
    pub(super) async fn save_record(&mut self, store: &Arc<CatalogStore>, approval: Approval) {
        let (Some(keeper), Some(proof)) = (&mut self.record, &self.proof) else {
            return;
        };
        let store = Arc::clone(store);
        let id = self
            .worker
            .run("read store id", move || {
                step("read store id", store_id(&store))
            })
            .await;
        let saved = match id {
            Ok(store_id) => {
                let record = AppliedRecord {
                    format: AppliedRecord::format(),
                    store_id,
                    root_id: approval.root_id,
                    list_seq: approval.list_seq,
                    list_sha256: approval.list_sha256,
                    floor: approval.floor,
                    storage_version: STORAGE_VERSION,
                    fingerprint: proof.fingerprint.hex(),
                    signed_rows: proof.fingerprint.rows(),
                };
                let saved = keeper.save(&record).await;
                self.start_record = Some(StartRecord::Known(Box::new(record)));
                saved
            }
            Err(error) => Err(error),
        };
        if let Err(error) = saved {
            eprintln!("fusiform: could not save the vault record of the catalog: {error}");
        }
    }
}
