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
mod local_record;
mod model_keys;
mod rebuild;
mod retained;
mod start_proof;
mod state;
#[cfg(test)]
mod tests;
mod translate;

use std::{
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use fusiform_protocol::CurationSkippedWire;
use fusiform_release::{
    history_day_name, validate_history_files, verify_envelope, verify_head,
    verify_history_attestation, Hash, Head, HeadBody, HistoryAttestation, HistoryFile,
    ReleaseEnvelope,
};
use fusiform_store::{
    CatalogStore, CurationRebuild, CurationSkip, CurationSkipState, DigestFrom, ReleaseArrival,
    StoreRelease,
};
use reqwest::Url;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::{files, signals::Signals, source::ReleaseKeys};
pub(crate) use applied_proof::{Approval, Floor};
use applied_proof::{Lost, Proof, Replayed, Rows};
use applied_record::RecordKeeper;
pub use applied_record::{DaemonVault, VaultFailure, VaultRoute};
use apply_worker::ApplyWorker;
use archive::Archive;
pub use current::VerifiedStoreHead;
pub use daemon_list::{
    DaemonKeyLists, EarlyList, KeyListError, KeyListReply, KeyListRoute, Refresh,
};
use download::{Download, FileKind, CONNECT_TIMEOUT, READ_TIMEOUT};
pub use fusiform_release::validate_judgments;
use key_list::Offer;
pub use key_trust::StartCheck;
use key_trust::TrustLink;
use local_record::{at, last, two_versions, Identity, SharedRecord, TwoVersions};
use model_keys::{ModelKeys, ModelPolicy, ReleasePolicy, SnapshotFile};
use retained::{Current, PackedSnapshot, Retained};
use start_proof::Known;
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
    /// This computer could not keep the replayed data, for example on a full disk.
    Disk(String),
    Other(String),
}

#[derive(Clone, Debug)]
enum PollError {
    Store(String),
    Trust(String),
    /// The key list closed a key without a cutoff. Every poll asks for a newer one.
    Withdrawn(String),
    /// The applied release and the published one differ, and both are signed.
    TwoVersions(Box<TwoVersions>),
    /// This computer could not finish the check or the rebuild. It is tried again
    /// on a schedule.
    Waiting {
        reason: String,
        /// Free bytes that another try needs, if there was too little room.
        needs: Option<u64>,
    },
    /// Only a digest is left of a second signed version, and the signed history
    /// that was read does not decide between the two.
    Undecided(String),
    /// The newest accepted key list is missing here.
    Unproven(String),
    /// What this poll started from no longer holds. Start it again.
    Recheck(String),
    /// The store now holds the approved history up to this release, and the poll
    /// has to start again from there.
    Restored(u64),
}

impl PollError {
    fn waiting(reason: String) -> Self {
        Self::Waiting {
            reason,
            needs: None,
        }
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
            | PollError::Withdrawn(detail)
            | PollError::Waiting { reason: detail, .. }
            | PollError::Undecided(detail)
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
            ReplayError::Verification(detail)
            | ReplayError::Disk(detail)
            | ReplayError::Other(detail) => detail,
        }
    }
}

impl From<ReplayError> for PollError {
    fn from(error: ReplayError) -> Self {
        match error {
            ReplayError::Disk(detail) => Self::waiting(detail),
            error => Self::Store(error.into()),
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
}

type Progress = Arc<dyn Fn(ProgressEvent) + Send + Sync>;

/// What the store held when this poll began.
struct StoredCatalog {
    store: Arc<CatalogStore>,
    cursor: Option<StoreRelease>,
    skips: Option<CurationSkipState>,
}

impl StoredCatalog {
    fn applied(&self) -> u64 {
        self.cursor.as_ref().map_or(0, |cursor| cursor.release)
    }
}

/// Which releases a replay has to reach.
#[derive(Clone, Copy)]
enum Target {
    /// The signed head the store publishes now.
    Published,
    /// The release this computer had, from local copies of the signed files. This
    /// authorizes nothing new, so it needs no signed head.
    Stored { snapshot: u64, release: u64 },
    /// The end of the history that the key list approves. The cutoff in the list
    /// names it, so it needs no signed head either.
    Approved { snapshot: u64 },
}

/// What the full check after a start or a refusal is measured by.
struct FullCheck {
    known: Known,
    rules: rebuild::Rules,
    policy: Arc<ModelPolicy>,
}

/// The result of one finished replay and commit.
struct Committed {
    retained: Retained,
    skip_warnings: Vec<(u64, usize)>,
    last_skips: Option<CurationSkippedWire>,
    /// Set under a key list.
    proof: Option<Proof>,
    /// What a full check found wrong and put right.
    fault: Option<String>,
    rebuilt: bool,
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

type OtherVersion = Arc<Mutex<Option<Box<TwoVersions>>>>;

/// The documents that a replay under a key list is compared with.
#[derive(Default)]
struct Expected {
    /// The proven releases, or `None` if all of them are compared afterwards.
    known: Option<Arc<Vec<Identity>>>,
    /// Set to a release whose replayed document is another one.
    other_version: OtherVersion,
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
    documents: Expected,
    /// The replayed releases, if a key list needs to know them.
    identities: Option<Vec<Identity>>,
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
        documents: Option<Expected>,
    ) -> Result<Self, ReplayError> {
        // Snapshot replay may have to verify already applied releases before
        // reaching the cursor. Only a batch of new releases uses the cache.
        let applied = cursor.as_ref().map_or(0, |cursor| cursor.release);
        let cache_from = (head_release.saturating_sub(applied) > 1).then(|| applied + 1);
        let mut replay = Self {
            cursor,
            identities: documents.is_some().then(Vec::new),
            documents: documents.unwrap_or_default(),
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
                    .map_err(ReplayError::Disk)?,
            ),
        };
        // Another version explains a different state, so it is looked for first.
        replay.note_document().map_err(ReplayError::Verification)?;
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

    /// Collect the replayed document, unless it is another one than expected.
    fn note_document(&mut self) -> Result<(), String> {
        let Some(identities) = &mut self.identities else {
            return Ok(());
        };
        let published = Identity::new(self.current.envelope(), self.current.signatures());
        let release = published.envelope.release;
        let applied = self.documents.known.as_deref();
        let known = applied.and_then(|applied| at(applied, release));
        if known.is_none() && applied.is_some_and(|applied| last(applied) >= release) {
            return Err(format!(
                "release {release} is not one of the applied releases"
            ));
        }
        if let Some(applied) = known.filter(|known| known.envelope != published.envelope) {
            note_other_version(&self.documents.other_version, applied, published);
            return Err(two_versions(release));
        }
        identities.push(published);
        Ok(())
    }

    fn capture_proof_boundary(&mut self) -> Result<(), ReplayError> {
        let release = self.current.envelope().release;
        if let Some(proof) = self
            .proof_spool
            .as_mut()
            .filter(|proof| release <= proof.cursor)
        {
            let end = step(
                "locate applied release in spool",
                self.arrivals.stream_position(),
            )
            .map_err(ReplayError::Disk)?;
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
        self.note_document().map_err(ReplayError::Verification)?;
        Self::check_cursor(self.cursor.as_ref(), self.current.envelope())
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
        .map_err(ReplayError::Disk)
    }
}

/// A verified replay on its way into the store.
struct Commit {
    store: Arc<CatalogStore>,
    applied: u64,
    release: u64,
    snapshot: u64,
    base: Option<BufReader<File>>,
    attestation: Option<HistoryAttestation>,
    rebuild: Option<CurationRebuild>,
    full: Option<FullCheck>,
    /// The stored rows, if they are proven.
    proof: Option<Proof>,
    local: SharedRecord,
    link: TrustLink,
    progress: Progress,
}

impl Commit {
    fn run(mut self, replay: Replay) -> Result<Committed, PollError> {
        let Replay {
            current,
            arrivals,
            skip_warnings,
            last_skips,
            identities,
            proof_spool,
            ..
        } = replay;
        let disk = |error: std::io::Error| {
            PollError::waiting(format!("could not read the release replay spool: {error}"))
        };
        let retained = current.into_retained()?;
        let mut arrivals = arrivals
            .into_inner()
            .map_err(|error| disk(error.into_error()))?;
        arrivals.rewind().map_err(disk)?;
        let replayed = identities.unwrap_or_default();
        let mut committed = Committed {
            retained,
            skip_warnings,
            last_skips,
            proof: None,
            fault: None,
            rebuilt: false,
        };
        committed.proof = match self.full.take() {
            Some(full) => Some(self.compare_and_commit(
                full,
                replayed,
                arrivals,
                proof_spool,
                &mut committed,
            )?),
            None => self.append(replayed, arrivals)?,
        };
        Ok(committed)
    }

    /// Compare what is stored with the replay, replace it if it differs, and add
    /// the releases after it.
    fn compare_and_commit(
        mut self,
        full: FullCheck,
        replayed: Vec<Identity>,
        mut arrivals: File,
        spool: Option<ProofSpool>,
        committed: &mut Committed,
    ) -> Result<Proof, PollError> {
        let FullCheck {
            known,
            rules,
            policy,
        } = full;
        let disk = |error: std::io::Error| {
            PollError::waiting(format!("could not read the release replay spool: {error}"))
        };
        let lost = applied_proof::settle_versions(
            self.local.lock().known(),
            &known.releases,
            &Replayed {
                releases: &replayed,
                snapshot: self.snapshot,
            },
            &known.bound,
            &policy,
        )?;
        let compared = match spool.and_then(|spool| spool.reached) {
            Some((compared, bytes)) => {
                let base = self
                    .base
                    .take()
                    .expect("a full check reads the signed base");
                let rows = applied_proof::compare_rows(
                    &self.store,
                    &replayed,
                    (self.applied, compared),
                    base,
                    BufReader::new((&mut arrivals).take(bytes)),
                )?;
                arrivals.seek(SeekFrom::Start(bytes)).map_err(disk)?;
                Some((compared, rows))
            }
            None => None,
        };
        // Other programs have copies of what was reported verified. They keep
        // them if the rows are the approved ones after all.
        let same = matches!(compared, Some((_, Rows::Same(_))));
        let lost = lost.filter(|lost| !same || lost.release > self.applied);
        if let Some(Lost { reason, .. }) = &lost {
            let seq = policy.list().seq();
            step(
                "catalog trust file",
                self.link.withdraw(seq, reason, false, || Ok(())),
            )
            .map_err(PollError::Trust)?;
        }
        let record = {
            let mut local = self.local.lock();
            let record = local.known().with(
                Arc::new(replayed),
                policy.keys().cutoffs(),
                self.attestation.take(),
            );
            local.save(record.clone()).map_err(PollError::waiting)?;
            record
        };
        let mut digest = DigestFrom::Empty;
        match compared {
            Some((_, Rows::Same(fingerprint))) => {
                digest = DigestFrom::Proven(Box::new(fingerprint))
            }
            Some((compared, Rows::Different(mut difference))) => {
                if let Some(Lost { reason, .. }) = lost {
                    difference.reason = reason;
                }
                let rebuilt = rebuild::rebuild(
                    &self.store,
                    *difference,
                    BufReader::new(&mut arrivals),
                    (compared, self.release),
                    &rules,
                    &self.progress,
                )?;
                committed.fault = rebuilt.fault;
                committed.rebuilt = true;
                return Ok(Proof::new(&record, rebuilt.fingerprint));
            }
            None => {}
        }
        if let Some(Lost { reason, .. }) = lost {
            committed.fault = Some(reason);
        }
        let fingerprint = match digest {
            DigestFrom::Proven(proven) if self.release <= self.applied => *proven,
            digest => {
                let applied = self.applied;
                self.commit(arrivals, digest, None)
                    .map_err(|error| match error {
                        PollError::Store(reason) if applied > 0 => PollError::waiting(reason),
                        error => error,
                    })?
                    .ok_or_else(changed_meanwhile)?
            }
        };
        Ok(Proof::new(&record, fingerprint))
    }

    /// Add releases to rows that are proven, or that a pinned key verified.
    fn append(
        mut self,
        replayed: Vec<Identity>,
        arrivals: File,
    ) -> Result<Option<Proof>, PollError> {
        let rebuild = self.rebuild.take();
        let commits = self.release > self.applied || rebuild.is_some();
        let Some(proof) = self.proof.take() else {
            if commits {
                self.commit(arrivals, DigestFrom::Unused, rebuild)?;
            }
            return Ok(None);
        };
        let known = last(&proof.releases);
        let added = replayed
            .into_iter()
            .filter(|release| release.envelope.release > known);
        let mut releases = proof.releases.as_ref().clone();
        releases.extend(added);
        let releases = Arc::new(releases);
        let read_history = self.attestation.is_some();
        let record = {
            let mut local = self.local.lock();
            let record = local.known().with(
                Arc::clone(&releases),
                proof.cutoffs.clone(),
                self.attestation.take(),
            );
            local.save(record.clone())?;
            record
        };
        let fingerprint = if commits {
            let store = Arc::clone(&self.store);
            let digest = DigestFrom::Proven(Box::new(proof.fingerprint.clone()));
            let written = self.commit(arrivals, digest, rebuild).map_err(|error| {
                // Without an answer from SQLite, the rows can be the old ones or
                // the new ones. The old ones are still proven.
                let old = &proof.fingerprint;
                let same = start_proof::same_rows(&store, &proof.releases, old.rows(), &old.hex());
                if matches!(same, Ok(Ok(_))) {
                    return error;
                }
                PollError::Recheck(String::from(error))
            })?;
            written.ok_or_else(changed_meanwhile)?
        } else {
            proof.fingerprint.clone()
        };
        Ok(Some(if read_history {
            Proof::new(&record, fingerprint)
        } else {
            proof.extended(&releases, fingerprint)
        }))
    }

    fn commit(
        self,
        arrivals: File,
        digest: DigestFrom,
        rebuild: Option<CurationRebuild>,
    ) -> Result<Option<fusiform_store::SignedFingerprint>, PollError> {
        const NAME: &str = "commit verified store history";
        step(NAME, files::point(self.store.path(), "commit"))?;
        let fingerprint = step(
            NAME,
            self.store.apply_spooled_store_releases(
                self.base,
                BufReader::new(arrivals),
                self.release,
                rebuild,
                digest,
            ),
        )?;
        step(NAME, files::point(self.store.path(), "after commit"))?;
        Ok(fingerprint)
    }
}

/// A row that another program added must not count as proven.
fn changed_meanwhile() -> PollError {
    PollError::Recheck("another program changed the stored catalog".into())
}

pub struct StorePoller {
    client: reqwest::Client,
    url: Url,
    keys: Arc<ReleaseKeys>,
    key_list: Option<key_list::Reader>,
    daemon: Option<daemon_list::DaemonLists>,
    /// The key list in force, with the history its cutoffs approve.
    model_policy: Option<Arc<ModelPolicy>>,
    /// The digest of the list under which nothing about the applied releases is
    /// left to judge.
    settled: Option<[u8; 32]>,
    /// The digest of the list that was judged last.
    judged: Option<[u8; 32]>,
    verified: Option<Arc<Retained>>,
    /// Under a key list, nothing is served without it.
    proof: Option<Proof>,
    local: SharedRecord,
    other_version: OtherVersion,
    /// A release has two signed versions, and nothing says which one is right.
    conflict: Option<Box<TwoVersions>>,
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
    /// The vault record this process started from, or saved since.
    start_record: Option<applied_record::StartRecord>,
    /// The stored rows were compared with that record.
    record_compared: bool,
    /// What health has to say about the last check of the stored catalog.
    fault: Option<String>,
    /// When a check from the local files is due.
    retry: rebuild::Retry,
    /// Why the last full check did not end. It is tried again when `retry` says so.
    waiting: Option<PollError>,
    machine: rebuild::Machine,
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

/// Keep a downloaded signed file for a later check. A failure does not fail the
/// poll: it is reported, and the next poll fetches what is missing.
fn keep_copy(archive: Option<&Archive>, name: &str, body: impl Read) {
    if let Some(archive) = archive {
        if let Err(error) = archive.save(name, body) {
            let failure = format!("could not keep a local copy of {name}: {error}");
            eprintln!("fusiform: {failure}");
            archive.set_failure(Some(failure));
        }
    }
}

fn note_other_version(noted: &OtherVersion, applied: &Identity, published: Identity) {
    let mut noted = noted.lock().unwrap_or_else(|p| p.into_inner());
    *noted = Some(Box::new(TwoVersions {
        applied: applied.clone(),
        published,
        disputed: false,
    }));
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
            settled: None,
            judged: None,
            verified: None,
            proof: None,
            local: SharedRecord::default(),
            other_version: OtherVersion::default(),
            conflict: None,
            archive: None,
            archive_trusted: true,
            archive_limit: 100,
            walk_limit: 2_000,
            stale_local: AtomicBool::new(false),
            published_snapshot: 0,
            record: None,
            start_record: None,
            record_compared: false,
            fault: None,
            retry: rebuild::Retry::default(),
            waiting: None,
            machine: rebuild::Machine::default(),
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
        poller.local = SharedRecord::beside(store_path);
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
            let expected = attested.sha256;
            let name = Archive::history_name(path, expected);
            let copy = self
                .worker
                .run(path, move || {
                    let Some(mut copy) = archive.open(&name) else {
                        return Ok::<_, ReplayError>(None);
                    };
                    let spool = step("open history spool", tempfile::tempfile())
                        .map_err(ReplayError::Disk)?;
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
                    step(&name, spool.rewind()).map_err(ReplayError::Disk)?;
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
                step("open history download spool", tempfile::tempfile()).map_err(ReplayError::Disk)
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
                        step("write history download spool", spool.write_all(&pending))
                            .map_err(ReplayError::Disk)?;
                        pending.clear();
                        Ok::<_, ReplayError>((spool, digest, pending))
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
                let mut keep = || {
                    spool.write_all(&pending)?;
                    spool.rewind()?;
                    if archive.is_some() {
                        let copy = Archive::history_name(&name, expected_hash);
                        keep_copy(archive.as_ref(), &copy, &spool);
                        spool.rewind()?;
                    }
                    Ok::<_, std::io::Error>(())
                };
                step(&name, keep()).map_err(ReplayError::Disk)?;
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
            |policy| ReleasePolicy::Fleet(Arc::clone(policy)),
        )
    }

    fn expected_documents(&self) -> Option<Expected> {
        self.key_list.as_ref().map(|_| Expected {
            known: self.proof.as_ref().map(|proof| Arc::clone(&proof.releases)),
            other_version: Arc::clone(&self.other_version),
        })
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
            file: step("open release spool", tempfile::tempfile()).map_err(ReplayError::Disk)?,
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
                    step(&label, walk.file.write_all(&bytes)).map_err(ReplayError::Disk)?;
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
        full: bool,
    ) -> Result<(Replay, Option<BufReader<File>>, HistoryAttestation), ReplayError> {
        let newest = target.newest(head);
        let snapshot_number = head.latest_snapshot;
        let head_release = head.release.get();
        let (snapshot, attestation) = self
            .verified_snapshot(snapshot_number, newest, progress)
            .await?;
        let (first, first_bytes) = self.first_release(progress).await?;
        let archive = self.archive.clone();
        let policy = self.release_policy();
        let stamp = Arc::clone(progress);
        let rules = self.reader_rules();
        let first_rules = rules.clone();
        let cache_genesis = (cursor.is_none() || full) && head_release > 1;
        let first = self
            .worker
            .run("verify release 1", move || {
                let keys = policy.release(&first.envelope, &first.signatures, newest)?;
                let first = Current::first(first, &keys, &first_rules, cache_genesis)?;
                if let Some(bytes) = first_bytes {
                    keep_copy(archive.as_ref(), FIRST_RELEASE_PATH, bytes.as_slice());
                }
                stamp(ProgressEvent::Verified);
                Ok::<_, String>(first)
            })
            .await?;
        let (base, days) = validate_history_files(&attestation.body.history)?;
        let tables = if cursor.is_none() || self.key_list.is_some() {
            let verified_base = self
                .attested_file(HISTORY_BASE_PATH, base, FileKind::HistoryBase, progress)
                .await?;
            (cursor.is_none() || full).then_some(verified_base)
        } else {
            None
        };
        let documents = self.expected_documents();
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
                let proof = if full {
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
                    if full { None } else { cursor },
                    first,
                    last_observation,
                    rules,
                    head_release,
                    if full { None } else { rebuild_from },
                    documents,
                )?;
                replay.proof_spool = proof;
                replay.capture_proof_boundary()?;
                Ok::<_, ReplayError>((replay, tables))
            })
            .await?;

        for file in days {
            let path = format!("v1/history/{}", file.file);
            // validate_history_files already checked every day path and their order.
            let day = history_day_name(&file.file)
                .ok_or_else(|| "history day path is invalid".to_owned())?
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
                    let mut disk = None;
                    let read = history_day::read(input, &day, |release| {
                        let keys =
                            policy.release(&release.envelope, &release.signatures, newest)?;
                        replay.advance(release, &keys).map_err(|error| {
                            if let ReplayError::Disk(why) = &error {
                                disk = Some(why.clone());
                            }
                            String::from(error)
                        })?;
                        progress(ProgressEvent::Verified);
                        Ok(())
                    });
                    if let Some(why) = disk {
                        return Err(ReplayError::Disk(why));
                    }
                    step(&history_path, read)?;
                    Ok(replay)
                })
                .await?;
        }
        if replay.current.envelope().release != snapshot_number {
            return Err("snapshot history does not end at the attested release"
                .to_owned()
                .into());
        }
        if replay.current.envelope() != &snapshot.envelope {
            return Err("verified history does not reproduce the snapshot envelope"
                .to_owned()
                .into());
        }
        Ok((replay, tables, attestation))
    }

    /// The signed parts of a snapshot: its release and its list of history files.
    async fn verified_snapshot(
        &self,
        number: u64,
        newest: u64,
        progress: &Progress,
    ) -> Result<(Identity, HistoryAttestation), String> {
        let path = format!("v1/snapshots/{number}");
        let mut file = self.snapshot(number, true, progress).await?;
        let policy = self.release_policy();
        let jumps = self.reader_rules().jumps;
        let archive = self.archive.clone();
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
                if let Some(bytes) = file.unsaved.take() {
                    keep_copy(archive.as_ref(), &snapshot_path, bytes.as_slice());
                }
                let snapshot = file.snapshot;
                Ok::<_, String>((
                    Identity::new(&snapshot.envelope, &snapshot.signatures),
                    snapshot.history_attestation.expect("checked above"),
                ))
            })
            .await
    }

    /// Every update adds a release file, and a quick restart never replays them.
    /// Once many have gathered, replace them with a newer published snapshot. This
    /// also fetches again what could not be kept.
    async fn renew_archive(&mut self, progress: &Progress) -> Result<(), PollError> {
        let Some((archive, proof)) = self.archive.clone().zip(self.proof.as_ref()) else {
            return Ok(());
        };
        let releases = Arc::clone(&proof.releases);
        let (published, limit) = (self.published_snapshot, self.archive_limit);
        let incomplete = archive.failure().is_some();
        let files = archive.clone();
        let due = self
            .worker
            .run("count local signed files", move || {
                Ok::<_, String>(
                    files.releases_after(1) > limit && {
                        let kept = files.newest_snapshot(u64::MAX).unwrap_or(1);
                        published > kept && files.releases_after(kept) > limit
                    },
                )
            })
            .await?;
        if !due && !incomplete {
            return Ok(());
        }
        archive.set_failure(None);
        let (snapshot, attestation) = self.verified_snapshot(published, 0, progress).await?;
        if let Some(applied) = at(&releases, published) {
            if applied.envelope != snapshot.envelope {
                note_other_version(&self.other_version, applied, snapshot);
                return Err(two_versions(published).into());
            }
        }
        let (base, days) = validate_history_files(&attestation.body.history)?;
        drop(
            self.attested_file(HISTORY_BASE_PATH, base, FileKind::HistoryBase, progress)
                .await?,
        );
        for file in days {
            let path = format!("v1/history/{}", file.file);
            drop(
                self.attested_file(&path, file, FileKind::HistoryDay, progress)
                    .await?,
            );
        }
        let later = releases.iter().filter(|release| {
            let number = release.envelope.release;
            number == 1 || number > published
        });
        for release in later {
            let path = format!("v1/releases/{}", release.envelope.release);
            if archive.has(&path) {
                continue;
            }
            let bytes = self.download(&path, FileKind::Release).await?;
            let bytes = bytes.bytes(progress).await?;
            let (archive, release) = (archive.clone(), release.clone());
            self.worker
                .run(&path.clone(), move || {
                    let file: SignedRelease = step(&path, serde_json::from_slice(&bytes))?;
                    if file.envelope != release.envelope {
                        return Err(format!("{path}: not the applied release"));
                    }
                    keep_copy(Some(&archive), &path, bytes.as_slice());
                    Ok(())
                })
                .await?;
        }
        self.prune_archive(archive, published).await
    }

    async fn prune_archive(&self, archive: Archive, snapshot: u64) -> Result<(), PollError> {
        let policy = self.model_policy.as_ref();
        let cutoffs = policy.map(|policy| policy.cutoffs()).unwrap_or_default();
        self.worker
            .run("prune local signed files", move || {
                archive.prune(snapshot, &cutoffs);
                Ok(())
            })
            .await
    }

    /// The first release, with the bytes of a download, for the caller to keep once
    /// it is verified.
    async fn first_release(
        &self,
        progress: &Progress,
    ) -> Result<(SignedRelease, Option<Vec<u8>>), ReplayError> {
        let local = self.local_copy(FIRST_RELEASE_PATH).await;
        let downloaded = local.is_none();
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
                Ok((first, downloaded.then_some(bytes)))
            })
            .await
    }

    /// `keep` the bytes of a download, for the caller to save once it has verified
    /// them.
    async fn snapshot(
        &self,
        number: u64,
        keep: bool,
        progress: &Progress,
    ) -> Result<SnapshotFile, ReplayError> {
        let path = format!("v1/snapshots/{number}");
        let local = self.local_copy(&path).await;
        let unsaved = keep && self.archive.is_some() && local.is_none();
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
                let mut file = step(&label, SnapshotFile::decode(&bytes, needs_proof))
                    .map_err(ReplayError::Verification)?;
                if file.snapshot.envelope.release != number {
                    return Err(ReplayError::Verification(format!(
                        "{label}: envelope names a different release"
                    )));
                }
                file.unsaved = unsaved.then_some(bytes);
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

    /// Keep persisted rows behind the read gate until the restart proof runs.
    pub fn block_unproven_start(&self, signals: &Signals, release: u64) {
        if self.key_list.is_some() && self.proof.is_none() {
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
                Err(PollError::Recheck(_)) => {
                    // Nothing is read meanwhile: the rows may not be approved.
                    self.proof = None;
                    self.record_compared = false;
                    self.retry = rebuild::Retry::default();
                }
                Err(PollError::Restored(release)) => {
                    if let Some(signals) = signals {
                        adopt_release(store, signals, *release).await;
                    }
                }
                _ => break,
            }
            self.report(signals, result.as_ref().err());
            result = self.poll_once(store, signals, &progress).await;
        }
        match &result {
            Err(PollError::Restored(release)) => result = Ok(*release),
            Err(PollError::Recheck(_)) => self.proof = None,
            // A proven catalog stays in use, and the next poll tries again. So
            // does one that pinned keys verified.
            Err(PollError::Waiting { reason, .. })
                if self.proof.is_some() || self.key_list.is_none() =>
            {
                result = Err(PollError::Store(reason.clone()));
            }
            Err(error) => self.wait_for(error),
            Ok(_) => {}
        }
        self.report(signals, result.as_ref().err());
        result
    }

    /// Put off the next full check. An error from an earlier try only repeats
    /// until then.
    fn wait_for(&mut self, error: &PollError) {
        let (reason, needs) = match error {
            PollError::Waiting { reason, needs } => (reason, *needs),
            PollError::Undecided(reason) => (reason, None),
            _ => return,
        };
        if self.waiting.is_none() {
            let wait = self.retry.failed((self.machine.now)(), needs);
            let next = crate::route::now_ms() + wait.as_millis() as i64;
            let room = needs.map_or(String::new(), |needs| {
                format!(", once {needs} bytes are free")
            });
            self.fault = Some(format!(
                "{reason}; the next try is at {}{room}",
                fusiform_store::utc_minute(next),
            ));
            self.waiting = Some(PollError::Waiting {
                reason: reason.clone(),
                needs,
            });
        }
    }

    /// Open or close the catalog for reads, and say what is wrong with it. Under
    /// a key list, only a proof opens it.
    fn report(&self, signals: Option<&Arc<Signals>>, error: Option<&PollError>) {
        let Some(signals) = signals.filter(|_| self.key_list.is_some()) else {
            return;
        };
        let reason = match error {
            Some(PollError::TwoVersions(found)) => Some(found.reason()),
            Some(
                PollError::Waiting { reason, .. }
                | PollError::Undecided(reason)
                | PollError::Unproven(reason)
                | PollError::Recheck(reason),
            ) => Some(reason.clone()),
            // Without the network, a poll ends with another error. What the
            // catalog waits for stays the same.
            _ => match (&self.waiting, &self.conflict) {
                (Some(PollError::Waiting { reason, .. }), _) => Some(reason.clone()),
                (_, Some(found)) => Some(found.reason()),
                _ => None,
            },
        };
        if self.proof.is_some() {
            signals.set_catalog_read_refusal(None);
        } else if let Some(reason) = &reason {
            signals.set_catalog_read_refusal(Some(reason.clone()));
        } else if let Some(release) = signals.store_applied_release() {
            self.block_unproven_start(signals, release);
        }
        let current = match error {
            Some(PollError::Unproven(_)) => reason,
            _ => self.conflict.as_ref().map(|found| found.reason()),
        };
        let copies = self.archive.as_ref().and_then(Archive::failure);
        signals.set_catalog_fault(current.or_else(|| self.fault.clone()).or(copies));
    }

    async fn read_stored(&self, store: &Arc<CatalogStore>) -> Result<StoredCatalog, PollError> {
        let reader = Arc::clone(store);
        let (cursor, skips) = self
            .worker
            .run("read store cursor", move || {
                let cursor = step("read store cursor", reader.latest_store_release())?;
                let skips = step("read curation skip markers", reader.curation_skip_state())?;
                Ok::<_, String>((cursor, skips))
            })
            .await?;
        Ok(StoredCatalog {
            store: Arc::clone(store),
            cursor,
            skips,
        })
    }

    /// Prove the stored catalog with what is on this computer. The model store may
    /// be away, and a withdrawal already on disk must not wait for it either.
    async fn check_stored(
        &mut self,
        stored: &StoredCatalog,
        link: &TrustLink,
        progress: &Progress,
    ) -> Result<(), PollError> {
        let Some(reader) = &self.key_list else {
            return Ok(());
        };
        let list = reader.cached(&self.worker).await;
        let Some(list) = list.map_err(PollError::Trust)? else {
            return Ok(());
        };
        self.settle_key_list(list, stored, link, progress).await?;
        if self.proof.is_none()
            && self.waiting.is_none()
            && self.archive_trusted
            && self.retry.ready(&self.machine, stored.store.path())
        {
            self.prove_by_files(stored, link, progress).await?;
        }
        Ok(())
    }

    async fn poll_once(
        &mut self,
        store: &Arc<CatalogStore>,
        signals: Option<&Arc<Signals>>,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        let link = TrustLink::new(signals, store);
        let offer = self.ask_daemon(false).await;
        let mut stored = self.read_stored(store).await?;
        // What was found before the model store answered. Unless its key list
        // changes that, it is what this poll has to say.
        let mut known = None;
        if self.key_list.is_some() {
            self.ensure_trust_started(&link, progress).await?;
            if self.retry.take_due(&self.machine, store.path()) {
                self.waiting = None;
                // The files on this computer are enough for another try.
                self.archive_trusted = true;
            }
            self.keep_conflict().await;
        }
        if self.key_list.is_some() && self.proof.is_none() {
            match self.check_stored(&stored, &link, progress).await {
                Ok(()) => (),
                Err(error @ (PollError::Recheck(_) | PollError::Restored(_))) => return Err(error),
                Err(error) => {
                    // The published files can decide what the local ones cannot.
                    if matches!(error, PollError::Waiting { .. }) {
                        self.wait_for(&error);
                    }
                    known = Some(error);
                }
            }
            // The check may have replaced the stored rows.
            stored = self.read_stored(store).await?;
            self.report(signals, known.as_ref());
        }
        // The daemon's list comes first: a withdrawal must stop reads even if the
        // model store does not answer, or still serves the older list.
        let mut judged = None;
        if let Offer::Newest(list) = &offer {
            if self.settled != Some(*list.document_digest()) {
                let result = self
                    .settle_key_list((**list).clone(), &stored, &link, progress)
                    .await;
                match result {
                    Err(error @ (PollError::Recheck(_) | PollError::Restored(_))) => {
                        return Err(error)
                    }
                    Err(error @ PollError::Withdrawn(_)) => {
                        judged = Some((*list.document_digest(), Err(error.clone())));
                        known = Some(error);
                    }
                    result => judged = Some((*list.document_digest(), result)),
                }
            }
        }
        if let Some(reader) = &self.key_list {
            // Without an answer from the store, nothing new is taken on.
            let list = match reader.fetch(&self.worker, progress).await {
                Ok(list) => list,
                Err(error) => {
                    return Err(known
                        .filter(|known| !matches!(known, PollError::Store(_) | PollError::Trust(_)))
                        .unwrap_or(PollError::Trust(error)))
                }
            };
            let local = reader.local();
            match judged {
                Some((digest, result)) if digest == *list.document_digest() => result?,
                _ => {
                    self.settle_key_list(list, &stored, &link, progress).await?;
                }
            }
            if let Some(why) = local.contradiction() {
                return Err(PollError::Trust(why));
            }
        }
        if let Offer::Contradicts(why) = offer {
            return Err(PollError::Trust(why));
        }
        if let Some(error) = self.waiting.as_ref().filter(|_| self.proof.is_none()) {
            return Err(error.clone());
        }
        let unknown_signer = |poller: &Self| {
            let policy = poller.model_policy.as_ref();
            policy.is_some_and(|policy| policy.take_unknown_signer())
        };
        unknown_signer(self);
        let result = self
            .check_and_apply(Target::Published, &stored, &link, progress)
            .await;
        if result.is_ok() || !unknown_signer(self) {
            return result;
        }
        // A key that neither source has listed yet may just have been added.
        let current = self.model_policy.as_ref().map(|policy| policy.list().seq());
        match self.ask_daemon(true).await {
            Offer::Newest(list) if Some(list.seq()) > current => {
                self.settle_key_list(*list, &stored, &link, progress)
                    .await?;
                self.check_and_apply(Target::Published, &stored, &link, progress)
                    .await
            }
            _ => result,
        }
    }

    /// Save a conflict that could not be saved when it was found.
    async fn keep_conflict(&self) {
        let Some(conflict) = self.conflict.clone() else {
            return;
        };
        let local = self.local.clone();
        let saved = self
            .worker
            .run("keep both versions of a release", move || {
                let mut local = local.lock();
                let mut record = local.known().clone();
                record.conflict = Some(conflict);
                local.save(record)
            })
            .await;
        if let Err(error) = saved {
            eprintln!("fusiform: could not record two versions of a release: {error}");
        }
    }

    /// Prove the stored releases if this process has not, then apply the ones
    /// up to `target`.
    async fn check_and_apply(
        &mut self,
        target: Target,
        stored: &StoredCatalog,
        link: &TrustLink,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        let applied = stored.applied();
        let was_proven = self.proof.is_some();
        self.stale_local.store(false, Ordering::Relaxed);
        let mut result = self.apply_head(target, stored, link, progress).await;
        if result.is_ok() {
            self.publish(stored, link).await?;
            let published = matches!(target, Target::Published);
            let failure = self.archive.as_ref().and_then(Archive::failure);
            let new = result.as_ref().is_ok_and(|release| *release != applied);
            if published && self.proof.is_some() && (new || failure.is_some()) {
                if let Err(error) = self.renew_archive(progress).await {
                    let error = String::from(error);
                    eprintln!("fusiform: could not renew the local signed files: {error}");
                    if let Some((archive, failure)) = self.archive.as_ref().zip(failure) {
                        archive.set_failure(Some(failure));
                    }
                }
            }
        } else if self.stale_local.swap(false, Ordering::Relaxed) {
            // Releases that were dropped can leave a copy with the same number.
            self.archive_trusted = false;
        }
        let other = {
            let mut other = self.other_version.lock().unwrap_or_else(|p| p.into_inner());
            other.take()
        };
        let found = match &result {
            Err(PollError::TwoVersions(found)) => Some(found.clone()),
            _ => other,
        };
        if let Some(found) = found {
            let reason = found.reason();
            // Both versions are saved before anything else happens. Only the
            // published files can show which one was approved.
            self.conflict = Some(found.clone());
            self.keep_conflict().await;
            self.proof = None;
            self.archive_trusted = false;
            result = Err(if was_proven {
                PollError::Recheck(reason)
            } else {
                PollError::TwoVersions(found)
            });
        }
        result
    }

    /// The signed head names other values for the applied release. Fetch that
    /// release: if it is a second signed version, the two are in conflict.
    async fn compare_same_release(
        &self,
        head: &HeadBody,
        applied: &Identity,
        progress: &Progress,
    ) -> Result<PollError, PollError> {
        #[derive(serde::Deserialize)]
        struct Signed {
            envelope: ReleaseEnvelope,
            signatures: fusiform_release::Signatures,
        }
        let path = format!("v1/releases/{}", head.release);
        let differs =
            |why: String| format!("{HEAD_PATH}: same release has a different state hash: {why}");
        let bytes = self.download(&path, FileKind::Release).await;
        let bytes = match bytes {
            Ok(bytes) => bytes.bytes(progress).await,
            Err(error) => Err(error),
        };
        let bytes = bytes.map_err(differs)?;
        let published: Signed =
            serde_json::from_slice(&bytes).map_err(|error| differs(error.to_string()))?;
        check_head(&published.envelope, head).map_err(differs)?;
        let keys = self.release_policy();
        let newest = head.release.get();
        let keys = keys
            .release(&published.envelope, &published.signatures, newest)
            .map_err(differs)?;
        verify_envelope(&published.envelope, &published.signatures, &keys)
            .map_err(|error| differs(error.to_string()))?;
        Ok(PollError::TwoVersions(Box::new(TwoVersions {
            applied: applied.clone(),
            published: Identity::new(&published.envelope, &published.signatures),
            disputed: false,
        })))
    }

    /// The head that a replay ends at.
    async fn target_head(
        &mut self,
        target: Target,
        progress: &Progress,
    ) -> Result<HeadBody, PollError> {
        let policy = self.model_policy.as_ref();
        let cutoff = policy.map_or(0, |policy| policy.approved_through());
        let local = |release: u64, snapshot: u64| {
            Ok::<_, PollError>(HeadBody {
                release: std::num::NonZeroU64::new(release)
                    .ok_or_else(|| "the key list approves no release".to_owned())?,
                latest_snapshot: snapshot,
                // The replay ends there because of its number, not of a head.
                state_hash: Hash::from_bytes([0; 32]),
                published_at_ms: 0,
            })
        };
        let open = |found: &TwoVersions, snapshot: u64| {
            (!found.settled_by(snapshot, cutoff))
                .then(|| PollError::TwoVersions(Box::new(found.clone())))
        };
        let head = match target {
            Target::Stored { snapshot, release } => local(release, snapshot)?,
            Target::Approved { snapshot } => local(snapshot, snapshot)?,
            Target::Published => {
                // Two histories already disagree, so the head cannot tell anything.
                if let Some(error) = self.conflict.as_ref().and_then(|c| open(c, u64::MAX)) {
                    return Err(error);
                }
                self.head(progress).await?
            }
        };
        // The replay that follows ends at this same head.
        if let Some(error) = self
            .conflict
            .as_ref()
            .and_then(|c| open(c, head.latest_snapshot))
        {
            return Err(error);
        }
        if matches!(target, Target::Published) {
            self.published_snapshot = head.latest_snapshot;
        }
        Ok(head)
    }

    async fn apply_head(
        &mut self,
        target: Target,
        stored: &StoredCatalog,
        link: &TrustLink,
        progress: &Progress,
    ) -> Result<u64, PollError> {
        let store = &stored.store;
        let cursor = stored.cursor.clone();
        let applied = stored.applied();
        let head = self.target_head(target, progress).await?;
        let head_release = head.release.get();
        // Without a proof under a key list, everything is read and compared.
        let fleet = self.key_list.is_some();
        let full = if fleet && self.proof.is_none() {
            Some(self.full_check(stored, link).await?)
        } else {
            None
        };
        let rebuild = stored
            .skips
            .as_ref()
            .zip(cursor.as_ref())
            .and_then(|(skips, cursor)| {
                (skips.reader_revision != self.rules.revision()).then(|| CurationRebuild {
                    first_release: skips.first_release,
                    cursor: cursor.clone(),
                })
            });
        let persisted_report = stored
            .skips
            .as_ref()
            .filter(|_| rebuild.is_none())
            .and_then(|skips| skips.latest_report.clone())
            .map(|report| {
                step(
                    "decode curation skip report",
                    serde_json::from_value(report),
                )
            })
            .transpose()?;
        // A full check may end before stored releases that nobody approves.
        let end = full
            .as_ref()
            .map_or(applied, |full| full.known.bound.release);
        if end > head_release {
            return Err(format!("{HEAD_PATH}: store head moved backwards").into());
        }
        if applied == head_release && full.is_none() {
            let known = self.proof.as_ref().and_then(|proof| proof.releases.last());
            if let Some(known) = known {
                if check_head(&known.envelope, &head).is_err() {
                    return Err(self.compare_same_release(&head, known, progress).await?);
                }
            } else if cursor
                .as_ref()
                .is_none_or(|cursor| cursor.state_hash != head.state_hash.to_string())
            {
                return Err(format!("{HEAD_PATH}: same release has a different state hash").into());
            }
            if rebuild.is_none() {
                if let Some((policy, known)) = self.model_policy.as_ref().zip(known) {
                    policy.release(&known.envelope, &known.signature, true)?;
                }
                self.last_skips = persisted_report;
                return Ok(applied);
            }
        }
        let rules = self.reader_rules();
        let retained = self
            .verified
            .as_ref()
            .zip(cursor.as_ref())
            .filter(|(retained, cursor)| {
                full.is_none() && rebuild.is_none() && retained.matches_cursor(cursor)
            });
        let warm = if let Some((retained, cursor)) = retained {
            let store = Arc::clone(store);
            let retained = Arc::clone(retained);
            let cursor = cursor.clone();
            let rules = rules.clone();
            let documents = self.expected_documents();
            let replay = self
                .worker
                .run("start retained store replay", move || {
                    let last_observation = observation_watermark(&store)?;
                    let current = retained.start_replay().map_err(ReplayError::Verification)?;
                    Replay::new(
                        Some(cursor),
                        current,
                        last_observation,
                        rules,
                        head_release,
                        None,
                        documents,
                    )
                })
                .await;
            let warm = match replay {
                Ok(replay) => self.suffix(replay, &head, target, progress).await,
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
        let (replay, base, attestation) = match warm {
            Some(replay) => (replay, None, None),
            None => {
                let (replay, base, attestation) = if let Some(cursor) =
                    cursor.as_ref().filter(|cursor| {
                        full.is_none()
                            && rebuild.is_none()
                            && cursor.release >= head.latest_snapshot
                    }) {
                    let snapshot = self
                        .snapshot(head.latest_snapshot, false, progress)
                        .await?
                        .snapshot;
                    let policy = self.release_policy();
                    let documents = self.expected_documents();
                    let store = Arc::clone(store);
                    let cursor = cursor.clone();
                    let stamp = Arc::clone(progress);
                    // Releases through the cursor rebuild the state and check
                    // its hashes; only newer releases enter the SQLite spool.
                    let replay = self
                        .worker
                        .run("start snapshot replay", move || {
                            let keys = policy
                                .release(&snapshot.envelope, &snapshot.signatures, head_release)?
                                .into_owned();
                            // Its signature is checked here. Without one, a
                            // different document would say nothing.
                            let current = Current::from_snapshot(snapshot, &keys, &rules)?;
                            let last_observation = observation_watermark(&store)?;
                            let replay = Replay::new(
                                Some(cursor),
                                current,
                                last_observation,
                                rules,
                                head_release,
                                None,
                                documents,
                            )?;
                            stamp(ProgressEvent::Verified);
                            Ok::<_, ReplayError>(replay)
                        })
                        .await?;
                    (replay, None, None)
                } else {
                    // Reproduce the signed archive to recover release history
                    // before the snapshot, including the first skip on upgrade.
                    let (replay, base, attestation) = self
                        .history(
                            &head,
                            target,
                            store,
                            cursor,
                            progress,
                            rebuild.as_ref().map(|plan| plan.first_release),
                            full.is_some() && applied > 0,
                        )
                        .await?;
                    (replay, base, Some(attestation))
                };
                let replay = self
                    .suffix(replay, &head, target, progress)
                    .await?
                    .ok_or_else(|| "release beyond the snapshot is missing".to_owned())?;
                (replay, base, attestation)
            }
        };
        let read_history = attestation.is_some();
        let was_full = full.is_some();
        let commit = Commit {
            store: Arc::clone(store),
            applied,
            release: head_release,
            snapshot: head.latest_snapshot,
            base,
            attestation,
            rebuild,
            full,
            proof: self.proof.clone(),
            local: self.local.clone(),
            link: link.clone(),
            progress: Arc::clone(progress),
        };
        // All network and verification work finishes before the store's
        // single-writer lock is taken, so no download waits under it. SQLite
        // then imports the verified spool in one transaction.
        let committed = self
            .worker
            .run("commit verified store history", move || {
                let committed = commit.run(replay);
                crate::allocator::trim();
                committed
            })
            .await?;
        self.verified = Some(Arc::new(committed.retained));
        self.proof = committed.proof;
        if was_full {
            self.retry = rebuild::Retry::default();
            self.waiting = None;
            self.conflict = None;
            self.fault = committed.fault;
        }
        if let (true, Some(archive)) = (read_history, self.archive.clone()) {
            // The files of this replay are now verified local copies.
            self.archive_trusted = true;
            if let Some(proof) = &self.proof {
                let kept = Arc::clone(&proof.releases);
                let ends = matches!(target, Target::Approved { .. });
                archive.forget_releases(|number| {
                    if number > head_release {
                        ends
                    } else {
                        at(&kept, number).is_none()
                    }
                });
            }
            self.prune_archive(archive, head.latest_snapshot).await?;
        }
        if committed.rebuilt {
            let link = link.clone();
            self.worker
                .run("check the rebuilt store", move || {
                    link.check_replaced_store();
                    Ok::<_, String>(())
                })
                .await?;
        }
        for (release, count) in committed.skip_warnings {
            eprintln!(
                "WARN fusiform: skipped {count} unrecognized curation entries in release {release}"
            );
        }
        self.last_skips = match committed.last_skips {
            Some(CurationSkippedWire { count: 0, .. }) => None,
            Some(report) => Some(report),
            None => persisted_report,
        };
        Ok(head_release)
    }

    /// What a full check is measured by, and how a rebuild after it is reported.
    async fn full_check(
        &mut self,
        stored: &StoredCatalog,
        link: &TrustLink,
    ) -> Result<FullCheck, PollError> {
        let known = self.bound(stored, link).await;
        let (Some(known), Some(policy)) = (known, self.model_policy.clone()) else {
            return Err("no signing key list is in force".to_owned().into());
        };
        let record = self.start_record(stored).await;
        let unapproved = known.refused || policy.approved(&known.releases).1.is_some();
        Ok(FullCheck {
            rules: rebuild::Rules::new(&record, unapproved, known.whole, self.machine.clone()),
            known,
            policy,
        })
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
            Err(PollError::Waiting { .. } | PollError::Undecided(_)) => {
                // Health already names the reason, as a fault of the catalog.
                signals.store_trust_poll_failure(
                    "waiting for another try to check the stored catalog".into(),
                );
                false
            }
            Err(
                PollError::Trust(error)
                | PollError::Withdrawn(error)
                | PollError::Unproven(error)
                | PollError::Recheck(error),
            ) => {
                signals.store_trust_poll_failure(error);
                false
            }
        }
    }
}
