//! The poll under a signing key list.
//!
//! The vault record says which signed releases the stored rows were proven to be.
//! At a start the module compares the rows with it, judges those releases under the
//! newest key list it knows, and serves them without a network. Whenever anything
//! does not fit, it installs the published catalog again, like a new computer.
//!
//! Two questions are kept apart: whether the stored catalog may be read now
//! ([`Fleet::reads`]), and whether an installation is due ([`Fleet::install_due`]).

use std::{sync::Arc, time::Duration};

use cortexkit_trust::{TrustRoot, VerifiedKeyList};
use fusiform_release::{verify_envelope, HeadBody, ReleaseEnvelope, Signatures};
use fusiform_store::{utc_minute, CatalogStore, SignedFingerprint, STORAGE_VERSION};
use reqwest::Url;
use tokio::{runtime::Handle, sync::Mutex};

use super::{
    bound::{acceptable, judge, Blocked, Chain, Conflict, Entry, Identity, Verdict},
    check_head,
    daemon_list::{DaemonLists, KeyListRoute},
    install::{needed_room, Commit, Machine, Schedule, Spool},
    key_list::{Lists, Reader, Taken},
    model_keys::ModelKeys,
    step,
    vault::{Record, Vault, VaultRoute},
    FileKind, PollError, Progress, Replay, ReplayError, StorePoller, StoredCatalog, HEAD_PATH,
};
use crate::{catalog_trust::TrustManager, signals::Signals};

/// All modules start together, so the vault may need a moment.
const VAULT_RETRY: Duration = Duration::from_secs(1);
/// With more releases than this, a new installation costs less.
const UPDATE_LIMIT: usize = 500;

/// The stored rows are those of the entry.
#[derive(Clone)]
struct Proof {
    entry: Entry,
    fingerprint: SignedFingerprint,
}

/// Why there is no proof of the stored rows.
struct Misfit {
    reason: String,
    /// Something changed the rows. Every other reason is an ordinary one.
    fault: bool,
}

pub(super) struct Fleet {
    reader: Reader,
    lists: Lists,
    /// The saved lists were read.
    loaded: bool,
    /// The daemon or the model store gave the newest list to this process.
    fetched: bool,
    daemon: Option<DaemonLists>,
    vault: Option<Arc<Mutex<Vault>>>,
    /// `None` until the vault answered.
    record: Option<Option<Record>>,
    signals: Option<Arc<Signals>>,
    /// The key list in force, or why there is none.
    keys: Result<Arc<ModelKeys>, String>,
    proof: Option<Proof>,
    misfit: Option<Misfit>,
    verdict: Verdict,
    conflict: Option<Box<Conflict>>,
    /// The model store answered the last poll.
    answered: bool,
    pub(super) schedule: Schedule,
    pub(super) machine: Machine,
    /// Why the last installation failed, and when the next one is due.
    waiting: Option<String>,
    /// What an installation put right.
    repaired: Option<String>,
    /// A new key list arrived during an installation.
    again: bool,
    pub(super) update_limit: usize,
    #[cfg(test)]
    pub(super) installations: usize,
}

impl Fleet {
    pub(super) fn new(
        url: &Url,
        root: TrustRoot,
        bundled: Option<Vec<u8>>,
    ) -> Result<Self, String> {
        Ok(Self {
            reader: Reader::new(url)?,
            lists: Lists::new(root, bundled),
            loaded: false,
            fetched: false,
            daemon: None,
            vault: None,
            record: None,
            signals: None,
            keys: Err("waiting for a signing key list".into()),
            proof: None,
            misfit: None,
            verdict: Verdict::Permitted,
            conflict: None,
            answered: false,
            schedule: Schedule::default(),
            machine: Machine::default(),
            waiting: None,
            repaired: None,
            again: false,
            update_limit: UPDATE_LIMIT,
            #[cfg(test)]
            installations: 0,
        })
    }

    pub(super) fn keys_in_force(&self) -> Result<Arc<ModelKeys>, String> {
        self.keys.clone()
    }

    fn record(&self) -> Option<&Record> {
        self.record.as_ref()?.as_ref()
    }

    fn bound(&self) -> Option<&Entry> {
        self.record()?.bound()
    }

    /// Whether the stored catalog may be read, or why not.
    fn reads(&self) -> Result<(), String> {
        if self.record.is_none() {
            return Err("waiting for the vault, which knows what the stored catalog was".into());
        }
        self.keys.as_ref().map_err(Clone::clone)?;
        if let Some(why) = self.verdict.withdrawal() {
            return Err(why.into());
        }
        if let Some(conflict) = &self.conflict {
            return Err(conflict.reason.clone());
        }
        if self.proof.is_none() {
            return Err(self.misfit.as_ref().map_or_else(
                || "waiting for proof of the stored catalog".into(),
                |misfit| misfit.reason.clone(),
            ));
        }
        Ok(())
    }

    /// Why the published catalog has to be installed anew, if it has to. The stored
    /// one can go on serving meanwhile.
    fn install_due(&self, stored: &StoredCatalog, revision: u32) -> Option<String> {
        if self.proof.is_none() {
            let misfit = self.misfit.as_ref();
            return Some(misfit.map_or_else(String::new, |misfit| misfit.reason.clone()));
        }
        match &self.verdict {
            Verdict::Permitted => {}
            Verdict::Unchecked(why)
            | Verdict::Suspect(why)
            | Verdict::Refused(why)
            | Verdict::Closed(why) => return Some(why.clone()),
        }
        if let Some(conflict) = &self.conflict {
            return Some(conflict.reason.clone());
        }
        let skips = stored.skips.as_ref();
        if skips.is_some_and(|skips| skips.reader_revision != revision) {
            return Some("this build reads more of the signed curation".into());
        }
        None
    }

    fn take(&mut self, envelope: &[u8]) -> Result<Taken, String> {
        let taken = self.lists.take(envelope)?;
        self.fetched |= taken == Taken::Newest;
        Ok(taken)
    }

    /// The newest list, if it may be put in force. A list below one that this
    /// computer already used is never judged, because it cannot know the newer keys.
    fn choose(&self, trust: &TrustManager) -> Result<VerifiedKeyList, String> {
        let root = self.lists.root_id();
        let (missing, needs_fetch) = trust.needed_list();
        let saved = trust.keys();
        let saved = if saved.root_id == root {
            saved.list_seq
        } else {
            0
        };
        let vault = self.record().filter(|record| record.root_id == root);
        let floor = missing.max(saved);
        let floor = floor.max(vault.map_or(0, |record| record.list_seq));
        let list = self.lists.newest().filter(|list| list.seq() >= floor);
        let Some(list) = list else {
            return Err(match floor {
                0 => "waiting for a signing key list".into(),
                floor => format!(
                    "waiting for signing key list {floor} or a newer one, because this computer already used that one"
                ),
            });
        };
        if needs_fetch && !self.fetched {
            return Err("the last change of the catalog trust file was interrupted; waiting for a signing key list".into());
        }
        let other = vault.filter(|record| {
            record.list_seq == list.seq() && record.list_sha256 != list.document_digest_hex()
        });
        match other {
            Some(record) => Err(format!(
                "two signed key lists have sequence {}, {} here and {} in the vault record; waiting for the next one",
                list.seq(),
                list.document_digest_hex(),
                record.list_sha256
            )),
            None => Ok(list.clone()),
        }
    }
}

/// Why an installation did not end.
enum Failure {
    /// The key list changed meanwhile.
    List,
    Versions(Box<Conflict>),
    Other {
        reason: String,
        needs: Option<u64>,
    },
}

impl From<String> for Failure {
    fn from(reason: String) -> Self {
        Self::Other {
            reason,
            needs: None,
        }
    }
}

impl From<ReplayError> for Failure {
    fn from(error: ReplayError) -> Self {
        String::from(error).into()
    }
}

impl StorePoller {
    /// Who signs the key lists, if this source uses them.
    pub fn trust_root(&self) -> Option<String> {
        let fleet = self.fleet.as_ref()?;
        Some(fleet.lists.root_id().to_owned())
    }

    /// Keep the record of the proven catalog in this vault. Without a key list
    /// there is nothing to record, and the vault is never called.
    pub fn use_vault(&mut self, route: Arc<dyn VaultRoute>) {
        if let Some(fleet) = &mut self.fleet {
            fleet.vault = Some(Arc::new(Mutex::new(Vault::new(route))));
        }
    }

    /// Also read the key list from the daemon. Without a key list configured
    /// the daemon is never asked.
    pub fn use_daemon_lists(&mut self, route: Arc<dyn KeyListRoute>) {
        if let Some(fleet) = &mut self.fleet {
            fleet.daemon = Some(DaemonLists::new(route));
        }
    }

    /// Keep persisted rows behind the read gate until they are proven.
    pub fn block_unproven_start(&self, signals: &Signals, release: u64) {
        if self.fleet.is_some() {
            signals.set_catalog_read_refusal(Some(format!(
                "applied release {release}: waiting for proof of the stored catalog"
            )));
        }
    }

    pub(super) fn use_signals(&mut self, signals: &Arc<Signals>) {
        if let Some(fleet) = &mut self.fleet {
            fleet.signals = Some(Arc::clone(signals));
        }
    }

    /// Ends when the next poll should not wait for its time.
    pub(super) async fn wakes_early(&self, signals: &Signals) {
        match &self.fleet {
            Some(fleet) if fleet.record.is_none() => tokio::time::sleep(VAULT_RETRY).await,
            // The daemon may have learned of a withdrawal meanwhile.
            Some(fleet) if fleet.daemon.is_some() => signals.daemon_reconnected().await,
            _ => std::future::pending().await,
        }
    }

    fn fleet(&mut self) -> &mut Fleet {
        self.fleet.as_mut().expect("a poll under a key list")
    }

    fn fleet_ref(&self) -> &Fleet {
        self.fleet.as_ref().expect("a poll under a key list")
    }

    fn signals(&self) -> Arc<Signals> {
        let signals = &self.fleet_ref().signals;
        Arc::clone(signals.as_ref().expect("set when the poll began"))
    }

    pub(super) async fn poll_fleet(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        self.start_trust(store).await?;
        let mut result = self.poll_once(store, progress).await;
        if std::mem::take(&mut self.fleet().again) {
            result = self.poll_once(store, progress).await;
        }
        if result.is_ok() {
            // Nothing is due any more, also if no installation ended.
            self.fleet().waiting = None;
        }
        self.report();
        result
    }

    /// Tooling polls without the signals of a running module.
    async fn start_trust(&mut self, store: &Arc<CatalogStore>) -> Result<(), PollError> {
        let root = self.trust_root();
        let url = self.url.to_string();
        let fleet = self.fleet();
        let own = fleet.signals.is_none();
        let signals = fleet
            .signals
            .get_or_insert_with(|| Arc::new(Signals::for_store(url)));
        let (signals, store) = (Arc::clone(signals), Arc::clone(store));
        self.worker
            .run("start catalog trust", move || {
                let (trust, now) = (&signals.catalog_trust, crate::route::now_ms());
                let started = if own {
                    let file = store.path().with_file_name("catalog-trust.json");
                    trust.start(file, root, &store, now)
                } else {
                    trust.ensure_started(&store, now)
                };
                // Files that cannot be written are tried again. Here only the state
                // that they had counts.
                match started {
                    Err(error) if !trust.is_started() => step("catalog trust", Err(error)),
                    _ => Ok(()),
                }
            })
            .await
            .map_err(PollError::Trust)
    }

    /// A trust file that cannot be written is a fault, and is tried again each
    /// minute. What was decided holds all the same.
    async fn change_trust(
        &self,
        store: &Arc<CatalogStore>,
        change: impl FnOnce(&TrustManager, &CatalogStore) -> std::io::Result<()> + Send + 'static,
    ) {
        let (store, signals) = (Arc::clone(store), self.signals());
        let trust = Arc::clone(&signals);
        let changed = self.worker.run("update catalog trust", move || {
            change(&signals.catalog_trust, &store).map_err(|error| error.to_string())
        });
        let changed = changed.await.map_err(std::io::Error::other);
        trust.catalog_trust.record_result(changed);
    }

    /// Open or close the catalog for reads, and say what is wrong with it.
    fn report(&self) {
        let (fleet, signals) = (self.fleet_ref(), self.signals());
        let reads = fleet.reads();
        let conflict = fleet.conflict.as_ref().map(|found| found.reason.clone());
        let misfit = fleet.misfit.as_ref().filter(|misfit| misfit.fault);
        let fault = conflict
            .or_else(|| fleet.waiting.clone())
            .or_else(|| fleet.keys.as_ref().err().cloned())
            .or_else(|| misfit.map(|misfit| misfit.reason.clone()))
            .or_else(|| fleet.repaired.clone());
        signals.set_catalog_read_refusal(reads.err());
        signals.set_catalog_fault(fault);
    }

    async fn poll_once(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        self.read_vault().await?;
        let signals = self.signals();
        let fleet = self.fleet();
        if !fleet.loaded {
            let saved = signals.catalog_trust.keys();
            fleet.lists.load(&saved);
            fleet.conflict = signals.catalog_trust.conflict();
            fleet.loaded = true;
            let newer = fleet.record().is_some_and(|record| {
                record.root_id == fleet.lists.root_id()
                    && (record.root_id != saved.root_id || record.list_seq > saved.list_seq)
            });
            if newer {
                self.change_trust(store, |trust, store| trust.outdated(store))
                    .await;
            }
        }
        let fleet = self.fleet();
        if fleet.proof.is_none() && fleet.misfit.is_none() {
            self.prove(store).await;
        }
        // What is on this computer decides first. It must not wait for anybody.
        self.enforce(store).await;
        self.report();
        // The daemon's list comes next: a withdrawal must stop reads even if the
        // model store does not answer, or still serves the older list.
        let vouched = self.ask_daemon(false).await;
        self.enforce(store).await;
        self.report();
        let fleet = self.fleet.as_mut().expect("a poll under a key list");
        let fetched = fleet.reader.fetch(&mut fleet.lists, &self.worker, progress);
        let fetched = fetched.await.map_err(|error| {
            fleet.answered = false;
            PollError::Trust(error)
        })?;
        fleet.fetched |= fetched == Taken::Newest;
        self.enforce(store).await;
        self.report();
        // Without the newest list from the model store, nothing new is taken on. It
        // may lag behind the daemon.
        match fetched {
            Taken::Older if !vouched => {
                return Err(PollError::Trust(
                    "the model store sent an older signing key list than the one in use".into(),
                ))
            }
            Taken::Contradicts(why) => return Err(PollError::Trust(why)),
            _ => {}
        }
        let fleet = self.fleet();
        if let Some(why) = fleet.lists.contradiction() {
            return Err(PollError::Trust(why));
        }
        let keys = fleet.keys_in_force().map_err(PollError::Trust)?;
        keys.take_unknown_signer();
        let result = self.follow(store, progress).await;
        if result.is_ok() || !keys.take_unknown_signer() {
            return result;
        }
        // A key that neither source has listed yet may just have been added.
        self.ask_daemon(true).await;
        self.enforce(store).await;
        let newer = self.fleet_ref().keys_in_force();
        if newer.is_ok_and(|newer| newer.sequence() > keys.sequence()) {
            return self.follow(store, progress).await;
        }
        result
    }

    /// A running module goes on while the vault restarts. Only a start needs it.
    async fn read_vault(&mut self) -> Result<(), PollError> {
        let fleet = self.fleet();
        let Some(vault) = fleet.vault.clone() else {
            return Err(PollError::Trust("there is no vault to ask".into()));
        };
        let mut vault = vault.lock().await;
        if vault.is_read() {
            return Ok(());
        }
        match vault.load().await {
            Ok(record) => {
                if fleet.record.as_ref() != Some(&record) {
                    fleet.record = Some(record);
                    fleet.proof = None;
                    fleet.misfit = None;
                }
                Ok(())
            }
            Err(_) if fleet.record.is_some() => Ok(()),
            Err(why) => {
                self.report();
                Err(PollError::Trust(format!(
                    "the stored catalog cannot be checked without the vault: {why}"
                )))
            }
        }
    }

    /// Compare the stored rows with what the vault says they are.
    async fn prove(&mut self, store: &Arc<CatalogStore>) {
        let record = self.fleet_ref().record.clone().flatten();
        let store = Arc::clone(store);
        let found = self.worker.run("check the stored catalog", move || {
            let ordinary = |reason: &str| Misfit {
                reason: reason.into(),
                fault: false,
            };
            let Some(cursor) = step("read store cursor", store.latest_store_release())? else {
                return Ok(Err(ordinary("no catalog is installed yet")));
            };
            let Some(record) = record.filter(|record| record.bound().is_some()) else {
                return Ok(Err(ordinary(
                    "the stored catalog was not checked against its signed releases yet",
                )));
            };
            let mut why = format!("release {} is stored", cursor.release);
            for (entry, usable) in record.entries() {
                if entry.storage_version != STORAGE_VERSION {
                    return Ok(Err(ordinary(
                        "another build stored the catalog in another form",
                    )));
                }
                if entry.chain.release() != cursor.release {
                    continue;
                }
                match step(
                    "digest stored catalog",
                    store.signed_fingerprint(entry.rows),
                )? {
                    Ok(fingerprint) if fingerprint.hex() == entry.fingerprint => {
                        if !usable {
                            return Ok(Err(ordinary(
                                "the installation of the approved catalog did not end",
                            )));
                        }
                        let entry = entry.clone();
                        return Ok(Ok(Proof { entry, fingerprint }));
                    }
                    Ok(_) => why = "its rows were changed".into(),
                    Err(row) => why = row,
                }
            }
            Ok(Err(Misfit {
                reason: format!("the stored catalog is not the one recorded in the vault: {why}"),
                fault: true,
            }))
        });
        let found = found.await.unwrap_or_else(|error: String| {
            Err(Misfit {
                reason: format!("the stored catalog cannot be read: {error}"),
                fault: true,
            })
        });
        let fleet = self.fleet();
        (fleet.proof, fleet.misfit) = match found {
            Ok(proof) => (Some(proof), None),
            Err(misfit) => (None, Some(misfit)),
        };
    }

    /// Ask the daemon for its list. Returns whether it gave the newest one known.
    async fn ask_daemon(&mut self, refresh: bool) -> bool {
        let fleet = self.fleet();
        let Some(daemon) = &mut fleet.daemon else {
            return false;
        };
        let Some(envelope) = daemon.ask(refresh).await else {
            return false;
        };
        match fleet.take(envelope.as_bytes()) {
            Ok(taken) => taken == Taken::Newest,
            Err(why) => {
                eprintln!("fusiform: the daemon's signing key list: {why}");
                false
            }
        }
    }

    /// Put the newest list in force, judge the catalog under it, and publish the
    /// result.
    async fn enforce(&mut self, store: &Arc<CatalogStore>) {
        let signals = self.signals();
        let fleet = self.fleet();
        let list = match fleet.choose(&signals.catalog_trust) {
            Ok(list) => list,
            Err(why) => {
                let missing = fleet.lists.newest().is_some() || fleet.record().is_some();
                fleet.keys = Err(why.clone());
                if missing {
                    self.change_trust(store, |trust, store| trust.unknown(store, why))
                        .await;
                }
                return;
            }
        };
        let same = |keys: &Arc<ModelKeys>| keys.list().document_digest() == list.document_digest();
        let keys = match fleet.keys.as_ref().ok().filter(|keys| same(keys)) {
            Some(keys) => Arc::clone(keys),
            None => match ModelKeys::new(list.clone()) {
                Ok(keys) => Arc::new(keys),
                Err(why) => {
                    fleet.keys = Err(why);
                    return;
                }
            },
        };
        fleet.keys = Ok(Arc::clone(&keys));
        let held = fleet.proof.as_ref().map(|proof| &proof.entry);
        let held = held.or_else(|| fleet.bound());
        let verdict = held.map_or(Verdict::Permitted, |entry| judge(&entry.chain, &keys));
        fleet.verdict = verdict.clone();
        let settled = fleet
            .conflict
            .take_if(|found| !found.counts(&keys))
            .is_some();
        let saved = fleet.lists.state();
        let withdrawal = verdict.withdrawal().map(str::to_owned);
        let pending = !matches!(verdict, Verdict::Closed(_));
        self.change_trust(store, move |trust, store| {
            match withdrawal {
                Some(why) => trust.withdraw(store, saved, &why, pending)?,
                None => trust.save_keys(store, saved)?,
            }
            if settled {
                trust.save_conflict(store, None)?;
            }
            Ok(())
        })
        .await;
        self.record_list(&list).await;
        if self.fleet_ref().reads().is_ok() {
            let unchecked = matches!(verdict, Verdict::Unchecked(_));
            let seq = list.seq();
            self.change_trust(store, move |trust, store| {
                trust.verified(store, seq, unchecked)
            })
            .await;
        }
    }

    /// The vault remembers the newest list too. If it does not answer, the next poll
    /// tries again.
    async fn record_list(&mut self, list: &VerifiedKeyList) {
        let fleet = self.fleet();
        let Some((record, vault)) = fleet.record().zip(fleet.vault.clone()) else {
            return;
        };
        let new = Record {
            applied: record.applied.clone(),
            next: record.next.clone(),
            replaced: record.replaced.clone(),
            ..Record::new(list)
        };
        if new != *record && vault.lock().await.save(&new).await.is_ok() {
            fleet.record = Some(Some(new));
        }
    }

    async fn set_conflict(&mut self, store: &Arc<CatalogStore>, conflict: Box<Conflict>) {
        self.fleet().conflict = Some(conflict.clone());
        self.change_trust(store, |trust, store| {
            trust.save_conflict(store, Some(conflict))
        })
        .await;
        self.report();
    }

    /// Bring the stored catalog to the published head.
    async fn follow(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        if let Verdict::Closed(why) = &self.fleet_ref().verdict {
            return Err(PollError::Trust(why.clone()));
        }
        let head = self.head(progress).await;
        let fleet = self.fleet();
        let answered = std::mem::replace(&mut fleet.answered, head.is_ok());
        let head = head?;
        if !answered {
            // Earlier failures were about a store that did not answer. Try again now.
            fleet.schedule = Schedule::default();
        }
        self.compare_head(store, &head, progress).await?;
        let stored = self.read_stored(store).await?;
        let persisted = self.persisted_report(&stored)?;
        let revision = self.rules.revision();
        let fleet = self.fleet();
        if let Some(conflict) = &fleet.conflict {
            if !conflict.covered_by(head.latest_snapshot) {
                return Err(PollError::Trust(conflict.reason.clone()));
            }
        }
        let release = head.release.get();
        let bound = fleet.bound().map_or(0, |bound| bound.chain.release());
        if release < bound && !matches!(fleet.verdict, Verdict::Refused(_)) {
            return Err(PollError::Store(format!(
                "{HEAD_PATH}: store head moved backwards: it names release {release}, and this computer already used release {bound}"
            )));
        }
        if let Some(why) = fleet.install_due(&stored, revision) {
            return self.install(&stored, &head, &why, progress).await;
        }
        if release == stored.applied() {
            self.last_skips = persisted;
            return Ok(release);
        }
        if self.update(&stored, &head, progress).await? {
            return Ok(release);
        }
        let why = "single releases do not lead to the published head";
        self.install(&stored, &head, why, progress).await
    }

    /// The signed head can name other values for the applied release. Fetch that
    /// release: only another document, signed by a permitted key, is a second
    /// version.
    async fn compare_head(
        &mut self,
        store: &Arc<CatalogStore>,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<(), PollError> {
        #[derive(serde::Deserialize)]
        struct Signed {
            envelope: ReleaseEnvelope,
            signatures: Signatures,
        }
        let fleet = self.fleet_ref();
        let Some(proof) = fleet.proof.as_ref().filter(|_| fleet.conflict.is_none()) else {
            return Ok(());
        };
        let applied = proof.entry.chain.last.clone();
        let number = applied.envelope.release;
        if number != head.release.get() || check_head(&applied.envelope, head).is_ok() {
            return Ok(());
        }
        let path = format!("v1/releases/{number}");
        let published: Signed = self.json(&path, FileKind::Release, progress).await?;
        check_head(&published.envelope, head)?;
        let keys = self.policy()?;
        let keys = keys.release(&published.signatures.kid, number)?;
        step(
            &path,
            verify_envelope(&published.envelope, &published.signatures, &keys),
        )?;
        let published = Identity::new(&published.envelope, &published.signatures);
        let conflict = Conflict::new(applied, published);
        if !conflict.counts(&*self.fleet_ref().keys_in_force()?) {
            return Ok(());
        }
        self.set_conflict(store, Box::new(conflict)).await;
        Ok(())
    }

    /// Add the releases after the stored ones. `false` if that is not possible.
    async fn update(
        &mut self,
        stored: &StoredCatalog,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<bool, PollError> {
        let fleet = self.fleet_ref();
        let limit = fleet.update_limit;
        let proof = fleet.proof.clone().expect("rows are proven");
        let chain = Chain::after(&proof.entry.chain);
        let replay = match self
            .resume(stored, head, Some(chain), limit, progress)
            .await
        {
            Ok(Some(replay)) => replay,
            Ok(None) => return Ok(false),
            Err(ReplayError::OtherVersion(published)) => {
                let applied = proof.entry.chain.last;
                if published.envelope.release != applied.envelope.release {
                    // The published chain leaves out the applied release.
                    return Ok(false);
                }
                let conflict = Box::new(Conflict::new(applied, *published));
                let why = conflict.reason.clone();
                self.set_conflict(&stored.store, conflict).await;
                return Err(PollError::Trust(why));
            }
            Err(error) => return Err(String::from(error).into()),
        };
        let mut done = self
            .worker
            .run("finish release replay", move || replay.finish())
            .await?;
        let chain = done.chain.take().expect("a chain under a key list");
        let keys = self.fleet_ref().keys_in_force()?;
        let bound = self.fleet_ref().bound().expect("proven rows have a record");
        if acceptable(&chain, &bound.chain, &keys) != Ok(true) {
            return Ok(false);
        }
        let commit = self.commit(stored, chain, (Some(proof.entry), None), &keys)?;
        let spool = done.spool;
        let committed = self.worker.run("commit verified releases", move || {
            let committed = commit.append(spool, proof.fingerprint);
            crate::allocator::trim();
            Ok::<_, String>(committed)
        });
        let committed = committed.await?;
        self.committed(stored, committed.record, committed.result.as_ref().ok())
            .await;
        step("commit verified releases", committed.result)?;
        let persisted = self.persisted_report(stored)?;
        self.adopt_replay(
            done.retained,
            done.skip_warnings,
            done.last_skips,
            persisted,
        );
        Ok(true)
    }

    fn commit(
        &self,
        stored: &StoredCatalog,
        chain: Chain,
        (applied, replaced): (Option<Entry>, Option<Entry>),
        keys: &ModelKeys,
    ) -> Result<Commit, String> {
        let vault = self.fleet_ref().vault.clone();
        Ok(Commit {
            store: Arc::clone(&stored.store),
            vault: vault.expect("the vault was read"),
            list: keys.list().clone(),
            applied,
            replaced,
            chain: chain.into_summary()?,
            runtime: Handle::current(),
        })
    }

    /// Take over what a commit did. After an error, only the rows themselves can say
    /// whether it happened.
    async fn committed<T>(
        &mut self,
        stored: &StoredCatalog,
        record: Option<Record>,
        done: Option<&(SignedFingerprint, T)>,
    ) {
        let fleet = self.fleet();
        if let Some(record) = record {
            fleet.record = Some(Some(record));
        }
        fleet.misfit = None;
        fleet.proof = done.and_then(|(fingerprint, _)| {
            Some(Proof {
                entry: fleet.record()?.next.clone()?,
                fingerprint: fingerprint.clone(),
            })
        });
        if fleet.proof.is_none() {
            self.prove(&stored.store).await;
        }
    }

    /// Install the published catalog, unless the last try failed a moment ago.
    pub(super) async fn install(
        &mut self,
        stored: &StoredCatalog,
        head: &HeadBody,
        why: &str,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        let store = stored.store.path();
        let fleet = self.fleet();
        let keys = fleet.keys_in_force()?;
        let about = (*keys.list().document_digest(), head.release.get());
        if !fleet.schedule.ready(about, &fleet.machine, store) {
            let waiting = fleet.waiting.clone();
            return Err(PollError::Trust(waiting.unwrap_or_else(|| why.into())));
        }
        #[cfg(test)]
        {
            fleet.installations += 1;
        }
        eprintln!("fusiform: installing the published catalog: {why}");
        let failure = match self.try_install(stored, head, &keys, progress).await {
            Ok(()) => {
                let fleet = self.fleet();
                fleet.schedule = Schedule::default();
                fleet.waiting = None;
                return Ok(head.release.get());
            }
            Err(failure) => failure,
        };
        let (reason, needs) = match failure {
            Failure::List => {
                self.fleet().again = true;
                return Err(PollError::Trust(
                    "a newer signing key list arrived during the installation".into(),
                ));
            }
            Failure::Versions(conflict) => {
                let reason = conflict.reason.clone();
                self.set_conflict(&stored.store, conflict).await;
                (reason, None)
            }
            Failure::Other { reason, needs } => (reason, needs),
        };
        let fleet = self.fleet();
        let wait = fleet.schedule.failed(about, &fleet.machine, needs);
        let next = crate::route::now_ms() + wait.as_millis() as i64;
        let room = needs.map_or(String::new(), |needs| {
            format!(", once {needs} bytes are free")
        });
        let waiting = format!(
            "could not install the published catalog: {reason}; the next try is at {}{room}",
            utc_minute(next)
        );
        fleet.waiting = Some(waiting.clone());
        // What failed can have changed what is stored.
        self.enforce(&stored.store).await;
        Err(PollError::Trust(waiting))
    }

    async fn try_install(
        &mut self,
        stored: &StoredCatalog,
        head: &HeadBody,
        keys: &Arc<ModelKeys>,
        progress: &Progress,
    ) -> Result<(), Failure> {
        let store = &stored.store;
        let bound = self.fleet_ref().bound().map(|bound| bound.chain.clone());
        let chain = Chain::new(bound.as_ref().map_or(0, |bound| bound.release()));
        let (replay, base) = self
            .history(head, store, None, progress, None, Some(chain))
            .await?;
        let replay: Replay = self
            .suffix(replay, head, usize::MAX, progress)
            .await?
            .ok_or_else(|| "a release after the newest snapshot is missing".to_owned())?;
        let mut done = self
            .worker
            .run("finish release replay", move || replay.finish())
            .await?;
        let chain = done.chain.take().expect("a chain under a key list");
        // All of this took a while. Only the list in force now can approve it.
        self.ask_daemon(false).await;
        let fleet = self.fleet.as_mut().expect("a poll under a key list");
        let fetched = fleet.reader.fetch(&mut fleet.lists, &self.worker, progress);
        fleet.fetched |= fetched.await.is_ok_and(|taken| taken == Taken::Newest);
        let newest = fleet.lists.newest().map(|list| *list.document_digest());
        if newest != Some(*keys.list().document_digest()) {
            return Err(Failure::List);
        }
        if let Some(why) = fleet.lists.contradiction() {
            return Err(why.into());
        }
        let contained = match bound.as_ref().map(|bound| acceptable(&chain, bound, keys)) {
            None => true,
            Some(Ok(contained)) => contained,
            Some(Err(Blocked::Older(why))) => return Err(why.into()),
            Some(Err(Blocked::TwoVersions(reason))) => {
                let applied = bound.expect("it was compared").last;
                let published = chain.seen().unwrap_or(&applied).clone();
                return Err(Failure::Versions(Box::new(Conflict {
                    applied,
                    published,
                    reason,
                })));
            }
        };
        if !contained {
            // Other programs have copies of what was never approved.
            let release = bound.as_ref().map_or(0, |bound| bound.release());
            let (lists, reason) = (
                fleet.lists.state(),
                match fleet.verdict.withdrawal() {
                    Some(why) => why.to_owned(),
                    None => format!(
                        "the releases used here up to {release} are not the ones that the signed history approves"
                    ),
                },
            );
            self.change_trust(store, move |trust, store| {
                trust.withdraw(store, lists, &reason, true)
            })
            .await;
        }
        let fleet = self.fleet_ref();
        let machine = fleet.machine.clone();
        let fault = fleet.misfit.as_ref().filter(|misfit| misfit.fault);
        let fault = fault.map(|misfit| misfit.reason.clone());
        let held = fleet.proof.as_ref().map(|proof| proof.entry.clone());
        let held = if contained {
            (held, None)
        } else {
            (None, held)
        };
        let commit = self.commit(stored, chain, held, keys)?;
        let base = base.ok_or_else(|| "the history base is missing".to_owned())?;
        let (spool, keep_old, stamp): (Spool, _, _) =
            (done.spool, fault.is_some(), Arc::clone(progress));
        let committed = self.worker.run("install the catalog", move || {
            let committed = commit.install(base, spool, &machine, keep_old, &stamp);
            crate::allocator::trim();
            Ok::<_, String>(committed)
        });
        let committed = committed.await?;
        self.committed(stored, committed.record, committed.result.as_ref().ok())
            .await;
        let (_, replaced) = committed.result.map_err(|error| Failure::Other {
            needs: needed_room(&error),
            reason: error.to_string(),
        })?;
        self.adopt_replay(done.retained, done.skip_warnings, done.last_skips, None);
        for row in &replaced.dropped {
            eprintln!("WARN fusiform: dropped a local row during the installation: {row}");
        }
        let mut notes = Vec::new();
        if let Some(fault) = fault {
            let now = utc_minute(crate::route::now_ms());
            notes.push(format!("{fault}; the catalog was installed again at {now}"));
            if !replaced.dropped.is_empty() {
                notes.push(format!("local rows dropped: {}", replaced.dropped.len()));
            }
            if let Some(error) = &replaced.copy_error {
                notes.push(format!("the old database was not kept: {error}"));
            }
        }
        // Losing a person's own grades is worth a report without a fault too.
        if !replaced.lost.is_empty() {
            notes.push(format!(
                "the installation lost rows made on this computer: {}",
                replaced.lost.join(", ")
            ));
        }
        let fleet = self.fleet();
        if !notes.is_empty() {
            fleet.repaired = Some(notes.join("; "));
        }
        fleet.conflict = None;
        self.enforce(store).await;
        self.report();
        // Health shows the last check of the database file, which was replaced.
        let (store, signals) = (Arc::clone(store), self.signals());
        self.worker
            .run("check the installed catalog", move || {
                let (at, started) = (crate::route::now_ms(), std::time::Instant::now());
                let result = store.quick_check();
                let took = started.elapsed().as_millis() as u64;
                signals.replace_store_quick_check(result, at, took);
                Ok::<_, String>(())
            })
            .await?;
        Ok(())
    }
}
