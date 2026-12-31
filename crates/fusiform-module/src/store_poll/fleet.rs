//! The poll under a signing key list.
//!
//! The vault record says which signed releases the stored rows were proven to be.
//! At a start the module compares the rows with it, judges those releases under the
//! newest key list it knows, and serves them without a network. Whenever anything
//! does not fit, it installs the published catalog again, like a new computer.
//!
//! Two questions are kept apart: whether the stored catalog may be read now
//! ([`Fleet::reads`]), and whether an installation is due ([`Fleet::install_due`]).
//!
//! A new computer or a first start under a key list can serve before there is such
//! a record: see `early.rs`.

use std::{collections::BTreeSet, future::Future, sync::Arc, time::Duration};

use cortexkit_trust::{TrustRoot, VerifiedKeyList};
use fusiform_release::{verify_envelope, HeadBody, ReleaseEnvelope, Signatures, VerifyingKey};
use fusiform_store::{
    utc_minute, CatalogError, CatalogStore, SignedFingerprint, REPLACED_STORE_FILE, STORAGE_VERSION,
};
use reqwest::Url;
use tokio::{runtime::Handle, sync::Mutex, time::Instant};

use super::{
    bound::{
        acceptable, judge, Blocked, Chain, Conflict, Entry, Identity, Summary, Verdict, Version,
    },
    check_head,
    daemon_list::{DaemonLists, KeyListRoute},
    early::{Conditions, Early, PinnedStart, MISUSED},
    failure::keeps_history_away,
    install::{needed_room, written_reader_revision, Commit, Schedule, Scratch},
    key_list::{Lists, Reader, Taken},
    model_keys::ModelKeys,
    pinned_start::{self, Document},
    spool::Spool,
    step,
    vault::{Record, Vault, VaultRoute},
    FileKind, Finished, PollError, PollFailure, Progress, ProgressEvent, Replay, ReplayError,
    StorePoller, StoredCatalog, HEAD_PATH,
};
use crate::{
    catalog_trust::{KeyState, TrustManager},
    files,
    signals::Signals,
};

/// All modules start together, so the vault may need a moment.
const VAULT_RETRY: Duration = Duration::from_secs(1);
/// With more releases than this, a new installation costs less.
const UPDATE_LIMIT: usize = 500;
const VAULT_SILENT: &str =
    "the vault did not take the record of the new releases; they wait until it answers again";

/// The stored rows are those of the entry.
#[derive(Clone)]
struct Proof {
    entry: Entry,
    fingerprint: SignedFingerprint,
}

/// Why there is no proof of the stored rows.
struct Misfit {
    reason: String,
    /// The mismatch should be reported as a fault, not just repaired.
    fault: bool,
}

/// The last installation failed.
#[derive(Clone)]
struct Waiting {
    why: String,
    /// The network or the server kept a file from arriving.
    lacks_files: bool,
}

const NO_HISTORY: &str = "only the current catalog is here, without its history";
const PINNED_PROOF: &str = "the stored catalog is serving while its signed history is checked";

impl Misfit {
    fn ordinary(reason: &str) -> Self {
        Self {
            reason: reason.into(),
            fault: false,
        }
    }
}

/// How long a pinned start waits for the model store before it serves what is stored.
const PINNED_START_PATIENCE: Duration = Duration::from_secs(4);

/// `None` if the deadline passed first.
async fn within<T>(deadline: Option<Instant>, work: impl Future<Output = T>) -> Option<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, work).await.ok(),
        None => Some(work.await),
    }
}

pub(super) struct Fleet {
    reader: Reader,
    lists: Lists,
    /// The saved lists were read.
    loaded: bool,
    /// The newest list that came from the model store, or that the daemon just
    /// refreshed. What the daemon had already can be as old as the saved one.
    fetched: Option<u64>,
    /// What [`StorePoller::refresh_keys`] returned to the quick way. The poll that
    /// follows it at once takes this and does not ask everybody again.
    refreshed: Option<Result<bool, PollError>>,
    daemon: Option<DaemonLists>,
    /// The last daemon reply checked between online polls, including old lists.
    cached_list: Option<String>,
    vault: Option<Arc<Mutex<Vault>>>,
    /// `None` until the vault answered.
    record: Option<Option<Record>>,
    signals: Option<Arc<Signals>>,
    /// The key list in force, or why there is none.
    keys: Result<Arc<ModelKeys>, String>,
    proof: Option<Proof>,
    misfit: Option<Misfit>,
    /// What may be served until there is a proof.
    early: Option<Early>,
    pinned_key: Option<VerifyingKey>,
    /// The stored state hash or fixed-key signature failed its first-start check.
    pinned_ineligible: bool,
    /// A list with a suspect key normally withdraws unproven rows. First check
    /// whether the fixed key accounts for the rows instead.
    checking_pinned: bool,
    /// The vault record's id for the rows just swapped in, not yet published.
    pinned_replacement_id: Option<String>,
    /// The last try to read the store failed.
    unreadable: bool,
    /// Releases that this computer must never use again, from the state file and the
    /// vault. Each may miss one that the other has.
    refuted: Vec<Version>,
    verdict: Verdict,
    conflict: Option<Box<Conflict>>,
    /// The key list and the head of the last update that was replayed without finding
    /// anything wrong.
    replayed: Option<([u8; 32], HeadBody)>,
    /// The model store answered the last poll.
    answered: bool,
    schedule: Schedule,
    /// Why the last installation failed, and when the next one is due.
    waiting: Option<Waiting>,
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
            fetched: None,
            refreshed: None,
            daemon: None,
            cached_list: None,
            vault: None,
            record: None,
            signals: None,
            keys: Err("waiting for a signing key list".into()),
            proof: None,
            misfit: None,
            early: None,
            pinned_key: None,
            pinned_ineligible: false,
            checking_pinned: false,
            pinned_replacement_id: None,
            unreadable: false,
            refuted: Vec::new(),
            verdict: Verdict::Permitted,
            conflict: None,
            replayed: None,
            answered: false,
            schedule: Schedule::default(),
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

    fn take_daemon_list(&mut self, envelope: &str) -> Result<Taken, String> {
        let taken = self.lists.take(envelope.as_bytes());
        if let Err(why) = &taken {
            tracing::warn!(why = %why, "the daemon's signing key list");
        }
        taken
    }

    fn record(&self) -> Option<&Record> {
        self.record.as_ref()?.as_ref()
    }

    /// What was refuted counts only under the root that it was refuted under.
    fn learn(&mut self, root: &str, refuted: &[Version]) {
        for version in refuted.iter().filter(|_| root == self.lists.root_id()) {
            if !self.refuted.contains(version) {
                self.refuted.push(*version);
            }
        }
    }

    /// Once the stored rows are those of `next`, the older entry is about nothing.
    fn proven(&mut self, proof: Proof) {
        if let Some(Some(record)) = &mut self.record {
            if record.next.as_ref() == Some(&proof.entry) {
                record.applied = record.next.take();
            }
        }
        self.proof = Some(proof);
        self.misfit = None;
        self.early = None;
    }

    /// Which entries of the record `new` replaces because it contradicts them. The
    /// releases of all other entries are part of `new`.
    fn contradicted(&self, new: &Chain, keys: &ModelKeys) -> Result<Vec<Version>, Blocked> {
        if let Some(release) = new.refuted(&self.refuted) {
            return Err(Blocked::Older(format!(
                "the model store sent a release {release} that a signed history has refuted; waiting for the approved releases"
            )));
        }
        let mut found = Vec::new();
        for entry in self.record().into_iter().flat_map(Record::entries) {
            if !acceptable(new, &entry.chain, keys)? {
                found.push(entry.chain.version());
            }
        }
        Ok(found)
    }

    /// The worst that the list says about anything this computer may have served.
    fn judge(&self, keys: &ModelKeys, used: bool) -> Verdict {
        let early = self.early.as_ref().map(|early| early.judge(keys));
        let Some(record) = self.record() else {
            if let Some(early) = early {
                return early;
            }
            if used && keys.suspects && !self.checking_pinned {
                return Verdict::Suspect(format!(
                    "key-list sequence {} names a suspect key, and there is no record of who signed the stored catalog",
                    keys.sequence()
                ));
            }
            return Verdict::Permitted;
        };
        let entries = record.entries();
        let entries = entries.map(|entry| judge(&entry.chain, keys, &self.refuted));
        Verdict::worst(entries.chain(early))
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
        if self.proof.is_none() && self.early.is_some() {
            return match &self.verdict {
                Verdict::Unchecked(why) => Err(why.clone()),
                _ => Ok(()),
            };
        }
        if self.proof.is_none() {
            return Err(self.misfit.as_ref().map_or_else(
                || "waiting for proof of the stored catalog".into(),
                |misfit| misfit.reason.clone(),
            ));
        }
        Ok(())
    }

    /// Whether nothing is wrong except that the history of the served catalog could not
    /// be downloaded.
    fn lacks_only_history(&self) -> bool {
        let is_loading = |signals: &Arc<Signals>| signals.history_is_loading();
        self.waiting.as_ref().is_some_and(|last| last.lacks_files)
            && self.early.is_some()
            && self.signals.as_ref().is_some_and(is_loading)
            && self.reads().is_ok()
    }

    /// Why the published catalog has to be installed anew, if it has to. The stored
    /// one can go on serving meanwhile.
    fn install_due(&self) -> Option<String> {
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
        let conflict = self.conflict.as_ref();
        conflict.map(|conflict| conflict.reason.clone())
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
        if needs_fetch && self.fetched < Some(floor) {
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
    /// The history is another one than what is served before it was here.
    Contradicts(String),
    Store(CatalogError),
    Other(String),
}

impl From<String> for Failure {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

impl From<Blocked> for Failure {
    fn from(blocked: Blocked) -> Self {
        match blocked {
            Blocked::Older(why) => Self::Other(why),
            Blocked::TwoVersions(conflict) => Self::Versions(conflict),
        }
    }
}

impl From<ReplayError> for Failure {
    fn from(error: ReplayError) -> Self {
        match error {
            ReplayError::Contradicts(why) => Self::Contradicts(why),
            error => String::from(error).into(),
        }
    }
}

impl StorePoller {
    pub(crate) fn use_pinned_start_key(&mut self, key: VerifyingKey) {
        self.fleet().pinned_key = Some(key);
    }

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

    pub(super) async fn fleet_is_current(&self) -> bool {
        let Some(fleet) = &self.fleet else {
            return true;
        };
        fleet.record.is_some()
            && fleet.keys.is_ok()
            && fleet.early.is_none()
            && fleet.install_due().is_none()
            && fleet.waiting.is_none()
            && fleet.lists.contradiction().is_none()
            && !fleet.unreadable
            && !fleet.again
            && self.signals().catalog_trust.file_error().is_none()
            && self.is_saved().await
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
            Ok::<_, String>(change(&signals.catalog_trust, &store))
        });
        let changed = changed
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error)));
        trust.catalog_trust.record_result(changed);
    }

    /// Open or close the catalog for reads, and say what is wrong with it.
    fn report(&self) {
        let (fleet, signals) = (self.fleet_ref(), self.signals());
        let reads = fleet.reads();
        let conflict = fleet.conflict.as_ref().map(|found| found.reason.clone());
        let misfit = fleet.misfit.as_ref().filter(|misfit| misfit.fault);
        let pinned_reads = self.serving_pinned() && reads.is_ok();
        let pending = conflict
            .or_else(|| {
                let waiting = fleet.waiting.as_ref();
                let waiting = waiting.filter(|_| !pinned_reads && !fleet.lacks_only_history());
                waiting.map(|waiting| waiting.why.clone())
            })
            .or_else(|| fleet.keys.as_ref().err().cloned())
            .or_else(|| misfit.map(|misfit| misfit.reason.clone()));
        let reloaded = pending.is_none() && fleet.repaired.is_some();
        let fault = pending.or_else(|| fleet.repaired.clone());
        signals.set_catalog_read_refusal(reads.err());
        signals.set_catalog_fault_observation(fault, reloaded);
    }

    async fn poll_once(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        match self.fleet().refreshed.take() {
            Some(refreshed) => refreshed?,
            None => self.refresh_keys(store, progress).await?,
        };
        let keys = self.fleet_ref().keys_in_force()?;
        keys.take_unknown_signer();
        let result = self.follow(store, progress).await;
        if result.is_ok() || !keys.take_unknown_signer() {
            return result;
        }
        // A key that neither source has listed yet may just have been added.
        self.ask_daemon(store, true).await;
        let newer = self.fleet_ref().keys_in_force();
        if newer.is_ok_and(|newer| newer.sequence() > keys.sequence()) {
            return self.follow(store, progress).await;
        }
        result
    }

    /// Put the newest key list in force, and judge with it what is stored here.
    /// Returns whether the model store sent or confirmed that list just now.
    async fn refresh_keys(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
    ) -> Result<bool, PollError> {
        self.read_vault().await?;
        let signals = self.signals();
        signals.clear_store_poll_failure(PollFailure::Vault);
        let fleet = self.fleet();
        if !fleet.loaded {
            let saved = signals.catalog_trust.keys();
            fleet.lists.load(&saved);
            fleet.conflict = signals.catalog_trust.conflict();
            fleet.loaded = true;
            fleet.learn(&saved.root_id, &saved.refuted);
            let id = signals.catalog_trust.id();
            if fleet.record().is_some_and(|record| record.trust_id != id) {
                let why = "the saved trust state is not the one in the vault record".to_owned();
                self.change_trust(store, |trust, store| {
                    trust.renew(store)?;
                    trust.unknown(store, why)
                })
                .await;
            }
        }
        let fleet = self.fleet();
        if fleet.proof.is_none() && (fleet.misfit.is_none() || fleet.unreadable) {
            self.prove(store).await;
        }
        if self.checks_pinned_start() {
            let fleet = self.fleet_ref();
            if let Some(vault) = &fleet.vault {
                let check = !fleet.pinned_ineligible && vault.lock().await.has_no_record();
                self.fleet().checking_pinned = check;
            }
        }
        // What is on this computer decides first. It must not wait for anybody.
        self.enforce(store).await;
        // The daemon's list comes next: a withdrawal must stop reads even if the
        // model store does not answer, or still serves the older list.
        let vouched = self.ask_daemon(store, false).await;
        // Nobody can choose a model until a pinned start serves, so a network that
        // hangs soon counts as no answer. Later polls wait as long as usual.
        let waits_for_reads = self.fleet_ref().checking_pinned && !self.serving_pinned();
        let deadline = waits_for_reads.then(|| Instant::now() + PINNED_START_PATIENCE);
        let fetched = self.fetch_list(store, progress, deadline).await;
        if self.fleet_ref().lists.contradiction().is_none()
            && !matches!(&fetched, Ok(Taken::Contradicts(_)))
        {
            self.check_pinned_start(store, progress, deadline).await;
        }
        if std::mem::take(&mut self.fleet().checking_pinned) && !self.serving_pinned() {
            self.enforce(store).await;
        }
        let fetched = fetched.map_err(|error| {
            self.fleet().answered = false;
            if self.serving_pinned() && self.fleet_ref().reads().is_ok() {
                PollError::Store(error)
            } else {
                PollError::Trust(error)
            }
        })?;
        // Without the newest list from the model store, nothing new is taken on. It
        // may lag behind the daemon.
        let is_fresh = fetched == Taken::Newest;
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
        fleet.keys_in_force().map_err(PollError::Trust)?;
        Ok(is_fresh)
    }

    /// The first part of a poll, for the quick way and for the poll that follows. `None`
    /// if it failed, which that poll reports.
    pub(super) async fn keys_for_quick_way(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
    ) -> Option<bool> {
        if let Some(refreshed) = &self.fleet_ref().refreshed {
            return refreshed.as_ref().ok().copied();
        }
        self.start_trust(store).await.ok()?;
        let refreshed = self.refresh_keys(store, progress).await;
        let is_fresh = refreshed.as_ref().ok().copied();
        self.fleet().refreshed = Some(refreshed);
        is_fresh
    }

    /// Collect what [`Conditions`] asks for. `chain` is there once the snapshot and the
    /// releases after it were verified.
    pub(super) async fn allows_quick_way(
        &self,
        stored: &StoredCatalog,
        list_is_fresh: bool,
        snapshot: u64,
        signers: &BTreeSet<String>,
        chain: Option<&Chain>,
    ) -> Result<(), String> {
        let fleet = self.fleet_ref();
        let vault_has_no_record = match &fleet.vault {
            Some(vault) => vault.lock().await.has_no_record() && fleet.record().is_none(),
            None => false,
        };
        let mut signers = signers.clone();
        let mut snapshot = snapshot;
        if let Some(early) = &fleet.early {
            signers.extend(early.signers.iter().cloned());
            snapshot = snapshot.min(early.snapshot);
        }
        let chain = chain.and_then(Chain::summary);
        let pinned = fleet.early.as_ref().and_then(|early| early.pinned.as_ref());
        if let Some(chain) = chain {
            signers.extend(
                chain
                    .signers_after(pinned.map_or(0, |pinned| pinned.release))
                    .cloned(),
            );
        }
        let signals = self.signals();
        Conditions {
            // Without release 1, these are the rows of an earlier quick start.
            store_is_new: pinned.is_some() || stored.cursor.is_none() || !stored.complete,
            vault_has_no_record,
            never_withdrawn: signals.catalog_trust.never_withdrawn(),
            keys: fleet.keys.as_deref().map_err(String::as_str),
            signers: &signers,
            list_is_fresh,
            list_is_saved: signals.catalog_trust.is_saved(),
            snapshot,
            has_jumps: chain.is_some_and(Summary::has_jumps),
            contradiction: fleet
                .early
                .as_ref()
                .and_then(|early| early.contradiction.as_deref()),
        }
        .check()
    }

    /// The last release that is served early.
    pub(super) fn early_catalog(&self) -> Option<&Summary> {
        let early = self.fleet.as_ref()?.early.as_ref()?;
        early.chain.as_ref()
    }

    pub(super) fn serving_pinned(&self) -> bool {
        self.fleet
            .as_ref()
            .and_then(|fleet| fleet.early.as_ref())
            .is_some_and(|early| early.pinned.is_some())
    }

    pub(super) fn has_early_catalog(&self) -> bool {
        self.fleet
            .as_ref()
            .is_some_and(|fleet| fleet.early.is_some())
    }

    pub(super) fn can_extend_pinned(&self) -> bool {
        self.fleet_ref()
            .early
            .as_ref()
            .and_then(|early| early.pinned.as_ref())
            .is_some_and(|pinned| pinned.signature_checked)
            && self.fleet_ref().reads().is_ok()
    }

    pub(super) fn checks_pinned_start(&self) -> bool {
        self.fleet
            .as_ref()
            .is_some_and(|fleet| fleet.pinned_key.is_some())
            && self.signals().catalog_trust.pinned_start()
    }

    async fn check_pinned_start(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
        deadline: Option<Instant>,
    ) {
        let fleet = self.fleet_ref();
        let pending = fleet.early.as_ref().and_then(|early| early.pinned.as_ref());
        if pending.is_some_and(|pinned| pinned.signature_checked)
            || fleet.pinned_ineligible
            || !self.checks_pinned_start()
            || fleet.conflict.is_some()
            || !fleet.refuted.is_empty()
        {
            return;
        }
        let Some(public) = fleet.pinned_key else {
            return;
        };
        let Ok(keys) = fleet.keys_in_force() else {
            return;
        };
        if !keys.includes_pinned(&public) {
            return;
        }
        let (release, state_hash) = if let Some(pinned) = pending {
            (pinned.release, pinned.state_hash)
        } else {
            let empty = match &fleet.vault {
                Some(vault) => fleet.record().is_none() && vault.lock().await.has_no_record(),
                None => false,
            };
            if !empty || !self.signals().catalog_trust.never_withdrawn() {
                return;
            }
            let old = Arc::clone(store);
            let started = std::time::Instant::now();
            let checked = self
                .worker
                .run("check the pinned catalog state", move || {
                    pinned_start::stored_state(&old)
                })
                .await;
            tracing::info!(
                matched = matches!(&checked, Ok(Some((_, _, true)))),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "checked the stored pinned catalog state hash"
            );
            match checked {
                Ok(Some((release, state_hash, true))) => (release, state_hash),
                Ok(Some((_, _, false))) => {
                    let fleet = self.fleet();
                    fleet.pinned_ineligible = true;
                    fleet.misfit = Some(Misfit {
                        reason:
                            "the stored upstream rows do not give the pinned release's state hash"
                                .into(),
                        fault: true,
                    });
                    return;
                }
                _ => return,
            }
        };
        if keys.closed_from(release).next().is_some() {
            return;
        }
        let was_served = pending.is_some();
        let doc = self.pinned_document(release, state_hash, public, progress);
        let doc = within(deadline, doc).await.unwrap_or(Document::Unanswered);
        let fleet = self.fleet();
        match doc {
            Document::Refused(why) => {
                fleet.pinned_ineligible = true;
                if let Some(early) = &mut fleet.early {
                    early.contradiction = Some(why);
                    self.enforce(store).await;
                }
            }
            Document::Signed(chain) => {
                if let Some(early) = &mut fleet.early {
                    early
                        .pinned
                        .as_mut()
                        .expect("checking the pinned signature")
                        .signature_checked = true;
                    early.chain = chain.map(|chain| *chain);
                } else {
                    fleet.early = Some(Early::pinned(
                        PinnedStart {
                            release,
                            state_hash,
                            public_key: public,
                            signature_checked: true,
                        },
                        chain.map(|chain| *chain),
                    ));
                }
                fleet.misfit = Some(Misfit::ordinary(PINNED_PROOF));
                self.serve_early(store).await;
            }
            Document::Unanswered if !was_served => {
                fleet.early = Some(Early::pinned(
                    PinnedStart {
                        release,
                        state_hash,
                        public_key: public,
                        signature_checked: false,
                    },
                    None,
                ));
                fleet.misfit = Some(Misfit::ordinary(PINNED_PROOF));
                self.serve_early(store).await;
            }
            Document::Unanswered => {}
        }
    }

    /// The stored rows are now those of `chain`, which the quick way allowed.
    pub(super) async fn keep_early(
        &mut self,
        store: &Arc<CatalogStore>,
        chain: Chain,
        continues: bool,
        signers: BTreeSet<String>,
    ) -> Result<(), String> {
        let earlier = self.fleet().early.take();
        if earlier.is_none() {
            // Nobody knows any more what an earlier start had served.
            self.change_trust(store, |trust, store| trust.renew(store))
                .await;
        }
        let mut signers = signers;
        if let Some(pinned) = earlier.as_ref().and_then(|early| early.pinned.as_ref()) {
            signers.extend(
                chain
                    .summary()
                    .into_iter()
                    .flat_map(|chain| chain.signers_after(pinned.release).cloned()),
            );
        }
        let early = Early::new(earlier, chain, continues, signers)?;
        let fleet = self.fleet();
        fleet.early = Some(early);
        fleet.misfit = Some(Misfit::ordinary(NO_HISTORY));
        Ok(())
    }

    /// The next poll is one of another round.
    #[cfg(test)]
    pub(super) fn end_round(&mut self) {
        self.fleet().refreshed = None;
    }

    /// Say that the early catalog is verified, and open it for reads.
    pub(super) async fn serve_early(&mut self, store: &Arc<CatalogStore>) -> bool {
        self.enforce(store).await;
        let fleet = self.fleet_ref();
        fleet.early.is_some() && fleet.reads().is_ok()
    }

    /// Why this history can't end at `end`, if that is because it contradicts what is
    /// served already.
    pub(super) fn contradiction_in(&self, history: &Chain, end: u64) -> Option<String> {
        let early = self.fleet.as_ref()?.early.as_ref()?;
        Some(early.contradiction_in(history, end)?.reason)
    }

    /// A running module goes on while the vault restarts. Only a start needs it.
    async fn read_vault(&mut self) -> Result<(), PollError> {
        let signals = self.signals();
        let fleet = self.fleet();
        let Some(vault) = fleet.vault.clone() else {
            return Err(PollError::Trust(
                "the stored catalog cannot be checked without the vault: there is no vault to ask"
                    .into(),
            ));
        };
        let mut vault = vault.lock().await;
        if vault.is_read() {
            return Ok(());
        }
        let loaded = vault.load().await;
        signals.set_vault_locked(matches!(&loaded, Err(why) if why == "vault_locked"));
        match loaded {
            Ok(record) => {
                if let Some(record) = &record {
                    fleet.learn(&record.root_id, &record.refuted);
                }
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
        let revision = self.rules.revision();
        let store = Arc::clone(store);
        let found = self.worker.run("check the stored catalog", move || {
            let ordinary = Misfit::ordinary;
            step("read the store", files::point(store.path(), "read"))?;
            let Some(cursor) = step("read store cursor", store.latest_store_release())? else {
                return Ok(Err(ordinary("no catalog is installed yet")));
            };
            // A proof is written right before its rows. A stop in between leaves those of
            // the quick start.
            let was_proven = record
                .as_ref()
                .is_some_and(|record| record.applied.is_some());
            if !was_proven && !step("read the first release", store.has_complete_history())? {
                return Ok(Err(ordinary(NO_HISTORY)));
            }
            let Some(record) = record.filter(|record| record.bound().is_some()) else {
                return Ok(Err(ordinary(
                    "the stored catalog was not checked against its signed releases yet",
                )));
            };
            let mut why = format!("release {} is stored", cursor.release);
            for entry in record.entries() {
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
                        let entry = entry.clone();
                        return Ok(Ok(Proof { entry, fingerprint }));
                    }
                    Ok(_) => why = "its rows were changed".into(),
                    Err(row) => why = row,
                }
            }
            let reason = format!("the stored catalog is not the one recorded in the vault: {why}");
            if written_reader_revision(store.path()).is_some_and(|written| written > revision) {
                // Someone who can write the data folder can forge the revision. It
                // only suppresses the fault report: the unproven rows are still replaced.
                return Ok(Err(ordinary(&reason)));
            }
            Ok(Err(Misfit {
                reason,
                fault: true,
            }))
        });
        let found: Result<_, String> = found.await;
        let fleet = self.fleet();
        let again = std::mem::replace(&mut fleet.unreadable, found.is_err());
        fleet.proof = None;
        fleet.misfit = match found {
            Ok(Ok(proof)) => return fleet.proven(proof),
            Ok(Err(misfit)) => Some(misfit),
            // Another program can lock the database for a moment. Only the second
            // time in a row says something about the database.
            Err(_) if !again => None,
            Err(error) => {
                let reason = format!("the stored catalog cannot be read: {error}");
                let fault = true;
                Some(Misfit { reason, fault })
            }
        };
    }

    /// Download the model store's list. A list that was taken is put in force before
    /// anything else is waited for.
    async fn fetch_list(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
        deadline: Option<Instant>,
    ) -> Result<Taken, String> {
        let fleet = self.fleet.as_mut().expect("a poll under a key list");
        let fetched = fleet.reader.fetch(&mut fleet.lists, &self.worker, progress);
        let fetched = within(deadline, fetched)
            .await
            .unwrap_or_else(|| Err("store signing key list: no quick answer".into()));
        self.took(store, matches!(&fetched, Ok(Taken::Newest)))
            .await;
        fetched
    }

    /// Ask the daemon for its list, and put it in force if it is the newest one known.
    async fn ask_daemon(&mut self, store: &Arc<CatalogStore>, refresh: bool) -> bool {
        let fleet = self.fleet();
        let Some(daemon) = &mut fleet.daemon else {
            return false;
        };
        let Some(envelope) = daemon.ask(refresh).await else {
            return false;
        };
        let taken = fleet.take_daemon_list(&envelope);
        let newest = taken == Ok(Taken::Newest);
        self.took(store, newest && refresh).await;
        newest
    }

    /// A locally cached list is not proof that the publisher serves it now.
    pub(super) async fn check_cached_keys(&mut self, store: &Arc<CatalogStore>) -> bool {
        let Some(fleet) = &mut self.fleet else {
            return false;
        };
        let Some(daemon) = &fleet.daemon else {
            return false;
        };
        let Some(envelope) = daemon.cached().await else {
            return false;
        };
        if fleet.cached_list.as_ref() == Some(&envelope) {
            return false;
        }
        let current = fleet.lists.newest();
        let unchanged = current.is_some_and(|list| list.envelope_bytes() == envelope.as_bytes());
        let changed = !unchanged
            && matches!(
                fleet.take_daemon_list(&envelope),
                Ok(Taken::Newest | Taken::Contradicts(_))
            );
        fleet.cached_list = Some(envelope);
        if changed {
            self.enforce(store).await;
        }
        changed
    }

    /// Enforce the newest list. `fresh` says that its source had it from the publisher now.
    async fn took(&mut self, store: &Arc<CatalogStore>, fresh: bool) {
        let fleet = self.fleet();
        if let Some(list) = fleet.lists.newest().filter(|_| fresh) {
            fleet.fetched = fleet.fetched.max(Some(list.seq()));
        }
        self.enforce(store).await;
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
                self.report();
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
        let verdict = fleet.judge(&keys, signals.catalog_trust.is_used());
        fleet.verdict = verdict.clone();
        // A conflict is about a version that is still in use, and that the list permits.
        let entries = || fleet.record.iter().flatten().flat_map(Record::entries);
        let open = |found: &mut Box<Conflict>| {
            found.counts(&keys) && entries().any(|entry| found.is_about(&entry.chain))
        };
        let settled = fleet.conflict.take_if(|found| !open(found)).is_some();
        let saved = KeyState {
            refuted: fleet.refuted.clone(),
            ..fleet.lists.state()
        };
        let withdrawal = verdict.withdrawal().map(str::to_owned);
        let pending = !matches!(verdict, Verdict::Closed(_));
        // Closing the catalog must not wait for a file or the vault.
        if fleet.reads().is_err() {
            self.report();
        }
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
        if self.fleet_ref().reads().is_ok() {
            let unchecked = matches!(verdict, Verdict::Unchecked(_));
            let seq = list.seq();
            if self.serving_pinned() {
                self.change_trust(store, |trust, store| trust.pinned_proof_pending(store))
                    .await;
            } else {
                let id = self.fleet().pinned_replacement_id.take();
                self.change_trust(store, move |trust, store| {
                    if id.is_some() {
                        trust.verified_with_id(store, seq, unchecked, id)
                    } else {
                        trust.verified(store, seq, unchecked)
                    }
                })
                .await;
            }
        }
        if !self.serving_pinned() {
            self.record(&list).await;
        }
        self.report();
    }

    /// The vault remembers all of this too. If it does not answer, the next poll tries
    /// again.
    async fn record(&mut self, list: &VerifiedKeyList) {
        let id = self.signals().catalog_trust.id();
        let fleet = self.fleet();
        let Some((record, vault)) = fleet.record().zip(fleet.vault.clone()) else {
            return;
        };
        let new = Record {
            applied: record.applied.clone(),
            next: record.next.clone(),
            ..Record::new(list, id, &fleet.refuted)
        };
        if vault.lock().await.save(&new).await.is_ok() {
            fleet.record = Some(Some(new));
        }
    }

    /// Whether both places hold what this process has learned.
    async fn is_saved(&self) -> bool {
        self.vault_is_read().await && self.signals().catalog_trust.is_saved()
    }

    /// Whether the vault can take a record now.
    async fn vault_is_read(&self) -> bool {
        let vault = self.fleet_ref().vault.as_ref();
        let vault = vault.expect("the vault was read").lock().await;
        vault.is_read()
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
        let head = self.head(progress).await;
        let fleet = self.fleet();
        let answered = std::mem::replace(&mut fleet.answered, head.is_ok());
        let head = head?;
        if !answered {
            fleet.schedule.answered_again();
        }
        self.compare_head(store, &head, progress).await?;
        let fleet = self.fleet_ref();
        if let Some(conflict) = &fleet.conflict {
            // If the list has something against the applied version, the approved
            // history decides, which the installation compares with every cutoff.
            let open = fleet.verdict == Verdict::Permitted;
            if open && !conflict.covered_by(head.latest_snapshot) {
                return Err(PollError::Trust(conflict.reason.clone()));
            }
        }
        let release = head.release.get();
        let bound = fleet.record().and_then(Record::bound);
        let bound = bound.map_or(0, |bound| bound.chain.release());
        if release < bound && !matches!(fleet.verdict, Verdict::Refused(_) | Verdict::Closed(_)) {
            return Err(PollError::Store(format!(
                "{HEAD_PATH}: store head moved backwards: it names release {release}, and this computer already used release {bound}"
            )));
        }
        let early = fleet.early.as_ref().zip(fleet.keys.as_ref().ok());
        let early = early.filter(|(early, keys)| early.judge_signers(keys) == Verdict::Permitted);
        if let Some((early, _)) = early.filter(|(early, _)| release < early.release()) {
            return Err(PollError::Store(format!(
                "{HEAD_PATH}: store head moved backwards: it names release {release}, and this computer already serves release {}",
                early.release()
            )));
        }
        if fleet.proof.is_none() && fleet.misfit.is_none() {
            let why = "the stored catalog could not be read; trying once more at the next poll";
            return Err(PollError::Store(why.into()));
        }
        if let Some(why) = fleet.install_due() {
            return self.install(store, &head, &why, progress).await;
        }
        let read = self.read_stored(store).await;
        let read = read.and_then(|stored| Ok((self.persisted_report(&stored)?, stored)));
        let again = std::mem::replace(&mut self.fleet().unreadable, read.is_err());
        let (persisted, stored) = match read {
            Ok(read) => read,
            Err(why) if again => {
                return self
                    .install(store, &head, &String::from(why), progress)
                    .await
            }
            Err(why) => return Err(why),
        };
        let (skips, revision) = (stored.skips.as_ref(), self.rules.revision());
        if skips.is_some_and(|skips| skips.reader_revision != revision) {
            let why = "this build reads more of the signed curation";
            progress(ProgressEvent::CurationReplay);
            return self.install(store, &head, why, progress).await;
        }
        if release == stored.applied() {
            self.last_skips = persisted;
            return Ok(release);
        }
        if self.update(&stored, &head, progress).await? {
            return Ok(release);
        }
        let why = "single releases do not lead to the published head";
        self.install(store, &head, why, progress).await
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
        let settled = fleet.conflict.is_none() && fleet.verdict.withdrawal().is_none();
        let proven = fleet.proof.as_ref().map(|proof| &proof.entry.chain);
        let early = fleet.early.as_ref().and_then(|early| early.chain.as_ref());
        let Some(chain) = proven.or(early).filter(|_| settled) else {
            return Ok(());
        };
        let applied = chain.last.clone();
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
        if let Some(early) = &mut self.fleet().early {
            early.contradiction = Some(format!(
                "release {number} was served before its history was here, and the model store has another document for it now; {MISUSED}"
            ));
            self.enforce(store).await;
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
        let keys = fleet.keys_in_force()?;
        let about = (*keys.list().document_digest(), head.clone());
        // Only a replay can find a second version of a release, so each new head gets
        // one also without the vault. Another one of the same head finds nothing new.
        if fleet.replayed.as_ref() == Some(&about) && !self.vault_is_read().await {
            return Err(VAULT_SILENT.to_owned().into());
        }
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
        if self.fleet_ref().contradicted(&chain, &keys) != Ok(Vec::new()) {
            return Ok(false);
        }
        self.fleet().replayed = Some(about);
        if !self.vault_is_read().await {
            // A commit would digest all rows and then end without the record.
            return Err(VAULT_SILENT.to_owned().into());
        }
        let commit = self.commit(&stored.store, chain, &keys)?;
        let spool = done.spool;
        let committed = self.worker.run("commit verified releases", move || {
            let committed = commit.append(spool, proof.fingerprint);
            crate::allocator::trim();
            Ok::<_, String>(committed)
        });
        let committed = committed.await?;
        let written = committed.result.as_ref().ok();
        self.committed(&stored.store, committed.record, written)
            .await;
        PollError::store_step("commit verified releases", committed.result)?;
        let persisted = self.persisted_report(stored)?;
        self.adopt_replay(
            done.retained,
            done.skip_warnings,
            done.last_skips,
            persisted,
        );
        self.enforce(&stored.store).await;
        Ok(true)
    }

    fn commit(
        &self,
        store: &Arc<CatalogStore>,
        chain: Chain,
        keys: &ModelKeys,
    ) -> Result<Commit, String> {
        let (fleet, id) = (self.fleet_ref(), self.signals().catalog_trust.id());
        let vault = fleet.vault.clone();
        Ok(Commit {
            store: Arc::clone(store),
            reader_revision: self.rules.revision(),
            vault: vault.expect("the vault was read"),
            record: Record {
                applied: fleet.proof.as_ref().map(|proof| proof.entry.clone()),
                ..Record::new(keys.list(), id, &fleet.refuted)
            },
            chain: chain.into_summary()?,
            runtime: Handle::current(),
        })
    }

    /// Take over what a commit did. After an error, only the rows themselves can say
    /// whether it happened.
    async fn committed<T>(
        &mut self,
        store: &Arc<CatalogStore>,
        record: Option<Record>,
        done: Option<&(SignedFingerprint, T)>,
    ) {
        let fleet = self.fleet();
        if let Some(record) = record {
            fleet.record = Some(Some(record));
        }
        let next = fleet.record().and_then(|record| record.next.clone());
        match next.zip(done) {
            Some((entry, (fingerprint, _))) => fleet.proven(Proof {
                entry,
                fingerprint: fingerprint.clone(),
            }),
            None => self.prove(store).await,
        }
    }

    /// Install the published catalog, unless the last try failed a moment ago.
    pub(super) async fn install(
        &mut self,
        store: &Arc<CatalogStore>,
        head: &HeadBody,
        why: &str,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        // Looking for room deletes files and reads the store, which can wait for the
        // other readers.
        let (machine, measured) = (self.machine.clone(), Arc::clone(store));
        let room = self.worker.run("look for disk space", move || {
            let path = measured.path();
            Scratch::remove_leftovers(path);
            Ok::<_, String>(((machine.free_space)(path), needed_room(&measured)))
        });
        let (free, estimate) = room.await.map_err(PollError::Trust)?;
        let now = (self.machine.now)();
        let fleet = self.fleet();
        let keys = fleet.keys_in_force()?;
        let about = (*keys.list().document_digest(), head.release.get());
        let needed = estimate.max(fleet.schedule.room);
        if let Some(free) = free.filter(|free| *free < needed) {
            let why = format!(
                "could not install the published catalog: it needs {needed} bytes of free disk space, not {free}"
            );
            fleet.waiting = Some(Waiting {
                why: why.clone(),
                lacks_files: false,
            });
            return Err(PollError::Trust(why));
        }
        if !fleet.schedule.ready(about, now) {
            let waiting = fleet.waiting.as_ref().map(|waiting| waiting.why.clone());
            let waiting = waiting.unwrap_or_else(|| why.into());
            if fleet.lacks_only_history() {
                return Err(PollError::History(waiting));
            }
            return Err(PollError::for_store(
                waiting,
                None,
                !self.serving_pinned() || self.fleet_ref().reads().is_err(),
            ));
        }
        #[cfg(test)]
        {
            fleet.installations += 1;
        }
        tracing::info!(why = %why, "installing the published catalog");
        let failure = match self.try_install(store, head, &keys, progress).await {
            Ok(()) => {
                let fleet = self.fleet();
                fleet.schedule = Schedule::default();
                fleet.waiting = None;
                return Ok(head.release.get());
            }
            Err(failure) => {
                // The replay can have used as much memory as a complete one.
                crate::allocator::trim();
                failure
            }
        };
        let missing_history = matches!(&failure, Failure::Other(_));
        let mut cause = None;
        let reason = match failure {
            Failure::List => {
                self.fleet().again = true;
                return Err(PollError::Trust(
                    "a newer signing key list arrived during the installation".into(),
                ));
            }
            Failure::Versions(conflict) => {
                let reason = conflict.reason.clone();
                self.set_conflict(store, conflict).await;
                reason
            }
            Failure::Contradicts(reason) => {
                if let Some(early) = &mut self.fleet().early {
                    early.contradiction = Some(reason.clone());
                }
                reason
            }
            Failure::Store(error) => {
                cause = crate::health::store_cause(&error);
                if let Some(free) = free.filter(|_| error.is_disk_full()) {
                    // So much was free, and it was not enough. If that is far more than
                    // the estimate, another program filled the disk meanwhile.
                    let more = free.saturating_add(free / 4);
                    self.fleet().schedule.room = more.min(estimate.saturating_mul(2));
                }
                error.to_string()
            }
            Failure::Other(reason) => reason,
        };
        let now = (self.machine.now)();
        let fleet = self.fleet();
        let wait = fleet.schedule.failed(about, now);
        let next = crate::route::now_ms() + wait.as_millis() as i64;
        let waiting = format!(
            "could not install the published catalog ({why}): {reason}; the next try is at {}",
            utc_minute(next)
        );
        fleet.waiting = Some(Waiting {
            why: waiting.clone(),
            lacks_files: missing_history && keeps_history_away(&reason),
        });
        // What failed can have changed what is stored.
        self.enforce(store).await;
        if self.fleet_ref().lacks_only_history() {
            return Err(PollError::History(waiting));
        }
        let still_serves = self.serving_pinned() && self.fleet_ref().reads().is_ok();
        Err(PollError::for_store(
            waiting,
            cause,
            !(missing_history && still_serves),
        ))
    }

    /// Replay everything that is published, up to the head.
    async fn replay_published(
        &self,
        head: &HeadBody,
        store: &Arc<CatalogStore>,
        chain: Chain,
        progress: &Progress,
    ) -> Result<(Finished, Option<Spool>), Failure> {
        let (replay, base) = self
            .history(head, store, None, progress, None, Some(chain))
            .await?;
        let replay: Replay = self
            .suffix(replay, head, usize::MAX, progress)
            .await?
            .ok_or_else(|| "a release after the newest snapshot is missing".to_owned())?;
        let done = self
            .worker
            .run("finish release replay", move || replay.finish())
            .await?;
        Ok((done, base))
    }

    async fn try_install(
        &mut self,
        store: &Arc<CatalogStore>,
        head: &HeadBody,
        keys: &Arc<ModelKeys>,
        progress: &Progress,
    ) -> Result<(), Failure> {
        let bound = self.fleet_ref().record().and_then(Record::bound);
        let chain = Chain::new(bound.map_or(0, |bound| bound.chain.release()));
        if self.fleet_ref().early.is_some() {
            // The replay needs as much memory as the current catalog did. Free that first.
            self.verified = None;
            crate::allocator::trim();
        }
        let replayed = match self.replay_published(head, store, chain, progress).await {
            Err(Failure::Contradicts(why)) => Err(Failure::Contradicts(why)),
            replayed => Ok(replayed?),
        };
        // All of this took a while. Only the list in force now can approve it.
        self.ask_daemon(store, false).await;
        let _ = self.fetch_list(store, progress, None).await;
        let fleet = self.fleet_ref();
        let newest = fleet.lists.newest().map(|list| *list.document_digest());
        if newest != Some(*keys.list().document_digest()) {
            return Err(Failure::List);
        }
        if let Some(why) = fleet.lists.contradiction() {
            return Err(why.into());
        }
        let (mut done, base) = replayed?;
        let chain = done.chain.take().expect("a chain under a key list");
        let mut refuted = fleet.contradicted(&chain, keys)?;
        let early = fleet.early.as_ref();
        let found = early.and_then(|early| early.contradiction_in(&chain, head.release.get()));
        // If the list has withdrawn the early catalog, another history is no surprise.
        let is_surprise = fleet.verdict.withdrawal().is_none();
        if let Some((early, found)) = early.zip(found) {
            if !early.gives_way_to(&chain, &found, keys) {
                return Err(Failure::Contradicts(found.reason));
            }
            refuted.extend(found.version);
            if is_surprise {
                let early = self.fleet().early.as_mut();
                early.expect("compared above").contradiction = Some(found.reason);
            }
        }
        let fleet = self.fleet_ref();
        // The proof of what is served early continues its trust period.
        if fleet.record().is_none() && fleet.early.is_none() {
            self.change_trust(store, |trust, store| trust.renew(store))
                .await;
        }
        self.fleet().learn(&keys.list().root().key_id, &refuted);
        self.enforce(store).await;
        if !self.is_saved().await {
            let why = "what this computer found out about its catalog could not be saved";
            return Err(why.to_owned().into());
        }
        let machine = self.machine.clone();
        let early = self.fleet_ref().early.as_ref();
        let contradiction = early.and_then(|early| early.contradiction.clone());
        let fault = self.fleet_ref().misfit.as_ref();
        let fault = fault.filter(|misfit| misfit.fault);
        let fault = fault.map(|misfit| misfit.reason.clone());
        let compare_through = early
            .filter(|early| early.pinned.is_some() && early.contradiction.is_none())
            .filter(|_| self.fleet_ref().verdict == Verdict::Permitted)
            .and_then(|early| {
                chain
                    .envelopes()
                    .position(|envelope| envelope.release == early.release())
                    .map(|index| (index + 1, early.release()))
            });
        let commit = self.commit(store, chain, keys)?;
        let base = base.ok_or_else(|| "the history base is missing".to_owned())?;
        let (spool, keep_old, stamp): (Spool, _, _) =
            (done.spool, fault.is_some(), Arc::clone(progress));
        let committed = self.worker.run("install the catalog", move || {
            let committed =
                commit.install(base, spool, &machine, keep_old, &stamp, compare_through);
            crate::allocator::trim();
            Ok::<_, String>(committed)
        });
        let committed = committed.await?;
        self.replaced = true;
        let written = committed.result.as_ref().ok();
        self.committed(store, committed.record, written).await;
        if compare_through.is_some() {
            let fleet = self.fleet();
            // Even an error reported after the swap can leave the new rows in place.
            if fleet.proof.is_some() {
                fleet.pinned_replacement_id = fleet.record().map(|record| record.trust_id.clone());
            }
        }
        let (_, (replaced, differences)) = committed.result.map_err(Failure::Store)?;
        for difference in differences {
            tracing::warn!(table = difference.table, rows = difference.rows, examples = ?difference.examples, "the pinned catalog and signed replay answered differently");
        }
        self.adopt_replay(done.retained, done.skip_warnings, done.last_skips, None);
        for row in &replaced.dropped {
            tracing::warn!(row = %row, "dropped a local row during the installation");
        }
        let mut notes = Vec::new();
        let now = utc_minute(crate::route::now_ms());
        if let Some(why) = contradiction {
            notes.push(format!(
                "{why}; the published catalog was installed at {now}"
            ));
        }
        if let Some(fault) = fault {
            notes.push(format!("{fault}; the catalog was installed again at {now}"));
            if let Some(error) = &replaced.copy_error {
                notes.push(format!("the old database was not kept: {error}"));
            }
        }
        // Losing a person's own rows is worth a report without a fault too.
        if !replaced.dropped.is_empty() {
            notes.push(format!(
                "local rows dropped: {} (still in {REPLACED_STORE_FILE})",
                replaced.dropped.len()
            ));
        }
        if !replaced.lost.is_empty() {
            notes.push(format!(
                "the installation lost rows made on this computer, and {REPLACED_STORE_FILE} is the only copy: {}",
                replaced.lost.join(", ")
            ));
        }
        let fleet = self.fleet();
        if !notes.is_empty() {
            fleet.repaired = Some(notes.join("; "));
        }
        fleet.conflict = None;
        self.enforce(store).await;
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
