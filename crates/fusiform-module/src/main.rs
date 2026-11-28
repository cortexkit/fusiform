#![forbid(unsafe_code)]

//! The ck-fusiform daemon: read signed catalog releases, keep their
//! history, and answer questions about it.
//!
//! The module owns its domain and nothing else. HELLO, authentication, route
//! binding, reconnect and control dispatch all come from `subc-client-rs`, and
//! storage comes from `cortexkit-store`; re-deriving any of that by hand is how
//! a module ends up subtly wrong at handshake.
//!
//! # Startup order, and why it is this way
//!
//! The store is opened AFTER the daemon connection, using the storage
//! descriptor that arrives in HELLO_ACK. Keying storage before connecting means
//! the module's idea of its own path can differ from the supervisor's, and the
//! symptom is two databases where one is silently ignored.
//!
//! The poll loop starts only once the store is open, so there is no window in
//! which a tick can find no store.

use std::sync::{Arc, Mutex};

mod seed_fallback;
use seed_fallback::SeedFallback;

use subc_client_rs::{async_trait, HandlerOutcome, ModuleHandler, RequestCtx};
use subc_protocol::session::HealthReport;
use subc_protocol::ModuleHelloAckBody;
use tokio::time::Instant;

use fusiform_store::CatalogStore;

use fusiform_module::enrollment;
use fusiform_module::health;
use fusiform_module::serve_request;
use fusiform_module::settings::Settings;
use fusiform_module::signals::Signals;
use fusiform_module::store_poll::StorePoller;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let process_start = Instant::now();
    // Answered BEFORE any argument validation, and before the subc connection
    // arg is required.
    //
    // A version probe runs a bare binary with no daemon context — that is
    // exactly when a deploy ladder and an incident responder ask it. Gating it
    // behind a config argument makes it fail in the only situation it exists
    // for: SUBC's placement ladder invoked `--version` on this binary and got
    // `MissingSubcArg` with exit 1, and fell back to timing an argument
    // refusal.
    //
    // Fleet convention, from CKCRED via SUBC: name, version, and build rev
    // before any config gate.
    if std::env::args()
        .skip(1)
        .any(|a| a == "--version" || a == "-V")
    {
        println!(
            "{}",
            fusiform_protocol::version_line("ck-fusiform", env!("CARGO_PKG_VERSION"))
        );
        return Ok(());
    }

    // `--manifest` also answers before any connection argument is required:
    // deployment tooling runs it on a staged binary, with no daemon running,
    // to read which commit the build was made from before installing it.
    if std::env::args().nth(1).as_deref() == Some("--manifest") {
        println!("{}", fusiform_module::manifest_json());
        return Ok(());
    }

    let handler = Fusiform::with_settings(Settings::load()?, process_start);
    subc_client_rs::serve(fusiform_module::manifest(), handler).await?;
    Ok(())
}

struct Fusiform {
    signals: Arc<Signals>,
    /// Set once, when HELLO_ACK delivers the storage descriptor.
    ///
    /// A mutex rather than a channel because the health path reads whether the
    /// store exists and must never block: it checks an atomic in `Signals`, not
    /// this. Nothing on the health path touches this lock.
    store: Mutex<Option<Arc<CatalogStore>>>,
    fallback: Arc<Mutex<Option<Arc<SeedFallback>>>>,
    settings: Settings,
    #[cfg(test)]
    after_store_check: Option<fn(&CatalogStore)>,
    #[cfg(test)]
    move_aside_at_ms: Option<i64>,
}

impl Fusiform {
    fn with_settings(settings: Settings, process_start: Instant) -> Self {
        let signals =
            Signals::for_store(settings.source.url.clone()).with_process_start(process_start);
        Self {
            signals: Arc::new(signals),
            store: Mutex::new(None),
            fallback: Arc::new(Mutex::new(None)),
            settings,
            #[cfg(test)]
            after_store_check: None,
            #[cfg(test)]
            move_aside_at_ms: None,
        }
    }
}

#[async_trait]
impl ModuleHandler for Fusiform {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        // Clone the handle rather than holding the mutex across the off-thread
        // read and render. The lock guards the Option, not the store: holding it
        // while awaiting a multi-megabyte render would serialize every concurrent
        // request behind the slowest one, and the store has its own connection
        // serialization.
        let store = {
            let guard = self.store.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().map(Arc::clone)
        };

        let Some(store) = store else {
            // Connected, but the store never opened. An explicit refusal rather
            // than an empty catalog: a consumer receiving zero models cannot
            // tell "the upstream describes nothing" from "this module cannot
            // read", and would cache the first as if it were data.
            return HandlerOutcome::Error {
                code: "unavailable".to_string(),
                message: "fusiform has no store open; no catalog can be read".to_string(),
            };
        };

        let fallback = self
            .fallback
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(fallback) = fallback {
            if let Some(tool) = seed_fallback::mutating_tool(&body) {
                return HandlerOutcome::Error { code: "refused".into(), message: format!("{tool} is unavailable on the built-in snapshot; wait for a verified store release") };
            }
            return fusiform_module::serve_catalog_request(
                Arc::clone(&fallback.store),
                Arc::clone(&self.signals),
                body,
                true,
            )
            .await;
        }
        if self.signals.store_poll_error().is_some() {
            if let Some(tool) = seed_fallback::mutating_tool(&body) {
                if !matches!(store.latest_store_release(), Ok(Some(_))) {
                    return HandlerOutcome::Error {
                        code: "refused".into(),
                        message: format!("{tool} requires a verified store release"),
                    };
                }
            }
        }
        serve_request(store, Arc::clone(&self.signals), body).await
    }

    async fn on_hello_ack(&self, ack: &ModuleHelloAckBody) {
        let Some(descriptor_json) = ack.storage.as_ref() else {
            // No managed storage configured. The module stays up and reports
            // Failing, because a fusiform that cannot persist history is
            // running but useless, and that is exactly what the health status
            // is for.
            eprintln!("fusiform: HELLO_ACK carried no storage descriptor; no history can be kept");
            return;
        };

        let descriptor: cortexkit_store_types::StorageDescriptor =
            match serde_json::from_value(descriptor_json.clone()) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("fusiform: storage descriptor did not deserialize: {e}");
                    return;
                }
            };

        let at_ms = now_ms();
        #[cfg(test)]
        let at_ms = self.move_aside_at_ms.unwrap_or(at_ms);
        match fusiform_store::move_aside_legacy_store(&descriptor, at_ms) {
            Ok(Some(name)) => {
                eprintln!("WARN fusiform: moved the old models.dev database to {name}; starting with a fresh store");
                self.signals.record_legacy_store_moved_to(name);
            }
            Ok(None) => {}
            Err(error) => {
                let reason = format!("could not prepare store for startup: {error}");
                eprintln!("fusiform: {reason}");
                self.signals.store_startup_status(reason);
                return;
            }
        };
        let store = match CatalogStore::open_for_store(&descriptor) {
            Ok(store) => Arc::new(store),
            Err(e) => {
                eprintln!("fusiform: store did not open: {e}");
                self.signals
                    .store_startup_status(format!("store did not open: {e}"));
                return;
            }
        };

        // Inspect the previous process's pages before seed or curated writes.
        // A read-pool connection avoids the poll writer, and the blocking pool
        // keeps the SQLite scan off the async runtime's reader thread.
        let check_store = Arc::clone(&store);
        let checked_at_ms = now_ms();
        let started = std::time::Instant::now();
        let result = tokio::task::spawn_blocking(move || check_store.quick_check())
            .await
            .unwrap_or_else(|error| format!("quick_check task did not complete: {error}"));
        let duration_ms = started.elapsed().as_millis() as u64;
        eprintln!("fusiform: store quick_check: {result:?} ({duration_ms} ms)");
        self.signals
            .record_store_quick_check(result, checked_at_ms, duration_ms);
        #[cfg(test)]
        if let Some(after_store_check) = self.after_store_check {
            after_store_check(&store);
        }

        // Enroll the store with engram, the fleet's backup owner, by writing its
        // descriptor beside the database. Placed by the path the store actually
        // opened, so the descriptor's relative `store.db` names this database.
        // A failure is logged and makes health Degraded but does not stop the
        // module: a backup gap is not a reason to stop answering reads.
        enrollment::write_beside_store(store.path(), &self.signals);

        let fusiform_module::settings::Source { url, keys, .. } = &self.settings.source;
        let poller = fusiform_module::settings::validate_store(url, keys)
            .and_then(|(url, keys)| StorePoller::new(url, keys).map_err(|error| error.to_string()));
        let bootstrap = match store.latest_store_release() {
            Ok(Some(cursor)) => {
                self.signals.record_store_applied_release(cursor.release);
                false
            }
            Ok(None) => true,
            Err(error) => {
                self.signals.store_startup_status(error.to_string());
                return;
            }
        };
        self.signals
            .adopt_from_store(&store, fusiform_core::SourceId::ModelsDev);
        let floor = (store.rates_version() as i64).saturating_add(1);
        let fallback = match SeedFallback::prepare(&descriptor, bootstrap, floor) {
            Ok(fallback) => fallback,
            Err(error) => {
                eprintln!("fusiform: built-in snapshot fallback unavailable: {error}");
                None
            }
        };
        // Once a release replaces the seed fallback, the selected store
        // must not offer a cursor at or below one already served by the seed.
        let startup_at = fallback.as_ref().map_or_else(now_ms, |seed| {
            now_ms().max((seed.store.rates_version() as i64).saturating_add(1))
        });
        advance_versions_at_start(&store, startup_at);
        *self.fallback.lock().unwrap_or_else(|p| p.into_inner()) = fallback.map(Arc::new);
        *self.store.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&store));
        self.signals.store_opened();
        if !bootstrap {
            tokio::spawn(fusiform_module::catalog_bus::run_publisher(
                Arc::clone(&store),
                Arc::clone(&self.signals),
                fusiform_module::catalog_bus::CatalogBus::default(),
            ));
        }
        match poller {
            Ok(poller) => {
                let fallback = Arc::clone(&self.fallback);
                let publisher = bootstrap.then(|| (Arc::clone(&store), Arc::clone(&self.signals)));
                let uses_seed = fallback.lock().unwrap_or_else(|p| p.into_inner()).is_some();
                self.signals.store_startup_status(
                    if uses_seed {
                        seed_fallback::OFFLINE_REASON
                    } else {
                        "waiting for verified store head"
                    }
                    .into(),
                );
                tokio::spawn(poller.run(
                    store,
                    Arc::clone(&self.signals),
                    move || {
                        fallback.lock().unwrap_or_else(|p| p.into_inner()).take();
                        if let Some((store, signals)) = publisher {
                            tokio::spawn(fusiform_module::catalog_bus::run_publisher(
                                store,
                                signals,
                                fusiform_module::catalog_bus::CatalogBus::default(),
                            ));
                        }
                    },
                    uses_seed,
                ));
            }
            Err(error) => self.signals.store_startup_status(if bootstrap {
                format!("{}: {error}", seed_fallback::OFFLINE_REASON)
            } else {
                error
            }),
        }
    }

    async fn health(&self) -> HealthReport {
        // Reads in-memory signals. No blocking lock, no disk, no subprocess:
        // a health reply that queues behind a degraded resource is useless
        // exactly when it is needed.
        health::report(&self.signals, now_ms())
    }
}

fn advance_versions_at_start(store: &CatalogStore, at_ms: i64) {
    if let Err(e) = store.advance_catalog_version_at_start(fusiform_core::Timestamp(at_ms)) {
        eprintln!(
            "fusiform: could not advance the catalog and rates versions at start, so \
             readers that refetch on a version change may keep their previous copy: {e}"
        );
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod store_boot_tests {
    use super::*;
    use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
    use fusiform_core::{ObservationOutcome, SourceId, Timestamp};
    use fusiform_module::settings::Source;
    use fusiform_store::NewObservation;
    use subc_protocol::session::HealthStatus;

    #[tokio::test]
    async fn store_cursor_read_failure_before_install_is_failing() {
        let dir = tempfile::tempdir().unwrap();
        let mut module = Fusiform::with_settings(
            Settings {
                source: Source::new("https://example.test/".into(), Vec::new()),
            },
            Instant::now(),
        );
        module.after_store_check = Some(|store| {
            // Opening also reads the cursor. Fail only the later startup read.
            rusqlite::Connection::open(store.path())
                .unwrap()
                .execute("DROP TABLE store_release", [])
                .unwrap();
        });
        let descriptor = StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        };
        module
            .on_hello_ack(&ModuleHelloAckBody {
                negotiated_ver: 1,
                subc_ops: Vec::new(),
                subc_capabilities: Vec::new(),
                storage: Some(serde_json::to_value(descriptor).unwrap()),
                machine_id: None,
                resume_token: None,
            })
            .await;

        assert!(module.store.lock().unwrap().is_none());
        let report = fusiform_module::health::report(&module.signals, now_ms());
        assert_eq!(report.status, HealthStatus::Failing, "{report:?}");
        assert!(report.detail.unwrap().contains("store_release"));
    }

    const ARCHIVE: &str = "store.models-dev-20231114T221320Z.db";

    fn legacy_store(dir: &std::path::Path) -> (StorageDescriptor, u64) {
        let path = dir.join("store.db");
        let descriptor = StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: path.to_string_lossy().into_owned(),
            },
        };
        let store = CatalogStore::open(&descriptor).unwrap();
        for at in [100, 200] {
            store
                .record_observation(&NewObservation {
                    source: SourceId::ModelsDev,
                    observed_at: Timestamp(at),
                    outcome: ObservationOutcome::Unchanged,
                    normalized_hash: Some(format!("h{at}")),
                    raw_hash: None,
                    etag: None,
                    duration_ms: None,
                    detail: None,
                })
                .unwrap();
        }
        let epoch = store.epoch();
        drop(store);

        // Leave a committed change in the WAL, not in the main database.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        conn.execute(
            "UPDATE observation SET observed_at_ms = 300 WHERE observed_at_ms = 200",
            [],
        )
        .unwrap();
        drop(conn);
        assert!(std::fs::metadata(dir.join("store.db-wal")).unwrap().len() > 32);
        assert!(dir.join("store.db-shm").is_file());
        (descriptor, epoch)
    }

    async fn start(descriptor: StorageDescriptor) -> Fusiform {
        let mut module = Fusiform::with_settings(
            Settings {
                source: Source::new(
                    "http://127.0.0.1:1/".into(),
                    Settings::default().source.keys,
                ),
            },
            Instant::now(),
        );
        module.move_aside_at_ms = Some(1_700_000_000_000);
        module
            .on_hello_ack(&ModuleHelloAckBody {
                negotiated_ver: 1,
                subc_ops: Vec::new(),
                subc_capabilities: Vec::new(),
                storage: Some(serde_json::to_value(descriptor).unwrap()),
                machine_id: None,
                resume_token: None,
            })
            .await;
        module
    }

    #[tokio::test]
    async fn store_legacy_startup_moves_database_and_uncheckpointed_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let (descriptor, epoch) = legacy_store(dir.path());
        let old_wal = std::fs::read(dir.path().join("store.db-wal")).unwrap();
        let module = start(descriptor).await;
        let store = module
            .store
            .lock()
            .unwrap()
            .clone()
            .expect("fresh store opens");
        assert_eq!(store.path(), dir.path().join("store.db"));
        assert!(store.epoch() > epoch);
        assert!(store
            .recent_observations(SourceId::ModelsDev, 10)
            .unwrap()
            .is_empty());
        let enrollment = std::fs::read(dir.path().join("engram-catalog.json")).unwrap();
        let enrollment: serde_json::Value = serde_json::from_slice(&enrollment).unwrap();
        assert_eq!(enrollment["entries"][0]["path"], "store.db");

        let archive = dir.path().join(ARCHIVE);
        assert_eq!(
            std::fs::read(dir.path().join(format!("{ARCHIVE}-wal"))).unwrap(),
            old_wal
        );
        assert!(dir.path().join(format!("{ARCHIVE}-shm")).is_file());
        let historical = rusqlite::Connection::open_with_flags(
            &archive,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let instants: Vec<i64> = historical
            .prepare("SELECT observed_at_ms FROM observation ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(instants, [100, 300]);

        let seed = module
            .fallback
            .lock()
            .unwrap()
            .clone()
            .expect("offline fallback stays available");
        let response = fusiform_module::serve_catalog_request(
            Arc::clone(&seed.store),
            Arc::clone(&module.signals),
            br#"{"name":"catalog.status","arguments":{"polls":0}}"#.to_vec(),
            true,
        )
        .await;
        let HandlerOutcome::Response(bytes) = response else {
            panic!("status must reply: {response:?}")
        };
        let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["source"], "built_in_snapshot");
        assert_eq!(status["legacy_store_moved_to"], ARCHIVE);
    }

    #[tokio::test]
    async fn store_legacy_startup_fails_without_replacing_an_existing_archive() {
        let dir = tempfile::tempdir().unwrap();
        let (descriptor, _) = legacy_store(dir.path());
        let blocked = dir.path().join(ARCHIVE);
        std::fs::write(&blocked, b"already archived").unwrap();
        let module = start(descriptor).await;
        assert!(module.store.lock().unwrap().is_none());
        let report = module.health().await;
        assert_eq!(report.status, HealthStatus::Failing, "{report:?}");
        let detail = report.detail.unwrap();
        assert!(
            detail.contains("rename") && detail.contains(ARCHIVE),
            "{detail}"
        );
        assert_eq!(std::fs::read(blocked).unwrap(), b"already archived");
        for file in ["store.db", "store.db-wal", "store.db-shm"] {
            assert!(dir.path().join(file).is_file(), "missing {file}");
        }
    }
}
