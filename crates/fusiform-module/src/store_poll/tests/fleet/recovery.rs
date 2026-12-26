//! The recorded replies of the real publisher before, during and after the theft
//! of its signing key. Every computer ends with the catalog of a fresh one.

use std::collections::BTreeMap;

use super::{daemon::Daemon, module::Vault, *};

const STAGES: [&str; 3] = ["1-before", "2-thief", "3-after"];

type Files = BTreeMap<String, Vec<u8>>;

struct Recording {
    stages: [(Value, Files); 3],
}

fn read_files(dir: &std::path::Path, path: &str, files: &mut Files) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = format!("{path}/{}", entry.file_name().to_str().unwrap());
        if entry.file_type().unwrap().is_dir() {
            read_files(&entry.path(), &path, files);
        } else {
            files.insert(path, std::fs::read(entry.path()).unwrap());
        }
    }
}

impl Recording {
    fn load() -> Self {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/store_poll/fixtures/models-recovery-v1");
        Self {
            stages: STAGES.map(|stage| {
                let mut files = Files::new();
                read_files(&dir.join(stage), "", &mut files);
                let expected = files.remove("/expected.json").unwrap();
                (serde_json::from_slice(&expected).unwrap(), files)
            }),
        }
    }
}

/// The recorded store at one stage, and one computer that reads it.
struct Computer {
    recording: Recording,
    url: Url,
    replies: Replies,
    requests: Requests,
    dir: tempfile::TempDir,
    vault: Arc<Vault>,
    store: Arc<CatalogStore>,
    poller: StorePoller,
    signals: Arc<Signals>,
}

fn open(
    recording: &Recording,
    url: &Url,
    dir: &tempfile::TempDir,
    vault: &Arc<Vault>,
) -> (Arc<CatalogStore>, StorePoller, Arc<Signals>) {
    let store = poll_store(&descriptor(dir, "store.db"));
    let root = &recording.stages[0].0["root"];
    let public: [u8; 32] = hex::decode(root["public_key"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let root = TrustRoot {
        key_id: root["key_id"].as_str().unwrap().into(),
        public_key: fusiform_release::VerifyingKey::from_bytes(&public).unwrap(),
    };
    let mut poller = Source::with_trust_root(url.to_string(), root, None)
        .into_poller()
        .unwrap();
    poller.use_vault(vault.clone());
    let signals = start_signals(url, &store, &mut poller);
    (store, poller, signals)
}

impl Computer {
    fn new(stage: usize) -> Self {
        let recording = Recording::load();
        let (url, replies, requests) = http();
        let dir = super::super::folder();
        let vault = Arc::new(Vault::default());
        let (store, poller, signals) = open(&recording, &url, &dir, &vault);
        let computer = Self {
            recording,
            url,
            replies,
            requests,
            dir,
            vault,
            store,
            poller,
            signals,
        };
        computer.serve(stage);
        computer
    }

    fn serve(&self, stage: usize) {
        self.replies.lock().unwrap().clear();
        for (path, body) in &self.recording.stages[stage].1 {
            if path == LIST {
                serve_list(&self.replies, body);
                continue;
            }
            let reply = Response {
                status: 200,
                headers: String::new(),
                body: body.clone(),
            };
            self.replies.lock().unwrap().insert(path.clone(), reply);
        }
    }

    fn unreachable(&self) {
        self.replies.lock().unwrap().clear();
    }

    async fn tick(&mut self) -> bool {
        self.poller.poll_tick(&self.store, &self.signals).await
    }

    /// Install the releases up to a snapshot. The recording has no older head.
    async fn apply_through(&mut self, number: u64) {
        let head = self.replies.lock().unwrap().remove("/v1/head").unwrap();
        assert!(!self.tick().await, "this reads the key list");
        let snapshot = &self.recording.stages[0].1[&format!("/v1/snapshots/{number}")];
        let snapshot: Snapshot = serde_json::from_slice(snapshot).unwrap();
        let old = HeadBody {
            release: NonZeroU64::new(number).unwrap(),
            latest_snapshot: number,
            state_hash: snapshot.envelope.state_hash,
            published_at_ms: snapshot.envelope.published_at_ms,
        };
        let progress: Progress = Arc::new(|_| {});
        let installed = self.poller.install(&self.store, &old, "", &progress);
        let installed = installed.await;
        assert_eq!(installed.unwrap(), number);
        adopt_release(&self.store, &self.signals, number, false).await;
        self.replies.lock().unwrap().insert("/v1/head".into(), head);
    }

    /// Stop, and start again with or without the record in the vault.
    fn restart(self, recorded: bool) -> Self {
        let Self {
            recording,
            url,
            replies,
            requests,
            dir,
            mut vault,
            store,
            poller,
            signals,
        } = self;
        drop((store, poller, signals));
        if !recorded {
            vault = Arc::default();
        }
        requests.lock().unwrap().clear();
        let (store, poller, signals) = open(&recording, &url, &dir, &vault);
        Self {
            recording,
            url,
            replies,
            requests,
            dir,
            vault,
            store,
            poller,
            signals,
        }
    }

    fn requested(&self) -> Vec<String> {
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        requests.into_iter().map(|(path, _)| path).collect()
    }

    fn trust(&self) -> CatalogTrust {
        let file = self.dir.path().join(module::TRUST);
        fusiform_protocol::read_catalog_trust(&file).unwrap()
    }

    fn events(&self) -> Vec<CatalogTrustState> {
        let mut states = Vec::new();
        while let Some(event) = self.signals.catalog_trust.next_event() {
            states.push(event.state);
            self.signals.catalog_trust.event_published();
        }
        states
    }

    fn applied(&self) -> (u64, String) {
        let cursor = self.store.latest_store_release().unwrap().unwrap();
        (cursor.release, cursor.state_hash)
    }

    fn expected(&self, stage: usize) -> (u64, String) {
        let head = &self.recording.stages[stage].0["head"];
        let hash = head["state_hash"].as_str().unwrap().to_owned();
        (head["release"].as_u64().unwrap(), hash)
    }

    async fn read(&self, name: &str, at_ms: i64) -> Result<Value, String> {
        let body = json!({"name": name, "arguments": {"at_ms": at_ms}}).to_string();
        let answer = request(&self.store, &self.signals, body.as_bytes()).await;
        let HandlerOutcome::Response(bytes) = answer else {
            return Err(format!("{answer:?}"));
        };
        let mut reply: Value = serde_json::from_slice(&bytes).unwrap();
        // These two belong to this computer, not to the catalog.
        for own in ["trust_id", "catalog_version"] {
            reply.as_object_mut().unwrap().remove(own);
        }
        Ok(reply)
    }

    /// Everything a request can see: the replies now, before and long after the
    /// theft, and the stored rows behind them.
    async fn content(&self) -> (Vec<Value>, BTreeMap<&'static str, Vec<String>>) {
        let mut replies = Vec::new();
        let now = |stage: usize| self.recording.stages[stage].0["now_ms"].as_i64().unwrap();
        for at in [now(0), now(2), now(1)] {
            for name in ["catalog.get", "plan.prices"] {
                replies.push(self.read(name, at).await.unwrap());
            }
        }
        let db = rusqlite::Connection::open(self.store.path()).unwrap();
        let mut tables = BTreeMap::new();
        for table in fusiform_store::signed_tables() {
            let mut query = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let names: Vec<String> = query.column_names().map(Into::into).collect();
            let rows = query
                .query_map([], |row| {
                    let mut text = String::new();
                    for (column, name) in names.iter().enumerate() {
                        // When this computer applied a release is its own.
                        if name != "applied_at_ms" {
                            text += &format!("{name}={:?} ", row.get_ref(column)?);
                        }
                    }
                    Ok(text)
                })
                .unwrap();
            tables.insert(table, rows.collect::<Result<_, _>>().unwrap());
        }
        (replies, tables)
    }

    /// After the recovery, this computer holds exactly the catalog of a fresh one,
    /// also after a restart without a network.
    async fn assert_recovered(self) {
        let mut fresh = Self::new(2);
        assert!(
            fresh.tick().await,
            "fresh: {:?}",
            fresh.signals.store_poll_issue()
        );
        assert_eq!(fresh.applied(), fresh.expected(2));
        let expected = fresh.content().await;
        self.assert_same(&expected).await;

        // With the vault record, offline and then online.
        assert_eq!(self.vault.release(), 12);
        let mut computer = self.restart(true);
        computer.unreachable();
        assert!(!computer.tick().await);
        computer.assert_same(&expected).await;
        assert_eq!(computer.requested(), [LIST]);
        computer.serve(2);
        assert!(computer.tick().await);
        computer.assert_same(&expected).await;

        // Without it, the computer waits for the network.
        computer = computer.restart(false);
        computer.unreachable();
        assert!(!computer.tick().await);
        assert!(computer.read("catalog.get", 0).await.is_err());
        computer.serve(2);
        assert!(computer.tick().await);
        computer.assert_same(&expected).await;
        // The recording is from the future, which is the only thing to complain about.
        let health = crate::health::report(&computer.signals, crate::route::now_ms());
        let detail = health.detail.unwrap();
        assert!(detail.starts_with("this computer's clock"), "{detail}");
    }

    async fn assert_same(&self, expected: &(Vec<Value>, BTreeMap<&'static str, Vec<String>>)) {
        assert_eq!(self.applied(), self.expected(2));
        assert_eq!(self.trust().state, Verified);
        assert_eq!(self.signals.catalog_fault(), None);
        let (replies, tables) = self.content().await;
        for (table, rows) in &expected.1 {
            assert_eq!(&tables[table], rows, "{table}");
        }
        assert_eq!(replies, expected.0);
    }
}

#[tokio::test]
async fn fleet_recovery_takes_a_computer_at_or_behind_the_cutoff_over_the_gap() {
    for release in [2, 4] {
        let mut computer = Computer::new(0);
        computer.apply_through(release).await;
        computer.events();
        computer.serve(2);
        assert!(
            computer.tick().await,
            "{:?}",
            computer.signals.store_poll_issue()
        );
        computer.assert_recovered().await;
    }
}

#[tokio::test]
async fn fleet_recovery_drops_everything_the_thief_published() {
    let mut computer = Computer::new(1);
    assert!(
        computer.tick().await,
        "{:?}",
        computer.signals.store_poll_issue()
    );
    assert_eq!(computer.applied(), computer.expected(1));
    let stolen = computer.content().await;
    let id = computer.trust().id;
    computer.events();
    computer.serve(2);
    assert!(
        computer.tick().await,
        "{:?}",
        computer.signals.store_poll_issue()
    );
    assert_eq!(computer.events(), [Withdrawn, Verified]);
    assert_ne!(computer.trust().id, id);
    assert_ne!(computer.content().await, stolen);
    computer.assert_recovered().await;
}

#[tokio::test]
async fn fleet_recovery_starts_with_the_daemons_list_while_the_store_is_away() {
    let mut computer = Computer::new(0);
    assert!(
        computer.tick().await,
        "{:?}",
        computer.signals.store_poll_issue()
    );
    assert_eq!(computer.applied(), computer.expected(0));
    computer.unreachable();
    let daemon = Daemon::new();
    daemon.offer(&computer.recording.stages[2].1[LIST]);
    computer.poller.use_daemon_lists(daemon);
    computer.events();
    assert!(!computer.tick().await);
    assert_eq!(computer.events(), [Withdrawn]);
    assert_eq!(computer.trust().state, Withdrawn);
    assert!(computer.read("catalog.get", 0).await.is_err());
    computer.serve(2);
    assert!(
        computer.tick().await,
        "{:?}",
        computer.signals.store_poll_issue()
    );
    computer.assert_recovered().await;
}
