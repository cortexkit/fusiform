//! Fetch and verify the published chain before offering it to the history store.

mod applied_proof;
mod applied_record;
mod apply_worker;
mod archive;
mod current;
mod daemon_list;
mod download;
mod history_day;
mod key_list;
mod key_trust;
mod model_keys;
mod rebuild;
mod retained;
mod start_proof;
mod state;
#[cfg(test)]
mod tests;
mod translate;

use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use fusiform_protocol::CurationSkippedWire;
use fusiform_release::{
    history_day_name, validate_history_files, verify_head, verify_history_attestation, Hash, Head,
    HeadBody, HistoryAttestation, HistoryFile, ReleaseEnvelope,
};
use fusiform_store::{
    CatalogStore, CurationRebuild, CurationSkip, CurationSkipState, DigestFrom, ReleaseArrival,
    SignedFingerprint, StoreRelease,
};
use reqwest::Url;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::{signals::Signals, source::ReleaseKeys};
use applied_proof::{ApprovedHistory, Checked, Extent, Identity, SignerProbe, TwoVersions};
use applied_record::RecordKeeper;
pub use applied_record::{DaemonVault, VaultFailure, VaultRoute};
use apply_worker::ApplyWorker;
use archive::Archive;
use cortexkit_trust::VerifiedKeyList;
pub use current::VerifiedStoreHead;
pub use daemon_list::{
    request_body as key_list_request_body, EarlyList, KeyListError, KeyListReply, KeyListRoute,
    Refresh, TRUST_KEYS_GET_OP,
};
use download::{Download, FileKind, CONNECT_TIMEOUT, READ_TIMEOUT};
pub use fusiform_release::validate_judgments;
use key_list::Offer;
pub use key_trust::StartCheck;
use key_trust::TrustLink;
use model_keys::{
    extend_signed_prefix, signed_prefix, ModelKeys, ModelPolicy, ReleasePolicy, SnapshotFile,
};
use retained::{Current, PackedSnapshot, Retained};
use state::{ReaderRules, SignedRelease, SignedSnapshot, Verified};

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
const FIRST_RELEASE_PATH: &str = "v1/releases/1";
pub(crate) const POLL_INTERVAL_MS: i64 = 60_000;
const INTERVAL: Duration = Duration::from_millis(POLL_INTERVAL_MS as u64);

enum ReplayError {
    Verification(String),
    Other(String),
}

#[derive(Clone, Debug)]
enum PollError {
    Store(String),
    Trust(String),
    /// The key list withdraws the applied catalog, and no later list can restore it.
    Withdrawn(String),
    /// Local catalog data does not match its signed history. Signing keys are not involved.
    Damaged(String),
    /// The applied release and the published one differ, and both are signed.
    TwoVersions(Box<TwoVersions>),
    /// The stored catalog could not be replaced, and is still refused.
    NotRebuilt {
        reason: String,
        /// Free bytes that another try needs, if there was too little room.
        needs: Option<u64>,
    },
    Unproven(String),
    /// What this poll started from no longer holds. Start it again.
    Recheck(String),
    /// The store now holds the approved history up to this release, and the poll
    /// has to start again from there.
    Restored(u64),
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
            | PollError::Withdrawn(detail)
            | PollError::Damaged(detail)
            | PollError::NotRebuilt { reason: detail, .. }
            | PollError::Unproven(detail)
            | PollError::Recheck(detail) => detail,
            PollError::TwoVersions(found) => found.reason(),
            PollError::Restored(release) => format!("restored approved release {release}"),
        }
    }
}

impl From<ReplayError> for String {
    fn from(error: ReplayError) -> Self {
        match error {
            ReplayError::Verification(detail) | ReplayError::Other(detail) => detail,
        }
    }
}

impl From<ReplayError> for PollError {
    fn from(error: ReplayError) -> Self {
        Self::Store(error.into())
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
}

type Progress = Arc<dyn Fn(ProgressEvent) + Send + Sync>;

/// What the store held when this poll began.
struct StoredCatalog {
    store: Arc<CatalogStore>,
    cursor: Option<StoreRelease>,
    skips: Option<CurationSkipState>,
    /// The signers this process has proven, or else the ones saved in the
    /// local signer record.
    identities: Arc<Vec<Identity>>,
}

impl StoredCatalog {
    fn applied(&self) -> u64 {
        self.cursor.as_ref().map_or(0, |cursor| cursor.release)
    }
}

/// The applied releases, judged under a key list that is now saved.
struct SettledKeys {
    seq: u64,
    identities: Arc<Vec<Identity>>,
}

/// Which releases a replay has to reach.
#[derive(Clone, Copy)]
enum Target {
    /// The signed head the store publishes now.
    Published,
    /// The applied release, from local copies of the signed files. This checks
    /// what is stored and authorizes nothing new, so it needs no signed head.
    Stored { snapshot: u64 },
    /// The end of the history that the key list approves. The cutoff in the list
    /// names it, so it needs no signed head either.
    Approved { snapshot: u64 },
}

/// The history files that a replay read, and the signed list that names them.
struct SignedDays {
    files: BTreeSet<String>,
    attestation: HistoryAttestation,
}

struct Applied {
    target: Target,
    cursor: Option<StoreRelease>,
    skips: Option<CurationSkipState>,
    known: Option<Identity>,
    require_archive: bool,
    /// Set after a restart, when the stored rows still have to be proven.
    restart_proof: Option<rebuild::Rules>,
    identities: Arc<Vec<Identity>>,
    trust: TrustLink,
}

/// Downloaded releases, from the head backwards.
struct Walk {
    file: File,
    /// The number and size of each, and whether it was a local copy.
    parts: Vec<(u64, usize, bool)>,
}

impl Walk {
    /// The bytes of the earliest release that is left.
    fn take_last(mut self) -> Result<(Self, (Vec<u8>, bool)), String> {
        let (_, size, local) = self.parts.pop().ok_or("no release is left")?;
        let start: u64 = self.parts.iter().map(|(_, size, _)| *size as u64).sum();
        let mut bytes = vec![0; size];
        step("read release spool", self.file.seek(SeekFrom::Start(start)))?;
        step("read release spool", self.file.read_exact(&mut bytes))?;
        Ok((self, (bytes, local)))
    }
}

struct ProofSpool {
    cursor: u64,
    live_observation: i64,
    /// The last release up to the cursor, and where its entries end.
    reached: Option<(u64, u64)>,
    /// A release after the cursor was replayed.
    passed: bool,
}

struct Replay {
    cursor: Option<StoreRelease>,
    cursor_prefix: Option<Hash>,
    signed_prefix: Option<Hash>,
    /// The releases applied here, to compare with the ones replayed.
    known: Option<Arc<Vec<Identity>>>,
    /// Set to the number of a release whose replayed document is another one.
    other_version: Arc<AtomicU64>,
    identities: Vec<Identity>,
    proof_spool: Option<ProofSpool>,
    rebuild_from: Option<u64>,
    cache_from: Option<u64>,
    current: Current,
    last_observation: i64,
    arrivals: BufWriter<File>,
    rules: ReaderRules,
    skip_warnings: Vec<(u64, usize)>,
    last_skips: Option<CurationSkippedWire>,
}

impl Replay {
    fn new(
        cursor: Option<StoreRelease>,
        current: Current,
        last_observation: i64,
        rules: ReaderRules,
        head_release: u64,
        rebuild_from: Option<u64>,
    ) -> Result<Self, ReplayError> {
        Self::check_cursor(cursor.as_ref(), current.envelope())
            .map_err(ReplayError::Verification)?;
        // Snapshot replay may have to verify already applied releases before
        // reaching the cursor. Only a batch of new releases uses the cache.
        let applied = cursor.as_ref().map_or(0, |cursor| cursor.release);
        let cache_from = (head_release.saturating_sub(applied) > 1).then(|| applied + 1);
        let mut replay = Self {
            cursor,
            cursor_prefix: None,
            signed_prefix: None,
            known: None,
            other_version: Arc::default(),
            identities: Vec::new(),
            proof_spool: None,
            rebuild_from,
            cache_from,
            current,
            last_observation,
            rules,
            skip_warnings: Vec::new(),
            last_skips: None,
            arrivals: BufWriter::new(
                step("open release replay spool", tempfile::tempfile())
                    .map_err(ReplayError::Other)?,
            ),
        };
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

    fn start_signed_prefix(&mut self, applied: Option<Hash>) -> Result<(), String> {
        self.check_document()?;
        self.signed_prefix = Some(extend_signed_prefix(None, self.current.envelope()));
        self.identities.push(Identity::new(
            self.current.envelope(),
            self.current.signatures(),
        ));
        self.cursor_prefix = applied;
        self.check_cursor_prefix()
    }

    fn capture_proof_boundary(&mut self) -> Result<(), String> {
        let release = self.current.envelope().release;
        if let Some(proof) = self
            .proof_spool
            .as_mut()
            .filter(|proof| release <= proof.cursor)
        {
            let end = step(
                "locate applied release in spool",
                self.arrivals.stream_position(),
            )?;
            proof.reached = Some((release, end));
        }
        Ok(())
    }

    /// Releases after the cursor continue its rows, so their observations come
    /// after every one that this computer has recorded.
    fn leave_proof_boundary(&mut self) {
        let release = self.current.envelope().release;
        if let Some(proof) = self
            .proof_spool
            .as_mut()
            .filter(|proof| release > proof.cursor && !proof.passed)
        {
            proof.passed = true;
            // Without the applied release, the rows after `reached` are replaced.
            if proof.reached.is_some_and(|(last, _)| last == proof.cursor) {
                self.last_observation = self.last_observation.max(proof.live_observation);
            }
        }
    }

    fn check_document(&self) -> Result<(), String> {
        let document = self.current.envelope();
        let known = self
            .known
            .as_ref()
            .and_then(|known| applied_proof::at(known, document.release));
        if known.is_some_and(|known| known.envelope != *document) {
            self.other_version
                .store(document.release, Ordering::Relaxed);
            return Err(applied_proof::two_versions(document.release));
        }
        Ok(())
    }

    fn check_cursor_prefix(&self) -> Result<(), String> {
        if self
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.release == self.current.envelope().release)
            && self
                .cursor_prefix
                .is_some_and(|known| Some(known) != self.signed_prefix)
        {
            return Err("published history does not preserve the applied signed prefix".into());
        }
        Ok(())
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
        let before = self.current.envelope().release;
        if let Some(cursor) = &self.cursor {
            if before < cursor.release && release.envelope.release > cursor.release {
                return Err(ReplayError::Other(format!(
                    "release {} has parent {before}: the applied release {} is not in the published chain",
                    release.envelope.release, cursor.release
                )));
            }
        }
        let previous_observed_at_ms = self.current.envelope().upstream_observed_at_ms;
        let before = self
            .current
            .advance(&release, keys, &self.rules)
            .map_err(ReplayError::Verification)?;
        self.check_document().map_err(ReplayError::Verification)?;
        Self::check_cursor(self.cursor.as_ref(), self.current.envelope())
            .map_err(ReplayError::Verification)?;
        if self.signed_prefix.is_some() {
            self.signed_prefix = Some(extend_signed_prefix(
                self.signed_prefix,
                self.current.envelope(),
            ));
            self.identities
                .push(Identity::new(self.current.envelope(), &release.signatures));
        }
        self.check_cursor_prefix()
            .map_err(ReplayError::Verification)?;
        self.leave_proof_boundary();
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
        self.capture_proof_boundary()?;
        self.current.finish_release().map_err(ReplayError::Other)
    }

    fn spool(
        &mut self,
        arrival: ReleaseArrival,
        replaces_curation: bool,
        before: Option<&fusiform_release::ReceivedCuration>,
    ) -> Result<(), ReplayError> {
        let current = self.current.arrival_state();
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
    key_list: Option<key_list::Reader>,
    daemon: Option<daemon_list::DaemonLists>,
    model_policy: Option<Arc<ModelPolicy>>,
    verified_list: Option<[u8; 32]>,
    verified_prefix: Option<Hash>,
    verified: Option<Arc<Retained>>,
    applied_identities: Option<Arc<Vec<Identity>>>,
    proof_pending: bool,
    withdrawn: bool,
    signer_probe: Option<Arc<SignerProbe>>,
    /// See the field of the same name in `Replay`.
    other_version: Arc<AtomicU64>,
    /// A release has two signed versions, and the stored rows were not compared
    /// with the approved one yet.
    conflict: bool,
    /// The key list does not approve all of the applied releases.
    unapproved: bool,
    /// Why a stored release is refused, when its signer was not known here and
    /// only the signed archive could name it.
    refused_rows: Option<String>,
    archive: Option<Archive>,
    /// Cleared when a check from the local files failed, until a download
    /// replaced them.
    archive_trusted: bool,
    /// How many release files may gather after the local snapshot.
    archive_limit: usize,
    /// How many releases a poll follows back from the head to find the applied
    /// one, before it uses the newest snapshot instead.
    walk_limit: usize,
    /// A verified local copy was not the published file.
    stale_local: AtomicBool,
    /// The newest snapshot that the last verified head named.
    published_snapshot: u64,
    record: Option<RecordKeeper>,
    fingerprint: Option<SignedFingerprint>,
    /// The vault record this process started from, or saved since.
    start_record: Option<applied_record::StartRecord>,
    /// Set when the last full check replaced the stored rows, with the fault to
    /// report for it.
    repaired: Option<Option<String>>,
    retry: rebuild::Retry,
    machine: rebuild::Machine,
    /// The checks that need no network ran once in this process.
    start_checked: bool,
    recovery: Option<PollError>,
    rules: ReaderRules,
    last_skips: Option<CurationSkippedWire>,
    worker: ApplyWorker,
}

fn step<T, E: std::fmt::Display>(name: &str, value: Result<T, E>) -> Result<T, String> {
    value.map_err(|err| format!("{name}: {err}"))
}

impl Target {
    /// The release that only an active key may sign, or none for stored ones.
    fn newest(self, head: &HeadBody) -> u64 {
        match self {
            Self::Published => head.release.get(),
            Self::Stored { .. } | Self::Approved { .. } => 0,
        }
    }
}

struct HashingWriter<W> {
    inner: W,
    digest: Sha256,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.digest.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Keep a downloaded signed file for a later check. Without the copy that check
/// downloads it again, so a failure here never fails the poll.
fn keep_copy(archive: Option<&Archive>, name: &str, body: impl Read) -> bool {
    let Some(archive) = archive else {
        return false;
    };
    if let Err(error) = archive.save(name, body) {
        eprintln!("fusiform: could not keep a local copy of {name}: {error}");
    }
    true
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

/// Tell the rest of the module which release the store holds now.
async fn adopt_release(store: &Arc<CatalogStore>, signals: &Arc<Signals>, release: u64) {
    if signals.store_applied_release() == Some(release) {
        return;
    }
    signals.record_store_applied_release(release);
    signals.poll_recorded();
    let (store, adopted) = (Arc::clone(store), Arc::clone(signals));
    if let Err(error) = tokio::task::spawn_blocking(move || {
        if let Err(error) = adopted.catalog_trust.first_release_committed(&store) {
            adopted.catalog_trust.record_result(Err(error));
        }
        adopted.adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
    })
    .await
    {
        eprintln!("fusiform: could not adopt store health after poll: {error}");
        signals.adoption_failed();
    }
}

fn observation_watermark(store: &CatalogStore) -> Result<i64, String> {
    step(
        "read upstream observation watermark",
        store.latest_observation_id(),
    )
}

/// TLS for catalog HTTP clients, shared by the reader and publisher tooling.
pub fn catalog_tls_config() -> rustls::ClientConfig {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("the AWS-LC provider supports the default TLS versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    // Reqwest is built without HTTP/2.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

impl StorePoller {
    pub fn new(url: Url, keys: ReleaseKeys) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                .use_preconfigured_tls(catalog_tls_config())
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
                .user_agent(concat!("ck-fusiform/", env!("CARGO_PKG_VERSION")))
                .build()?,
            url,
            keys: Arc::new(keys),
            key_list: None,
            daemon: None,
            model_policy: None,
            verified_list: None,
            verified_prefix: None,
            verified: None,
            applied_identities: None,
            proof_pending: false,
            withdrawn: false,
            signer_probe: None,
            other_version: Arc::default(),
            conflict: false,
            unapproved: false,
            refused_rows: None,
            archive: None,
            archive_trusted: true,
            archive_limit: 100,
            walk_limit: 2_000,
            stale_local: AtomicBool::new(false),
            published_snapshot: 0,
            record: None,
            fingerprint: None,
            start_record: None,
            repaired: None,
            retry: rebuild::Retry::default(),
            machine: rebuild::Machine::default(),
            start_checked: false,
            recovery: None,
            rules: ReaderRules::default(),
            last_skips: None,
            worker: ApplyWorker::default(),
        })
    }

    pub(crate) fn with_trust_root(
        url: Url,
        root: cortexkit_trust::TrustRoot,
        bundled_list: Option<Vec<u8>>,
        store_path: &std::path::Path,
    ) -> Result<Self, String> {
        let mut poller = step("build store client", Self::new(url, ReleaseKeys::new()))?;
        poller.archive = Some(Archive::beside(store_path));
        poller.key_list = Some(key_list::Reader::new(
            &poller.url,
            root,
            bundled_list,
            store_path,
        )?);
        Ok(poller)
    }

    async fn download<'a>(&self, path: &'a str, kind: FileKind) -> Result<Download<'a>, String> {
        Download::get(&self.client, &self.url, path, kind).await
    }

    /// A verified copy kept on this computer. Callers check it like a download.
    async fn local_copy(&self, name: &str) -> Option<Vec<u8>> {
        let archive = self.archive.clone().filter(|_| self.archive_trusted)?;
        let name = name.to_owned();
        self.worker
            .run("read local signed file", move || {
                Ok::<_, String>(archive.read(&name))
            })
            .await
            .ok()
            .flatten()
    }

    async fn json<T: DeserializeOwned + Send + 'static>(
        &self,
        name: &str,
        kind: FileKind,
        progress: &Progress,
    ) -> Result<T, ReplayError> {
        let bytes = self.download(name, kind).await?.bytes(progress).await?;
        let path = name.to_owned();
        self.worker
            .run(name, move || {
                step(&path, serde_json::from_slice(&bytes)).map_err(ReplayError::Verification)
            })
            .await
    }

    async fn attested_file(
        &self,
        path: &str,
        attested: &HistoryFile,
        kind: FileKind,
        progress: &Progress,
    ) -> Result<BufReader<File>, ReplayError> {
        let local = self.archive.clone().filter(|_| self.archive_trusted);
        if let Some(archive) = local {
            let (name, expected) = (path.to_owned(), attested.sha256);
            let copy = self
                .worker
                .run(path, move || {
                    let Some(mut copy) = archive.open(&name) else {
                        return Ok::<_, String>(None);
                    };
                    let spool = step("open history spool", tempfile::tempfile())?;
                    let mut hashing = HashingWriter {
                        inner: spool,
                        digest: Sha256::new(),
                    };
                    // A copy that does not decompress or match is downloaded.
                    if std::io::copy(&mut copy, &mut hashing).is_err()
                        || Hash::from_bytes(hashing.digest.finalize().into()) != expected
                    {
                        return Ok(None);
                    }
                    let mut spool = hashing.inner;
                    step(&name, spool.rewind())?;
                    Ok(Some(BufReader::new(spool)))
                })
                .await?;
            if let Some(copy) = copy {
                return Ok(copy);
            }
        }
        let mut download = self.download(path, kind).await?.require_success()?;
        let mut spool = self
            .worker
            .run(path, || {
                step("open history download spool", tempfile::tempfile())
            })
            .await?;
        let mut digest = Sha256::new();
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
        let archive = self.archive.clone();
        self.worker
            .run(path, move || {
                digest.update(&pending);
                if Hash::from_bytes(digest.finalize().into()) != expected_hash {
                    return Err(ReplayError::Verification(format!(
                        "{name}: history file does not match its attested hash"
                    )));
                }
                step(&name, spool.write_all(&pending))?;
                step(&name, spool.rewind())?;
                if keep_copy(archive.as_ref(), &name, &spool) {
                    step(&name, spool.rewind())?;
                }
                Ok(BufReader::new(spool))
            })
            .await
    }

    async fn head(&self, progress: &Progress) -> Result<HeadBody, String> {
        let Head { head, signatures } = self.json(HEAD_PATH, FileKind::Head, progress).await?;
        let policy = self.release_policy();
        let head = self
            .worker
            .run(HEAD_PATH, move || {
                let keys = policy.head(&signatures.kid)?;
                step(
                    &format!("{HEAD_PATH} signature"),
                    verify_head(&head, &signatures, &keys),
                )?;
                Ok::<_, String>(head)
            })
            .await?;
        if i64::try_from(head.release.get()).is_err() {
            return Err(format!(
                "{HEAD_PATH}: release is outside the supported SQLite integer range"
            ));
        }
        Ok(head)
    }

    fn release_policy(&self) -> ReleasePolicy {
        self.model_policy.as_ref().map_or_else(
            || ReleasePolicy::Pinned(Arc::clone(&self.keys)),
            |policy| ReleasePolicy::Fleet(Arc::clone(policy), self.signer_probe.clone()),
        )
    }

    /// The rules for the releases of the current key list.
    fn reader_rules(&self) -> ReaderRules {
        self.model_policy.as_ref().map_or_else(
            || self.rules.clone(),
            |policy| self.rules.with_jumps(policy.jumps()),
        )
    }

    /// The bytes of one release after the snapshot, and whether they are a local
    /// copy. `None` if only the snapshot's history can have it.
    async fn release_file(
        &self,
        path: &str,
        number: u64,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<Option<(Vec<u8>, bool)>, ReplayError> {
        if let Some(local) = self.local_copy(path).await {
            return Ok(Some((local, true)));
        }
        let download = self.download(path, FileKind::Release).await?;
        // Only an absent object covered by the snapshot can use the
        // archive. Malformed releases and other fetch failures stay errors.
        if number <= head.latest_snapshot && download.missing() {
            return Ok(None);
        }
        Ok(Some((download.bytes(progress).await?, false)))
    }

    /// Follow `parent` from the head down to `from`, because the key list permits
    /// missing numbers between them. The files are kept, not verified: the caller
    /// replays them in order. `None` if the snapshot has to be used instead.
    async fn walk_back(
        &self,
        from: u64,
        head: &HeadBody,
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
        while number != from {
            if walk.parts.len() == self.walk_limit {
                return Ok(None);
            }
            let path = format!("v1/releases/{number}");
            let Some((bytes, local)) = self.release_file(&path, number, head, progress).await?
            else {
                return Ok(None);
            };
            let label = path.clone();
            let parent;
            (walk, parent) = self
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
                    walk.parts.push((number, bytes.len(), local));
                    Ok((walk, envelope.parent.unwrap_or(0)))
                })
                .await
                .inspect_err(|_| self.note_stale(local))?;
            if parent < from {
                self.note_stale(local);
                return Err(ReplayError::Other(format!(
                    "release {number} has parent {parent}: release {from} is not in the published chain"
                )));
            }
            number = parent;
        }
        Ok(Some(walk))
    }

    fn note_stale(&self, local: bool) {
        self.stale_local.fetch_or(local, Ordering::Relaxed);
    }

    async fn suffix(
        &self,
        mut replay: Replay,
        head: &HeadBody,
        target: Target,
        progress: &Progress,
    ) -> Result<Option<Replay>, ReplayError> {
        let head_release = head.release.get();
        let newest = target.newest(head);
        let from = replay.current.envelope().release;
        let skips = self
            .model_policy
            .as_ref()
            .is_some_and(|policy| policy.may_skip_between(from, head_release));
        let mut walk = None;
        let numbers: Vec<u64> = if skips {
            let Some(found) = self.walk_back(from, head, progress).await? else {
                return Ok(None);
            };
            let numbers = found.parts.iter().rev().map(|(number, ..)| *number);
            let numbers = numbers.collect();
            walk = Some(found);
            numbers
        } else {
            (from + 1..=head_release).collect()
        };
        let mut last_local = false;
        for number in numbers {
            let file = format!("v1/releases/{number}");
            let (bytes, local) = if let Some(found) = walk.take() {
                let bytes;
                (walk, bytes) = self
                    .worker
                    .run(&file, move || found.take_last())
                    .await
                    .map(|(walk, bytes)| (Some(walk), bytes))?;
                bytes
            } else {
                let found = self.release_file(&file, number, head, progress).await?;
                let Some(found) = found else {
                    return Ok(None);
                };
                found
            };
            last_local = local;
            let archive = self.archive.clone().filter(|_| !local);
            let policy = self.release_policy();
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
                        .release(&release.envelope, &release.signatures, newest)
                        .map_err(ReplayError::Verification)?;
                    replay.advance(release, &keys)?;
                    keep_copy(archive.as_ref(), &path, bytes.as_slice());
                    progress(ProgressEvent::Verified);
                    Ok(replay)
                })
                .await
                .inspect_err(|error| {
                    self.note_stale(local && matches!(error, ReplayError::Verification(_)));
                })?;
        }
        if matches!(target, Target::Published) {
            check_head(replay.current.envelope(), head)
                .inspect_err(|_| self.note_stale(last_local))
                .map_err(ReplayError::Verification)?;
        }
        Ok(Some(replay))
    }

    #[allow(clippy::too_many_arguments)]
    async fn history(
        &self,
        head: &HeadBody,
        target: Target,
        store: &Arc<CatalogStore>,
        cursor: Option<StoreRelease>,
        progress: &Progress,
        rebuild_from: Option<u64>,
        restart_proof: bool,
        identities: &Arc<Vec<Identity>>,
    ) -> Result<(Replay, Option<BufReader<File>>, SignedDays), String> {
        let newest = target.newest(head);
        let snapshot_number = head.latest_snapshot;
        let head_release = head.release.get();
        let (envelope, attestation) = self
            .verified_snapshot(snapshot_number, newest, true, progress)
            .await?;
        let (first, first_bytes) = self.first_release(progress).await?;
        let archive = self.archive.clone();
        let policy = self.release_policy();
        let stamp = Arc::clone(progress);
        let rules = self.reader_rules();
        let first_rules = rules.clone();
        let cache_genesis = (cursor.is_none() || restart_proof) && head_release > 1;
        let first = self
            .worker
            .run("verify release 1", move || {
                let keys = policy.release(&first.envelope, &first.signatures, newest)?;
                let first = Current::first(first, &keys, &first_rules, cache_genesis)?;
                keep_copy(archive.as_ref(), FIRST_RELEASE_PATH, first_bytes.as_slice());
                stamp(ProgressEvent::Verified);
                Ok::<_, String>(first)
            })
            .await?;
        let (base, days) = validate_history_files(&attestation.body.history)?;
        let files = days.iter().map(|day| day.file.clone()).collect();
        let tables = if cursor.is_none() || self.key_list.is_some() {
            let verified_base = self
                .attested_file(HISTORY_BASE_PATH, base, FileKind::HistoryBase, progress)
                .await?;
            (cursor.is_none() || restart_proof).then_some(verified_base)
        } else {
            None
        };
        let fleet = self.key_list.is_some();
        let cursor_prefix = cursor
            .as_ref()
            .filter(|_| !restart_proof)
            .and(self.verified_prefix);
        let known = (fleet && !restart_proof).then(|| Arc::clone(identities));
        let other_version = Arc::clone(&self.other_version);
        let store = Arc::clone(store);
        let (mut replay, tables) = self
            .worker
            .run("start signed history replay", move || {
                let mut tables = tables;
                let last_observation = match tables.as_mut() {
                    Some(spool) => step(
                        HISTORY_BASE_PATH,
                        CatalogStore::history_observation_watermark(spool),
                    )?,
                    None => observation_watermark(&store)?,
                };
                let proof = if restart_proof {
                    Some(ProofSpool {
                        cursor: cursor
                            .as_ref()
                            .expect("restart proof needs a cursor")
                            .release
                            .min(head_release),
                        live_observation: observation_watermark(&store)?,
                        reached: None,
                        passed: false,
                    })
                } else {
                    None
                };
                let mut replay = Replay::new(
                    if restart_proof { None } else { cursor },
                    first,
                    last_observation,
                    rules,
                    head_release,
                    if restart_proof { None } else { rebuild_from },
                )?;
                replay.proof_spool = proof;
                replay.known = known;
                replay.other_version = other_version;
                replay.capture_proof_boundary()?;
                if fleet {
                    replay.start_signed_prefix(cursor_prefix)?;
                }
                Ok::<_, String>((replay, tables))
            })
            .await?;

        for file in days {
            let path = format!("v1/history/{}", file.file);
            // validate_history_files already checked every day path and their order.
            let day = history_day_name(&file.file)
                .ok_or("history day path is invalid")?
                .to_owned();
            let input = self
                .attested_file(&path, file, FileKind::HistoryDay, progress)
                .await?;
            let policy = self.release_policy();
            let progress = Arc::clone(progress);
            let history_path = path.clone();
            replay = self
                .worker
                .run(&path, move || {
                    step(
                        &history_path,
                        history_day::read(input, &day, |release| {
                            let keys =
                                policy.release(&release.envelope, &release.signatures, newest)?;
                            replay.advance(release, &keys)?;
                            progress(ProgressEvent::Verified);
                            Ok(())
                        }),
                    )?;
                    Ok::<_, String>(replay)
                })
                .await?;
        }
        if replay.current.envelope().release != snapshot_number {
            return Err("snapshot history does not end at the attested release".into());
        }
        if replay.current.envelope() != &envelope {
            return Err("verified history does not reproduce the snapshot envelope".into());
        }
        Ok((replay, tables, SignedDays { files, attestation }))
    }

    /// The signed parts of a snapshot: its release and its list of history files.
    async fn verified_snapshot(
        &self,
        number: u64,
        newest: u64,
        keep: bool,
        progress: &Progress,
    ) -> Result<(ReleaseEnvelope, HistoryAttestation), String> {
        let path = format!("v1/snapshots/{number}");
        let mut file = self.snapshot(number, keep, progress).await?;
        let policy = self.release_policy();
        let jumps = self.reader_rules().jumps;
        let snapshot_path = path.clone();
        // Keep only the signed envelope and file list before replaying history.
        self.worker
            .run(&path, move || {
                let keys =
                    policy.release(&file.snapshot.envelope, &file.snapshot.signatures, newest)?;
                state::verify_snapshot(&mut file.snapshot, &keys, &jumps)?;
                let attestation = file
                    .snapshot
                    .history_attestation
                    .as_ref()
                    .ok_or_else(|| format!("{snapshot_path}: missing history_attestation"))?;
                let attestation_keys = policy.attestation(&file, &attestation.signatures.kid)?;
                step(
                    "snapshot history attestation",
                    verify_history_attestation(
                        attestation,
                        &file.snapshot.envelope,
                        &attestation_keys,
                    ),
                )?;
                let snapshot = file.snapshot;
                Ok::<_, String>((
                    snapshot.envelope,
                    snapshot.history_attestation.expect("checked above"),
                ))
            })
            .await
    }

    /// Every update adds a release file, and a quick restart never replays them.
    /// Once many have gathered, replace them with a newer published snapshot.
    async fn bound_archive(&self, progress: &Progress) -> Result<(), String> {
        let Some(archive) = self.archive.clone() else {
            return Ok(());
        };
        let (published, limit) = (self.published_snapshot, self.archive_limit);
        let files = archive.clone();
        let due = self
            .worker
            .run("count local signed files", move || {
                let kept = files.newest_snapshot(u64::MAX).unwrap_or(1);
                Ok::<_, String>(published > kept && files.releases_after(kept) > limit)
            })
            .await?;
        if !due {
            return Ok(());
        }
        let (_, attestation) = self
            .verified_snapshot(published, 0, false, progress)
            .await?;
        let (base, days) = validate_history_files(&attestation.body.history)?;
        drop(
            self.attested_file(HISTORY_BASE_PATH, base, FileKind::HistoryBase, progress)
                .await?,
        );
        let mut kept = BTreeSet::new();
        for file in days {
            let path = format!("v1/history/{}", file.file);
            drop(
                self.attested_file(&path, file, FileKind::HistoryDay, progress)
                    .await?,
            );
            kept.insert(file.file.clone());
        }
        // The snapshot goes last: a full check starts from the newest one, and
        // needs every file that it lists.
        self.snapshot(published, true, progress).await?;
        self.prune_archive(archive, published, kept).await
    }

    async fn prune_archive(
        &self,
        archive: Archive,
        snapshot: u64,
        days: BTreeSet<String>,
    ) -> Result<(), String> {
        let policy = self.model_policy.as_ref();
        let cutoffs = policy.map(|policy| policy.cutoffs()).unwrap_or_default();
        self.worker
            .run("prune local signed files", move || {
                archive.prune(snapshot, &cutoffs, &days);
                Ok::<_, String>(())
            })
            .await
    }

    /// The first release, with its bytes so that a verified one can be kept.
    async fn first_release(
        &self,
        progress: &Progress,
    ) -> Result<(SignedRelease, Vec<u8>), ReplayError> {
        let local = self.local_copy(FIRST_RELEASE_PATH).await;
        let bytes = match local {
            Some(local) => local,
            None => {
                self.download(FIRST_RELEASE_PATH, FileKind::Release)
                    .await?
                    .bytes(progress)
                    .await?
            }
        };
        self.worker
            .run(FIRST_RELEASE_PATH, move || {
                let first: SignedRelease = step(FIRST_RELEASE_PATH, serde_json::from_slice(&bytes))
                    .map_err(ReplayError::Verification)?;
                if first.envelope.release != 1 {
                    return Err(ReplayError::Verification(format!(
                        "{FIRST_RELEASE_PATH}: wrong release number"
                    )));
                }
                Ok((first, bytes))
            })
            .await
    }

    /// `keep` a copy only when the history files the snapshot lists follow it,
    /// because a full check starts from the newest local snapshot.
    async fn snapshot(
        &self,
        number: u64,
        keep: bool,
        progress: &Progress,
    ) -> Result<SnapshotFile, ReplayError> {
        let path = format!("v1/snapshots/{number}");
        let local = self.local_copy(&path).await;
        let archive = self.archive.clone().filter(|_| keep && local.is_none());
        let bytes = match local {
            Some(local) => local,
            None => {
                self.download(&path, FileKind::Snapshot)
                    .await?
                    .bytes(progress)
                    .await?
            }
        };
        let label = path.clone();
        let needs_proof = self.key_list.is_some();
        self.worker
            .run(&path, move || {
                let file = step(&label, SnapshotFile::decode(&bytes, needs_proof))
                    .map_err(ReplayError::Verification)?;
                if file.snapshot.envelope.release != number {
                    return Err(ReplayError::Verification(format!(
                        "{label}: envelope names a different release"
                    )));
                }
                keep_copy(archive.as_ref(), &label, bytes.as_slice());
                Ok(file)
            })
            .await
    }

    /// Verify the store head and return the release now held locally.
    pub async fn poll(&mut self, store: &Arc<CatalogStore>) -> Result<u64, String> {
        self.poll_with_progress(store, None, |_| {})
            .await
            .map_err(String::from)
    }

    /// The accepted key list requires cutoff replay that has not yet verified.
    pub fn proof_pending(&self) -> bool {
        self.proof_pending
    }

    /// The applied prefix has been withdrawn; this does not include startup proof.
    pub fn applied_prefix_withdrawn(&self) -> bool {
        self.withdrawn
    }

    /// Keep persisted rows behind the read gate until the restart proof runs.
    pub fn block_unproven_start(&self, signals: &Signals, release: u64) {
        if self.key_list.is_some() && self.applied_identities.is_none() {
            signals.set_catalog_read_refusal(Some(format!(
                "applied release {release}: waiting for proof of stored catalog history"
            )));
        }
    }

    async fn poll_with_progress(
        &mut self,
        store: &Arc<CatalogStore>,
        signals: Option<&Arc<Signals>>,
        progress: impl Fn(ProgressEvent) + Send + Sync + 'static,
    ) -> Result<u64, PollError> {
        let progress: Progress = Arc::new(progress);
        let mut result = self.poll_once(store, signals, &progress).await;
        // Learning of a refused release, returning to the approved history and
        // going on from there are one poll.
        for _ in 0..3 {
            match &result {
                Err(PollError::Recheck(reason)) => {
                    // Nothing is read meanwhile: the rows may not be approved.
                    self.applied_identities = None;
                    if let Some(signals) = signals {
                        signals.set_catalog_read_refusal(Some(reason.clone()));
                    }
                }
                Err(PollError::Restored(release)) => {
                    if let Some(signals) = signals {
                        signals.set_catalog_read_refusal(None);
                        adopt_release(store, signals, *release).await;
                    }
                }
                _ => break,
            }
            result = self.poll_once(store, signals, &progress).await;
        }
        if let Err(PollError::Restored(release)) = result {
            result = Ok(release);
        }
        match &result {
            Err(error @ PollError::Withdrawn(_)) => {
                self.proof_pending = false;
                self.recovery = Some(error.clone());
            }
            Err(error @ PollError::Damaged(reason)) => {
                self.recovery = Some(error.clone());
                if let Some(signals) = signals {
                    signals.set_catalog_read_refusal(Some(reason.clone()));
                }
            }
            // An error from an earlier try only repeats until the next one is due.
            Err(error @ PollError::NotRebuilt { reason, needs }) if self.recovery.is_none() => {
                let wait = self.retry.failed((self.machine.now)(), *needs);
                self.recovery = Some(error.clone());
                if let Some(signals) = signals {
                    signals.set_catalog_read_refusal(Some(reason.clone()));
                    let next = crate::route::now_ms() + wait.as_millis() as i64;
                    signals.set_catalog_fault(Some(format!(
                        "{reason}; the next try is at {}{}",
                        fusiform_store::utc_minute(next),
                        needs.map_or(String::new(), |needs| {
                            format!(", once {needs} bytes are free")
                        })
                    )));
                }
            }
            Err(PollError::TwoVersions(found)) => {
                self.wait_for_approved_version(found.clone(), signals);
            }
            Err(PollError::Unproven(reason) | PollError::Recheck(reason)) => {
                self.applied_identities = None;
                if let Some(signals) = signals {
                    signals.set_catalog_read_refusal(Some(reason.clone()));
                }
            }
            _ => {}
        }
        result
    }

    fn wait_for_approved_version(
        &mut self,
        found: Box<TwoVersions>,
        signals: Option<&Arc<Signals>>,
    ) {
        if let Some(signals) = signals {
            signals.set_catalog_read_refusal(Some(found.reason()));
            signals.set_catalog_fault(Some(found.reason()));
        }
        self.applied_identities = None;
        self.conflict = true;
        self.recovery = Some(PollError::TwoVersions(found));
    }

    async fn read_stored(&self, store: &Arc<CatalogStore>) -> Result<StoredCatalog, PollError> {
        let unproven = self.key_list.is_some() && self.applied_identities.is_none();
        let reader = Arc::clone(store);
        let (cursor, skips, recorded) = self
            .worker
            .run("read store cursor", move || {
                let cursor = step("read store cursor", reader.latest_store_release())?;
                let recorded = if unproven && cursor.is_some() {
                    applied_proof::load(&reader)
                } else {
                    Vec::new()
                };
                let skips = step("read curation skip markers", reader.curation_skip_state())?;
                Ok::<_, String>((cursor, skips, recorded))
            })
            .await?;
        let identities = self.applied_identities.clone();
        Ok(StoredCatalog {
            store: Arc::clone(store),
            cursor,
            skips,
            identities: identities.unwrap_or_else(|| Arc::new(recorded)),
        })
    }

    async fn poll_once(
        &mut self,
        store: &Arc<CatalogStore>,
        signals: Option<&Arc<Signals>>,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        if let Some(error @ PollError::Withdrawn(_)) = &self.recovery {
            return Err(error.clone());
        }
        if matches!(self.recovery, Some(PollError::NotRebuilt { .. }))
            && self.retry.ready(&self.machine, store.path())
        {
            self.recovery = None;
            // The files on this computer are enough for another try.
            self.start_checked = false;
        }
        let offer = self.ask_daemon(false).await;
        let trust = TrustLink::new(signals, store);
        if self.key_list.is_some() {
            self.ensure_trust_started(&trust).await?;
        }
        let restart_proof = self.key_list.is_some() && self.applied_identities.is_none();
        self.signer_probe = None;
        let mut stored = self.read_stored(store).await?;
        let applied = stored.applied();
        if let Some(reader) = self
            .key_list
            .as_ref()
            .filter(|_| restart_proof && applied > 0)
        {
            if let Some(signals) = signals.filter(|_| self.recovery.is_none()) {
                self.block_unproven_start(signals, applied);
            }
            // A failed refresh must not hide a withdrawal already on disk.
            if let Some(list) = reader
                .cached(&self.worker)
                .await
                .map_err(PollError::Trust)?
            {
                let keys = ModelKeys::new(list.clone()).map_err(PollError::Trust)?;
                let known = applied_proof::known_signers(&stored.identities, &keys, applied);
                match self.accept_key_list(&keys, &known, applied, &trust).await {
                    Ok(_) => {
                        if self.recovery.is_none() && !self.start_checked {
                            let (store, list) = (Arc::clone(store), list.clone());
                            let found = self
                                .worker
                                .run("read earlier release conflict", move || {
                                    let keys = ModelKeys::new(list)?;
                                    Ok::<_, String>(TwoVersions::load(&store, &keys, applied))
                                })
                                .await?;
                            if let Some(found) = found {
                                self.wait_for_approved_version(Box::new(found), signals);
                            }
                        }
                        self.prove_stored_catalog(list, &stored, &trust, signals, progress)
                            .await?;
                    }
                    // Damage must not stop the download of a list that may
                    // withdraw the catalog. The same list reports it again below.
                    Err(PollError::Damaged(_)) => (),
                    Err(error) => return Err(error),
                }
            }
        }
        if restart_proof && self.applied_identities.is_some() {
            // The check at the start may have replaced the stored rows.
            stored = self.read_stored(store).await?;
        }
        // The daemon's list comes first: a withdrawal must stop reads even if the
        // model store does not answer, or still serves the older list.
        let mut judged = None;
        if let Offer::Newest(list) = &offer {
            if self.verified_list.as_ref() != Some(list.document_digest()) {
                let result = self
                    .settle_key_list((**list).clone(), &stored, &trust, progress)
                    .await;
                if let Err(
                    error @ (PollError::Withdrawn(_)
                    | PollError::Recheck(_)
                    | PollError::Restored(_)),
                ) = result
                {
                    return Err(error);
                }
                judged = Some((*list.document_digest(), result));
            }
        }
        let mut settled = None;
        if let Some(reader) = &self.key_list {
            // Without an answer from the store, nothing new is taken on.
            let list = reader
                .fetch(&self.worker, progress)
                .await
                .map_err(PollError::Trust)?;
            settled = Some(match judged {
                Some((digest, result)) if digest == *list.document_digest() => result?,
                _ => {
                    self.settle_key_list(list, &stored, &trust, progress)
                        .await?
                }
            });
        }
        if let Offer::Contradicts(why) = offer {
            return Err(PollError::Trust(why));
        }
        if let Some(PollError::TwoVersions(found)) = &self.recovery {
            let found = found.clone();
            let policy = self.model_policy.as_ref();
            let cutoff = policy.map_or(0, |policy| policy.approved_through());
            // Two histories already disagree, so the head cannot tell anything.
            let snapshot = if found.settled_by(u64::MAX, cutoff) {
                self.head(progress).await?.latest_snapshot
            } else {
                0
            };
            if !found.settled_by(snapshot, cutoff) {
                return Err(PollError::TwoVersions(found));
            }
            self.recovery = None;
            self.archive_trusted = false;
        }
        let unknown_signer = |poller: &Self| {
            let policy = poller.model_policy.as_ref();
            policy.is_some_and(|policy| policy.take_unknown_signer())
        };
        unknown_signer(self);
        let result = self
            .check_and_apply(Target::Published, &stored, settled, &trust, progress)
            .await;
        if result.is_ok() || !unknown_signer(self) {
            return result;
        }
        // A key that neither source has listed yet may just have been added.
        let current = self.model_policy.as_ref().map(|policy| policy.list().seq());
        match self.ask_daemon(true).await {
            Offer::Newest(list) if Some(list.seq()) > current => {
                let settled = self
                    .settle_key_list(*list, &stored, &trust, progress)
                    .await?;
                self.check_and_apply(Target::Published, &stored, Some(settled), &trust, progress)
                    .await
            }
            _ => result,
        }
    }

    /// Judge the applied releases under `list`, save it, and check the cutoffs
    /// it names. Withdraws or recovers the catalog accordingly.
    async fn settle_key_list(
        &mut self,
        list: VerifiedKeyList,
        stored: &StoredCatalog,
        trust: &TrustLink,
        progress: &Progress,
    ) -> Result<SettledKeys, PollError> {
        let applied = stored.applied();
        let restart_proof = self.applied_identities.is_none();
        let mut identities = Arc::clone(&stored.identities);
        let seq = list.seq();
        // Read before this list is recorded as accepted for the catalog.
        let known_valid = trust.holds_under(seq);
        if self.verified_list.as_ref() != Some(list.document_digest()) || restart_proof {
            let keys = ModelKeys::new(list.clone()).map_err(PollError::Trust)?;
            if restart_proof {
                let known = applied_proof::known_signers(&identities, &keys, applied);
                if !known_valid && applied_proof::last(&known) < applied {
                    let store = Arc::clone(&stored.store);
                    let rows = self
                        .worker
                        .run("read stored releases", move || {
                            step("read stored releases", store.store_releases())
                        })
                        .await?;
                    self.signer_probe = Some(Arc::new(SignerProbe::new(rows)));
                }
                identities = Arc::new(known);
            }
            let applied_needs_proof = self
                .accept_key_list(&keys, &identities, applied, trust)
                .await?;
            let mut prepared = self.prepare_model_policy(keys, progress).await;
            if self.archive.is_some()
                && self.archive_trusted
                && matches!(prepared, Err(ReplayError::Verification(_)))
            {
                // Only the published files can show that a proof is invalid.
                self.archive_trusted = false;
                let keys = ModelKeys::new(list).map_err(PollError::Trust)?;
                prepared = self.prepare_model_policy(keys, progress).await;
            }
            if let Err(error) = prepared {
                let invalid = matches!(error, ReplayError::Verification(_));
                let detail = String::from(error);
                self.withdraw_refused_signer(trust, seq).await?;
                if invalid && applied_needs_proof && !known_valid {
                    let reason =
                        format!("applied release {applied}: cutoff proof failed: {detail}");
                    // A later download may still prove the cutoff.
                    self.withdraw(trust, seq, reason, true, None).await?;
                }
                return Err(PollError::Trust(detail));
            }
        } else {
            self.save_judged_key_list(&list).await?;
        }
        let unapproved = self
            .model_policy
            .as_ref()
            .and_then(|policy| policy.unapproved(&identities, applied))
            .or_else(|| self.refused_rows.clone());
        self.unapproved = unapproved.is_some();
        if let Some(reason) = unapproved {
            if known_valid {
                return Err(PollError::Damaged(reason));
            }
            let settled = SettledKeys { seq, identities };
            return self
                .return_to_approved(settled, reason, stored, trust, progress)
                .await;
        }
        // This precedes the head check, so a refused new release cannot keep
        // a proven catalog withdrawn. After a restart, reads still wait for
        // the proof of the stored rows.
        self.applied_releases_hold(trust, seq, Arc::clone(&identities), applied)
            .await?;
        match &self.recovery {
            // The published history may settle this one, whatever the list says.
            None | Some(PollError::TwoVersions(_)) => (),
            Some(error) => return Err(error.clone()),
        }
        Ok(SettledKeys { seq, identities })
    }

    /// Withdraw the applied releases, and replace them with the end of the
    /// history that the list approves. If permitted releases follow that, only the
    /// published history can lead back to them.
    async fn return_to_approved(
        &mut self,
        settled: SettledKeys,
        reason: String,
        stored: &StoredCatalog,
        trust: &TrustLink,
        progress: &Progress,
    ) -> Result<SettledKeys, PollError> {
        self.withdraw(trust, settled.seq, reason, false, None)
            .await?;
        match &self.recovery {
            None | Some(PollError::TwoVersions(_)) => self.recovery = None,
            // A failed rebuild is tried again on its own schedule.
            Some(error) => return Err(error.clone()),
        }
        self.applied_identities = None;
        let approved = self
            .model_policy
            .as_ref()
            .map_or(0, |policy| policy.approved_through());
        if self.known_release(stored).await > approved {
            self.archive_trusted = false;
            return Ok(settled);
        }
        let target = Target::Approved { snapshot: approved };
        let release = self
            .check_and_apply(target, stored, Some(settled), trust, progress)
            .await?;
        Err(PollError::Restored(release))
    }

    /// The highest release that a rebuild must reach.
    async fn known_release(&mut self, stored: &StoredCatalog) -> u64 {
        let record = self.start_record().await;
        let releases = [
            stored.applied(),
            record.known().map_or(0, |record| record.release),
        ];
        let refused = self.refused_rows.is_some();
        self.model_policy.as_ref().map_or(releases[0], |policy| {
            policy.known_release(&stored.identities, refused, releases)
        })
    }

    /// Prove the stored releases if this process has not, then apply the ones
    /// up to `target`.
    async fn check_and_apply(
        &mut self,
        target: Target,
        stored: &StoredCatalog,
        settled: Option<SettledKeys>,
        trust: &TrustLink,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        let applied = stored.applied();
        let restart_proof =
            self.key_list.is_some() && self.applied_identities.is_none() && applied > 0;
        self.stale_local.store(false, Ordering::Relaxed);
        let (seq, identities) = settled.map_or_else(
            || (None, Arc::clone(&stored.identities)),
            |settled| (Some(settled.seq), settled.identities),
        );
        let known = stored.cursor.as_ref().and_then(|cursor| {
            self.applied_identity(cursor).or_else(|| {
                // After a quick restart the signer record is all this process
                // knows about the applied release.
                applied_proof::at(self.applied_identities.as_ref()?, applied).cloned()
            })
        });
        let require_archive = self.model_policy.as_ref().is_some_and(|policy| {
            known.as_ref().is_none_or(|known| {
                policy
                    .release(&known.envelope, &known.signature, false)
                    .is_err()
            }) || (self.verified_list.as_ref() != Some(policy.list().document_digest())
                && !self
                    .verified_prefix
                    .is_some_and(|prefix| policy.matches_prefix(applied, prefix)))
        });
        let rules = if restart_proof {
            let record = self.start_record().await;
            let known_release = self.known_release(stored).await;
            let list = self.model_policy.as_ref().map(|policy| policy.list());
            Some(rebuild::Rules::new(
                &record,
                known_release,
                list.map(|list| (list.root().key_id.as_str(), list.seq())),
                trust.accepted_seq(),
                self.unapproved,
                self.machine.clone(),
            ))
        } else {
            None
        };
        let applied_head = self
            .apply_head(
                &stored.store,
                Arc::clone(progress),
                Applied {
                    target,
                    cursor: stored.cursor.clone(),
                    skips: stored.skips.clone(),
                    known,
                    require_archive,
                    restart_proof: rules,
                    identities,
                    trust: trust.clone(),
                },
            )
            .await;
        if let (Err(_), Some(seq)) = (&applied_head, seq) {
            if self.withdraw_refused_signer(trust, seq).await? {
                let reason = self.refused_rows.clone().unwrap_or_default();
                return Err(PollError::Recheck(reason));
            }
        }
        if applied_head.is_err() && self.stale_local.swap(false, Ordering::Relaxed) {
            // Releases that were dropped can leave a copy with the same number.
            self.archive_trusted = false;
        }
        let other = self.other_version.swap(0, Ordering::Relaxed);
        if applied_head.is_err() && other != 0 {
            // Only the published files can show which version was approved.
            self.archive_trusted = false;
            self.conflict = true;
            return Err(PollError::Recheck(format!(
                "{}; checking the whole signed history",
                applied_proof::two_versions(other)
            )));
        }
        let release = applied_head?;
        if let Some(seq) = seq {
            if restart_proof {
                self.retry = rebuild::Retry::default();
                self.conflict = false;
                self.unapproved = false;
                self.refused_rows = None;
                let (trust, rebuilt) = (trust.clone(), self.repaired.take());
                let store = Arc::clone(&stored.store);
                self.worker
                    .run("report the full check", move || {
                        TwoVersions::forget(&store);
                        trust.full_check_done(rebuilt);
                        Ok::<_, String>(())
                    })
                    .await?;
            }
            self.stored_catalog_holds(trust, seq).await?;
            self.save_record(&stored.store).await;
            if matches!(target, Target::Published) && release > applied {
                if let Err(error) = self.bound_archive(progress).await {
                    eprintln!("fusiform: could not renew the local signed files: {error}");
                }
            }
        }
        Ok(release)
    }

    async fn apply_head(
        &mut self,
        store: &Arc<CatalogStore>,
        progress: Progress,
        applied: Applied,
    ) -> Result<u64, PollError> {
        let Applied {
            target,
            cursor,
            skips,
            known,
            require_archive,
            restart_proof: rebuild_rules,
            identities,
            trust,
        } = applied;
        let restart_proof = rebuild_rules.is_some();
        let applied = cursor.as_ref().map_or(0, |cursor| cursor.release);
        let head = match (target, &cursor) {
            (Target::Stored { snapshot }, Some(cursor)) => HeadBody {
                release: std::num::NonZeroU64::new(cursor.release)
                    .ok_or_else(|| "stored release has no number".to_owned())?,
                latest_snapshot: snapshot,
                // Not compared for a stored release, whose own row may be damaged.
                state_hash: cursor
                    .state_hash
                    .parse()
                    .unwrap_or_else(|_| Hash::from_bytes([0; 32])),
                published_at_ms: 0,
            },
            (Target::Approved { snapshot }, _) => HeadBody {
                release: std::num::NonZeroU64::new(snapshot)
                    .ok_or_else(|| "the key list approves no release".to_owned())?,
                latest_snapshot: snapshot,
                state_hash: Hash::from_bytes([0; 32]),
                published_at_ms: 0,
            },
            _ => {
                let head = self.head(&progress).await?;
                self.published_snapshot = head.latest_snapshot;
                head
            }
        };
        let rebuild = skips
            .as_ref()
            .zip(cursor.as_ref())
            .and_then(|(skips, cursor)| {
                (skips.reader_revision != self.rules.revision()).then(|| CurationRebuild {
                    first_release: skips.first_release,
                    cursor: cursor.clone(),
                })
            });
        let persisted_report = skips
            .filter(|_| rebuild.is_none())
            .and_then(|skips| skips.latest_report)
            .map(|report| {
                step(
                    "decode curation skip report",
                    serde_json::from_value(report),
                )
            })
            .transpose()?;
        // A full check may end before the stored releases that the list refuses.
        let end = rebuild_rules
            .as_ref()
            .map_or(applied, |rules| rules.known_release.min(applied));
        if end > head.release.get() {
            return Err(format!("{HEAD_PATH}: store head moved backwards").into());
        }
        if applied == head.release.get() && !restart_proof {
            if cursor
                .as_ref()
                .is_none_or(|cursor| cursor.state_hash != head.state_hash.to_string())
            {
                return Err(format!("{HEAD_PATH}: same release has a different state hash").into());
            }
            if rebuild.is_none() && !require_archive {
                if let Some(policy) = &self.model_policy {
                    let known = known.as_ref().expect("warm signed-list cursor");
                    policy.release(&known.envelope, &known.signature, true)?;
                    self.verified_list = Some(*policy.list().document_digest());
                }
                self.last_skips = persisted_report;
                return Ok(applied);
            }
        }
        let rules = self.reader_rules();
        let head_release = head.release.get();
        let warm = if let Some((retained, cursor)) = self
            .verified
            .as_ref()
            .zip(cursor.as_ref())
            .filter(|(old, cursor)| {
                !require_archive
                    && !restart_proof
                    && rebuild.is_none()
                    && old.matches_cursor(cursor)
            }) {
            let store = Arc::clone(store);
            let retained = Arc::clone(retained);
            let cursor = cursor.clone();
            let signed_prefix = self.verified_prefix;
            let rules = rules.clone();
            let replay = self
                .worker
                .run("start retained store replay", move || {
                    let last_observation = observation_watermark(&store)?;
                    let current = retained.start_replay().map_err(ReplayError::Verification)?;
                    let mut replay = Replay::new(
                        Some(cursor),
                        current,
                        last_observation,
                        rules,
                        head_release,
                        None,
                    )?;
                    replay.signed_prefix = signed_prefix;
                    Ok(replay)
                })
                .await;
            let warm = match replay {
                Ok(replay) => self.suffix(replay, &head, target, &progress).await,
                Err(error) => Err(error),
            };
            match warm {
                Ok(replay) => replay,
                Err(error) => {
                    // Keep the state on transport or disk failure. If
                    // verification fails, let the next poll rebuild it from
                    // a signed snapshot or archived history.
                    if matches!(error, ReplayError::Verification(_)) {
                        self.verified = None;
                    }
                    return Err(error.into());
                }
            }
        } else {
            None
        };
        let (replay, base, days) = match warm {
            Some(replay) => (replay, None, None),
            None => {
                // Under a key list, only releases this process or its vault
                // record has proven may be skipped this way.
                let proven = self.key_list.is_none() || !(restart_proof || require_archive);
                let (replay, base, days) = if let Some(cursor) = cursor.as_ref().filter(|cursor| {
                    proven && rebuild.is_none() && cursor.release >= head.latest_snapshot
                }) {
                    let snapshot = self
                        .snapshot(head.latest_snapshot, false, &progress)
                        .await?
                        .snapshot;
                    let policy = self.release_policy();
                    let known = self.key_list.is_some().then(|| Arc::clone(&identities));
                    let cursor_prefix = self.verified_prefix;
                    let store = Arc::clone(store);
                    let cursor = cursor.clone();
                    let stamp = Arc::clone(&progress);
                    let other_version = Arc::clone(&self.other_version);
                    // Releases through the cursor rebuild the state and check
                    // its hashes; only newer releases enter the SQLite spool.
                    let replay = self
                        .worker
                        .run("start snapshot replay", move || {
                            let keys = policy
                                .release(&snapshot.envelope, &snapshot.signatures, head_release)?
                                .into_owned();
                            let number = snapshot.envelope.release;
                            let current = Current::from_snapshot(snapshot, &keys, &rules)?;
                            // Its signature is checked by now. Without one, a
                            // different document would say nothing.
                            let through = known
                                .as_ref()
                                .map(|known| {
                                    let through = applied_proof::through(known, number)
                                        .ok_or("snapshot release has an unknown signer")?;
                                    let same = through
                                        .last()
                                        .is_some_and(|last| last.envelope == *current.envelope());
                                    if !same {
                                        other_version.store(number, Ordering::Relaxed);
                                        return Err(applied_proof::two_versions(number));
                                    }
                                    Ok::<_, String>(signed_prefix(through))
                                })
                                .transpose()?;
                            let last_observation = observation_watermark(&store)?;
                            let mut replay = Replay::new(
                                Some(cursor),
                                current,
                                last_observation,
                                rules,
                                head_release,
                                None,
                            )?;
                            if let Some(through) = through {
                                replay.signed_prefix = through;
                                replay.cursor_prefix = cursor_prefix;
                                replay.known = known;
                                replay.other_version = other_version;
                                replay.check_cursor_prefix()?;
                            }
                            stamp(ProgressEvent::Verified);
                            Ok::<_, String>(replay)
                        })
                        .await?;
                    (replay, None, None)
                } else {
                    // Reproduce the signed archive to recover release history
                    // before the snapshot, including the first skip on upgrade.
                    let (replay, base, days) = self
                        .history(
                            &head,
                            target,
                            store,
                            cursor,
                            &progress,
                            rebuild.as_ref().map(|plan| plan.first_release),
                            restart_proof,
                            &identities,
                        )
                        .await?;
                    (replay, base, Some(days))
                };
                let replay = self
                    .suffix(replay, &head, target, &progress)
                    .await?
                    .ok_or_else(|| "release beyond the snapshot is missing".to_owned())?;
                (replay, base, days)
            }
        };
        let store = Arc::clone(store);
        let (release, snapshot) = (head.release.get(), head.latest_snapshot);
        let mut fingerprint = self.fingerprint.clone();
        let stamp = Arc::clone(&progress);
        let policy = self.model_policy.clone();
        let (files, attestation) = days.map(|days| (days.files, days.attestation)).unzip();
        // All network and verification work finishes before the store's
        // single-writer lock is taken, so no download waits under it. SQLite
        // then imports the verified spool in one transaction.
        let (
            retained,
            skip_warnings,
            last_skips,
            signed_prefix,
            applied_identities,
            fingerprint,
            repaired,
        ) = self
            .worker
            .run("commit verified store history", move || {
                let Replay {
                    current,
                    arrivals,
                    skip_warnings,
                    last_skips,
                    signed_prefix,
                    identities: replay_identities,
                    proof_spool,
                    ..
                } = replay;
                let retained = current.into_retained()?;
                let mut arrivals = step("flush release replay spool", arrivals.into_inner())?;
                step("rewind release replay spool", arrivals.rewind())?;
                let mut base = base;
                let mut applied = applied;
                let mut repaired = None;
                if let Some(proof) = proof_spool {
                    let rules = rebuild_rules.as_ref().expect("a restart has rebuild rules");
                    // Without the applied release, only stored rows that the key
                    // list does not approve may be replaced.
                    let (compared, bytes) = proof
                        .reached
                        .filter(|(reached, _)| {
                            *reached == applied || rules.may_drop_after(*reached)
                        })
                        .ok_or_else(|| {
                            format!("published archive omits applied release {applied}")
                        })?;
                    let policy = policy.as_deref().expect("a restart proof has a key list");
                    let checked = applied_proof::verify_store(
                        &store,
                        &identities,
                        &replay_identities,
                        Extent {
                            applied,
                            compared,
                            snapshot,
                        },
                        policy,
                        base.take().expect("restart proof has a signed base"),
                        BufReader::new((&mut arrivals).take(bytes)),
                    )?;
                    step(
                        "seek to unapplied releases",
                        arrivals.seek(SeekFrom::Start(bytes)),
                    )?;
                    match checked {
                        Checked::Same(proven) => fingerprint = Some(proven),
                        Checked::Different(difference) => {
                            if difference.lost {
                                let seq = policy.list().seq();
                                step(
                                    "catalog trust file",
                                    trust.withdraw(seq, &difference.reason, false, || Ok(())),
                                )
                                .map_err(PollError::Trust)?;
                            }
                            let rebuilt = rebuild::rebuild(
                                &store,
                                *difference,
                                BufReader::new(&mut arrivals),
                                (compared, release),
                                rules,
                                &stamp,
                            )?;
                            fingerprint = Some(rebuilt.fingerprint);
                            repaired = Some(rebuilt.fault);
                            applied = release;
                        }
                    }
                }
                let rebuilt = rebuild.is_some() && !restart_proof;
                if release > applied || rebuilt {
                    let digest = match fingerprint {
                        Some(proven) => DigestFrom::Proven(Box::new(proven)),
                        None if signed_prefix.is_some() && applied == 0 => DigestFrom::Empty,
                        None => DigestFrom::Unused,
                    };
                    let unproven = matches!(digest, DigestFrom::Unused);
                    fingerprint = step(
                        "commit verified store history",
                        store.apply_spooled_store_releases(
                            base,
                            BufReader::new(arrivals),
                            release,
                            if restart_proof { None } else { rebuild },
                            digest,
                        ),
                    )?;
                    if fingerprint.is_none() && !unproven {
                        eprintln!(
                            "WARN fusiform: another program changed the stored catalog; \
                             the next start checks all of it"
                        );
                    }
                }
                let applied_identities = if signed_prefix.is_some() {
                    let mut proof = if replay_identities
                        .first()
                        .is_some_and(|identity| identity.envelope.release == 1)
                    {
                        Vec::new()
                    } else {
                        (*identities).clone()
                    };
                    // A replay from a snapshot repeats releases already known.
                    let known = applied_proof::last(&proof);
                    proof.extend(
                        replay_identities
                            .into_iter()
                            .filter(|identity| identity.envelope.release > known),
                    );
                    applied_proof::save(&store, &proof).map_err(|error| {
                        PollError::Unproven(format!("applied release {release}: {error}"))
                    })?;
                    if let Some(attestation) = attestation {
                        ApprovedHistory::note(&store, attestation, &proof)?;
                    }
                    Some(Arc::new(proof))
                } else {
                    None
                };
                crate::allocator::trim();
                Ok::<_, PollError>((
                    retained,
                    skip_warnings,
                    last_skips,
                    signed_prefix,
                    applied_identities,
                    fingerprint,
                    repaired,
                ))
            })
            .await?;
        self.verified = Some(Arc::new(retained));
        self.verified_prefix = signed_prefix;
        self.applied_identities = applied_identities;
        self.fingerprint = fingerprint;
        self.repaired = repaired;
        if let (Some(files), Some(archive)) = (files, self.archive.clone()) {
            // The files of this replay are now verified local copies.
            self.archive_trusted = true;
            if let Some(kept) = &self.applied_identities {
                let ends = matches!(target, Target::Approved { .. });
                archive.forget_releases(|number| {
                    if number > release {
                        ends
                    } else {
                        applied_proof::at(kept, number).is_none()
                    }
                });
            }
            self.prune_archive(archive, head.latest_snapshot, files)
                .await?;
        }
        self.verified_list = self
            .model_policy
            .as_ref()
            .map(|policy| *policy.list().document_digest());
        for (release, count) in skip_warnings {
            eprintln!(
                "WARN fusiform: skipped {count} unrecognized curation entries in release {release}"
            );
        }
        self.last_skips = match last_skips {
            Some(CurationSkippedWire { count: 0, .. }) => None,
            Some(report) => Some(report),
            None => persisted_report,
        };
        Ok(release)
    }

    fn applied_identity(&self, cursor: &StoreRelease) -> Option<Identity> {
        self.key_list.as_ref()?;
        self.verified
            .as_ref()
            .filter(|known| known.matches_cursor(cursor))
            .map(|known| Identity::new(&known.envelope, &known.signatures))
    }

    pub async fn run(
        mut self,
        store: Arc<CatalogStore>,
        signals: Arc<Signals>,
        installed: impl FnOnce(),
    ) {
        let mut ticks = tokio::time::interval(INTERVAL);
        let mut install = Some(installed);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticks.tick() => (),
                // The daemon may have learned of a withdrawal meanwhile.
                () = signals.daemon_reconnected(), if self.daemon.is_some() => (),
            }
            if self.poll_tick(&store, &signals).await {
                if let Some(installed) = install.take() {
                    installed();
                }
            }
        }
    }

    async fn poll_tick(&mut self, store: &Arc<CatalogStore>, signals: &Arc<Signals>) -> bool {
        signals.attempted(crate::route::now_ms());
        let progress = Arc::clone(signals);
        match self
            .poll_with_progress(store, Some(signals), move |_| {
                progress.store_replay_progress(crate::route::now_ms())
            })
            .await
        {
            Ok(release) => {
                signals.set_curation_skipped(self.last_skips.clone());
                adopt_release(store, signals, release).await;
                signals.store_head_checked(crate::route::now_ms());
                signals.store_poll_result(None);
                signals.set_catalog_read_refusal(None);
                true
            }
            Err(PollError::Store(error)) => {
                signals.store_poll_result(Some(error));
                false
            }
            Err(PollError::TwoVersions(found)) => {
                signals.store_trust_poll_failure(format!(
                    "no signed history covers release {} yet",
                    found.release()
                ));
                false
            }
            // `poll_with_progress` ends such a poll itself.
            Err(PollError::Restored(_)) => false,
            Err(PollError::NotRebuilt { .. }) => {
                // Health already names the reason, as a fault of the catalog.
                signals.store_trust_poll_failure(
                    "waiting for another try to rebuild the stored catalog".into(),
                );
                false
            }
            Err(
                PollError::Trust(error)
                | PollError::Withdrawn(error)
                | PollError::Damaged(error)
                | PollError::Unproven(error)
                | PollError::Recheck(error),
            ) => {
                signals.store_trust_poll_failure(error);
                false
            }
        }
    }
}
