//! Fetch and verify the published chain before offering it to the history store.

mod apply_worker;
mod bound;
mod current;
mod daemon_list;
mod download;
mod early;
mod failure;
mod first_start;
mod fleet;
mod history_day;
mod install;
mod key_list;
mod model_keys;
mod pinned_start;
mod retained;
mod spool;
mod state;
#[cfg(test)]
mod tests;
mod translate;
mod vault;

use std::{
    fs::File,
    future::Future,
    io::{Read, Seek, SeekFrom, Write},
    sync::Arc,
    time::Duration,
};

use fusiform_core::SourceId;
use fusiform_protocol::CurationSkippedWire;
use fusiform_release::{
    history_day_name, validate_history_files, verify_head, verify_history_attestation, Hasher,
    Head, HeadBody, HistoryFile, ReleaseEnvelope,
};
use fusiform_store::{
    CatalogStore, CurationRebuild, CurationSkip, CurationSkipState, ReleaseArrival, StoreRelease,
};
use reqwest::Url;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::Instant;

use crate::{signals::Signals, source::ReleaseKeys};
use apply_worker::ApplyWorker;
use bound::{Chain, Identity};
pub(crate) use bound::{Conflict, Version};
pub use current::VerifiedStoreHead;
pub use daemon_list::{DaemonKeyLists, KeyListError, KeyListReply, KeyListRoute, Refresh};
use download::{Download, DownloadError, FileKind, CONNECT_TIMEOUT, READ_TIMEOUT};
pub(crate) use failure::PollFailure;
use failure::{keeps_history_away, Named, Outage};
use fleet::Fleet;
pub use fusiform_release::validate_judgments;
use install::{Machine, Scratch};
use model_keys::{ApprovedEnd, ReleasePolicy, SnapshotFile};
use retained::{Current, PackedSnapshot, Retained};
use spool::{Packer, Spool};
use state::{ReaderRules, Refused, SignedRelease, SignedSnapshot, Verified};
pub use vault::{DaemonVault, VaultRoute};

/// Run the same signature checks and state transitions as the daemon poller.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn verify_chain_for_tests(
    releases: &[fusiform_release::Release],
    keys: &ReleaseKeys,
) -> Result<fusiform_release::State, String> {
    let (first, rest) = releases.split_first().ok_or("release chain is empty")?;
    let rules = ReaderRules::default();
    let as_signed = |release: &fusiform_release::Release| {
        serde_json::from_value(serde_json::to_value(release).expect("release is JSON"))
            .expect("a typed release is also a received release")
    };
    let mut verified = Verified::first(as_signed(first), keys, &rules)?;
    for release in rest {
        verified.advance(&as_signed(release), keys, &rules)?;
    }
    Ok(fusiform_release::State {
        upstream: verified.upstream,
        curation_set: verified.curation.set,
    })
}

const HEAD_PATH: &str = "v1/head";
const HISTORY_BASE_PATH: &str = "v1/history/base.json";
pub(crate) const RETRY_INTERVAL_MS: i64 = 60_000;
pub(crate) const POLL_INTERVAL_MS: i64 = 10 * RETRY_INTERVAL_MS;
const LOCAL_INTERVAL: Duration = Duration::from_millis(RETRY_INTERVAL_MS as u64);

struct PollDeadline {
    monotonic: Instant,
    wall_ms: i64,
}

impl PollDeadline {
    fn after(started: Instant, wall_ms: i64, delay_ms: i64) -> Self {
        Self {
            monotonic: started + Duration::from_millis(delay_ms as u64),
            wall_ms: wall_ms.saturating_add(delay_ms),
        }
    }

    fn due(&mut self, now: Instant, wall_ms: i64) -> bool {
        // The monotonic clock can stop during sleep. Use the wall clock too,
        // but rebase it if it moves back so a later sleep still counts.
        let remaining_ms = self.monotonic.saturating_duration_since(now).as_millis() as i64;
        self.wall_ms = self.wall_ms.min(wall_ms.saturating_add(remaining_ms));
        now >= self.monotonic || wall_ms >= self.wall_ms
    }
}

fn spread_out(interval_ms: i64) -> i64 {
    let mut bytes = [0; 2];
    let _ = rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut bytes);
    // Take time off rather than adding it: the next retry is still within a minute.
    interval_ms - i64::from(u16::from_be_bytes(bytes)) * (interval_ms / 10) / i64::from(u16::MAX)
}

enum ReplayError {
    Verification(String),
    /// A signer, a signature, a parent or a hash is wrong.
    Wrong(String),
    /// Another signed document than the one applied here, or one that leaves it out.
    OtherVersion(Box<Identity>),
    /// The signed history does not lead to what is served before it was here.
    Contradicts(String),
    Other(String),
}

#[derive(Debug)]
enum PollError {
    Store(String),
    /// The key list or the proof of the stored catalog stands in the way.
    Trust(String),
    /// The current catalog is served and was just compared with the published head.
    /// Only its history could not be downloaded.
    History(String),
    Database {
        detail: String,
        cause: Box<cortexkit_causes::Cause>,
        trust_blocked: bool,
    },
}

impl PollError {
    fn for_store(
        detail: String,
        cause: Option<cortexkit_causes::Cause>,
        trust_blocked: bool,
    ) -> Self {
        match cause {
            Some(cause) => Self::Database {
                detail,
                cause: Box::new(cause),
                trust_blocked,
            },
            None if trust_blocked => Self::Trust(detail),
            None => Self::Store(detail),
        }
    }

    fn store_step<T>(
        name: &str,
        result: Result<T, fusiform_store::CatalogError>,
    ) -> Result<T, Self> {
        result.map_err(|error| {
            Self::for_store(
                format!("{name}: {error}"),
                crate::health::store_cause(&error),
                false,
            )
        })
    }
}

impl From<String> for PollError {
    fn from(detail: String) -> Self {
        Self::Store(detail)
    }
}

impl From<PollError> for String {
    fn from(error: PollError) -> Self {
        match error {
            PollError::Store(detail)
            | PollError::Trust(detail)
            | PollError::History(detail)
            | PollError::Database { detail, .. } => detail,
        }
    }
}

impl From<ReplayError> for PollError {
    fn from(error: ReplayError) -> Self {
        String::from(error).into()
    }
}

impl From<ReplayError> for String {
    fn from(error: ReplayError) -> Self {
        match error {
            ReplayError::Verification(detail)
            | ReplayError::Wrong(detail)
            | ReplayError::Contradicts(detail)
            | ReplayError::Other(detail) => detail,
            ReplayError::OtherVersion(other) => {
                format!("release {} has two signed versions", other.envelope.release)
            }
        }
    }
}

impl From<String> for ReplayError {
    fn from(detail: String) -> Self {
        Self::Other(detail)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProgressEvent {
    BodyChunk,
    Verified,
    /// The catalog can be read, and the curation in it is derived again.
    CurationReplay,
}

type Progress = Arc<dyn Fn(ProgressEvent) + Send + Sync>;

/// What the store held when this poll began.
struct StoredCatalog {
    store: Arc<CatalogStore>,
    cursor: Option<StoreRelease>,
    skips: Option<CurationSkipState>,
    /// See [`CatalogStore::has_complete_history`].
    complete: bool,
}

impl StoredCatalog {
    fn applied(&self) -> u64 {
        self.cursor.as_ref().map_or(0, |cursor| cursor.release)
    }
}

/// Downloaded releases, from the head backwards.
struct Walk {
    file: File,
    /// The number and size of each.
    parts: Vec<(u64, usize)>,
}

impl Walk {
    /// The bytes of the earliest release that is left.
    fn take_last(mut self) -> Result<(Self, Vec<u8>), String> {
        let (_, size) = self.parts.pop().ok_or("no release is left")?;
        let start: u64 = self.parts.iter().map(|(_, size)| *size as u64).sum();
        let mut bytes = vec![0; size];
        step("read release spool", self.file.seek(SeekFrom::Start(start)))?;
        step("read release spool", self.file.read_exact(&mut bytes))?;
        Ok((self, bytes))
    }
}

struct Replay {
    cursor: Option<StoreRelease>,
    /// Collects the replayed documents under a key list.
    chain: Option<Chain>,
    /// The signers of a snapshot used to resume a fixed-key catalog before proof.
    early_snapshot_signers: Option<[String; 2]>,
    rebuild_from: Option<u64>,
    cache_from: Option<u64>,
    current: Current,
    last_observation: i64,
    /// The curated rows on hold that the store has recorded. None if that is unknown.
    holds: Option<Value>,
    arrivals: Packer,
    rules: ReaderRules,
    skip_warnings: Vec<(u64, usize)>,
    last_skips: Option<CurationSkippedWire>,
}

/// A replay that is complete and ready for the store.
struct Finished {
    spool: Spool,
    retained: Retained,
    chain: Option<Chain>,
    skip_warnings: Vec<(u64, usize)>,
    last_skips: Option<CurationSkippedWire>,
}

impl Replay {
    fn new(
        cursor: Option<StoreRelease>,
        current: Current,
        recorded: Recorded,
        rules: ReaderRules,
        head_release: u64,
        rebuild_from: Option<u64>,
        chain: Option<Chain>,
    ) -> Result<Self, ReplayError> {
        // Snapshot replay may have to verify already applied releases before
        // reaching the cursor. Only a batch of new releases uses the cache.
        let applied = cursor.as_ref().map_or(0, |cursor| cursor.release);
        let cache_from = (head_release.saturating_sub(applied) > 1).then(|| applied + 1);
        let mut replay = Self {
            cursor,
            chain,
            early_snapshot_signers: None,
            rebuild_from,
            cache_from,
            current,
            last_observation: recorded.last_observation,
            holds: recorded.holds,
            rules,
            skip_warnings: Vec::new(),
            last_skips: None,
            arrivals: step("open release replay spool", Packer::new())?,
        };
        replay.note_document()?;
        Self::check_cursor(replay.cursor.as_ref(), replay.current.envelope())
            .map_err(ReplayError::Verification)?;
        if replay.cursor.is_none() || rebuild_from == Some(1) {
            let first = translate::arrival(
                None,
                None,
                replay.current.arrival_state(),
                &[],
                true,
                &mut replay.last_observation,
            )
            .map_err(ReplayError::Other)?;
            replay.spool(first, true, None)?;
        }
        Ok(replay)
    }

    fn note_document(&mut self) -> Result<(), ReplayError> {
        let Some(chain) = &mut self.chain else {
            return Ok(());
        };
        let document = Identity::new(self.current.envelope(), self.current.signatures());
        chain.add(document).map_err(ReplayError::OtherVersion)
    }

    fn finish(self) -> Result<Finished, String> {
        Ok(Finished {
            spool: step("finish release replay spool", self.arrivals.finish())?,
            retained: self.current.into_retained()?,
            chain: self.chain,
            skip_warnings: self.skip_warnings,
            last_skips: self.last_skips,
        })
    }

    fn check_cursor(
        cursor: Option<&StoreRelease>,
        envelope: &ReleaseEnvelope,
    ) -> Result<(), String> {
        if cursor.is_some_and(|cursor| {
            cursor.release == envelope.release
                && (cursor.state_hash != envelope.state_hash.to_string()
                    || cursor.curation_hash != envelope.curation_hash.to_string())
        }) {
            return Err("published history does not match the last applied release".into());
        }
        Ok(())
    }

    fn advance(&mut self, release: SignedRelease, keys: &ReleaseKeys) -> Result<(), ReplayError> {
        if self
            .cache_from
            .is_some_and(|from| release.envelope.release >= from)
        {
            self.cache_from = None;
            self.current.enable_hash_cache();
        }
        let previous_observed_at_ms = self.current.envelope().upstream_observed_at_ms;
        let before = self
            .current
            .advance(&release, keys, &self.rules)
            .map_err(|refused| match refused {
                Refused::Wrong(why) => ReplayError::Wrong(why),
                Refused::Other(why) => ReplayError::Verification(why),
            })?;
        self.note_document()?;
        Self::check_cursor(self.cursor.as_ref(), self.current.envelope())
            .map_err(ReplayError::Verification)?;
        let release_number = self.current.envelope().release;
        let append_upstream = self
            .cursor
            .as_ref()
            .is_none_or(|cursor| release_number > cursor.release);
        if append_upstream
            || self
                .rebuild_from
                .is_some_and(|first| release_number >= first)
        {
            let arrival = translate::arrival(
                Some(previous_observed_at_ms),
                before.as_ref(),
                self.current.arrival_state(),
                if append_upstream {
                    &release.change.upstream
                } else {
                    &[]
                },
                release.change.curation_set.is_some(),
                &mut self.last_observation,
            )
            .map_err(ReplayError::Other)?;
            self.spool(
                arrival,
                release.change.curation_set.is_some(),
                before.as_ref(),
            )?;
        }
        self.current.finish_release().map_err(ReplayError::Other)
    }

    fn spool(
        &mut self,
        mut arrival: ReleaseArrival,
        replaces_curation: bool,
        before: Option<&fusiform_release::ReceivedCuration>,
    ) -> Result<(), ReplayError> {
        let current = self.current.arrival_state();
        // Compared with the store, not with the release before: a build from before
        // the list was recorded can have applied a hold that is still in force.
        let holds = crate::curation::curated_holds(current.curation);
        if self.holds.as_ref() != Some(&holds) {
            let at = arrival.published_at_ms;
            crate::curation::record_curated_holds(&mut arrival.rows, &holds, at);
            self.holds = Some(holds);
        }
        let release = current.envelope.release;
        // The replay has checked this gap against the key list.
        let parent_across_gap = current
            .envelope
            .parent
            .filter(|parent| parent + 1 != release);
        let report = replaces_curation
            .then(|| {
                current.curation.skip_report(release).or_else(|| {
                    // SQL NULL means there is no report update. A clean
                    // replacement must explicitly clear an existing report.
                    before?.skip_report(release)?;
                    Some(CurationSkippedWire {
                        release,
                        count: 0,
                        entries: Vec::new(),
                    })
                })
            })
            .flatten();
        let skip = if let Some(report) = report {
            if report.count > 0 {
                self.skip_warnings.push((release, report.count));
            }
            let skip = CurationSkip {
                reader_revision: self.rules.revision(),
                report: step("encode curation skip report", serde_json::to_value(&report))?,
            };
            self.last_skips = Some(report);
            Some(skip)
        } else {
            None
        };
        step(
            "write release replay spool",
            arrival.spool_after(&mut self.arrivals, skip, parent_across_gap),
        )
        .map_err(ReplayError::Other)
    }
}

pub struct StorePoller {
    client: reqwest::Client,
    url: Url,
    keys: Arc<ReleaseKeys>,
    /// Set if a signing key list names the model keys instead.
    fleet: Option<Box<Fleet>>,
    verified: Option<Arc<Retained>>,
    rules: ReaderRules,
    last_skips: Option<CurationSkippedWire>,
    worker: ApplyWorker,
    machine: Machine,
    /// The whole catalog was installed again, perhaps under the same release number,
    /// and the rest of the module doesn't know yet.
    replaced: bool,
    outage: Outage,
    /// Why there was no current catalog before the history. The poll after it goes on
    /// without one, so this isn't part of an outage.
    current_failures: Named,
}

fn step<T, E: std::fmt::Display>(name: &str, value: Result<T, E>) -> Result<T, String> {
    value.map_err(|err| format!("{name}: {err}"))
}

fn check_head(envelope: &ReleaseEnvelope, head: &HeadBody) -> Result<(), String> {
    if envelope.release != head.release.get()
        || envelope.state_hash != head.state_hash
        || envelope.published_at_ms != head.published_at_ms
    {
        return Err(format!("verified release does not match {HEAD_PATH}"));
    }
    Ok(())
}

/// Check who signed the list of history files in a snapshot. Returns the key's name.
fn verify_attestation(
    file: &SnapshotFile,
    keys: &ReleasePolicy,
    path: &str,
) -> Result<String, String> {
    let attestation = file.snapshot.history_attestation.as_ref();
    let attestation = attestation.ok_or_else(|| format!("{path}: missing history_attestation"))?;
    let kid = &attestation.signatures.kid;
    let attestation_keys = keys.attestation(file, kid)?;
    step(
        "snapshot history attestation",
        verify_history_attestation(attestation, &file.snapshot.envelope, &attestation_keys),
    )?;
    Ok(kid.clone())
}

/// Tell the rest of the module which release the store holds now. `replaced` says that
/// another catalog can have come under the same number.
async fn adopt_release(
    store: &Arc<CatalogStore>,
    signals: &Arc<Signals>,
    release: u64,
    replaced: bool,
) {
    // The history of the same release is new content too.
    let is_known = signals.store_applied_release() == Some(release);
    if is_known && !replaced && !signals.history_is_loading() {
        return;
    }
    adopt_applied(store, signals, release, Signals::adopt_from_store).await;
}

/// Tell health and trust about the release that the store holds now. `read` is what
/// health takes over from the store.
async fn adopt_applied(
    store: &Arc<CatalogStore>,
    signals: &Arc<Signals>,
    release: u64,
    read: fn(&Signals, &CatalogStore, SourceId),
) {
    signals.record_store_applied_release(release);
    signals.poll_recorded();
    adopt_health(store, signals, move |signals, store| {
        if let Err(error) = signals.catalog_trust.first_release_committed(store) {
            signals.catalog_trust.record_result(Err(error));
        }
        read(signals, store, SourceId::ModelsDev);
    })
    .await;
}

/// Reads the whole catalog, also if nobody waits for it. It never replaces the result
/// of a count that began later.
fn count_models(
    store: &Arc<CatalogStore>,
    signals: &Arc<Signals>,
) -> impl Future<Output = ()> + Send + 'static {
    adopt_health(store, signals, |signals, store| {
        signals.adopt_counts(store, SourceId::ModelsDev);
    })
}

/// Begins at once, off the runtime.
fn adopt_health(
    store: &Arc<CatalogStore>,
    signals: &Arc<Signals>,
    read: impl FnOnce(&Signals, &CatalogStore) + Send + 'static,
) -> impl Future<Output = ()> + Send + 'static {
    let (store, signals) = (Arc::clone(store), Arc::clone(signals));
    let adopted = Arc::clone(&signals);
    let reading = tokio::task::spawn_blocking(move || read(&adopted, &store));
    async move {
        if let Err(error) = reading.await {
            tracing::warn!(error = %error, "could not adopt store health after poll");
            signals.adoption_failed();
        }
    }
}

/// What the store has already, as far as a replay on top of it must know.
struct Recorded {
    last_observation: i64,
    holds: Option<Value>,
}

impl Recorded {
    fn read(store: &CatalogStore, rebuilds: bool) -> Result<Self, String> {
        let last_observation = step(
            "read upstream observation watermark",
            store.latest_observation_id(),
        )?;
        let read = "read the curated rows on hold";
        let holds = step(read, crate::curation::recorded_curated_holds(store))?;
        // A rebuild first deletes the later curation rows, and with them perhaps
        // the newest list.
        let deletes = rebuilds && step(read, crate::curation::has_curated_holds_history(store))?;
        Ok(Self {
            last_observation,
            holds: (!deletes).then_some(holds),
        })
    }

    /// For an empty store, which gets the history base and then the replayed
    /// releases. The base has no hold list.
    fn nothing(last_observation: i64) -> Self {
        Self {
            last_observation,
            holds: Some(Value::Null),
        }
    }
}

/// TLS for catalog HTTP clients, shared by the reader and publisher tooling.
pub fn catalog_tls_config() -> rustls::ClientConfig {
    let mut config =
        cortexkit_tls::client_config(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .expect("the built-in roots and AWS-LC provider support catalog TLS");
    // Reqwest is built without HTTP/2.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

fn catalog_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .use_preconfigured_tls(catalog_tls_config())
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .user_agent(concat!("ck-fusiform/", env!("CARGO_PKG_VERSION")))
        // An explicit proxy disables reqwest's own environment proxy rules.
        .proxy(reqwest::Proxy::custom(|url| {
            download::proxy_for_url(url).map(|proxy| proxy.url())
        }))
}

impl StorePoller {
    pub fn new(url: Url, keys: ReleaseKeys) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: catalog_client().build()?,
            url,
            keys: Arc::new(keys),
            fleet: None,
            verified: None,
            rules: ReaderRules::default(),
            last_skips: None,
            worker: ApplyWorker::default(),
            machine: Machine::default(),
            replaced: false,
            outage: Outage::default(),
            current_failures: Named::default(),
        })
    }

    pub(crate) fn with_trust_root(
        url: Url,
        root: cortexkit_trust::TrustRoot,
        bundled_list: Option<Vec<u8>>,
    ) -> Result<Self, String> {
        let fleet = Fleet::new(&url, root, bundled_list)?;
        let mut poller = step("build store client", Self::new(url, ReleaseKeys::new()))?;
        poller.fleet = Some(Box::new(fleet));
        Ok(poller)
    }

    async fn download<'a>(&self, path: &'a str, kind: FileKind) -> Result<Download<'a>, String> {
        Download::get(&self.client, &self.url, path, kind).await
    }

    async fn download_bytes(
        &self,
        path: &str,
        kind: FileKind,
        progress: &Progress,
    ) -> Result<Vec<u8>, String> {
        Download::fetch(&self.client, &self.url, path, kind, |download| {
            download.bytes(progress)
        })
        .await
    }

    async fn json<T: DeserializeOwned + Send + 'static>(
        &self,
        name: &str,
        kind: FileKind,
        progress: &Progress,
    ) -> Result<T, String> {
        let bytes = self.download_bytes(name, kind, progress).await?;
        let path = name.to_owned();
        self.worker
            .run(name, move || step(&path, serde_json::from_slice(&bytes)))
            .await
    }

    async fn attested_file(
        &self,
        path: &str,
        attested: &HistoryFile,
        kind: FileKind,
        progress: &Progress,
    ) -> Result<Spool, String> {
        Download::fetch(&self.client, &self.url, path, kind, |download| {
            self.spool_attested_file(path, attested, progress, download)
        })
        .await
    }

    async fn spool_attested_file(
        &self,
        path: &str,
        attested: &HistoryFile,
        progress: &Progress,
        download: Download<'_>,
    ) -> Result<Spool, DownloadError> {
        let mut download = download.require_success().await?;
        let mut spool = self
            .worker
            .run(path, || step("open history download spool", Packer::new()))
            .await?;
        let mut digest = Hasher::default();
        // Batch streamed chunks so hashing and writing do not occupy a Tokio
        // worker or create a blocking job for every network frame.
        let mut pending = Vec::new();
        while let Some(chunk) = download.chunk(progress).await? {
            pending.extend_from_slice(&chunk);
            if pending.len() >= 1024 * 1024 {
                (spool, digest, pending) = self
                    .worker
                    .run(path, move || {
                        digest.update(&pending);
                        step("write history download spool", spool.write_all(&pending))?;
                        pending.clear();
                        Ok::<_, String>((spool, digest, pending))
                    })
                    .await?;
            }
        }
        let expected_hash = attested.sha256;
        let name = path.to_owned();
        let spool = self
            .worker
            .run(path, move || {
                digest.update(&pending);
                if digest.finish() != expected_hash {
                    return Err(format!(
                        "{name}: history file does not match its attested hash"
                    ));
                }
                step(&name, spool.write_all(&pending))?;
                step(&name, spool.finish())
            })
            .await?;
        Ok(spool)
    }

    fn policy(&self) -> Result<ReleasePolicy, String> {
        match &self.fleet {
            Some(fleet) => Ok(ReleasePolicy::Fleet(fleet.keys_in_force()?)),
            None => Ok(ReleasePolicy::Pinned(Arc::clone(&self.keys))),
        }
    }

    fn reader_rules(&self, policy: &ReleasePolicy) -> ReaderRules {
        match policy.fleet() {
            Some(keys) => self.rules.with_jumps(&keys.jumps),
            None => self.rules.clone(),
        }
    }

    async fn head(&self, progress: &Progress) -> Result<HeadBody, String> {
        Ok(self.signed_head(progress).await?.0)
    }

    /// The verified head and who signed it.
    async fn signed_head(&self, progress: &Progress) -> Result<(HeadBody, String), String> {
        let Head { head, signatures } = self.json(HEAD_PATH, FileKind::Head, progress).await?;
        let policy = self.policy()?;
        let signed = self
            .worker
            .run(HEAD_PATH, move || {
                let keys = policy.head(&signatures.kid)?;
                step(
                    &format!("{HEAD_PATH} signature"),
                    verify_head(&head, &signatures, &keys),
                )?;
                Ok::<_, String>((head, signatures.kid))
            })
            .await?;
        if i64::try_from(signed.0.release.get()).is_err() {
            return Err(format!(
                "{HEAD_PATH}: release is outside the supported SQLite integer range"
            ));
        }
        Ok(signed)
    }

    /// The bytes of one release, or `None` if only the signed history can have it.
    async fn release_file(
        &self,
        path: &str,
        number: u64,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<Option<Vec<u8>>, String> {
        // Only an absent object covered by the snapshot can use the
        // archive. Malformed releases and other fetch failures stay errors.
        // Under a key list, the number can also belong to a dropped release.
        let covered = number <= head.latest_snapshot || self.fleet.is_some();
        Download::fetch(
            &self.client,
            &self.url,
            path,
            FileKind::Release,
            |download| async move {
                if covered && download.missing() {
                    return Ok(None);
                }
                Ok(Some(download.bytes(progress).await?))
            },
        )
        .await
    }

    /// Follow `parent` from the head down to `from`, because the key list permits
    /// missing numbers between them. The files are kept, not verified: the caller
    /// replays them in order. `None` if they do not lead there.
    async fn walk_back(
        &self,
        from: u64,
        head: &HeadBody,
        limit: usize,
        progress: &Progress,
    ) -> Result<Option<Walk>, ReplayError> {
        #[derive(serde::Deserialize)]
        struct Parent {
            envelope: ReleaseEnvelope,
        }
        let mut walk = Walk {
            file: step("open release spool", tempfile::tempfile())?,
            parts: Vec::new(),
        };
        let mut number = head.release.get();
        while number > from {
            if walk.parts.len() == limit {
                return Ok(None);
            }
            let path = format!("v1/releases/{number}");
            let Some(bytes) = self.release_file(&path, number, head, progress).await? else {
                return Ok(None);
            };
            let label = path.clone();
            (walk, number) = self
                .worker
                .run(&path, move || {
                    let Parent { envelope } = step(&label, serde_json::from_slice(&bytes))
                        .map_err(ReplayError::Verification)?;
                    if envelope.release != number {
                        return Err(ReplayError::Verification(format!(
                            "{label}: wrong release number"
                        )));
                    }
                    step(&label, walk.file.write_all(&bytes))?;
                    walk.parts.push((number, bytes.len()));
                    Ok((walk, envelope.parent.unwrap_or(0)))
                })
                .await?;
        }
        Ok((number == from).then_some(walk))
    }

    /// Replay the releases up to the head. `None` if there are more than `limit`,
    /// or if they do not continue the replay.
    async fn suffix(
        &self,
        mut replay: Replay,
        head: &HeadBody,
        limit: usize,
        progress: &Progress,
    ) -> Result<Option<Replay>, ReplayError> {
        let policy = self.policy()?;
        let head_release = head.release.get();
        let from = replay.current.envelope().release;
        let skips = policy
            .fleet()
            .is_some_and(|keys| keys.may_skip_between(from, head_release));
        let mut walk = None;
        let numbers: Vec<u64> = if skips {
            let Some(found) = self.walk_back(from, head, limit, progress).await? else {
                return Ok(None);
            };
            let numbers = found.parts.iter().rev().map(|(number, _)| *number);
            let numbers = numbers.collect();
            walk = Some(found);
            numbers
        } else if head_release.saturating_sub(from) > limit as u64 {
            return Ok(None);
        } else {
            (from + 1..=head_release).collect()
        };
        for number in numbers {
            let file = format!("v1/releases/{number}");
            let bytes = if let Some(found) = walk.take() {
                let (rest, bytes) = self.worker.run(&file, move || found.take_last()).await?;
                walk = Some(rest);
                bytes
            } else {
                let found = self.release_file(&file, number, head, progress).await?;
                let Some(found) = found else {
                    return Ok(None);
                };
                found
            };
            let policy = policy.clone();
            let progress = Arc::clone(progress);
            let path = file.clone();
            replay = self
                .worker
                .run(&file, move || {
                    let release: SignedRelease = step(&path, serde_json::from_slice(&bytes))
                        .map_err(ReplayError::Verification)?;
                    if release.envelope.release != number {
                        return Err(ReplayError::Verification(format!(
                            "{path}: wrong release number"
                        )));
                    }
                    let keys = policy
                        .release(&release.signatures.kid, number)
                        .map_err(ReplayError::Verification)?;
                    replay.advance(release, &keys)?;
                    progress(ProgressEvent::Verified);
                    Ok(replay)
                })
                .await?;
        }
        check_head(replay.current.envelope(), head).map_err(ReplayError::Verification)?;
        Ok(Some(replay))
    }

    /// Read what the cutoffs in the key list approve: after which history file each
    /// one comes, and the release that has to be reached there. The new history has
    /// to start with the same files.
    async fn approved_ends(
        &self,
        policy: &ReleasePolicy,
        history: &[HistoryFile],
        progress: &Progress,
    ) -> Result<Vec<(usize, ReleaseEnvelope)>, String> {
        let mut ends = Vec::new();
        for cutoff in policy
            .fleet()
            .map(|keys| keys.cutoffs())
            .unwrap_or_default()
        {
            let path = format!("v1/snapshots/{}", cutoff.release);
            let bytes = self
                .download_bytes(&path, FileKind::Snapshot, progress)
                .await?;
            let end = self
                .worker
                .run(&path, move || ApprovedEnd::read(&bytes, &cutoff))
                .await?;
            if end.files.is_empty() || !history.starts_with(&end.files) {
                return Err(format!(
                    "the published history does not keep the files that the cutoff at release {} approves",
                    cutoff.release
                ));
            }
            ends.push((end.files.len() - 1, end.envelope));
        }
        Ok(ends)
    }

    /// Replay the signed history from the first release to the newest snapshot. The
    /// second value is the history base, for an empty store.
    async fn history(
        &self,
        head: &HeadBody,
        store: &Arc<CatalogStore>,
        cursor: Option<StoreRelease>,
        progress: &Progress,
        rebuild_from: Option<u64>,
        chain: Option<Chain>,
    ) -> Result<(Replay, Option<Spool>), ReplayError> {
        let policy = self.policy()?;
        let snapshot_number = head.latest_snapshot;
        let head_release = head.release.get();
        let path = format!("v1/snapshots/{snapshot_number}");
        let mut file = self.snapshot(snapshot_number, progress).await?;
        let rules = self.reader_rules(&policy);
        let (keys, jumps) = (policy.clone(), Arc::clone(&rules.jumps));
        let snapshot_path = path.clone();
        // Keep only the signed envelope and file list before replaying history.
        let (envelope, attestation) = self
            .worker
            .run(&path, move || {
                let kid = &file.snapshot.signatures.kid;
                let release_keys = keys.release(kid, snapshot_number)?;
                state::verify_snapshot(&mut file.snapshot, &release_keys, &jumps)?;
                verify_attestation(&file, &keys, &snapshot_path)?;
                let snapshot = file.snapshot;
                Ok::<_, String>((
                    snapshot.envelope,
                    snapshot.history_attestation.expect("checked above"),
                ))
            })
            .await?;
        let (base, days) = validate_history_files(&attestation.body.history)?;
        let ends = self
            .approved_ends(&policy, &attestation.body.history, progress)
            .await?;
        let check_end = |index: usize, reached: &ReleaseEnvelope| {
            let mut ends = ends.iter().filter(|(end, _)| *end == index);
            match ends.find(|(_, approved)| approved != reached) {
                Some((_, approved)) => Err(format!(
                    "the published history does not reach the state that the cutoff at release {} approves",
                    approved.release
                )),
                None => Ok(()),
            }
        };

        let first: SignedRelease = self
            .json("v1/releases/1", FileKind::Release, progress)
            .await?;
        if first.envelope.release != 1 {
            return Err("v1/releases/1: wrong release number".to_owned().into());
        }
        let keys = policy.clone();
        let stamp = Arc::clone(progress);
        let first_rules = rules.clone();
        let cache_genesis = cursor.is_none() && head_release > 1;
        let first = self
            .worker
            .run("verify release 1", move || {
                let keys = keys.release(&first.signatures.kid, 1)?;
                let first = Current::first(first, &keys, &first_rules, cache_genesis)?;
                stamp(ProgressEvent::Verified);
                Ok::<_, String>(first)
            })
            .await?;
        check_end(0, first.envelope())?;
        let tables = if cursor.is_none() {
            Some(
                self.attested_file(HISTORY_BASE_PATH, base, FileKind::HistoryBase, progress)
                    .await?,
            )
        } else {
            None
        };
        let store = Arc::clone(store);
        let (mut replay, tables) = self
            .worker
            .run("start signed history replay", move || {
                let mut tables = tables;
                let recorded = match tables.as_mut() {
                    Some(spool) => Recorded::nothing(step(
                        HISTORY_BASE_PATH,
                        CatalogStore::history_observation_watermark(spool),
                    )?),
                    None => Recorded::read(&store, rebuild_from.is_some())?,
                };
                let replay = Replay::new(
                    cursor,
                    first,
                    recorded,
                    rules,
                    head_release,
                    rebuild_from,
                    chain,
                )?;
                Ok::<_, String>((replay, tables))
            })
            .await?;

        for (index, file) in days.iter().enumerate() {
            let path = format!("v1/history/{}", file.file);
            // validate_history_files already checked every day path and their order.
            let day = history_day_name(&file.file)
                .ok_or_else(|| "history day path is invalid".to_owned())?
                .to_owned();
            let mut input = self
                .attested_file(&path, file, FileKind::HistoryDay, progress)
                .await?;
            let policy = policy.clone();
            let progress = Arc::clone(progress);
            let history_path = path.clone();
            let is_early = self.has_early_catalog();
            replay = self
                .worker
                .run(&path, move || {
                    let mut wrong = None;
                    let read = history_day::read(&mut input, &day, |release| {
                        let number = release.envelope.release;
                        let advanced = policy
                            .release(&release.signatures.kid, number)
                            .map_err(ReplayError::Wrong)
                            .and_then(|keys| replay.advance(release, &keys));
                        if matches!(advanced, Err(ReplayError::Wrong(_))) {
                            wrong = Some(number);
                        }
                        advanced?;
                        progress(ProgressEvent::Verified);
                        Ok(())
                    });
                    let Err(why) = step(&history_path, read) else {
                        return Ok(replay);
                    };
                    // An active key names the hash of this file, so nobody else wrote
                    // it. But what this build can't read has other hashes here too.
                    let Some(number) = wrong.filter(|_| is_early) else {
                        return Err(ReplayError::Other(why));
                    };
                    step(&history_path, input.rewind())?;
                    Err(if history_day::understands(input, number) {
                        ReplayError::Contradicts(format!(
                            "the published history is wrong at release {number}: {why}; {}",
                            early::MISUSED
                        ))
                    } else {
                        ReplayError::Other(why)
                    })
                })
                .await?;
            check_end(index + 1, replay.current.envelope())?;
        }
        let reached = replay.current.envelope();
        let missed = if reached.release != snapshot_number {
            Some("snapshot history does not end at the attested release")
        } else if reached != &envelope {
            Some("verified history does not reproduce the snapshot envelope")
        } else {
            None
        };
        if let Some(missed) = missed {
            let chain = replay.chain.as_ref();
            let contradiction = chain.and_then(|c| self.contradiction_in(c, snapshot_number));
            return Err(match contradiction {
                Some(why) => ReplayError::Contradicts(format!("{missed}: {why}")),
                None => missed.to_owned().into(),
            });
        }
        if let Some((chain, keys)) = replay.chain.as_mut().zip(policy.fleet()) {
            chain.attest(attestation.signatures.kid, keys.cutoffs());
        }
        Ok((replay, tables))
    }

    async fn snapshot(&self, number: u64, progress: &Progress) -> Result<SnapshotFile, String> {
        let path = format!("v1/snapshots/{number}");
        let bytes = self
            .download_bytes(&path, FileKind::Snapshot, progress)
            .await?;
        let label = path.clone();
        let needs_digests = self.fleet.is_some();
        self.worker
            .run(&path, move || {
                let file = step(&label, SnapshotFile::decode(&bytes, needs_digests))?;
                if file.snapshot.envelope.release != number {
                    return Err(format!("{label}: envelope names a different release"));
                }
                Ok(file)
            })
            .await
    }

    async fn read_stored(&self, store: &Arc<CatalogStore>) -> Result<StoredCatalog, PollError> {
        let reader = Arc::clone(store);
        let (cursor, skips, complete) = self
            .worker
            .run("read store cursor", move || {
                let cursor =
                    PollError::store_step("read store cursor", reader.latest_store_release())?;
                let skips = PollError::store_step(
                    "read curation skip markers",
                    reader.curation_skip_state(),
                )?;
                let complete =
                    PollError::store_step("read the first release", reader.has_complete_history())?;
                Ok::<_, PollError>((cursor, skips, complete))
            })
            .await?;
        Ok(StoredCatalog {
            store: Arc::clone(store),
            cursor,
            skips,
            complete,
        })
    }

    /// Continue from the stored releases, with the state in memory or with the newest
    /// snapshot. `None` if only the signed history leads to the head.
    async fn resume(
        &mut self,
        stored: &StoredCatalog,
        head: &HeadBody,
        chain: Option<Chain>,
        limit: usize,
        progress: &Progress,
    ) -> Result<Option<Replay>, ReplayError> {
        let Some(cursor) = stored.cursor.clone() else {
            return Ok(None);
        };
        let policy = self.policy()?;
        let rules = self.reader_rules(&policy);
        let head_release = head.release.get();
        let retained = self.verified.clone();
        if let Some(retained) = retained.filter(|retained| retained.matches_cursor(&cursor)) {
            let (store, cursor) = (Arc::clone(&stored.store), cursor.clone());
            let (rules, chain) = (rules.clone(), chain.clone());
            let replay = self
                .worker
                .run("start retained store replay", move || {
                    let recorded = Recorded::read(&store, false)?;
                    let current = retained.start_replay().map_err(ReplayError::Verification)?;
                    Replay::new(
                        Some(cursor),
                        current,
                        recorded,
                        rules,
                        head_release,
                        None,
                        chain,
                    )
                })
                .await;
            let warm = match replay {
                Ok(replay) => self.suffix(replay, head, limit, progress).await,
                Err(error) => Err(error),
            };
            match warm {
                Ok(Some(replay)) => return Ok(Some(replay)),
                Ok(None) => {}
                Err(error) => {
                    // Keep the state on transport or disk failure. If
                    // verification fails, let the next poll rebuild it from
                    // a signed snapshot or archived history.
                    if matches!(error, ReplayError::Verification(_) | ReplayError::Wrong(_)) {
                        self.verified = None;
                    }
                    return Err(error);
                }
            }
        }
        if cursor.release < head.latest_snapshot {
            return Ok(None);
        }
        let file = self.snapshot(head.latest_snapshot, progress).await?;
        let pinned = self.serving_pinned();
        let store = Arc::clone(&stored.store);
        let stamp = Arc::clone(progress);
        // Releases through the cursor rebuild the state and check
        // its hashes; only newer releases enter the SQLite spool.
        let replay = self
            .worker
            .run("start snapshot replay", move || {
                let early_snapshot_signers = if pinned {
                    let kid = &file.snapshot.signatures.kid;
                    let attester = verify_attestation(&file, &policy, "snapshot")?;
                    let active = policy.fleet().expect("a pinned upgrade uses a list");
                    active.active(kid)?;
                    active.active(&attester)?;
                    Some([kid.clone(), attester])
                } else {
                    None
                };
                let snapshot = file.snapshot;
                let kid = &snapshot.signatures.kid;
                let keys = policy.release(kid, snapshot.envelope.release)?.into_owned();
                let current = Current::from_snapshot(snapshot, &keys, &rules)?;
                let recorded = Recorded::read(&store, false)?;
                let mut replay = Replay::new(
                    Some(cursor),
                    current,
                    recorded,
                    rules,
                    head_release,
                    None,
                    chain,
                )?;
                replay.early_snapshot_signers = early_snapshot_signers;
                stamp(ProgressEvent::Verified);
                Ok::<_, ReplayError>(replay)
            })
            .await?;
        self.suffix(replay, head, limit, progress).await
    }

    /// Keep the state for the next poll, and report the curation entries that this
    /// build does not know.
    fn adopt_replay(
        &mut self,
        retained: Retained,
        skip_warnings: Vec<(u64, usize)>,
        last_skips: Option<CurationSkippedWire>,
        persisted: Option<CurationSkippedWire>,
    ) {
        self.verified = Some(Arc::new(retained));
        for (release, count) in skip_warnings {
            tracing::warn!(count, release, "skipped unrecognized curation entries");
        }
        self.last_skips = match last_skips {
            Some(CurationSkippedWire { count: 0, .. }) => None,
            Some(report) => Some(report),
            None => persisted,
        };
    }

    /// The report of skipped entries that the store holds, unless another build of
    /// this reader wrote it.
    fn persisted_report(
        &self,
        stored: &StoredCatalog,
    ) -> Result<Option<CurationSkippedWire>, String> {
        let skips = stored.skips.as_ref();
        skips
            .filter(|skips| skips.reader_revision == self.rules.revision())
            .and_then(|skips| skips.latest_report.clone())
            .map(|report| {
                step(
                    "decode curation skip report",
                    serde_json::from_value(report),
                )
            })
            .transpose()
    }

    /// Verify the store head and return the release now held locally.
    pub async fn poll(&mut self, store: &Arc<CatalogStore>) -> Result<u64, String> {
        Ok(self.poll_with_progress(store, |_| {}).await?)
    }

    async fn poll_with_progress(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: impl Fn(ProgressEvent) + Send + Sync + 'static,
    ) -> Result<u64, PollError> {
        let progress: Progress = Arc::new(progress);
        if self.fleet.is_some() {
            self.poll_fleet(store, &progress).await
        } else {
            self.poll_pinned(store, &progress).await
        }
    }

    async fn poll_pinned(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        let head = self.head(progress).await?;
        let stored = self.read_stored(store).await?;
        let rebuild =
            stored
                .skips
                .as_ref()
                .zip(stored.cursor.as_ref())
                .and_then(|(skips, cursor)| {
                    (skips.reader_revision != self.rules.revision()).then(|| CurationRebuild {
                        first_release: skips.first_release,
                        cursor: cursor.clone(),
                    })
                });
        let persisted = self.persisted_report(&stored)?;
        let (applied, release) = (stored.applied(), head.release.get());
        if applied > release {
            return Err(format!("{HEAD_PATH}: store head moved backwards").into());
        }
        if !stored.complete {
            let serves = stored.cursor.is_some();
            let installed = self.install_history(store, &head, progress).await;
            return installed.map_err(|error| match error {
                PollError::Store(why) if serves && keeps_history_away(&why) => {
                    PollError::History(why)
                }
                error => error,
            });
        }
        if applied == release {
            if stored
                .cursor
                .as_ref()
                .is_none_or(|cursor| cursor.state_hash != head.state_hash.to_string())
            {
                return Err(format!("{HEAD_PATH}: same release has a different state hash").into());
            }
            if rebuild.is_none() {
                self.last_skips = persisted;
                return Ok(applied);
            }
        }
        let resumed = if rebuild.is_none() {
            self.resume(&stored, &head, None, usize::MAX, progress)
                .await?
        } else {
            progress(ProgressEvent::CurationReplay);
            None
        };
        let (replay, base) = match resumed {
            Some(replay) => (replay, None),
            None => {
                // Reproduce the signed archive to recover release history
                // before the snapshot, including the first skip on upgrade.
                let first = rebuild.as_ref().map(|plan| plan.first_release);
                let (replay, base) = self
                    .history(&head, store, stored.cursor.clone(), progress, first, None)
                    .await?;
                let replay = self
                    .suffix(replay, &head, usize::MAX, progress)
                    .await?
                    .ok_or_else(|| "release beyond the snapshot is missing".to_owned())?;
                (replay, base)
            }
        };
        let store = Arc::clone(store);
        // All network and verification work finishes before the store's
        // single-writer lock is taken, so no download waits under it. SQLite
        // then imports the verified spool in one transaction.
        let done = self
            .worker
            .run("commit verified store history", move || {
                let mut done = replay.finish()?;
                PollError::store_step(
                    "commit verified store history",
                    store.apply_spooled_store_releases(base, &mut done.spool, release, rebuild),
                )?;
                crate::allocator::trim();
                Ok::<_, PollError>(done)
            })
            .await?;
        self.adopt_replay(
            done.retained,
            done.skip_warnings,
            done.last_skips,
            persisted,
        );
        Ok(release)
    }

    /// Keep the store at the published head. `installed` runs once, when the store has
    /// a catalog to serve.
    pub async fn run(
        mut self,
        store: Arc<CatalogStore>,
        signals: Arc<Signals>,
        installed: impl FnOnce(),
    ) {
        let mut installed = Some(installed);
        let mut serves = move || {
            if let Some(installed) = installed.take() {
                installed();
            }
        };
        self.use_signals(&signals);
        // A stopped installation can leave a whole database behind.
        let leftovers = Arc::clone(&store);
        let _ =
            tokio::task::spawn_blocking(move || Scratch::remove_leftovers(leftovers.path())).await;
        Self::acknowledge_restore(&store, &signals).await;

        let now = Instant::now();
        let mut local = tokio::time::interval_at(now + LOCAL_INTERVAL, LOCAL_INTERVAL);
        local.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut deadline = PollDeadline::after(now, crate::route::now_ms(), 0);
        let mut interval_ms = RETRY_INTERVAL_MS;
        loop {
            let local_tick = tokio::select! {
                _ = local.tick() => true,
                _ = tokio::time::sleep_until(deadline.monotonic) => false,
                () = self.wakes_early(&signals) => false,
            };
            if local_tick {
                Self::acknowledge_restore(&store, &signals).await;
                if !deadline.due(Instant::now(), crate::route::now_ms()) {
                    if interval_ms == RETRY_INTERVAL_MS {
                        continue;
                    }
                    // The daemon may already know a signing key was withdrawn.
                    if !self.cached_keys_need_poll(&store, &signals).await {
                        continue;
                    }
                    signals.set_store_poll_interval_ms(RETRY_INTERVAL_MS);
                }
            }
            let started = Instant::now();
            let wall_ms = crate::route::now_ms();
            if self.serve_current_first(&store, &signals).await {
                serves();
            }
            let succeeded = self.poll_tick(&store, &signals).await;
            interval_ms = self.poll_interval(succeeded, &signals).await;
            signals.set_store_poll_interval_ms(interval_ms);
            if succeeded {
                serves();
            }
            deadline = PollDeadline::after(started, wall_ms, spread_out(interval_ms));
        }
    }

    async fn poll_interval(&self, succeeded: bool, signals: &Signals) -> i64 {
        use fusiform_protocol::CatalogTrustState::Verified;

        if succeeded
            && signals.store_applied_release().is_some()
            && !signals.history_is_loading()
            && signals.catalog_read_refusal().is_none()
            && signals
                .catalog_trust
                .snapshot()
                .is_some_and(|status| status.trust.state == Verified && !status.proof_pending)
            && self.fleet_is_current().await
        {
            POLL_INTERVAL_MS
        } else {
            RETRY_INTERVAL_MS
        }
    }

    async fn cached_keys_need_poll(
        &mut self,
        store: &Arc<CatalogStore>,
        signals: &Signals,
    ) -> bool {
        self.check_cached_keys(store).await
            && self.poll_interval(true, signals).await == RETRY_INTERVAL_MS
    }

    async fn acknowledge_restore(store: &CatalogStore, signals: &Signals) {
        if signals.restore_ack_pending() {
            let path = store
                .path()
                .with_file_name(crate::restore::RESTORED_FILE_NAME);
            let deleted =
                tokio::task::spawn_blocking(move || crate::restore::acknowledge(&path)).await;
            if matches!(deleted, Ok(true)) {
                signals.set_restore_ack_pending(false);
            }
        }
    }

    async fn poll_tick(&mut self, store: &Arc<CatalogStore>, signals: &Arc<Signals>) -> bool {
        signals.attempted(crate::route::now_ms());
        let progress = Arc::clone(signals);
        let result = self
            .poll_with_progress(store, move |event| {
                progress.store_replay_progress(crate::route::now_ms());
                if event == ProgressEvent::CurationReplay {
                    progress.curation_replay_began();
                }
            })
            .await;
        let succeeded = result.is_ok();
        let done = match result {
            Ok(release) => {
                signals.set_curation_skipped(self.last_skips.clone());
                let replaced = std::mem::take(&mut self.replaced);
                adopt_release(store, signals, release, replaced).await;
                signals.store_head_checked(crate::route::now_ms());
                signals.store_poll_result(None);
                self.outage.ended();
                true
            }
            Err(PollError::Store(error)) => {
                self.outage.failed(&error, false);
                signals.store_poll_result(Some(error));
                false
            }
            Err(PollError::Trust(error)) => {
                self.outage.failed(&error, true);
                signals.store_trust_poll_failure(error);
                false
            }
            Err(PollError::History(error)) => {
                self.outage.failed(&error, false);
                signals.history_poll_failure(error);
                false
            }
            Err(PollError::Database {
                detail,
                cause,
                trust_blocked,
            }) => {
                self.outage.failed(&detail, trust_blocked);
                signals.store_poll_error_with_cause(detail, *cause, trust_blocked);
                false
            }
        };
        // Last, so that health never sees the time in between as a problem.
        signals.curation_replay_ended(succeeded);
        done
    }
}
