//! Fetch and verify the published chain before offering it to the history store.

mod applied_proof;
mod apply_worker;
mod current;
mod history_day;
mod key_list;
mod key_trust;
mod model_keys;
mod retained;
mod state;
#[cfg(test)]
mod tests;
mod translate;

use std::{
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    sync::Arc,
    time::Duration,
};

use fusiform_protocol::CurationSkippedWire;
use fusiform_release::{
    history_day_name, validate_history_files, verify_head, verify_history_attestation, Hash, Head,
    HeadBody, HistoryFile, ReleaseEnvelope,
};
use fusiform_store::{
    CatalogStore, CurationRebuild, CurationSkip, CurationSkipState, ReleaseArrival, StoreRelease,
};
use reqwest::{StatusCode, Url};
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::{signals::Signals, source::ReleaseKeys};
use applied_proof::{Identity, SignerProbe};
use apply_worker::ApplyWorker;
pub use current::VerifiedStoreHead;
pub use fusiform_release::validate_judgments;
pub use key_trust::StartCheck;
use key_trust::TrustLink;
use model_keys::{extend_signed_prefix, ModelKeys, ModelPolicy, ReleasePolicy, SnapshotFile};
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
    let mut verified = Verified::first(as_signed(first), keys, rules)?;
    for release in rest {
        verified.advance(&as_signed(release), keys, rules)?;
    }
    Ok(fusiform_release::State {
        upstream: verified.upstream,
        curation_set: verified.curation.set,
    })
}

const HEAD_PATH: &str = "v1/head";
const HISTORY_BASE_PATH: &str = "v1/history/base.json";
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
    Unproven(String),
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
            | PollError::Unproven(detail) => detail,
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

type Progress = Arc<dyn Fn() + Send + Sync>;

struct Applied {
    cursor: Option<StoreRelease>,
    skips: Option<CurationSkipState>,
    known_signature: Option<fusiform_release::Signatures>,
    require_archive: bool,
    restart_proof: bool,
    identities: Arc<Vec<Identity>>,
}

struct ProofSpool {
    cursor: u64,
    live_observation: i64,
    bytes: Option<u64>,
}

struct Replay {
    cursor: Option<StoreRelease>,
    cursor_prefix: Option<Hash>,
    signed_prefix: Option<Hash>,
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
        self.signed_prefix = Some(extend_signed_prefix(None, self.current.signatures()));
        self.identities.push(Identity::new(
            self.current.envelope(),
            self.current.signatures(),
        ));
        self.cursor_prefix = applied;
        self.check_cursor_prefix()
    }

    fn capture_proof_boundary(&mut self) -> Result<(), String> {
        if let Some(proof) = self
            .proof_spool
            .as_mut()
            .filter(|proof| proof.cursor == self.current.envelope().release)
        {
            proof.bytes = Some(step(
                "locate applied release in spool",
                self.arrivals.stream_position(),
            )?);
            self.last_observation = self.last_observation.max(proof.live_observation);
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
        if self.cache_from == Some(release.envelope.release) {
            self.current.enable_hash_cache();
        }
        let previous_observed_at_ms = self.current.envelope().upstream_observed_at_ms;
        let before = self
            .current
            .advance(&release, keys, self.rules)
            .map_err(ReplayError::Verification)?;
        Self::check_cursor(self.cursor.as_ref(), self.current.envelope())
            .map_err(ReplayError::Verification)?;
        if self.signed_prefix.is_some() {
            self.signed_prefix = Some(extend_signed_prefix(
                self.signed_prefix,
                &release.signatures,
            ));
            self.identities
                .push(Identity::new(self.current.envelope(), &release.signatures));
        }
        self.check_cursor_prefix()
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
            arrival.spool(&mut self.arrivals, skip),
        )
        .map_err(ReplayError::Other)
    }
}

pub struct StorePoller {
    client: reqwest::Client,
    url: Url,
    keys: Arc<ReleaseKeys>,
    key_list: Option<key_list::Reader>,
    model_policy: Option<Arc<ModelPolicy>>,
    verified_list: Option<[u8; 32]>,
    verified_prefix: Option<Hash>,
    verified: Option<Arc<Retained>>,
    applied_identities: Option<Arc<Vec<Identity>>>,
    proof_pending: bool,
    withdrawn: bool,
    signer_probe: Option<Arc<SignerProbe>>,
    recovery: Option<PollError>,
    rules: ReaderRules,
    last_skips: Option<CurationSkippedWire>,
    worker: ApplyWorker,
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
                .timeout(Duration::from_secs(90))
                .user_agent(concat!("ck-fusiform/", env!("CARGO_PKG_VERSION")))
                .build()?,
            url,
            keys: Arc::new(keys),
            key_list: None,
            model_policy: None,
            verified_list: None,
            verified_prefix: None,
            verified: None,
            applied_identities: None,
            proof_pending: false,
            withdrawn: false,
            signer_probe: None,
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
        poller.key_list = Some(key_list::Reader::new(
            &poller.url,
            root,
            bundled_list,
            store_path,
        )?);
        Ok(poller)
    }

    async fn fetch(&self, url: Url) -> Result<reqwest::Response, reqwest::Error> {
        self.client.get(url).send().await?.error_for_status()
    }

    async fn response(&self, name: &str) -> Result<reqwest::Response, String> {
        let url = step(name, self.url.join(name))?;
        // A signed head can reach this edge before its objects do. The fetcher
        // returns HTTP 404 as an error, so the next tick retries the same cursor.
        step(name, self.fetch(url).await)
    }

    async fn json<T: DeserializeOwned + Send + 'static>(
        &self,
        name: &str,
    ) -> Result<T, ReplayError> {
        let bytes = step(name, self.response(name).await?.bytes().await)?;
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
    ) -> Result<BufReader<File>, ReplayError> {
        let mut response = self.response(path).await?;
        let expected_size = response.content_length();
        let mut spool = self
            .worker
            .run(path, || {
                step("open history download spool", tempfile::tempfile())
            })
            .await?;
        let mut digest = Sha256::new();
        let mut size = 0_u64;
        // Batch streamed chunks so hashing and writing do not occupy a Tokio
        // worker or create a blocking job for every network frame.
        let mut pending = Vec::new();
        while let Some(chunk) = step(path, response.chunk().await)? {
            size += chunk.len() as u64;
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
        if expected_size.is_some_and(|expected| expected != size) {
            return Err(format!("{path}: response size does not match Content-Length").into());
        }
        let expected_hash = attested.sha256;
        let name = path.to_owned();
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
                Ok(BufReader::new(spool))
            })
            .await
    }

    async fn head(&self) -> Result<HeadBody, String> {
        let Head { head, signatures } = self.json(HEAD_PATH).await?;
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

    async fn suffix(
        &self,
        mut replay: Replay,
        head: &HeadBody,
        progress: &Progress,
    ) -> Result<Option<Replay>, ReplayError> {
        let head_release = head.release.get();
        for number in replay.current.envelope().release + 1..=head_release {
            let file = format!("v1/releases/{number}");
            let url = step(&file, self.url.join(&file)).map_err(ReplayError::Other)?;
            let response = self.fetch(url).await;
            // Only an absent object covered by the snapshot can use the
            // archive. Malformed releases and other fetch failures stay errors.
            if number <= head.latest_snapshot
                && response.as_ref().is_err_and(|error| {
                    matches!(
                        error.status(),
                        Some(StatusCode::NOT_FOUND | StatusCode::GONE)
                    )
                })
            {
                return Ok(None);
            }
            let response = step(&file, response).map_err(ReplayError::Other)?;
            let bytes = step(&file, response.bytes().await).map_err(ReplayError::Other)?;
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
                        .release(&release.envelope, &release.signatures, head_release)
                        .map_err(ReplayError::Verification)?;
                    replay.advance(release, &keys)?;
                    progress();
                    Ok(replay)
                })
                .await?;
        }
        check_head(replay.current.envelope(), head).map_err(ReplayError::Verification)?;
        Ok(Some(replay))
    }

    async fn history(
        &self,
        head: &HeadBody,
        store: &Arc<CatalogStore>,
        cursor: Option<StoreRelease>,
        progress: &Progress,
        rebuild_from: Option<u64>,
        restart_proof: bool,
    ) -> Result<(Replay, Option<BufReader<File>>), String> {
        let snapshot_number = head.latest_snapshot;
        let head_release = head.release.get();
        let path = format!("v1/snapshots/{snapshot_number}");
        let mut file = self.snapshot(snapshot_number).await?;
        let policy = self.release_policy();
        let snapshot_path = path.clone();
        // Keep only the signed envelope and file list before replaying history.
        let (envelope, snapshot_signature, history) = self
            .worker
            .run(&path, move || {
                let keys = policy.release(
                    &file.snapshot.envelope,
                    &file.snapshot.signatures,
                    head_release,
                )?;
                state::verify_snapshot(&mut file.snapshot, &keys)?;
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
                    snapshot.signatures,
                    snapshot
                        .history_attestation
                        .expect("checked above")
                        .body
                        .history,
                ))
            })
            .await?;

        let first: SignedRelease = self.json("v1/releases/1").await?;
        if first.envelope.release != 1 {
            return Err("v1/releases/1: wrong release number".into());
        }
        let policy = self.release_policy();
        let stamp = Arc::clone(progress);
        let rules = self.rules;
        let cache_genesis = (cursor.is_none() || restart_proof) && head_release > 1;
        let first = self
            .worker
            .run("verify release 1", move || {
                let keys = policy.release(&first.envelope, &first.signatures, head_release)?;
                let first = Current::first(first, &keys, rules, cache_genesis)?;
                stamp();
                Ok::<_, String>(first)
            })
            .await?;
        let (base, days) = validate_history_files(&history)?;
        let tables = if cursor.is_none() || self.key_list.is_some() {
            let verified_base = self.attested_file(HISTORY_BASE_PATH, base).await?;
            (cursor.is_none() || restart_proof).then_some(verified_base)
        } else {
            None
        };
        let fleet = self.key_list.is_some();
        let cursor_prefix = cursor
            .as_ref()
            .filter(|cursor| {
                self.verified
                    .as_ref()
                    .is_some_and(|known| known.matches_cursor(cursor))
            })
            .and(self.verified_prefix);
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
                            .release,
                        live_observation: observation_watermark(&store)?,
                        bytes: None,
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
            let input = self.attested_file(&path, file).await?;
            let policy = self.release_policy();
            let progress = Arc::clone(progress);
            let history_path = path.clone();
            replay = self
                .worker
                .run(&path, move || {
                    step(
                        &history_path,
                        history_day::read(input, &day, |release| {
                            let keys = policy.release(
                                &release.envelope,
                                &release.signatures,
                                head_release,
                            )?;
                            replay.advance(release, &keys)?;
                            progress();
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
        if replay.current.envelope() != &envelope
            || (self.key_list.is_some() && replay.current.signatures() != &snapshot_signature)
        {
            return Err("verified history does not reproduce the snapshot envelope".into());
        }
        Ok((replay, tables))
    }

    async fn snapshot(&self, number: u64) -> Result<SnapshotFile, ReplayError> {
        let path = format!("v1/snapshots/{number}");
        let bytes = step(&path, self.response(&path).await?.bytes().await)?;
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
                Ok(file)
            })
            .await
    }

    /// Verify the store head and return the release now held locally.
    pub async fn poll(&mut self, store: &Arc<CatalogStore>) -> Result<u64, String> {
        self.poll_with_progress(store, None, || {})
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
        progress: impl Fn() + Send + Sync + 'static,
    ) -> Result<u64, PollError> {
        let result = self.poll_once(store, signals, progress).await;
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
            Err(PollError::Unproven(reason)) => {
                self.applied_identities = None;
                if let Some(signals) = signals {
                    signals.set_catalog_read_refusal(Some(reason.clone()));
                }
            }
            _ => {}
        }
        result
    }

    async fn poll_once(
        &mut self,
        store: &Arc<CatalogStore>,
        signals: Option<&Arc<Signals>>,
        progress: impl Fn() + Send + Sync + 'static,
    ) -> Result<u64, PollError> {
        let progress: Progress = Arc::new(progress);
        if let Some(error @ PollError::Withdrawn(_)) = &self.recovery {
            return Err(error.clone());
        }
        let trust = TrustLink::new(signals, store);
        if self.key_list.is_some() {
            self.ensure_trust_started(&trust).await?;
        }
        let restart_proof = self.key_list.is_some() && self.applied_identities.is_none();
        let cursor_store = Arc::clone(store);
        let (cursor, skips, recorded) = self
            .worker
            .run("read store cursor", move || {
                let cursor = step("read store cursor", cursor_store.latest_store_release())?;
                let recorded = if restart_proof && cursor.is_some() {
                    applied_proof::load(&cursor_store)
                } else {
                    Vec::new()
                };
                Ok::<_, String>((
                    cursor,
                    step(
                        "read curation skip markers",
                        cursor_store.curation_skip_state(),
                    )?,
                    recorded,
                ))
            })
            .await?;
        let applied = cursor.as_ref().map_or(0, |cursor| cursor.release);
        self.signer_probe = None;
        let mut identities = self
            .applied_identities
            .clone()
            .unwrap_or_else(|| Arc::new(recorded));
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
                let keys = ModelKeys::new(list).map_err(PollError::Trust)?;
                let known = applied_proof::known_signers(&identities, &keys, applied);
                match self.accept_key_list(&keys, &known, applied, &trust).await {
                    // Damage must not stop the download of a list that may
                    // withdraw the catalog. The same list reports it again below.
                    Ok(_) | Err(PollError::Damaged(_)) => (),
                    Err(error) => return Err(error),
                }
            }
        }
        let mut key_list_seq = None;
        if let Some(reader) = &self.key_list {
            let list = reader.fetch(&self.worker).await.map_err(PollError::Trust)?;
            let seq = list.seq();
            key_list_seq = Some(seq);
            // Read before this list is recorded as accepted for the catalog.
            let known_valid = trust.holds_under(seq);
            if self.verified_list.as_ref() != Some(list.document_digest()) || restart_proof {
                let keys = ModelKeys::new(list).map_err(PollError::Trust)?;
                if restart_proof {
                    let known = applied_proof::known_signers(&identities, &keys, applied);
                    if !known_valid && (known.len() as u64) < applied {
                        let store = Arc::clone(store);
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
                    .accept_key_list(&keys, &identities, applied, &trust)
                    .await?;
                if let Err(error) = self.prepare_model_policy(keys, &progress).await {
                    let invalid = matches!(error, ReplayError::Verification(_));
                    let detail = String::from(error);
                    self.withdraw_refused_signer(&trust, seq).await?;
                    if invalid && applied_needs_proof && !known_valid {
                        let reason =
                            format!("applied release {applied}: cutoff proof failed: {detail}");
                        // A later download may still prove the cutoff.
                        self.withdraw(&trust, seq, reason, true, None).await?;
                    }
                    return Err(PollError::Trust(detail));
                }
            } else {
                self.save_judged_key_list(&list).await?;
            }
            if let Some(mismatch) = self
                .model_policy
                .as_ref()
                .and_then(|policy| policy.applied_mismatch(&identities, applied))
            {
                if known_valid {
                    return Err(PollError::Damaged(mismatch));
                }
                self.withdraw(&trust, seq, mismatch.clone(), false, None)
                    .await?;
                return Err(PollError::Withdrawn(mismatch));
            }
            // This precedes the head check, so a refused new release cannot keep
            // a proven catalog withdrawn. After a restart, reads still wait for
            // the proof of the stored rows.
            self.applied_releases_hold(&trust, seq, Arc::clone(&identities), applied)
                .await?;
            if let Some(error) = &self.recovery {
                return Err(error.clone());
            }
        }
        let known_signature = cursor
            .as_ref()
            .and_then(|cursor| self.applied_signature(cursor));
        let require_archive = self.model_policy.as_ref().is_some_and(|policy| {
            known_signature.is_none()
                || known_signature
                    .as_ref()
                    .is_some_and(|signature| policy.release(applied, signature, false).is_err())
                || (self.verified_list.as_ref() != Some(policy.list().document_digest())
                    && !self
                        .verified_prefix
                        .is_some_and(|prefix| policy.matches_prefix(applied, prefix)))
        });
        let applied_head = self
            .apply_head(
                store,
                progress,
                Applied {
                    cursor,
                    skips,
                    known_signature,
                    require_archive,
                    restart_proof: restart_proof && applied > 0,
                    identities,
                },
            )
            .await;
        if let (Err(_), Some(seq)) = (&applied_head, key_list_seq) {
            self.withdraw_refused_signer(&trust, seq).await?;
        }
        let release = applied_head?;
        if let Some(seq) = key_list_seq {
            self.stored_catalog_holds(&trust, seq).await?;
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
            cursor,
            skips,
            known_signature,
            require_archive,
            restart_proof,
            identities,
        } = applied;
        let applied = cursor.as_ref().map_or(0, |cursor| cursor.release);
        let head = self.head().await?;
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
        if applied > head.release.get() {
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
                    policy.release(
                        applied,
                        known_signature.as_ref().expect("warm signed-list cursor"),
                        true,
                    )?;
                    self.verified_list = Some(*policy.list().document_digest());
                }
                self.last_skips = persisted_report;
                return Ok(applied);
            }
        }
        let rules = self.rules;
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
                Ok(replay) => self.suffix(replay, &head, &progress).await,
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
        let (replay, base) = match warm {
            Some(replay) => (replay, None),
            None => {
                let (replay, base) = if let Some(cursor) = cursor.as_ref().filter(|cursor| {
                    self.key_list.is_none()
                        && rebuild.is_none()
                        && cursor.release >= head.latest_snapshot
                }) {
                    let snapshot = self.snapshot(head.latest_snapshot).await?.snapshot;
                    let keys = Arc::clone(&self.keys);
                    let store = Arc::clone(store);
                    let cursor = cursor.clone();
                    let stamp = Arc::clone(&progress);
                    // Releases through the cursor rebuild the state and check
                    // its hashes; only newer releases enter the SQLite spool.
                    let replay = self
                        .worker
                        .run("start snapshot replay", move || {
                            let current = Current::from_snapshot(snapshot, &keys, rules)?;
                            let last_observation = observation_watermark(&store)?;
                            let replay = Replay::new(
                                Some(cursor),
                                current,
                                last_observation,
                                rules,
                                head_release,
                                None,
                            )?;
                            stamp();
                            Ok::<_, String>(replay)
                        })
                        .await?;
                    (replay, None)
                } else {
                    // Reproduce the signed archive to recover release history
                    // before the snapshot, including the first skip on upgrade.
                    self.history(
                        &head,
                        store,
                        cursor,
                        &progress,
                        rebuild.as_ref().map(|plan| plan.first_release),
                        restart_proof,
                    )
                    .await?
                };
                let replay = self
                    .suffix(replay, &head, &progress)
                    .await?
                    .ok_or_else(|| "release beyond the snapshot is missing".to_owned())?;
                (replay, base)
            }
        };
        let store = Arc::clone(store);
        let release = head.release.get();
        // All network and verification work finishes before the store's
        // single-writer lock is taken, so no download waits under it. SQLite
        // then imports the verified spool in one transaction.
        let (retained, skip_warnings, last_skips, signed_prefix, applied_identities) = self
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
                if let Some(proof) = proof_spool {
                    let bytes = proof.bytes.ok_or_else(|| {
                        format!("published archive omits applied release {}", proof.cursor)
                    })?;
                    applied_proof::verify_store(
                        &store,
                        &identities,
                        &replay_identities,
                        proof.cursor,
                        base.take().expect("restart proof has a signed base"),
                        BufReader::new((&mut arrivals).take(bytes)),
                    )?;
                    step(
                        "seek to unapplied releases",
                        arrivals.seek(SeekFrom::Start(bytes)),
                    )?;
                }
                if release > applied || (rebuild.is_some() && !restart_proof) {
                    step(
                        "commit verified store history",
                        store.apply_spooled_store_releases(
                            base,
                            BufReader::new(arrivals),
                            release,
                            if restart_proof { None } else { rebuild },
                        ),
                    )?;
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
                    proof.extend(replay_identities);
                    applied_proof::save(&store, &proof).map_err(|error| {
                        PollError::Unproven(format!("applied release {release}: {error}"))
                    })?;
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
                ))
            })
            .await?;
        self.verified = Some(Arc::new(retained));
        self.verified_prefix = signed_prefix;
        self.applied_identities = applied_identities;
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

    fn applied_signature(&self, cursor: &StoreRelease) -> Option<fusiform_release::Signatures> {
        self.key_list.as_ref()?;
        self.verified
            .as_ref()
            .filter(|known| known.matches_cursor(cursor))
            .map(|known| known.signatures.clone())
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
            ticks.tick().await;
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
            .poll_with_progress(store, Some(signals), move || {
                progress.store_replay_progress(crate::route::now_ms())
            })
            .await
        {
            Ok(release) => {
                signals.set_curation_skipped(self.last_skips.clone());
                if signals.store_applied_release() != Some(release) {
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
                signals.store_head_checked(crate::route::now_ms());
                signals.store_poll_result(None);
                signals.set_catalog_read_refusal(None);
                true
            }
            Err(PollError::Store(error)) => {
                signals.store_poll_result(Some(error));
                false
            }
            Err(
                PollError::Trust(error)
                | PollError::Withdrawn(error)
                | PollError::Damaged(error)
                | PollError::Unproven(error),
            ) => {
                signals.store_trust_poll_failure(error);
                false
            }
        }
    }
}
