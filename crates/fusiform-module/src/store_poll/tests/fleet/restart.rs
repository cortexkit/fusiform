//! What a restarted module needs to show that the stored catalog is the one it
//! proved: its record in the vault, or the local copies of the signed files.

use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use fusiform_store::STORAGE_VERSION;

use super::{
    super::super::{Archive, VaultFailure, VaultRoute},
    *,
};

mod interrupted;
mod rebuild;
mod restored;

/// Answers like the vault: one versioned item, compared before replacement.
#[derive(Default)]
pub(super) struct Vault(Mutex<VaultState>);

#[derive(Default)]
struct VaultState {
    item: Option<(u64, Vec<u8>)>,
    /// A code to answer instead, or a failure to reach the vault at all.
    outage: Option<Outage>,
    calls: Vec<String>,
    /// Writes count as writes below this folder of a test.
    folder: Option<std::path::PathBuf>,
}

#[derive(Clone, Copy)]
enum Outage {
    Unreachable,
    Refused,
    Code(&'static str, &'static str),
}

#[async_trait::async_trait]
impl VaultRoute for Vault {
    async fn call(&self, body: Vec<u8>) -> Result<Vec<u8>, VaultFailure> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let mut state = self.0.lock().unwrap();
        let method = request["method"].as_str().unwrap().to_owned();
        state.calls.push(method.clone());
        if let Some(folder) = state.folder.as_ref().filter(|_| method.ends_with("put")) {
            crate::files::point(&folder.join("vault"), "put")
                .map_err(|error| VaultFailure::Unreachable(error.to_string()))?;
        }
        let refuse = |code: &str, class: &str| json!({"error": {"code": code, "class": class}});
        let params = request["params"].as_object().unwrap();
        assert_eq!(params["name"], "applied-catalog");
        assert!(!params.contains_key("protected"));
        let result = match (state.outage, method.as_str()) {
            (Some(Outage::Unreachable), _) => {
                return Err(VaultFailure::Unreachable("starting".into()))
            }
            (Some(Outage::Refused), _) => {
                return Err(VaultFailure::Refused("unknown_module".into()))
            }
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
                    assert!(value.len() < 1024, "the record must stay small");
                    let version = current.unwrap_or(0) + 1;
                    state.item = Some((version, value));
                    json!({"name": "applied-catalog", "version": version,
                        "created": current.is_none()})
                }
            }
            (None, method) => panic!("unexpected call {method}"),
        };
        Ok(json!({ "result": result }).to_string().into_bytes())
    }
}

impl Vault {
    pub(super) fn record(&self) -> Value {
        let state = self.0.lock().unwrap();
        serde_json::from_slice(&state.item.as_ref().expect("a stored record").1).unwrap()
    }

    fn change(&self, change: impl FnOnce(&mut Value)) {
        let mut record = self.record();
        change(&mut record);
        let mut state = self.0.lock().unwrap();
        state.item.as_mut().unwrap().1 = record.to_string().into_bytes();
    }

    fn outage(&self, outage: Option<Outage>) {
        self.0.lock().unwrap().outage = outage;
    }

    fn watch(&self, folder: &std::path::Path) {
        self.0.lock().unwrap().folder = Some(folder.to_owned());
    }

    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap().calls)
    }
}

struct Module {
    fixture: Fixture,
    dir: tempfile::TempDir,
    vault: Arc<Vault>,
    store: Arc<CatalogStore>,
    poller: StorePoller,
    signals: Arc<Signals>,
}

impl Module {
    /// A module that proved release 2 under list 1 and recorded it.
    async fn new() -> Self {
        let fixture = Fixture::new(KID, KID).with_base_plan_price();
        fixture.list(1, false, None);
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(Vault::default());
        let mut module = Self::start(fixture, dir, vault);
        assert!(module.tick().await);
        module.assert_serves().await;
        assert_eq!(module.vault.record()["floor"]["release"], 2);
        module.vault.take_calls();
        module
    }

    fn start(fixture: Fixture, dir: tempfile::TempDir, vault: Arc<Vault>) -> Self {
        let store = fixture.store(&dir);
        let (mut poller, signals) = fixture.start(&store);
        let route: Arc<dyn VaultRoute> = vault.clone();
        poller.use_vault_with_patience(route, Duration::from_millis(600));
        Self {
            fixture,
            dir,
            vault,
            store,
            poller,
            signals,
        }
    }

    /// Stop, change what is on this computer, and start again.
    fn restart(self, while_stopped: impl FnOnce(&CatalogStore)) -> Self {
        let Self {
            fixture,
            dir,
            vault,
            store,
            poller,
            signals,
        } = self;
        drop((poller, signals));
        while_stopped(&store);
        drop(store);
        fixture.requests.lock().unwrap().clear();
        Self::start(fixture, dir, vault)
    }

    /// From here on, nothing answers but this computer.
    fn go_offline(&self) {
        self.fixture.replies.lock().unwrap().clear();
    }

    async fn tick(&mut self) -> bool {
        self.poller.poll_tick(&self.store, &self.signals).await
    }

    async fn assert_serves(&self) {
        assert_catalog_serves(&self.store, &self.signals).await;
    }

    async fn assert_unavailable(&self, reason: &str) {
        assert_refused(&self.store, &self.signals, b"", reason).await;
    }

    fn fault(&self) -> Option<Arc<String>> {
        self.signals.catalog_fault()
    }

    fn requested(&self) -> Vec<String> {
        let requests = self.fixture.requests.lock().unwrap();
        requests.iter().map(|(path, _)| path.clone()).collect()
    }
}

fn change_price(store: &CatalogStore) {
    let db = rusqlite::Connection::open(store.path()).unwrap();
    let changed = db.execute("UPDATE plan_price_era SET minor_units = 1 WHERE id = 1", []);
    assert_eq!(changed.unwrap(), 1);
}

#[tokio::test]
async fn fleet_restart_serves_from_a_matching_record_without_any_signed_file() {
    let module = Module::new().await;
    module.go_offline();
    let mut module = module.restart(forget_local_files);
    module.assert_unavailable("waiting for proof").await;
    // The poll itself fails without a network. The stored catalog is served.
    assert!(!module.tick().await);
    module.assert_serves().await;
    assert_eq!(module.requested(), [LIST]);
    assert_eq!(module.vault.take_calls(), ["module_secret.get"]);
    assert!(module.fault().is_none());
}

#[tokio::test]
async fn fleet_restart_without_a_vault_checks_the_local_files_without_a_network() {
    for outage in [
        Outage::Unreachable,
        Outage::Refused,
        Outage::Code("vault_locked", "transient"),
    ] {
        let module = Module::new().await;
        module.go_offline();
        module.vault.outage(Some(outage));
        let mut module = module.restart(|_| {});
        let started = std::time::Instant::now();
        assert!(!module.tick().await);
        module.assert_serves().await;
        assert_eq!(module.requested(), [LIST]);
        assert!(module.fault().is_none());
        let waited = started.elapsed() >= Duration::from_millis(600);
        let retries = module.vault.take_calls();
        if matches!(outage, Outage::Refused) {
            // Without a vault on this computer there is nothing to wait for.
            assert!(retries.iter().all(|call| call == "module_secret.put") || retries.len() <= 2);
        } else {
            assert!(waited, "a starting vault gets a moment");
            assert!(retries.len() > 2, "{retries:?}");
        }
    }
}

#[tokio::test]
async fn fleet_restart_with_another_record_runs_the_full_check_without_a_fault() {
    type Change = fn(&mut Value);
    let changes: [(&str, Change); 6] = [
        ("format", |r| r["format"] = json!("later/v2")),
        ("unknown field", |r| r["extra"] = json!(1)),
        ("store", |r| r["store_id"] = json!("0".repeat(32))),
        ("storage version", |r| {
            r["storage_version"] = json!(STORAGE_VERSION + 1);
            r["fingerprint"] = json!("0".repeat(64));
        }),
        ("release", |r| r["floor"]["release"] = json!(1)),
        ("documents", |r| {
            r["floor"]["documents"] = json!("0".repeat(64))
        }),
    ];
    for (name, change) in changes {
        let module = Module::new().await;
        let proven = module.vault.record();
        module.vault.change(change);
        module.go_offline();
        let mut module = module.restart(|_| {});
        assert!(!module.tick().await, "{name}");
        module.assert_serves().await;
        assert!(module.fault().is_none(), "{name}");
        assert_eq!(module.vault.record(), proven, "{name}: a new record");
    }

    // No record at all, for example after an upgrade, and a quarantined one.
    for corrupt in [false, true] {
        let module = Module::new().await;
        module.vault.0.lock().unwrap().item = None;
        if corrupt {
            module
                .vault
                .outage(Some(Outage::Code("corrupt", "permanent")));
        }
        module.go_offline();
        let mut module = module.restart(|_| {});
        assert!(!module.tick().await);
        module.assert_serves().await;
        assert!(module.fault().is_none());
    }
}

#[tokio::test]
async fn fleet_restart_clears_the_fault_when_the_full_check_passes() {
    let module = Module::new().await;
    let proven = module.vault.record();
    module
        .vault
        .change(|record| record["fingerprint"] = json!("0".repeat(64)));
    module.go_offline();
    let mut module = module.restart(forget_local_files);
    // Nothing on this computer can settle it, so the catalog waits.
    assert!(!module.tick().await);
    module.assert_unavailable("waiting for proof").await;
    assert!(module.fault().is_some());

    let fixture = Fixture::new(KID, KID).with_base_plan_price();
    *module.fixture.replies.lock().unwrap() = fixture.replies.lock().unwrap().clone();
    module.fixture.list(1, false, None);
    assert!(module.tick().await);
    module.assert_serves().await;
    assert!(module.fault().is_none());
    assert_eq!(module.vault.record(), proven);
}

#[tokio::test]
async fn fleet_restart_finds_every_kind_of_added_row() {
    let ordinary = "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, \
        boundary_at_ms, boundary_kind) VALUES ('models.dev','zeta','mini','rate.input','1',5,'asserted')";
    let observation = "INSERT INTO observation (source, observed_at_ms, outcome) \
        VALUES ('models.dev', 5, 'changed')";
    let correction = "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, \
        boundary_at_ms, boundary_kind, corrected_fields_json, affected_from_ms, affected_until_ms, \
        correction_reason) VALUES ('models.dev','zeta','mini','model.name','\"Forged\"',\
        1900000000000,'corrected','[]',1,2,'x')";
    let trigger = "CREATE TRIGGER hide AFTER INSERT ON era BEGIN SELECT 1; END";
    for statement in [ordinary, observation, correction, trigger] {
        let module = Module::new().await;
        module.go_offline();
        let mut module = module.restart(|store| {
            forget_local_files(store);
            let db = rusqlite::Connection::open(store.path()).unwrap();
            db.execute_batch(statement).unwrap();
        });
        assert!(!module.tick().await);
        module.assert_unavailable("waiting for proof").await;
        assert!(module.fault().is_some(), "{statement}");
    }

    // Rows only this computer writes change nothing the releases say.
    let local = "INSERT INTO override_mark_era (model, decommissioned, marked_by, reason, \
            recorded_at_ms) VALUES ('zeta/mini', 0, 'operator', 'x', 5); \
        INSERT INTO observation_artifact_event (observation_id, action, reason, recorded_at_ms) \
            SELECT MAX(id), 'marked', 'x', 5 FROM observation; \
        INSERT INTO observation (source, observed_at_ms, outcome) VALUES ('models.dev', 5, 'failed')";
    let module = Module::new().await;
    module.go_offline();
    let mut module = module.restart(|store| {
        forget_local_files(store);
        let db = rusqlite::Connection::open(store.path()).unwrap();
        db.execute_batch(local).unwrap();
    });
    assert!(!module.tick().await);
    module.assert_serves().await;
    assert!(module.fault().is_none());
}

#[tokio::test]
async fn fleet_restart_finds_a_row_added_while_the_module_ran() {
    for update in [false, true] {
        let mut module = Module::new().await;
        let db = rusqlite::Connection::open(module.store.path()).unwrap();
        db.execute_batch(
            "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, boundary_at_ms, \
             boundary_kind) VALUES ('models.dev','zeta','mini','rate.input','1',5,'asserted')",
        )
        .unwrap();
        drop(db);
        if update {
            // The digest of this update must not adopt the added row. The same
            // poll finds that the rows are not proven and compares all of them.
            module.fixture.next(KID, None);
            module.fixture.head(2, KID);
        } else {
            module = module.restart(|_| {});
        }
        assert!(module.tick().await);
        module.assert_serves().await;
        let fault = module.fault().expect("a reported fault");
        assert!(fault.contains("stored era"), "{fault}");
        let db = rusqlite::Connection::open(module.store.path()).unwrap();
        let forged: i64 = db
            .query_row(
                "SELECT count(*) FROM era WHERE boundary_kind = 'asserted' AND boundary_at_ms = 5",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(forged, 0);
    }
}

#[tokio::test]
async fn fleet_restart_checks_the_signers_before_the_record() {
    let mut module = Module::new().await;
    module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    module.vault.take_calls();
    module.go_offline();
    let mut module = module.restart(|_| {});
    assert!(!module.tick().await);
    assert_withdrawn(&module.store, &module.signals, b"", "no longer authorized").await;
    assert!(module.vault.take_calls().is_empty());
}

#[tokio::test]
async fn fleet_restart_continues_from_the_record_without_replaying_the_history() {
    let mut module = Module::new().await;
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    assert!(module.tick().await);
    assert_eq!(module.vault.record()["floor"]["release"], 3);

    for release in [3, 4, 5] {
        if release > 3 {
            module.fixture.next(KID, None);
            module.fixture.head(2, KID);
        }
        // A local correction shifts the row ids of the releases after it.
        if release == 4 {
            let changed_at = module.fixture.snapshot.envelope.upstream_observed_at_ms - 120_000;
            correct_model_name(&module.store, changed_at);
        }
        module = module.restart(|_| {});
        module.vault.take_calls();
        assert!(module.tick().await);
        module.assert_serves().await;
        assert_eq!(module.signals.store_applied_release(), Some(release));
        assert!(module.fault().is_none());
        let requested = module.requested();
        assert!(
            !requested.iter().any(|path| path.contains("history")),
            "{requested:?}"
        );
        let calls = module.vault.take_calls();
        if release == 3 {
            // Nothing changed, so nothing is written.
            assert_eq!(calls, ["module_secret.get"]);
            assert_eq!(requested, [LIST, "/v1/head"]);
        } else {
            assert_eq!(calls, ["module_secret.get", "module_secret.put"]);
        }
        assert_eq!(module.vault.record()["floor"]["release"], release);
    }
}

#[tokio::test]
async fn fleet_restart_does_not_repeat_a_cutoff_proof_under_the_recorded_list() {
    let mut module = Module::new().await;
    let cutoff = module.fixture.next(NEW, Some("2026-11-21")).unwrap();
    module.fixture.head(3, NEW);
    module.fixture.list(2, true, Some(cutoff));
    assert!(module.tick().await);
    assert_eq!(module.vault.record()["list_seq"], 2);

    module.fixture.next(NEW, None);
    module.fixture.head(3, NEW);
    let mut module = module.restart(forget_local_files);
    assert!(module.tick().await);
    module.assert_serves().await;
    assert_eq!(module.signals.store_applied_release(), Some(4));
    assert_eq!(
        module.requested(),
        [LIST, "/v1/head", "/v1/snapshots/3", "/v1/releases/4"]
    );
}

#[tokio::test]
async fn fleet_restart_downloads_a_damaged_local_file_again() {
    let module = Module::new().await;
    module.vault.outage(Some(Outage::Refused));
    let copy = day_copy(&module.fixture, DAY_TWO).replace(".json", ".gz");
    let day = |store: &CatalogStore| store.path().with_file_name("signed-archive").join(&copy);
    let mut module = module.restart(|store| std::fs::write(day(store), b"damaged").unwrap());
    assert!(module.tick().await);
    module.assert_serves().await;
    assert!(module.requested().contains(&DAY_TWO.to_owned()));
    let repaired = std::fs::read(day(&module.store)).unwrap();
    assert_ne!(repaired, b"damaged");
}

#[tokio::test]
async fn fleet_local_files_move_to_a_newer_snapshot_when_many_releases_gather() {
    let mut module = Module::new().await;
    let archive = Archive::beside(module.store.path());
    module.fixture.next(KID, Some("2026-11-21"));
    module.fixture.head(3, KID);
    assert!(module.tick().await);
    assert_eq!(archive.newest_snapshot(u64::MAX), Some(2));
    assert_eq!(archive.releases_after(2), 1);

    module.poller.archive_limit = 1;
    module.fixture.next(KID, None);
    module.fixture.head(3, KID);
    assert!(module.tick().await);
    assert_eq!(archive.newest_snapshot(u64::MAX), Some(3));
    assert_eq!(
        archive.releases_after(1),
        1,
        "only release 4 is still needed"
    );

    // What was kept is enough for a full check without a network.
    module.vault.outage(Some(Outage::Refused));
    module.go_offline();
    let mut module = module.restart(|_| {});
    assert!(!module.tick().await);
    module.assert_serves().await;
}

#[tokio::test]
async fn fleet_record_writes_only_changes_and_survives_a_failed_write() {
    let mut module = Module::new().await;
    assert!(module.tick().await);
    assert!(module.vault.take_calls().is_empty(), "nothing changed");

    module.vault.outage(Some(Outage::Unreachable));
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    assert!(module.tick().await, "a failed write never stops serving");
    module.assert_serves().await;
    assert_eq!(module.vault.take_calls(), ["module_secret.put"]);
    module.vault.outage(None);
    assert_eq!(module.vault.record()["floor"]["release"], 2);
    assert!(module.tick().await);
    assert_eq!(module.vault.take_calls(), ["module_secret.put"]);
    assert_eq!(module.vault.record()["floor"]["release"], 3);

    // A restored vault holds another version. Read it once, then write.
    module.vault.0.lock().unwrap().item = Some((9, b"older".to_vec()));
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    assert!(module.tick().await);
    assert_eq!(
        module.vault.take_calls(),
        [
            "module_secret.put",
            "module_secret.get",
            "module_secret.put"
        ]
    );
    assert_eq!(module.vault.record()["floor"]["release"], 4);
}

#[tokio::test]
async fn pinned_key_poller_never_calls_the_vault_or_keeps_signed_files() {
    let fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let vault = Arc::new(Vault::default());
    for _ in 0..2 {
        let keys = ReleaseKeys::from([(KID.into(), signer(KID).verifying_key())]);
        let mut poller = StorePoller::new(fixture.url.clone(), keys).unwrap();
        let route: Arc<dyn VaultRoute> = vault.clone();
        poller.use_vault(route);
        assert_eq!(poller.poll(&store).await.unwrap(), 2);
    }
    assert!(vault.take_calls().is_empty());
    for name in ["signed-archive", "catalog-store-id"] {
        assert!(!store.path().with_file_name(name).exists(), "{name}");
    }
}

/// The digest of the rows that each storage version makes of the same signed
/// releases. If the last digest changes, releases become other rows: raise
/// `STORAGE_VERSION` and add a line. Never edit an existing line, because
/// installed modules compare their rows with a record written by that version.
const ROWS_BY_STORAGE_VERSION: &[(u32, &str)] = &[(
    1,
    "8fa745b060237a612409afdbe13b05f406eafc6f77310f9347157c0338f2cabd",
)];

#[tokio::test]
async fn fixed_releases_become_the_same_rows_until_the_storage_version_changes() {
    let mut fixture = Fixture::new(KID, KID).with_base_plan_price();
    fixture.next(KID, None);
    fixture.head(2, KID);
    fixture.list(1, false, None);
    let dir = tempfile::tempdir().unwrap();
    let vault = Arc::new(Vault::default());
    let mut module = Module::start(fixture, dir, vault);
    assert!(module.tick().await);
    let record = module.vault.record();
    let versions: Vec<_> = ROWS_BY_STORAGE_VERSION.iter().map(|(v, _)| *v).collect();
    assert!(versions.is_sorted_by(|a, b| a < b));
    assert_eq!(
        (STORAGE_VERSION, record["fingerprint"].as_str().unwrap()),
        *ROWS_BY_STORAGE_VERSION.last().unwrap(),
        "releases are stored differently: raise STORAGE_VERSION and add a line"
    );
}

#[tokio::test]
async fn fleet_restart_does_not_serve_a_matching_record_during_a_release_conflict() {
    use super::two_versions::{version, CONFLICT};

    let mut module = Module::new().await;
    let before = module.fixture.snapshot.clone();
    version(&before, "Applied", KID).publish(&mut module.fixture);
    assert!(module.tick().await);
    assert_eq!(module.vault.record()["floor"]["release"], 3);

    // The vault is away for one start, so the other version is noticed.
    module.vault.outage(Some(Outage::Refused));
    let mut module = module.restart(forget_local_files);
    version(&before, "Other", KID).publish(&mut module.fixture);
    assert!(!module.tick().await);
    module.assert_unavailable(CONFLICT).await;

    // Its record still matches the stored rows.
    module.vault.outage(None);
    let mut module = module.restart(|_| {});
    assert!(!module.tick().await);
    module.assert_unavailable(CONFLICT).await;
}

#[tokio::test]
async fn fleet_restart_ignores_another_version_without_a_valid_signature() {
    let mut module = Module::new().await;
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    let mut snapshot: Value =
        serde_json::from_slice(&module.fixture.replies.lock().unwrap()["/v1/snapshots/2"].body)
            .unwrap();
    let published = snapshot["envelope"]["published_at_ms"].as_i64().unwrap();
    snapshot["envelope"]["published_at_ms"] = json!(published + 1);
    module
        .fixture
        .object("/v1/snapshots/2", snapshot.to_string().into_bytes());
    let mut module = module.restart(forget_local_files);
    for _ in 0..2 {
        assert!(!module.tick().await);
        module.assert_serves().await;
        assert!(module.fault().is_none());
    }
}
