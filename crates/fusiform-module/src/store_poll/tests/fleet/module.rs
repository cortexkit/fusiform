//! One computer with a running module: its files, its vault, its clock and the
//! model store it reads.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::Connection;

use super::{
    super::super::{install::Machine, VaultRoute},
    *,
};

/// Answers like the vault: one versioned item, compared before replacement.
#[derive(Default)]
pub(super) struct Vault(Mutex<VaultState>);

#[derive(Default)]
struct VaultState {
    item: Option<(u64, Vec<u8>)>,
    outage: Option<Outage>,
    calls: Vec<String>,
    /// Writes count as writes below this folder of a test.
    folder: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Outage {
    Unreachable,
    Code(&'static str, &'static str),
}

#[async_trait::async_trait]
impl VaultRoute for Vault {
    async fn call(&self, body: Vec<u8>) -> Result<Vec<u8>, String> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let mut state = self.0.lock().unwrap();
        let method = request["method"].as_str().unwrap().to_owned();
        state.calls.push(method.clone());
        let write = state
            .folder
            .as_ref()
            .filter(|_| method.ends_with("put"))
            .map(|folder| folder.join("vault"));
        if let Some(write) = &write {
            crate::files::point(write, "put").map_err(|error| error.to_string())?;
        }
        let refuse = |code: &str, class: &str| json!({"error": {"code": code, "class": class}});
        let params = request["params"].as_object().unwrap();
        assert_eq!(params["name"], "applied-catalog");
        assert!(!params.contains_key("protected"));
        let result = match (state.outage, method.as_str()) {
            (Some(Outage::Unreachable), _) => return Err("starting".into()),
            (Some(Outage::Code(code, class)), _) => refuse(code, class),
            (None, "module_secret.get") => match &state.item {
                Some((version, value)) => json!({"name": "applied-catalog", "version": version,
                    "value": STANDARD.encode(value), "protected": false}),
                None => refuse("not_found", "permanent"),
            },
            (None, "module_secret.put") => {
                let current = state.item.as_ref().map(|(version, _)| *version);
                let expected = params.get("expected_version").map(|v| v.as_u64().unwrap());
                if expected.is_some() && expected != current {
                    refuse("module_secret_version_conflict", "permanent")
                } else {
                    let value = STANDARD.decode(params["value"].as_str().unwrap()).unwrap();
                    assert!(value.len() < 8192, "the record must stay small");
                    let version = current.unwrap_or(0) + 1;
                    state.item = Some((version, value));
                    json!({"name": "applied-catalog", "version": version,
                        "created": current.is_none()})
                }
            }
            (None, method) => panic!("unexpected call {method}"),
        };
        if let Some(write) = &write {
            crate::files::answered(write).map_err(|error| error.to_string())?;
        }
        Ok(json!({ "result": result }).to_string().into_bytes())
    }
}

impl Vault {
    pub(super) fn record(&self) -> Value {
        let state = self.0.lock().unwrap();
        serde_json::from_slice(&state.item.as_ref().expect("a stored record").1).unwrap()
    }

    /// The entry of the stored rows.
    pub(super) fn entry(&self) -> Value {
        entry(&self.record()).clone()
    }

    pub(super) fn release(&self) -> u64 {
        let last = &self.entry()["chain"]["last"]["envelope"]["release"];
        last.as_u64().unwrap()
    }

    pub(super) fn change(&self, change: impl FnOnce(&mut Value)) {
        let mut record = self.record();
        change(&mut record);
        self.set(Some(record.to_string().into_bytes()));
    }

    pub(super) fn bytes(&self) -> Option<Vec<u8>> {
        let state = self.0.lock().unwrap();
        state.item.as_ref().map(|(_, bytes)| bytes.clone())
    }

    /// Another program, or a restored vault, holds this now.
    pub(super) fn set(&self, bytes: Option<Vec<u8>>) {
        let mut state = self.0.lock().unwrap();
        let version = state.item.as_ref().map_or(0, |(version, _)| *version);
        state.item = bytes.map(|bytes| (version + 7, bytes));
    }

    pub(super) fn outage(&self, outage: Option<Outage>) {
        self.0.lock().unwrap().outage = outage;
    }

    pub(super) fn watch(&self, folder: &Path) {
        self.0.lock().unwrap().folder = Some(folder.to_owned());
    }

    pub(super) fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap().calls)
    }
}

pub(super) type Vaults = Mutex<BTreeMap<PathBuf, Arc<Vault>>>;

/// A clock and a disk size that the test sets.
#[derive(Clone)]
pub(super) struct TestMachine {
    now: Arc<Mutex<std::time::Instant>>,
    free: Arc<AtomicU64>,
}

impl Default for TestMachine {
    fn default() -> Self {
        Self {
            now: Arc::new(Mutex::new(std::time::Instant::now())),
            free: Arc::new(u64::MAX.into()),
        }
    }
}

impl TestMachine {
    fn install(&self, poller: &mut StorePoller) {
        let (clock, disk) = (self.now.clone(), self.free.clone());
        poller.machine = Machine {
            now: Arc::new(move || *clock.lock().unwrap()),
            free_space: Arc::new(move |_| Some(disk.load(Ordering::Relaxed))),
        };
    }

    pub(super) fn pass(&self, minutes: u64) {
        *self.now.lock().unwrap() += Duration::from_secs(minutes * 60);
    }

    pub(super) fn set_free(&self, bytes: u64) {
        self.free.store(bytes, Ordering::Relaxed);
    }
}

/// What a data read must return.
#[derive(Clone, Copy, Debug)]
pub(super) enum Reads {
    Served,
    Withdrawn,
    Unavailable,
}

pub(super) struct Module {
    pub(super) fixture: Fixture,
    pub(super) dir: tempfile::TempDir,
    pub(super) store: Arc<CatalogStore>,
    pub(super) poller: StorePoller,
    pub(super) signals: Arc<Signals>,
    pub(super) vault: Arc<Vault>,
    pub(super) machine: TestMachine,
}

impl Module {
    /// A module that installed the fixture's releases under list 1.
    pub(super) async fn new(fixture: Fixture) -> Self {
        fixture.list(1, false, None);
        let mut module = Self::start(fixture, folder());
        assert!(module.tick().await, "{}", module.issue());
        let trust = module.assert(Verified, false, Reads::Served).await;
        assert_eq!(trust.key_list_seq, 1);
        assert_eq!(module.installations(), 1);
        module.events();
        module.requested();
        module.vault.take_calls();
        module
    }

    pub(super) fn start(fixture: Fixture, dir: tempfile::TempDir) -> Self {
        let store = fixture.store(&dir);
        let (mut poller, signals) = fixture.start(&store);
        let machine = TestMachine::default();
        machine.install(&mut poller);
        Self {
            vault: fixture.vault(&store),
            fixture,
            dir,
            store,
            poller,
            signals,
            machine,
        }
    }

    /// Stop the module, change the files it left, and start it again.
    pub(super) fn restart(self, while_stopped: impl FnOnce(&Path)) -> Self {
        let Stopped { fixture, dir } = self.stopped();
        while_stopped(dir.path());
        Self::start(fixture, dir)
    }

    fn stopped(self) -> Stopped {
        let Self {
            fixture,
            dir,
            store,
            poller,
            signals,
            ..
        } = self;
        drop((poller, signals));
        // A count of the models can still read the store.
        let started = std::time::Instant::now();
        while Arc::strong_count(&store) > 1 && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(store);
        fixture.requests.lock().unwrap().clear();
        Stopped { fixture, dir }
    }

    pub(super) async fn tick(&mut self) -> bool {
        self.poller.poll_tick(&self.store, &self.signals).await
    }

    /// The first half of a round of the module: the quick way, if it is allowed. A
    /// [`Self::tick`] after it is a poll of a later round.
    pub(super) async fn quick(&mut self) -> bool {
        let (store, signals) = (&self.store, &self.signals);
        let served = self.poller.serve_current_first(store, signals).await;
        self.poller.end_round();
        served
    }

    /// Both halves, as the running module does them.
    pub(super) async fn round(&mut self) -> [bool; 2] {
        let (store, signals) = (&self.store, &self.signals);
        let quick = self.poller.serve_current_first(store, signals).await;
        [quick, self.poller.poll_tick(store, signals).await]
    }

    pub(super) fn installations(&self) -> usize {
        self.poller.fleet.as_ref().unwrap().installations
    }

    pub(super) fn set_update_limit(&mut self, limit: usize) {
        self.poller.fleet.as_mut().unwrap().update_limit = limit;
    }

    /// From here on, nothing answers but this computer and its vault. Returns what
    /// the store served.
    pub(super) fn go_offline(&self) -> BTreeMap<String, Response> {
        std::mem::take(&mut self.fixture.replies.lock().unwrap())
    }

    pub(super) fn go_online(&self, replies: BTreeMap<String, Response>) {
        *self.fixture.replies.lock().unwrap() = replies;
    }

    /// The store does not have this file any more.
    pub(super) fn take(&self, path: &str) -> Vec<u8> {
        let mut replies = self.fixture.replies.lock().unwrap();
        replies.remove(path).unwrap().body
    }

    pub(super) fn requested(&self) -> Vec<String> {
        let requests = std::mem::take(&mut *self.fixture.requests.lock().unwrap());
        requests.into_iter().map(|(path, _)| path).collect()
    }

    pub(super) fn issue(&self) -> String {
        let issue = self.signals.store_poll_issue();
        issue.map(|issue| issue.0.to_string()).unwrap_or_default()
    }

    pub(super) fn fault(&self) -> Option<Arc<String>> {
        self.signals.catalog_fault()
    }

    pub(super) fn cursor(&self) -> u64 {
        cursor(&self.store)
    }

    pub(super) fn names(&self) -> Vec<String> {
        names(&self.store)
    }

    /// The transitions that were announced since the last call.
    pub(super) fn events(&self) -> Vec<CatalogTrustState> {
        let mut states = Vec::new();
        while let Some(event) = self.signals.catalog_trust.next_event() {
            states.push(event.state);
            self.signals.catalog_trust.event_published();
        }
        // The check that runs each minute saves what was announced.
        self.signals.catalog_trust.recheck_for_tests(&self.store);
        states
    }

    pub(super) fn trust_file(&self) -> PathBuf {
        self.dir.path().join(TRUST)
    }

    pub(super) fn public(&self) -> CatalogTrust {
        fusiform_protocol::read_catalog_trust(&self.trust_file())
            .unwrap_or_else(|error| panic!("{error}: {}", self.issue()))
    }

    pub(super) fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.dir.path().join(STATE)).unwrap()).unwrap()
    }

    pub(super) fn saved_seq(&self) -> u64 {
        self.state()["keys"]["list_seq"].as_u64().unwrap()
    }

    /// The trust file, `catalog.status` and a data read have to agree.
    pub(super) async fn assert(
        &self,
        state: CatalogTrustState,
        proof_pending: bool,
        reads: Reads,
    ) -> CatalogTrust {
        let trust = self.public();
        assert_eq!(trust.state, state, "{trust:?}, {}", self.issue());
        let status = self.status().await.expect("a trust state");
        assert_eq!(
            (&status.trust, status.proof_pending),
            (&trust, proof_pending)
        );
        self.assert_reads(reads).await;
        trust
    }

    pub(super) async fn status(&self) -> Option<CatalogTrustStatus> {
        let status = request(&self.store, &self.signals, br#"{"name":"catalog.status"}"#).await;
        let HandlerOutcome::Response(bytes) = status else {
            return None;
        };
        let status: fusiform_protocol::StatusResponse = serde_json::from_slice(&bytes).unwrap();
        status.trust
    }

    pub(super) async fn read(&self) -> HandlerOutcome {
        request(&self.store, &self.signals, READ).await
    }

    pub(super) async fn assert_reads(&self, reads: Reads) {
        let trust = self.signals.catalog_trust.snapshot();
        match (reads, self.read().await) {
            (Reads::Served, HandlerOutcome::Response(bytes)) => {
                let reply: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(reply["trust_id"], trust.unwrap().trust.id);
            }
            (Reads::Withdrawn, HandlerOutcome::ErrorWithDetail { code, detail, .. }) => {
                assert_eq!(code, CODE_CATALOG_WITHDRAWN);
                let trust = serde_json::to_value(trust.unwrap().trust).unwrap();
                assert_eq!(detail["trust"], trust);
            }
            (Reads::Unavailable, HandlerOutcome::ErrorWithDetail { code, .. }) => {
                assert_eq!(code, "unavailable");
            }
            (_, read) => panic!("not {reads:?}, but {read:?}, {}", self.issue()),
        }
    }

    /// Before the first poll, nothing is proven.
    pub(super) async fn assert_reads_wait(&self, at: &str) {
        let read = self.read().await;
        assert!(
            !matches!(read, HandlerOutcome::Response(_)),
            "{at}: {read:?}"
        );
    }

    /// Reads wait, and say why. The trust file is what it was.
    pub(super) async fn assert_unavailable(&self, reason: &str) {
        assert_refused(&self.store, &self.signals, b"", reason).await;
    }

    pub(super) async fn assert_served(&self, release: u64) {
        assert_eq!(self.cursor(), release, "{}", self.issue());
        self.assert(Verified, false, Reads::Served).await;
    }

    /// Everything that a fresh computer would have.
    pub(super) async fn assert_like_a_fresh_one(&self, at: &str) {
        let dir = folder();
        let store = self.fixture.store(&dir);
        let (mut poller, signals) = self.fixture.start(&store);
        assert!(
            poller.poll_tick(&store, &signals).await,
            "{at}: a fresh one: {:?}",
            signals.store_poll_issue()
        );
        assert_same_record(
            &self.vault.record(),
            &self.fixture.vault(&store).record(),
            at,
        );
    }
}

/// Both computers have proven the same rows of the same releases.
pub(super) fn assert_same_record(here: &Value, there: &Value, at: &str) {
    for field in ["list_seq", "list_sha256"] {
        assert_eq!(here[field], there[field], "{at}: {field}");
    }
    for field in ["/fingerprint", "/rows", "/chain/documents", "/chain/last"] {
        let [here, there] = [here, there].map(|record| entry(record).pointer(field));
        assert_eq!(here, there, "{at}: {field}");
    }
}

/// What the record says about the newest rows.
fn entry(record: &Value) -> &Value {
    let next = &record["next"];
    if next.is_null() {
        &record["applied"]
    } else {
        next
    }
}

/// A folder for one computer. Simulated stops drop and reopen handles inside one
/// OS, so flushes are skipped here (and tmpfs on Linux holds the files).
pub(super) fn folder() -> tempfile::TempDir {
    super::super::folder()
}

struct Stopped {
    fixture: Fixture,
    dir: tempfile::TempDir,
}

pub(super) const READ: &[u8] =
    br#"{"name":"catalog.get","arguments":{"provider_id":"zeta","model_id":"mini"}}"#;
pub(super) const TRUST: &str = "catalog-trust.json";
pub(super) const STATE: &str = "catalog-state.json";
pub(super) const STORE: &str = "store.db";

pub(super) fn cursor(store: &CatalogStore) -> u64 {
    store.latest_store_release().unwrap().unwrap().release
}

pub(super) fn execute(store: &Path, sql: &str) {
    Connection::open(store).unwrap().execute_batch(sql).unwrap();
}

pub(super) fn number(store: &Path, sql: &str) -> i64 {
    let db = Connection::open(store).unwrap();
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

pub(super) fn names(store: &CatalogStore) -> Vec<String> {
    let db = Connection::open(store.path()).unwrap();
    let sql = "SELECT value_json FROM era WHERE fact_key = 'model.name' ORDER BY id";
    let mut query = db.prepare(sql).unwrap();
    let rows = query.query_map([], |row| row.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

/// Change a row that the fixture's history base contains.
pub(super) fn change_price(dir: &Path) {
    let sql = "UPDATE plan_price_era SET minor_units = 1 WHERE id = 1";
    execute(&dir.join(STORE), sql);
}

pub(super) fn price(module: &Module) -> i64 {
    let sql = "SELECT minor_units FROM plan_price_era WHERE id = 1";
    number(module.store.path(), sql)
}
