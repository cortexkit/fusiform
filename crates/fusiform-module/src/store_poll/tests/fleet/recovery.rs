//! The recorded replies of the real publisher before, during and after the theft
//! of its signing key. Every computer ends with the catalog of a fresh one.

use std::collections::BTreeMap;

use super::{
    daemon::Daemon,
    restart::Vault,
    trust::{drain_events, on_disk},
    *,
};
use CatalogTrustState::{Verified as Trusted, Withdrawn};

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
        .into_poller(store.path())
        .unwrap();
    poller.use_vault_with_patience(vault.clone(), std::time::Duration::ZERO);
    let signals = start_signals(url, &store, &poller);
    (store, poller, signals)
}

impl Computer {
    fn new(stage: usize) -> Self {
        let recording = Recording::load();
        let (url, replies, requests) = http();
        let dir = tempfile::tempdir().unwrap();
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

    /// Take on the releases up to a snapshot. The recording has no older head.
    async fn apply_through(&mut self, snapshot: u64) {
        let progress: Progress = Arc::new(|_| {});
        let trust = TrustLink::new(Some(&self.signals), &self.store);
        let poller = &self.poller;
        poller
            .ensure_trust_started(&trust, &progress)
            .await
            .unwrap();
        let stored = self.poller.read_stored(&self.store).await.unwrap();
        let reader = self.poller.key_list.as_ref().unwrap();
        let list = reader.fetch(&self.poller.worker, &progress).await.unwrap();
        self.poller
            .settle_key_list(list, &stored, &trust, &progress)
            .await
            .unwrap();
        let release = self
            .poller
            .check_and_apply(Target::Approved { snapshot }, &stored, &trust, &progress)
            .await
            .unwrap();
        assert_eq!(release, snapshot);
        adopt_release(&self.store, &self.signals, release).await;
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

    fn archive(&self) -> Archive {
        Archive::beside(self.store.path())
    }

    /// The history file that the thief published last.
    fn stolen_day(&self) -> String {
        let day = "v1/history/days/2036-11-21.json";
        let stolen = &self.recording.stages[1].1[&format!("/{day}")];
        Archive::history_name(day, sha256(stolen))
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

        // Nothing the thief published is left among the local files either.
        let archive = self.archive();
        for release in 5..=10 {
            for path in [
                format!("v1/releases/{release}"),
                format!("v1/snapshots/{release}"),
            ] {
                assert!(archive.read(&path).is_none(), "{path}");
            }
        }
        assert!(!archive.has(&self.stolen_day()));

        // With the vault record and then without it, offline and then online.
        let mut computer = self;
        for recorded in [true, false] {
            assert_eq!(computer.vault.record()["floor"]["release"], 12);
            computer = computer.restart(recorded);
            computer.unreachable();
            assert!(!computer.tick().await);
            computer.assert_same(&expected).await;
            assert_eq!(computer.requested(), [LIST], "recorded: {recorded}");
            computer.serve(2);
            assert!(computer.tick().await);
            computer.assert_same(&expected).await;
            let health = crate::health::report(&computer.signals, crate::route::now_ms());
            assert_eq!(health.status, HealthStatus::Ok, "{:?}", health.detail);
        }
    }

    async fn assert_same(&self, expected: &(Vec<Value>, BTreeMap<&'static str, Vec<String>>)) {
        assert_eq!(self.applied(), self.expected(2));
        assert_eq!(on_disk(&self.store).state, Trusted);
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
        drain_events(&computer.signals);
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
    let id = on_disk(&computer.store).id;
    assert!(computer.archive().has(&computer.stolen_day()));
    drain_events(&computer.signals);
    computer.serve(2);
    assert!(
        computer.tick().await,
        "{:?}",
        computer.signals.store_poll_issue()
    );
    assert_eq!(drain_events(&computer.signals), [Withdrawn, Trusted]);
    assert_ne!(on_disk(&computer.store).id, id);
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
    drain_events(&computer.signals);
    assert!(!computer.tick().await);
    assert_eq!(drain_events(&computer.signals)[0], Withdrawn);
    // Its own copy of the approved history is enough to serve again.
    assert_eq!(computer.applied().0, 4);
    assert_eq!(on_disk(&computer.store).state, Trusted);
    assert_eq!(computer.vault.record()["floor"]["release"], 4);
    computer.serve(2);
    assert!(
        computer.tick().await,
        "{:?}",
        computer.signals.store_poll_issue()
    );
    computer.assert_recovered().await;
}
