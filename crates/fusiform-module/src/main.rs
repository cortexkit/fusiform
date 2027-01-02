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
//! The HELLO_ACK callback starts store startup off the connection reader so
//! health can answer while the database opens. Settings delivery never controls
//! startup or changes the built-in catalog source.

use std::{
    collections::HashMap,
    io::{self, Write as _},
    path::Path,
    process::ExitCode,
    sync::{Arc, Mutex},
};

#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod fake_daemon;
#[cfg(test)]
mod flow_tests;
#[cfg(test)]
mod key_list_tests;
#[cfg(test)]
mod restore_tests;
mod tool_provider;

use cortexkit_cli_output::{errln, write_all, Report};
use subc_client_rs::{
    async_trait,
    config::{ConfigDeclareRequest, ConfigReviewReply, ConfigReviewRequest, ConfigView},
    BindDecision, HandlerOutcome, ModuleHandler, RequestCtx, RouteBindRequest, RouteHandle,
    ServeOptions, SubcModuleError,
};
use subc_protocol::session::{HealthAnswer, HealthReport};
use subc_protocol::{ModuleHelloAckBody, RouteTarget};
use tokio::time::Instant;

use fusiform_store::CatalogStore;

use fusiform_module::signals::Signals;
use fusiform_module::source::Source;
#[cfg(not(test))]
use fusiform_module::store_poll::DaemonVault;
use fusiform_module::store_poll::{DaemonKeyLists, KeyListRoute, StorePoller};
use fusiform_module::{catalog_trust, enrollment};
use fusiform_module::{health, management, rates_checkpoint};
use fusiform_module::{route, serve_request};

const USAGE: &str = "\
Usage: ck-fusiform --subc <connection-file>

Model Catalog's module is started by the CortexKit daemon, not run by hand.
For the command line, run 'ck models --help'.

Options:
  --version, -V             Print the module version.
  --manifest                Print the module's registration manifest as JSON.
  --causes                  Print the module's list of causes as JSON.
  doctor                    Check the module's files without the daemon.
  restore --here --json     Check what a restore would replace on this computer.
  --subc <connection-file>  Connect to the daemon using this file.
  --help, -h                Print this help.";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.iter().any(|arg| arg == "--causes") {
        return finish_output(write_all(fusiform_module::CAUSES_JSON));
    }
    fusiform_module::allocator::configure();
    if let Some((command, args)) = args.split_first() {
        if command == "doctor" {
            return fusiform_module::doctor::run(args);
        }
        if command == "restore" {
            return fusiform_module::restore::here(args);
        }
    }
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
    if args.iter().any(|a| a == "--version" || a == "-V") {
        let line = fusiform_protocol::version_line("ck-fusiform", env!("CARGO_PKG_VERSION"));
        // The release scripts refuse a program that says this.
        #[cfg(feature = "trial-key-list")]
        let line = format!("{line} trial");
        return report_line(format_args!("{line}"));
    }

    // `--manifest` also answers before any connection argument is required:
    // deployment tooling runs it on a staged binary, with no daemon running,
    // to read which commit the build was made from before installing it.
    if args.first().is_some_and(|arg| arg == "--manifest") {
        return finish_output(write_all(
            format!("{}\n", fusiform_module::manifest_json()).as_bytes(),
        ));
    }

    let mut args = args.iter();
    let mut unknown_option = None;
    while let Some(arg) = args.next() {
        // subc_client_rs accepts both connection-file forms. A separate path
        // is a value even if its first character is a dash.
        if arg == "--subc" {
            let _ = args.next();
        } else if arg == "--help" || arg == "-h" {
            return report_line(format_args!("{USAGE}"));
        } else if arg != "--manifest"
            && !arg.to_str().is_some_and(|arg| arg.starts_with("--subc="))
            && arg.as_encoded_bytes().starts_with(b"-")
        {
            unknown_option.get_or_insert(arg);
        }
    }
    if let Some(arg) = unknown_option {
        errln!("ck-fusiform: unknown option {arg:?}; run 'ck-fusiform --help'");
        return ExitCode::from(2);
    }

    match run_daemon() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            errln!("Error: {error:?}");
            ExitCode::FAILURE
        }
    }
}

fn report_line(text: std::fmt::Arguments<'_>) -> ExitCode {
    let mut out = Report::new(io::stdout().lock());
    finish_output(writeln!(out, "{text}").and_then(|()| out.flush()))
}

fn finish_output(result: io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            errln!("ck-fusiform: could not write stdout: {error}");
            ExitCode::FAILURE
        }
    }
}

// Store reads and release replay run off the runtime. Its workers mainly
// drive the connection, network I/O, and timers.
#[tokio::main(worker_threads = 2)]
async fn run_daemon() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let process_start = Instant::now();
    // Only the long-running module installs the file logger: version, manifest
    // and help probes and the unknown-option refusal above, and the doctor run
    // handled in main before run_daemon, keep their plain stdout and stderr and
    // create nothing under the data home.
    fusiform_module::logging::init();

    #[cfg(not(feature = "trial-key-list"))]
    let source = Source::for_module(Path::new(&cortexkit_store_types::resolve_config_home()));
    #[cfg(feature = "trial-key-list")]
    let source = {
        tracing::warn!("this is a trial build, for test computers only: it trusts a public test key instead of the real one");
        fusiform_module::trial::source()
    };
    let handler = Fusiform::new(source, process_start);
    serve(handler, None).await?;
    Ok(())
}

/// Connect to the daemon and serve until the connection ends. Without a
/// connection file, the command line names it.
async fn serve(
    mut module: Fusiform,
    connection_file: Option<&Path>,
) -> Result<(), SubcModuleError> {
    let key_lists = Arc::new(DaemonKeyLists::default());
    module.key_lists = Some(key_lists.clone());
    let (options, manifest) = (ServeOptions::default(), fusiform_module::manifest());
    let registered = match connection_file {
        Some(file) => options.serve_with_handle(file, manifest, module).await?,
        None => options.serve_from_env_with_handle(manifest, module).await?,
    };
    // Only a requested stop ends the registration without a connection.
    let Some((handle, serving)) = registered else {
        return Ok(());
    };
    key_lists.connect(handle);
    serving.await
}

#[derive(Clone, Copy)]
struct BoundRoute {
    flow_scoped: bool,
    management: bool,
    declares_tool_provider: bool,
}

fn flow_refusal() -> HandlerOutcome {
    HandlerOutcome::Error {
        code: fusiform_protocol::CODE_REFUSED.into(),
        message: "only catalog.get is served on flow-scoped routes".into(),
    }
}

#[cfg(test)]
type StoreCheck = Box<dyn FnOnce(&CatalogStore) -> String + Send>;

// Let the first catalog reads use the disk before the full database scan starts.
const STORE_QUICK_CHECK_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

/// The pause before the store is opened again after a failure that can pass. It
/// doubles after each try, up to the longest one.
const STORE_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(1);
const STORE_RETRY_LONGEST: std::time::Duration = std::time::Duration::from_secs(60);
const STORE_RETRY_DETAIL: &str =
    "the module tries again by itself at least once a minute and needs no restart";

struct Fusiform {
    signals: Arc<Signals>,
    routes: Mutex<HashMap<RouteHandle, BoundRoute>>,
    /// Installed once by the startup task. Health checks `Signals` instead of
    /// taking this lock.
    store: Arc<Mutex<Option<Arc<CatalogStore>>>>,
    /// Taken on the first HELLO_ACK; reconnecting must not start another poller.
    startup_source: Mutex<Option<Source>>,
    /// Reads the signing key list from the daemon. Set when the module is served.
    key_lists: Option<Arc<dyn KeyListRoute>>,
    #[cfg(test)]
    after_store_open: Option<fn(&CatalogStore)>,
    #[cfg(test)]
    store_check: Mutex<Option<StoreCheck>>,
    /// The start doesn't count models before the test drops the sender.
    #[cfg(test)]
    before_counts: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    #[cfg(test)]
    move_aside_at_ms: Option<i64>,
    #[cfg(test)]
    vault: Option<Arc<dyn fusiform_module::store_poll::VaultRoute>>,
}

impl Fusiform {
    fn new(source: Source, process_start: Instant) -> Self {
        Self {
            signals: Arc::new(Signals::new().with_process_start(process_start)),
            routes: Mutex::new(HashMap::new()),
            store: Arc::new(Mutex::new(None)),
            startup_source: Mutex::new(Some(source)),
            key_lists: None,
            #[cfg(test)]
            after_store_open: None,
            #[cfg(test)]
            store_check: Mutex::new(None),
            #[cfg(test)]
            before_counts: Mutex::new(None),
            #[cfg(test)]
            move_aside_at_ms: None,
            #[cfg(test)]
            vault: None,
        }
    }

    async fn handle_tool(&self, body: Vec<u8>) -> HandlerOutcome {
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
            return fusiform_module::catalog_unavailable(
                &self.signals,
                "fusiform has no store open; no catalog can be read",
            );
        };

        serve_request(store, Arc::clone(&self.signals), body).await
    }

    async fn handle_on_route(&self, handle: RouteHandle, body: Vec<u8>) -> HandlerOutcome {
        let bound = self
            .routes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&handle)
            .copied();
        let Some(bound) = bound else {
            // A request may have been queued just before its route was torn
            // down. Without the binding, there is no way to tell whether the
            // daemon stamped the route with a flow ID, so refuse the request.
            return HandlerOutcome::Error {
                code: fusiform_protocol::CODE_REFUSED.into(),
                message: "catalog request has no active route binding".into(),
            };
        };
        // Automations may only call the `catalog.get` tool, so everything on the
        // management surface is refused, whatever name the call carries.
        if bound.flow_scoped && (bound.management || !route::is_catalog_get_call(&body)) {
            return flow_refusal();
        }
        if bound.management {
            return management::serve(&body, |call| self.handle_tool(call)).await;
        }
        if let Some(reply) = tool_provider::dispatch(&body, bound.declares_tool_provider) {
            return reply;
        }
        self.handle_tool(body).await
    }
}

#[async_trait]
impl ModuleHandler for Fusiform {
    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        let management = match request.target {
            RouteTarget::ToolProvider { .. } => false,
            RouteTarget::ManagementSurface { .. } => true,
            RouteTarget::InternalService { .. } => {
                return BindDecision::reject(
                    "refused",
                    "Model Catalog serves only tool and management routes",
                );
            }
        };
        // The SDK exposes the daemon's scope stamp at bind time only. The full
        // handle keeps it tied to one binding, even when a channel is recycled.
        let flow_scoped = request
            .scope
            .as_ref()
            .is_some_and(|stamp| stamp.attributes.flow_id.is_some());
        self.routes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                request.handle,
                BoundRoute {
                    flow_scoped,
                    management,
                    declares_tool_provider: cortexkit_role_tool_provider::route_declares_v1(
                        request.role_versions.as_ref(),
                    ),
                },
            );
        BindDecision::accept()
    }

    async fn on_route_gone(&self, handle: &RouteHandle) {
        self.routes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(handle);
    }

    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        self.handle_on_route(ctx.route_handle(), body).await
    }

    async fn on_hello_ack(&self, ack: &ModuleHelloAckBody) {
        // Detach startup so quick_check cannot delay the daemon's first health request.
        if self.boot_after_hello(ack).is_none() {
            self.signals.record_daemon_reconnect();
        }
    }

    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        let file = Path::new(&cortexkit_store_types::resolve_config_home())
            .join("cortexkit/fusiform.jsonc");
        Some(ConfigDeclareRequest::new(
            serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "unevaluatedProperties": false,
                "properties": {
                    "source": {
                        "description": "Written by an early setup. No longer used.",
                        "x-ck-kind": "json",
                        "x-ck-hidden": true,
                        "x-ck-layers": ["user"],
                        "x-ck-apply": "live",
                        "x-ck-required": false
                    }
                }
            }),
            file.to_string_lossy(),
            vec![],
        ))
    }

    async fn config_review(&self, _request: ConfigReviewRequest) -> ConfigReviewReply {
        // The daemon validates the compatibility entry. There is nothing to apply.
        ConfigReviewReply::new(vec![], vec![])
    }

    async fn config_apply(&self, _view: ConfigView) -> Result<(), Vec<String>> {
        Ok(())
    }

    async fn health(&self) -> HealthReport {
        self.health_answer().await.into_parts().0
    }

    async fn health_answer(&self) -> HealthAnswer {
        // Health stays independent of store I/O, including while startup runs.
        let answer = health::asked(&self.signals, now_ms());
        #[cfg(feature = "trial-key-list")]
        let answer = {
            let mut answer = answer;
            let report = answer.report_mut();
            let notice = fusiform_module::trial::NOTICE;
            let detail = match &report.detail {
                Some(detail) => format!("{notice}; {detail}"),
                None => notice.into(),
            };
            report.detail = Some(detail);
            answer
        };
        answer
    }
}

impl Fusiform {
    fn boot_after_hello(&self, ack: &ModuleHelloAckBody) -> Option<tokio::task::JoinHandle<()>> {
        let source = self
            .startup_source
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()?;
        self.signals.set_store_url(source.url.clone());
        let startup = StoreStartup {
            signals: Arc::clone(&self.signals),
            store: Arc::clone(&self.store),
            key_lists: self.key_lists.clone(),
            #[cfg(test)]
            after_store_open: self.after_store_open,
            #[cfg(test)]
            store_check: self
                .store_check
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take(),
            #[cfg(test)]
            before_counts: self.before_counts.lock().unwrap().take(),
            #[cfg(test)]
            move_aside_at_ms: self.move_aside_at_ms,
            #[cfg(test)]
            vault: self.vault.clone(),
        };
        Some(tokio::spawn(startup.run(ack.storage.clone(), source)))
    }
}

struct StoreStartup {
    signals: Arc<Signals>,
    store: Arc<Mutex<Option<Arc<CatalogStore>>>>,
    key_lists: Option<Arc<dyn KeyListRoute>>,
    #[cfg(test)]
    after_store_open: Option<fn(&CatalogStore)>,
    #[cfg(test)]
    store_check: Option<StoreCheck>,
    #[cfg(test)]
    before_counts: Option<std::sync::mpsc::Receiver<()>>,
    #[cfg(test)]
    move_aside_at_ms: Option<i64>,
    #[cfg(test)]
    vault: Option<Arc<dyn fusiform_module::store_poll::VaultRoute>>,
}

/// An open store whose catalog version was already raised for this start.
struct OpenedStore {
    store: Arc<CatalogStore>,
    rates_checkpoint: Option<rates_checkpoint::Writer>,
    poller: Result<StorePoller, String>,
    /// No release was applied yet.
    bootstrap: bool,
    startup_at: i64,
}

enum StartupFailure {
    Restore(fusiform_module::restore::Error),
    Store(String, Option<Box<cortexkit_causes::Cause>>),
}

impl StartupFailure {
    fn archive(reason: String, error: &(dyn std::error::Error + 'static)) -> Self {
        // The archive uses a boxed error for both filesystem and database work.
        // Only a database error carries a cause from the store library.
        let module = fusiform_module::MODULE_ID;
        let cause = error
            .downcast_ref::<fusiform_store::CatalogError>()
            .and_then(health::store_cause)
            .or_else(|| {
                error
                    .downcast_ref::<cortexkit_store::StoreError>()
                    .map(|error| error.cause(module))
            })
            .or_else(|| {
                error
                    .downcast_ref::<rusqlite::Error>()
                    .map(|error| cortexkit_store::sqlite_error_cause(error, module))
            });
        Self::Store(reason, cause.map(Box::new))
    }
}

impl StoreStartup {
    async fn run(self, descriptor_json: Option<serde_json::Value>, source: Source) {
        let Some(descriptor_json) = descriptor_json else {
            // No managed storage configured. The module stays up and reports
            // Failing, because a fusiform that cannot persist history is
            // running but useless, and that is exactly what the health status
            // is for.
            tracing::error!("HELLO_ACK carried no storage descriptor; no history can be kept");
            self.signals.store_start_failed(false);
            return;
        };

        let descriptor: cortexkit_store_types::StorageDescriptor =
            match serde_json::from_value(descriptor_json) {
                Ok(d) => d,
                Err(e) => {
                    tracing::error!(error = %e, "storage descriptor did not deserialize");
                    self.signals.store_start_failed(false);
                    return;
                }
            };

        let uses_key_list = source.uses_key_list();
        let signals = Arc::clone(&self.signals);
        let (mut startup, mut inputs) = (self, (descriptor, source));
        let mut pause = STORE_RETRY_FIRST;
        let mut failed: Option<String> = None;
        let opened = loop {
            // Opening can archive or migrate a database and waits for the disk. The
            // runtime answers binds and health meanwhile.
            let opening = tokio::task::spawn_blocking(move || {
                let opened = startup.open(&inputs.0, &inputs.1);
                (startup, inputs, opened)
            });
            let opened;
            (startup, inputs, opened) = match opening.await {
                Ok(done) => done,
                Err(error) => {
                    let reason = format!("store startup did not complete: {error}");
                    signals.store_startup_status(reason);
                    signals.store_start_failed(false);
                    return;
                }
            };
            use fusiform_module::restore::Failure;
            let (reason, can_pass, cause) = match opened {
                Ok(opened) => break opened,
                Err(StartupFailure::Store(reason, cause)) => {
                    let can_pass = fusiform_store::open_failure_can_pass(&inputs.0, &reason);
                    (reason, can_pass, cause)
                }
                Err(StartupFailure::Restore(error)) => match error.failure {
                    Failure::Later(reason) => (reason, true, error.cause),
                    Failure::Refused(refusal) => {
                        signals.record_restore_refusal_with_cause(
                            refusal,
                            error.cause.map(|cause| *cause),
                        );
                        return;
                    }
                },
            };
            // The same reason once a minute would only fill the log.
            if failed.as_ref() != Some(&reason) {
                tracing::error!(error = %reason, "store did not open");
            }
            let cause = cause.map(|cause| *cause);
            if !can_pass {
                signals.store_startup_status_with_cause(reason, cause);
                signals.store_start_failed(false);
                return;
            }
            signals
                .store_startup_status_with_cause(format!("{reason}; {STORE_RETRY_DETAIL}"), cause);
            signals.store_start_failed(true);
            failed = Some(reason);
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(STORE_RETRY_LONGEST);
        };
        if failed.is_some() {
            tracing::info!("store opened after a failed try");
            // Health must not name the old reason until the first poll has ended.
            signals.store_poll_result(None);
        }
        startup.serve(opened, uses_key_list).await;
    }

    /// The steps before anything can read the store, in their order. After a failure
    /// they can all be done again, and the error says for health what failed.
    fn open(
        &self,
        descriptor: &cortexkit_store_types::StorageDescriptor,
        source: &Source,
    ) -> Result<OpenedStore, StartupFailure> {
        use fusiform_module::restore::Restore;
        let restore = match &descriptor.backend {
            cortexkit_store_types::StorageBackend::Sqlite { path } => {
                Restore::prepare(std::path::Path::new(path)).map_err(StartupFailure::Restore)?
            }
            _ => None,
        };
        let key_lists = self.key_lists.clone().filter(|_| source.uses_key_list());
        let at_ms = now_ms();
        #[cfg(test)]
        let at_ms = self.move_aside_at_ms.unwrap_or(at_ms);
        let archive = if restore.is_none() {
            fusiform_store::move_aside_legacy_store(descriptor, at_ms).map_err(|error| {
                StartupFailure::archive(
                    format!("could not prepare store for startup: {error}"),
                    error.as_ref(),
                )
            })?
        } else {
            None
        };
        let mut store = match (CatalogStore::open_for_store(descriptor), &restore) {
            (Ok(store), _) => store,
            (Err(error), Some(restore)) => {
                return Err(StartupFailure::Restore(restore.open_failed(error)));
            }
            (Err(error), None) => {
                self.signals
                    .record_store_open_denied(error.open_permission_was_denied(descriptor));
                return Err(StartupFailure::Store(
                    format!("store did not open: {error}"),
                    health::store_cause(&error).map(Box::new),
                ));
            }
        };
        if let Some(restore) = &restore {
            restore
                .take_over(&store, descriptor)
                .map_err(StartupFailure::Restore)?;
        } else {
            fusiform_module::restore::clear_stale_copies(store.path(), None);
        }
        #[cfg(test)]
        if let Some(after_store_open) = self.after_store_open {
            after_store_open(&store);
        }

        let mut poller = source.clone().into_poller();
        if let Ok(poller) = &mut poller {
            #[cfg(not(test))]
            poller.use_vault(Arc::new(DaemonVault::default()));
            #[cfg(test)]
            if let Some(vault) = &self.vault {
                poller.use_vault(Arc::clone(vault));
            }
            if let Some(route) = key_lists {
                poller.use_daemon_lists(route);
            }
        }
        let cursor = store.latest_store_release().map_err(|error| {
            StartupFailure::Store(error.to_string(), health::store_cause(&error).map(Box::new))
        })?;
        if let Some(cursor) = &cursor {
            if let Ok(poller) = &poller {
                poller.block_unproven_start(&self.signals, cursor.release);
            }
            self.signals.record_store_applied_release(cursor.release);
        }
        let archived_version = archive
            .as_ref()
            .map_or(0, |archive| archive.catalog_version);
        let floor = (store.rates_version() as i64)
            .max(archived_version)
            .saturating_add(1);
        let startup_at = now_ms().max(floor);
        let rates_checkpoint =
            rates_checkpoint::Writer::for_build(store.path(), fusiform_protocol::BUILD_REV);
        let advance = rates_checkpoint::Writer::advance_at_start(
            rates_checkpoint.as_ref(),
            &mut store,
            startup_at,
            restore.is_none() && archive.is_none(),
        );
        if let Some(archive) = archive {
            let name = archive.archive_name.clone();
            advance
                .map_err(Into::into)
                .and_then(|_| archive.complete(&store))
                .map_err(|error| {
                    StartupFailure::archive(
                        format!("could not complete archive {name}: {error}"),
                        error.as_ref(),
                    )
                })?;
            tracing::warn!(name = %name, "moved the old models.dev database; starting with a fresh store");
            self.signals.record_legacy_store_moved_to(name);
        } else if let Err(e) = advance {
            warn_version_advance_failed(&e);
        }

        // Enroll the store with engram, the fleet's backup owner, by writing its
        // descriptor beside the database. Placed by the path the store actually
        // opened, so the descriptor's relative `store.db` names this database.
        // A failure is logged and makes health Degraded but does not stop the
        // module: a backup gap is not a reason to stop answering reads. That failure
        // counts until the process ends, so this step comes last: when the steps
        // before are done again, one that is over must not stay in health.
        enrollment::write_beside_store(store.path(), &self.signals);
        if let Some(restore) = restore {
            self.signals
                .set_restore_ack_pending(restore.finish().is_some());
        }
        Ok(OpenedStore {
            store: Arc::new(store),
            rates_checkpoint,
            poller,
            bootstrap: cursor.is_none(),
            startup_at,
        })
    }

    async fn serve(
        self,
        OpenedStore {
            store,
            rates_checkpoint,
            poller,
            bootstrap,
            startup_at,
        }: OpenedStore,
        uses_key_list: bool,
    ) {
        if let Some(checkpoint) = rates_checkpoint {
            tokio::spawn(checkpoint.run(Arc::clone(&store)));
        }
        #[cfg(not(test))]
        let trust_file = catalog_trust::installed_path();
        #[cfg(test)]
        let trust_file: Result<_, cortexkit_paths::PathsError> =
            Ok(store.path().with_file_name("catalog-trust.json"));
        // Without its poller, nobody can say what a key list permits. A trust
        // manager that did not start answers every request with the reason.
        let unusable = poller.as_ref().err().filter(|_| uses_key_list).cloned();
        match trust_file {
            Ok(_) if unusable.is_some() => {
                let reason = unusable.unwrap_or_default();
                self.signals
                    .catalog_trust
                    .record_result(Err(std::io::Error::other(reason)));
            }
            Ok(file) => {
                let root = poller.as_ref().ok().and_then(StorePoller::trust_root);
                let (check_store, signals) = (Arc::clone(&store), Arc::clone(&self.signals));
                if let Err(error) = tokio::task::spawn_blocking(move || {
                    // The manager keeps the result for health and status.
                    let _ = signals
                        .catalog_trust
                        .start(file, root, &check_store, startup_at);
                })
                .await
                {
                    self.signals
                        .catalog_trust
                        .record_result(Err(std::io::Error::other(error)));
                }
                tokio::spawn(catalog_trust::run_recheck(
                    Arc::clone(&store),
                    Arc::clone(&self.signals),
                ));
            }
            Err(error) => self
                .signals
                .catalog_trust
                .record_result(Err(std::io::Error::other(error))),
        }
        *self.store.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&store));
        self.signals.store_opened();
        tokio::spawn(check_store_after_start(
            Arc::clone(&store),
            Arc::clone(&self.signals),
            #[cfg(test)]
            self.store_check,
        ));
        // Do not gate catalog reads on what health takes over from the store, but
        // finish before a poll can write the same signals. The counts scan the era
        // table.
        let source_id = fusiform_core::SourceId::ModelsDev;
        let records = adopt(&store, &self.signals, move |signals, store| {
            signals.adopt_records(store, source_id);
        });
        records.await;
        #[cfg(test)]
        let before_counts = self.before_counts;
        let counts = adopt(&store, &self.signals, move |signals, store| {
            #[cfg(test)]
            if let Some(held) = before_counts {
                let _ = held.recv();
            }
            signals.adopt_counts(store, source_id);
        });
        if uses_key_list {
            // The first poll proves the stored catalog, and reads wait for that, so it
            // doesn't wait for the counts. Newer ones replace them, never the reverse.
            tokio::spawn(counts);
        } else {
            counts.await;
        }
        if !bootstrap {
            tokio::spawn(fusiform_module::catalog_bus::run_publisher(
                Arc::clone(&store),
                Arc::clone(&self.signals),
                fusiform_module::catalog_bus::CatalogBus::default(),
            ));
        }
        match poller {
            Ok(poller) => {
                if !bootstrap {
                    self.signals
                        .store_startup_status("waiting for verified store head".into());
                }
                let publisher = bootstrap.then(|| (Arc::clone(&store), Arc::clone(&self.signals)));
                tokio::spawn(poller.run(store, Arc::clone(&self.signals), move || {
                    if let Some((store, signals)) = publisher {
                        tokio::spawn(fusiform_module::catalog_bus::run_publisher(
                            store,
                            signals,
                            fusiform_module::catalog_bus::CatalogBus::default(),
                        ));
                    }
                }));
            }
            Err(error) => {
                self.signals.store_startup_status(error);
                self.signals.store_start_failed(false);
            }
        }
    }
}

/// Let health take over what the store knows, off the runtime.
fn adopt(
    store: &Arc<CatalogStore>,
    signals: &Arc<Signals>,
    read: impl FnOnce(&Signals, &CatalogStore) + Send + 'static,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    let (store, signals) = (Arc::clone(store), Arc::clone(signals));
    async move {
        let adopted = Arc::clone(&signals);
        let reading = tokio::task::spawn_blocking(move || read(&adopted, &store));
        if reading.await.is_err() {
            signals.adoption_failed();
        }
    }
}

async fn check_store_after_start(
    store: Arc<CatalogStore>,
    signals: Arc<Signals>,
    #[cfg(test)] store_check: Option<StoreCheck>,
) {
    tokio::time::sleep(STORE_QUICK_CHECK_DELAY).await;
    let checked_at_ms = now_ms();
    let started = Instant::now();
    // Use a read-pool connection on the blocking pool so the scan takes
    // neither the writer lock nor an async runtime thread.
    let result = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(check) = store_check {
            return check(&store);
        }
        store.quick_check()
    })
    .await
    .unwrap_or_else(|error| format!("quick_check task did not complete: {error}"));
    let duration_ms = started.elapsed().as_millis() as u64;
    tracing::info!(result = %result, duration_ms, "store quick_check");
    signals.record_store_quick_check(result, checked_at_ms, duration_ms);
}

/// A failed write here doesn't stop the reads, because the store is already open.
/// (Opening it takes a write of its own. On a full disk that one fails first, and
/// then nothing is read until a later try goes through.) After a restore the catalog
/// version is then lower than the last one served, until a later write goes through.
fn warn_version_advance_failed(e: &fusiform_store::CatalogError) {
    tracing::warn!(
        error = %e,
        "could not advance the catalog and rates versions at start, so readers that refetch on a version change may keep their previous copy"
    );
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
    use fusiform_module::store_poll::{KeyListError, KeyListReply};
    use fusiform_store::NewObservation;
    use subc_protocol::session::HealthStatus;

    #[tokio::test]
    async fn store_cursor_read_failure_before_install_is_failing() {
        let dir = tempfile::tempdir().unwrap();
        let mut module = Fusiform::new(
            Source::new("https://example.test/".into(), Vec::new()),
            Instant::now(),
        );
        module.after_store_open = Some(|store| {
            // Opening also reads the cursor. Fail only the later startup read.
            rusqlite::Connection::open(store.path())
                .unwrap()
                .execute("DROP TABLE store_release", [])
                .unwrap();
        });
        module
            .boot_after_hello(&hello_ack(store_descriptor(dir.path())))
            .unwrap()
            .await
            .unwrap();

        assert!(module.store.lock().unwrap().is_none());
        let report = fusiform_module::health::report(&module.signals, now_ms());
        assert_eq!(report.status, HealthStatus::Failing, "{report:?}");
        assert!(report.detail.unwrap().contains("store_release"));
    }

    #[tokio::test]
    async fn health_counts_silence_only_while_it_is_asked() {
        let source = Source::new("https://example.test/".into(), Vec::new());
        let module = Fusiform::new(source, Instant::now());
        module.signals.store_opened();
        module.signals.attempted(now_ms() - 10 * 60 * 60_000);
        let report = module.health().await;
        assert_eq!(report.status, HealthStatus::Degraded);
        let detail = report.detail.unwrap();
        assert_eq!(detail, "waiting for verified store head");
    }

    #[tokio::test]
    async fn a_store_that_stays_closed_says_what_a_person_can_do() {
        for (broken, says) in [
            ("newer", "run `ck upgrade`"),
            ("damaged", "move its store.db files to another folder"),
            ("folder", "open and change its files"),
            ("none", "run `ck module restart fusiform`"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("store.db");
            let mut ack = hello_ack(store_descriptor(dir.path()));
            match broken {
                "newer" => {
                    drop(CatalogStore::open_for_store(&store_descriptor(dir.path())).unwrap());
                    let conn = rusqlite::Connection::open(&path).unwrap();
                    let insert = "INSERT INTO cortexkit_schema_version VALUES (?1, 2147483647, 0)";
                    conn.execute(insert, [fusiform_store::schema::NAMESPACE])
                        .unwrap();
                }
                "damaged" => std::fs::write(&path, [7; 8192]).unwrap(),
                "folder" => std::fs::create_dir(&path).unwrap(),
                _ => ack.storage = None,
            }
            let source = Source::new("http://127.0.0.1:1/".into(), Source::default().keys);
            let module = Fusiform::new(source, Instant::now());
            module.boot_after_hello(&ack).unwrap().await.unwrap();
            let report = module.health().await;
            assert_eq!(report.status, HealthStatus::Failing, "{broken}");
            let summary = report.summary.unwrap();
            assert!(
                summary.contains(says),
                "{broken}: {summary} {:?}",
                report.detail
            );
        }
    }

    #[tokio::test]
    async fn damaged_store_health_names_catalog_impact_then_the_library_cause() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("store.db"), [7; 8192]).unwrap();
        let module = Fusiform::new(
            Source::new("http://127.0.0.1:1/".into(), Source::default().keys),
            Instant::now(),
        );
        module
            .boot_after_hello(&hello_ack(store_descriptor(dir.path())))
            .unwrap()
            .await
            .unwrap();

        let answer = serde_json::to_value(module.health_answer().await).unwrap();
        assert_eq!(answer["op"], "health.check");
        assert_eq!(answer["status"], "failing");
        assert_eq!(answer["causes"][0]["code"], "data_damaged_closed");
        assert!(answer["causes"][0].get("module").is_none());
        assert_eq!(answer["causes"][1]["code"], "database_damaged");
        assert_eq!(answer["causes"][1]["module"], "cortexkit-store");
    }

    /// A folder with the name of SQLite's log file stands for a full disk: the file
    /// can't be created, and the reason passes.
    #[tokio::test(start_paused = true)]
    async fn a_store_that_could_not_be_written_opens_later_without_a_restart() {
        use std::time::Duration;
        for has_release in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let descriptor = store_descriptor(dir.path());
            let store = CatalogStore::open_for_store(&descriptor).unwrap();
            if has_release {
                apply_first_release(&store);
            }
            let epoch = store.epoch();
            drop(store);
            let log = dir.path().join("store.db-wal");
            std::fs::create_dir(&log).unwrap();

            let source = Source::new("http://127.0.0.1:1/".into(), Source::default().keys);
            let module = Fusiform::new(source, Instant::now());
            let ack = hello_ack(descriptor);
            let startup = module.boot_after_hello(&ack).unwrap();
            tokio::time::sleep(Duration::from_secs(600)).await;
            let report = module.health().await;
            assert_eq!(report.status, HealthStatus::Failing);
            let detail = report.detail.unwrap();
            assert!(detail.contains("unable to open database file"), "{detail}");
            assert!(detail.contains(STORE_RETRY_DETAIL), "{detail}");
            let summary = report.summary.unwrap();
            assert!(summary.contains("keeps trying by itself"), "{summary}");
            let read = module.handle_tool(Vec::new()).await;
            assert!(
                matches!(&read, HandlerOutcome::ErrorWithDetail { code, .. } if code == "unavailable")
            );
            assert!(module.boot_after_hello(&ack).is_none());

            std::fs::remove_dir(&log).unwrap();
            let opened = tokio::time::timeout(Duration::from_secs(61), startup).await;
            opened.expect("the next try is late").unwrap();
            let status = read_reply(&module, br#"{"name":"catalog.status"}"#).await;
            assert_eq!(
                status["store"]["release"].as_u64(),
                has_release.then_some(1)
            );
            let report = module.health().await;
            assert_eq!(report.status, HealthStatus::Degraded);
            let detail = report.detail.unwrap();
            assert!(!detail.contains("database file"), "{detail}");

            // Each try took the writer's lease, which counts them: seven in about the
            // first minute, then one a minute.
            let store = module.store.lock().unwrap().clone().unwrap();
            let tries = store.epoch() - epoch;
            assert!((14..=18).contains(&tries), "{tries} tries in ten minutes");
        }
    }

    static HELD_OPEN: Mutex<Option<std::sync::mpsc::Receiver<()>>> = Mutex::new(None);
    static OPEN_TIMED_OUT: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    #[tokio::test]
    async fn opening_a_slow_store_does_not_block_the_runtime() {
        use std::sync::{atomic::Ordering, mpsc};

        let dir = tempfile::tempdir().unwrap();
        let mut module = Fusiform::new(
            Source::new("http://127.0.0.1:1/".into(), Source::default().keys),
            Instant::now(),
        );
        let (release, held) = mpsc::channel();
        *HELD_OPEN.lock().unwrap() = Some(held);
        // Give up after a while, so that a blocked runtime fails this test instead
        // of stopping it for good.
        module.after_store_open = Some(|_| {
            let held = HELD_OPEN.lock().unwrap().take().unwrap();
            let waited = held.recv_timeout(std::time::Duration::from_secs(5));
            OPEN_TIMED_OUT.store(
                waited == Err(mpsc::RecvTimeoutError::Timeout),
                Ordering::Relaxed,
            );
        });
        let startup = module
            .boot_after_hello(&hello_ack(store_descriptor(dir.path())))
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        module.health().await;
        assert!(!startup.is_finished());
        drop(release);
        startup.await.unwrap();
        assert!(
            !OPEN_TIMED_OUT.load(Ordering::Relaxed),
            "a timer of the runtime waited for the store"
        );
        assert!(module.store.lock().unwrap().is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn health_answers_while_a_catalog_page_waits_for_sqlite() {
        use std::{future::ready, sync::mpsc, thread, time::Duration};

        let dir = tempfile::tempdir().unwrap();
        fusiform_store::test_support::skip_fsync_in(dir.path());
        let store = Arc::new(CatalogStore::open(&store_descriptor(dir.path())).unwrap());
        fusiform_module::seed::seed_if_empty(&store).unwrap();
        let module = Fusiform::new(Source::default(), Instant::now());
        module.signals.record_store_applied_release(1);
        *module.store.lock().unwrap() = Some(Arc::clone(&store));

        let (held, readers_held) = mpsc::channel();
        let mut release_readers = Vec::new();
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let store = Arc::clone(&store);
                let held = held.clone();
                let (release, until) = mpsc::channel::<()>();
                release_readers.push(release);
                thread::spawn(move || {
                    store
                        .with_read_snapshot(|| {
                            held.send(()).unwrap();
                            let _ = until.recv();
                        })
                        .unwrap();
                })
            })
            .collect();
        for _ in &readers {
            readers_held.recv_timeout(Duration::from_secs(5)).unwrap();
        }

        // A watchdog off the runtime releases the SQLite readers even if an
        // inline catalog read stalls the only runtime worker.
        let (answered, health_done) = mpsc::channel();
        let watchdog = thread::spawn(move || {
            let responsive = health_done.recv_timeout(Duration::from_secs(5)).is_ok();
            drop(release_readers);
            responsive
        });
        let page = read_reply(
            &module,
            br#"{"name":"catalog.get","arguments":{"paged":true}}"#,
        );
        tokio::pin!(page);
        tokio::select! {
            biased;
            reply = &mut page => panic!("catalog read finished while SQLite readers were held: {reply:?}"),
            () = ready(()) => {}
        }
        let health = module.health().await;
        assert_eq!(health.metrics.unwrap()["store_applied_release"], 1);
        let _ = answered.send(());
        assert!(watchdog.join().unwrap(), "health did not answer in time");
        for reader in readers {
            reader.join().unwrap();
        }
        assert!(page.await["next_page_token"].is_string());
    }

    const ARCHIVE: &str = "store.models-dev-20231114T221320Z.db";

    pub(super) fn store_descriptor(dir: &std::path::Path) -> StorageDescriptor {
        StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.join("store.db").to_string_lossy().into_owned(),
            },
        }
    }

    fn legacy_store(dir: &std::path::Path) -> (StorageDescriptor, u64) {
        let path = dir.join("store.db");
        let descriptor = store_descriptor(dir);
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

    pub(super) fn hello_ack(descriptor: StorageDescriptor) -> ModuleHelloAckBody {
        ModuleHelloAckBody {
            negotiated_ver: 1,
            subc_ops: Vec::new(),
            subc_capabilities: vec!["config.gate".into()],
            storage: Some(serde_json::to_value(descriptor).unwrap()),
            machine_id: None,
            resume_token: None,
        }
    }

    async fn start(descriptor: StorageDescriptor) -> Fusiform {
        let source = Source::new("http://127.0.0.1:1/".into(), Source::default().keys);
        let mut module = Fusiform::new(source, Instant::now());
        module.move_aside_at_ms = Some(1_700_000_000_000);
        let ack = hello_ack(descriptor);
        module.boot_after_hello(&ack).unwrap().await.unwrap();
        module
    }

    #[tokio::test]
    async fn hello_ack_starts_the_store_with_config_declared_but_no_view() {
        let dir = tempfile::tempdir().unwrap();
        let descriptor = store_descriptor(dir.path());
        let module = start(descriptor.clone()).await;
        assert!(
            module.config_declaration().is_some(),
            "declare the settings schema"
        );
        assert!(module.signals.store_is_open());
        assert!(module.boot_after_hello(&hello_ack(descriptor)).is_none());
    }

    #[tokio::test]
    async fn catalog_trust_upgrade_starts_verified_without_interrupting_existing_readers() {
        let dir = tempfile::tempdir().unwrap();
        let descriptor = store_descriptor(dir.path());
        let store = CatalogStore::open_for_store(&descriptor).unwrap();
        apply_first_release(&store);
        drop(store);

        let module = start(descriptor).await;
        let reply = read_reply(&module, br#"{"name":"catalog.status"}"#).await;
        let trust = &reply["trust"];
        assert_eq!(
            trust["state"], "verified",
            "an existing catalog is not pending"
        );
        assert_eq!(
            trust["since_ms"], 0,
            "rollout must not invalidate id-less copies"
        );
        let file: fusiform_protocol::CatalogTrust =
            serde_json::from_slice(&std::fs::read(dir.path().join("catalog-trust.json")).unwrap())
                .unwrap();
        assert_eq!(trust["id"], file.id);
        assert_eq!(file.state, fusiform_protocol::CatalogTrustState::Verified);
    }

    struct Daemon(
        Result<Vec<u8>, &'static str>,
        std::sync::atomic::AtomicUsize,
    );

    #[async_trait]
    impl KeyListRoute for Daemon {
        async fn get(&self, _: bool) -> Result<KeyListReply, KeyListError> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match &self.0 {
                Ok(list) => Ok(KeyListReply {
                    envelope: Some(String::from_utf8(list.clone()).unwrap()),
                    refresh: None,
                }),
                Err(code) => Err(KeyListError((*code).into())),
            }
        }
    }

    #[tokio::test]
    async fn catalog_trust_startup_without_a_key_list_never_asks_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon(Err("busy"), Default::default()));
        let mut module = Fusiform::new(
            Source::new("http://127.0.0.1:1/".into(), Source::default().keys),
            Instant::now(),
        );
        module.key_lists = Some(daemon.clone());
        module
            .boot_after_hello(&hello_ack(store_descriptor(dir.path())))
            .unwrap()
            .await
            .unwrap();
        assert_eq!(daemon.1.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// Only the vault knows what the stored rows were proven to be.
    #[tokio::test]
    async fn catalog_trust_startup_under_a_key_list_says_nothing_without_the_vault() {
        for file_exists in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let descriptor = store_descriptor(dir.path());
            let store = CatalogStore::open_for_store(&descriptor).unwrap();
            apply_first_release(&store);
            drop(store);
            let file = dir.path().join("catalog-trust.json");
            if file_exists {
                // Left by the build before, which used pinned keys.
                start(descriptor.clone()).await;
            }
            let before = std::fs::read(&file).ok();

            let source = Source::with_trust_root(
                "http://127.0.0.1:1/".into(),
                fake_daemon::trust_root(),
                None,
            );
            let module = Fusiform::new(source, Instant::now());
            module
                .boot_after_hello(&hello_ack(descriptor))
                .unwrap()
                .await
                .unwrap();
            let read = module.handle_tool(Vec::new()).await;
            assert!(
                matches!(&read, HandlerOutcome::ErrorWithDetail { code, .. } if code == "unavailable"),
                "{read:?}"
            );
            assert_eq!(std::fs::read(&file).ok(), before);
        }
    }

    /// Counting reads the whole history, and the proof that opens reads must not wait
    /// for that.
    #[tokio::test]
    async fn catalog_trust_startup_serves_a_proven_catalog_before_its_models_are_counted() {
        const GET: &[u8] = br#"{"name":"catalog.get","arguments":{"provider_id":"zeta"}}"#;
        let dir = tempfile::tempdir().unwrap();
        let descriptor = store_descriptor(dir.path());
        let vault = Arc::new(fake_daemon::Vault::default());
        let list = fake_daemon::sign_key_list(1, &[(fake_daemon::KEY_ID, "active")]);
        let (url, catalog) = fake_daemon::serve_catalog(Some(list)).await;
        let source = || Source::with_trust_root(url.clone(), fake_daemon::trust_root(), None);
        let store = Arc::new(CatalogStore::open_for_store(&descriptor).unwrap());
        let mut poller = source().into_poller().unwrap();
        poller.use_vault(vault.clone());
        poller.poll(&store).await.unwrap();
        drop((poller, store));
        fake_daemon::stop(catalog).await;

        let mut module = Fusiform::new(source(), Instant::now());
        module.vault = Some(vault);
        let (count, held) = std::sync::mpsc::channel();
        module.before_counts = Mutex::new(Some(held));
        let _startup = module.boot_after_hello(&hello_ack(descriptor)).unwrap();
        let patience = std::time::Duration::from_secs(20);
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(5));
        let served = tokio::time::timeout(patience, async {
            while !matches!(
                module.handle_tool(GET.to_vec()).await,
                HandlerOutcome::Response(_)
            ) {
                pause().await;
            }
        });
        served.await.expect("reads waited for the counts");
        assert_eq!(module.signals.model_counts(), (None, None));
        let metrics = module.health().await.metrics.unwrap();
        for unknown in ["model_count", "models_priced", "last_write_age_ms"] {
            assert!(metrics[unknown].is_null(), "{unknown}: {metrics}");
        }
        assert!(!metrics["observation_age_ms"].is_null());

        drop(count);
        let counted = tokio::time::timeout(patience, async {
            while module.signals.model_counts().0.is_none() {
                pause().await;
            }
        });
        counted.await.expect("the counts arrive");
    }

    /// Without its poller, nobody can say what the key list permits.
    #[tokio::test]
    async fn catalog_trust_startup_without_a_poller_for_the_key_list_serves_nothing() {
        for with_root in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let descriptor = store_descriptor(dir.path());
            let store = CatalogStore::open_for_store(&descriptor).unwrap();
            apply_first_release(&store);
            drop(store);
            let file = dir.path().join("catalog-trust.json");
            let source = if with_root {
                Source::with_trust_root("no address".into(), fake_daemon::trust_root(), None)
            } else {
                Source::new("no address".into(), Source::default().keys)
            };
            let module = Fusiform::new(source, Instant::now());
            module
                .boot_after_hello(&hello_ack(descriptor.clone()))
                .unwrap()
                .await
                .unwrap();
            let read = module.handle_tool(Vec::new()).await;
            if with_root {
                let HandlerOutcome::ErrorWithDetail { code, message, .. } = read else {
                    panic!("served without a key list: {read:?}");
                };
                assert_eq!(code, "unavailable");
                assert!(message.contains("invalid store URL"), "{message}");
                let health = module.health().await;
                assert!(health.detail.unwrap().contains("invalid store URL"));
                assert!(!file.exists(), "nothing was checked");
            } else {
                assert!(matches!(read, HandlerOutcome::Response(_)), "{read:?}");
            }
            assert!(module
                .boot_after_hello(&hello_ack(descriptor.clone()))
                .is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn catalog_trust_reads_survive_a_failed_quick_check() {
        let dir = tempfile::tempdir().unwrap();
        let descriptor = store_descriptor(dir.path());
        let store = CatalogStore::open_for_store(&descriptor).unwrap();
        apply_first_release(&store);
        drop(store);

        let module = Fusiform::new(
            Source::new("http://127.0.0.1:1/".into(), Source::default().keys),
            Instant::now(),
        );
        let (entered, checking) = tokio::sync::oneshot::channel();
        let (finish, held) = tokio::sync::oneshot::channel();
        *module.store_check.lock().unwrap() = Some(Box::new(move |_| {
            entered.send(()).unwrap();
            let _ = held.blocking_recv();
            "injected check failure".into()
        }));
        let startup = module.boot_after_hello(&hello_ack(descriptor)).unwrap();
        checking.await.unwrap();

        const GET: &[u8] = br#"{"name":"catalog.get","arguments":{"provider_id":"opencode","model_id":"signed-fixture"}}"#;
        let catalog = read_reply(&module, GET).await;
        assert!(catalog["models"]["opencode/signed-fixture"].is_object());
        let report = module.health().await;
        assert_ne!(report.status, HealthStatus::Failing);
        assert!(report.metrics.unwrap()["store_quick_check"].is_null());

        finish.send(()).unwrap();
        startup.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while module.signals.store_quick_check().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let report = module.health().await;
        assert_eq!(report.status, HealthStatus::Degraded);
        assert!(report.detail.unwrap().contains("injected check failure"));
        let status = read_reply(&module, br#"{"name":"catalog.status"}"#).await;
        let catalog = read_reply(&module, GET).await;
        assert_eq!(status["trust"]["state"], "verified");
        assert_eq!(catalog["trust_id"], status["trust"]["id"]);
        assert!(dir.path().join("catalog-trust.json").exists());
    }

    #[tokio::test]
    async fn fresh_bootstrap_catalog_get_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let module = start(store_descriptor(dir.path())).await;
        let reply = module
            .handle_tool(
                br#"{"name":"catalog.get","arguments":{"provider_id":"opencode"}}"#.to_vec(),
            )
            .await;
        assert!(
            matches!(&reply, HandlerOutcome::ErrorWithDetail { code, .. } if code == "unavailable"),
            "expected unavailable before the first release, got {}",
            match &reply {
                HandlerOutcome::Response(_) => "a successful catalog response".into(),
                other => format!("{other:?}"),
            }
        );
        for name in fusiform_module::route::TOOLS {
            if *name == "catalog.status" {
                continue;
            }
            let body = serde_json::to_vec(&serde_json::json!({"name": name})).unwrap();
            let reply = module.handle_tool(body).await;
            assert!(
                matches!(reply, HandlerOutcome::ErrorWithDetail { code, .. } if code == "unavailable"),
                "{name}"
            );
        }
        let status = read_reply(&module, br#"{"name":"catalog.status"}"#).await;
        assert!(status["store"]["release"].is_null());
        assert_eq!(status["model_count"], 0);
        assert_eq!(status["era_count"], 0);
        let health = module.health().await;
        assert_eq!(health.status, HealthStatus::Degraded);
        let metrics = health.metrics.unwrap();
        assert!(metrics["store_applied_release"].is_null());
        assert_eq!(metrics["model_count"], 0);
    }

    #[tokio::test]
    async fn fresh_bootstrap_never_serves_a_snapshot_only_identity() {
        const GET: &[u8] = br#"{"name":"catalog.get","arguments":{"provider_id":"opencode","model_id":"minimax-h3-image","include_retired":true}}"#;
        let dir = tempfile::tempdir().unwrap();
        let module = start(store_descriptor(dir.path())).await;
        let before = module.handle_tool(GET.to_vec()).await;
        let store = module.store.lock().unwrap().clone().unwrap();
        apply_first_release(&store);
        module.signals.record_store_applied_release(1);
        module
            .signals
            .catalog_trust
            .first_release_committed(&store)
            .unwrap();
        let after = module.handle_tool(GET.to_vec()).await;
        for reply in [before, after] {
            if let HandlerOutcome::Response(bytes) = reply {
                let catalog: fusiform_protocol::CatalogGetResponse =
                    serde_json::from_slice(&bytes).unwrap();
                assert!(
                    !catalog.models.contains_key("opencode/minimax-h3-image"),
                    "served an identity that never appeared in a signed release"
                );
            }
        }
        let first = read_reply(
            &module,
            br#"{"name":"catalog.get","arguments":{"include_retired":true}}"#,
        )
        .await;
        assert!(first["models"].get("opencode/signed-fixture").is_some());
        for model in [
            "opencode/minimax-h3-image",
            "opencode/minimax-h3-image-highspeed",
        ] {
            assert!(first["models"].get(model).is_none());
        }
    }

    async fn read_reply(module: &Fusiform, body: &[u8]) -> serde_json::Value {
        let reply = module.handle_tool(body.to_vec()).await;
        let HandlerOutcome::Response(bytes) = reply else {
            panic!("tool must reply: {reply:?}");
        };
        serde_json::from_slice(&bytes).unwrap()
    }

    fn ownerless_predecessor(dir: &std::path::Path) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(dir.join("store.db")).unwrap();
        // Recreate the 0.2.5 ledger and fence, without an owner table. The old
        // crate links a different SQLite version and cannot be a dev dependency.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE cortexkit_schema_version (
                 namespace TEXT NOT NULL,
                 version INTEGER NOT NULL,
                 applied_at_unix INTEGER NOT NULL,
                 PRIMARY KEY (namespace, version)
             );
             CREATE TABLE cortexkit_fence (
                 id INTEGER PRIMARY KEY CHECK (id = 0),
                 epoch INTEGER NOT NULL
             );
             INSERT INTO cortexkit_fence (id, epoch) VALUES (0, 1);",
        )
        .unwrap();
        for migration in &fusiform_store::schema::MIGRATIONS[..15] {
            conn.execute_batch(migration.statements).unwrap();
            conn.execute(
                "INSERT INTO cortexkit_schema_version (namespace, version, applied_at_unix)
                 VALUES (?1, ?2, 1700000000)",
                rusqlite::params![fusiform_store::schema::NAMESPACE, migration.version],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO observation (source, observed_at_ms, outcome, normalized_hash)
             VALUES ('models.dev', 100, 'unchanged', 'h100')",
            [],
        )
        .unwrap();
        assert!(!conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'cortexkit_owner')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap());
        conn
    }

    #[tokio::test]
    async fn store_startup_archives_the_ownerless_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        drop(ownerless_predecessor(dir.path()));

        let module = start(store_descriptor(dir.path())).await;
        assert!(
            dir.path().join(ARCHIVE).is_file(),
            "startup must archive the ownerless predecessor; {:?}",
            module.health().await.detail
        );
        assert!(module.store.lock().unwrap().is_some());
    }

    async fn assert_ownerless_store_not_archived(change: &str, opens: bool) {
        let dir = tempfile::tempdir().unwrap();
        let conn = ownerless_predecessor(dir.path());
        conn.execute_batch(change).unwrap();
        drop(conn);

        let module = start(store_descriptor(dir.path())).await;
        assert!(!dir.path().join(ARCHIVE).exists());
        assert!(!dir.path().join("store.db.archive-pending").exists());
        assert!(dir.path().join("store.db").is_file());
        let status = module.health().await;
        assert_eq!(module.store.lock().unwrap().is_some(), opens, "{status:?}");
        if !opens {
            assert_eq!(status.status, HealthStatus::Failing, "{status:?}");
        }
    }

    #[tokio::test]
    async fn store_startup_does_not_archive_ownerless_history_without_catalog_versions() {
        assert_ownerless_store_not_archived(
            "UPDATE cortexkit_schema_version SET namespace = 'other'",
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn store_startup_does_not_archive_ownerless_history_with_unknown_catalog_version() {
        assert_ownerless_store_not_archived(
            "INSERT INTO cortexkit_schema_version VALUES ('catalog', 2147483647, 1700000000)",
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn store_startup_does_not_archive_ownerless_history_with_a_release_cursor() {
        assert_ownerless_store_not_archived(
            "INSERT INTO store_release VALUES (1, printf('%064d', 1), printf('%064d', 2), 100)",
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn store_startup_does_not_archive_ownerless_empty_history() {
        assert_ownerless_store_not_archived(
            "DELETE FROM observation;
             DELETE FROM curated_model_era;
             DELETE FROM fact_override_era;
             DELETE FROM cache_lifetime_era;
             DELETE FROM quality_grade_era;
             DELETE FROM model_mark_era;",
            true,
        )
        .await;
    }

    fn stage_archive_intent(dir: &std::path::Path, name: &str, version: i64) {
        std::fs::write(
            dir.join("store.db.archive-pending"),
            serde_json::to_vec(&serde_json::json!({
                "archive_name": name,
                "catalog_version": version,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    async fn assert_store_archive_restart_preserves_wal(has_shm: bool, moved: &[&str]) {
        let dir = tempfile::tempdir().unwrap();
        let (descriptor, _) = legacy_store(dir.path());
        let interrupted = "store.models-dev-20231114T221319Z.db";
        if !has_shm {
            std::fs::remove_file(dir.path().join("store.db-shm")).unwrap();
        }
        stage_archive_intent(dir.path(), interrupted, 0);
        for suffix in moved {
            std::fs::rename(
                dir.path().join(format!("store.db{suffix}")),
                dir.path().join(format!("{interrupted}{suffix}")),
            )
            .unwrap();
        }

        let module = start(descriptor).await;
        let status = module.health().await;
        assert!(module.store.lock().unwrap().is_some(), "{status:?}");
        let archive = dir.path().join(interrupted);
        let historical = rusqlite::Connection::open_with_flags(
            if archive.is_file() {
                archive
            } else {
                dir.path().join(ARCHIVE)
            },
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
        assert_eq!(instants, [100, 300], "archive must retain the WAL change");
        assert!(dir.path().join(interrupted).is_file());
        assert!(!dir.path().join(ARCHIVE).exists());
        assert!(!dir.path().join("store.db.archive-pending").exists());
    }

    #[tokio::test]
    async fn store_archive_restart_after_wal_preserves_all_commits() {
        assert_store_archive_restart_preserves_wal(true, &["-wal"]).await;
    }

    #[tokio::test]
    async fn store_archive_restart_after_shm_preserves_all_commits() {
        assert_store_archive_restart_preserves_wal(true, &["-wal", "-shm"]).await;
    }

    #[tokio::test]
    async fn store_archive_restart_before_main_without_shm_preserves_all_commits() {
        assert_store_archive_restart_preserves_wal(false, &["-wal"]).await;
    }

    /// Older builds could leave a part of the intent under its final name.
    #[tokio::test]
    async fn store_archive_restart_writes_an_unreadable_intent_again() {
        for part in ["", r#"{"archive_name":"store.models-dev-2023"#] {
            let dir = tempfile::tempdir().unwrap();
            let (descriptor, _) = legacy_store(dir.path());
            let pending = dir.path().join("store.db.archive-pending");
            let temp = dir.path().join(".store.db.archive-pending.tmp");
            std::fs::write(&pending, part).unwrap();
            std::fs::write(&temp, "{").unwrap();

            let module = start(descriptor).await;
            let status = module.health().await;
            assert!(module.store.lock().unwrap().is_some(), "{status:?}");
            let historical = rusqlite::Connection::open_with_flags(
                dir.path().join(ARCHIVE),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let newest: i64 = historical
                .query_row("SELECT MAX(observed_at_ms) FROM observation", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(newest, 300, "archive must retain the WAL change");
            assert!(!pending.exists());
            assert!(!temp.exists());
        }
    }

    #[tokio::test]
    async fn store_archive_restart_stops_on_an_unreadable_intent_after_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let (descriptor, _) = legacy_store(dir.path());
        let pending = dir.path().join("store.db.archive-pending");
        std::fs::write(&pending, "{").unwrap();
        let moved = dir.path().join(format!("{ARCHIVE}-wal"));
        std::fs::rename(dir.path().join("store.db-wal"), &moved).unwrap();

        let module = start(descriptor).await;
        assert!(module.store.lock().unwrap().is_none());
        let report = module.health().await;
        assert_eq!(report.status, HealthStatus::Failing, "{report:?}");
        let detail = report.detail.unwrap();
        assert!(detail.contains(&pending.display().to_string()), "{detail}");
        // Someone who stops at the first step must not have deleted the file yet.
        let rename = detail.find("first rename it back to store.db-wal");
        let delete = detail.find("Then delete this file and start again");
        assert!(rename.is_some() && rename < delete, "{detail}");
        assert_eq!(std::fs::read(&pending).unwrap(), b"{");
        assert!(moved.is_file());
        assert!(dir.path().join("store.db").is_file());
        assert!(!dir.path().join("store.db-wal").exists());
    }

    #[tokio::test]
    async fn store_archive_restart_after_main_keeps_fresh_store_and_advances_versions() {
        const OLD_VERSION: i64 = 9_000_000_000_000;
        let dir = tempfile::tempdir().unwrap();
        let (descriptor, _) = legacy_store(dir.path());
        let old = CatalogStore::open(&descriptor).unwrap();
        old.advance_catalog_version_at_start(Timestamp(OLD_VERSION))
            .unwrap();
        drop(old);
        let interrupted = "store.models-dev-20231114T221319Z.db";
        stage_archive_intent(dir.path(), interrupted, OLD_VERSION);
        for suffix in ["-wal", "-shm", ""] {
            let from = dir.path().join(format!("store.db{suffix}"));
            if from.exists() {
                std::fs::rename(from, dir.path().join(format!("{interrupted}{suffix}"))).unwrap();
            }
        }

        // Simulate a stop after the new database was created but before its version advanced.
        let fresh = CatalogStore::open_for_store(&descriptor).unwrap();
        assert_eq!(fresh.catalog_version().unwrap(), 0);
        drop(fresh);
        let module = start(descriptor).await;
        let store = module.store.lock().unwrap().clone().unwrap();
        assert!(store.catalog_version().unwrap() > OLD_VERSION);
        assert!(store.rates_version() > OLD_VERSION as u64);
        assert!(!dir.path().join(ARCHIVE).exists());
        assert!(dir.path().join(interrupted).is_file());
        assert!(!dir.path().join("store.db.archive-pending").exists());
    }

    #[tokio::test]
    async fn store_cutover_advances_versions_past_the_archived_store() {
        const OLD_VERSION: i64 = 9_000_000_000_000;
        const STATUS: &[u8] = br#"{"name":"catalog.status","arguments":{"polls":0}}"#;
        let dir = tempfile::tempdir().unwrap();
        let (descriptor, _) = legacy_store(dir.path());
        let old = CatalogStore::open(&descriptor).unwrap();
        old.advance_catalog_version_at_start(Timestamp(OLD_VERSION))
            .unwrap();
        assert_eq!(old.catalog_version().unwrap(), OLD_VERSION);
        drop(old);
        assert!(now_ms() < OLD_VERSION);
        let module = start(descriptor).await;
        let starting = read_reply(&module, STATUS).await;
        assert_eq!(starting["legacy_store_moved_to"], ARCHIVE);
        assert!(starting["store"]["release"].is_null());

        let selected = module.store.lock().unwrap().clone().unwrap();
        apply_first_release(&selected);
        let signed = read_reply(&module, STATUS).await;
        assert_eq!(signed["store"]["release"], 1);
        let versions = [starting, signed].map(|reply| reply["catalog_version"].as_i64().unwrap());
        assert!(
            versions.into_iter().all(|version| version > OLD_VERSION),
            "startup and signed versions {versions:?} must both exceed archived {OLD_VERSION}"
        );
    }

    pub(super) fn apply_first_release(store: &CatalogStore) {
        let at = now_ms();
        let era = serde_json::json!({
            "id": 1, "source": "models.dev", "provider_id": "opencode",
            "model_id": "signed-fixture", "fact_key": "existence", "value_json": "\"present\"",
            "boundary_kind": "seed", "boundary_at_ms": at,
        });
        store
            .apply_store_releases(
                Some(&[("era".into(), vec![era.as_object().unwrap().clone()])].into()),
                &[fusiform_store::ReleaseArrival {
                    published_at_ms: at,
                    release: fusiform_store::StoreRelease {
                        release: 1,
                        state_hash: "a".repeat(64),
                        curation_hash: "b".repeat(64),
                        applied_at_ms: at,
                    },
                    rows: fusiform_store::ImportedTables::new(),
                    upstream: None,
                }],
            )
            .unwrap();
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

        let status = read_reply(
            &module,
            br#"{"name":"catalog.status","arguments":{"polls":0}}"#,
        )
        .await;
        assert_eq!(status["source"], "models.dev");
        assert!(status["store"]["release"].is_null());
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
