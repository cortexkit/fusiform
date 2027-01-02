#![deny(unsafe_code)]

//! The ck-fusiform daemon's logic, as a library.
//!
//! The binary is a thin `main` over this crate rather than the other way
//! around, so integration tests link the same code the daemon runs. The
//! alternative — a binary-only crate with tests pulling modules in by path —
//! compiles every module twice, once per target, and each copy sees the other's
//! exports as unused.

pub mod aliases;
pub mod allocator;
pub mod attachment_limits;
pub mod billing_planes;
pub mod cache_lifetimes;
pub mod canonical_links;
pub mod catalog_bus;
pub mod catalog_trust;
/// The published list, also available from `ck-fusiform --causes`.
pub const CAUSES_JSON: &[u8] = include_bytes!("../causes-fusiform.json");

mod charge_basis;
pub mod creators;
mod credit_billing;
pub mod curated_models;
pub mod curation;
pub mod doctor;
pub mod enrollment;
pub mod fact_overrides;
mod files;
pub mod health;
pub mod input_audio;
mod job_thread;
pub mod logging;
pub mod login_methods;
pub mod management;
pub mod model_lineage;
#[cfg(feature = "test-support")]
mod normalization;
pub mod output_audio;
pub mod plan_prices;
pub mod quota_pools;
#[doc(hidden)]
pub mod rates_checkpoint;
mod request_log;
pub mod restore;
pub mod route;
#[cfg(feature = "test-support")]
pub mod seed;
pub mod signals;
pub mod source;
pub mod speed_twins;
pub mod store_poll;
pub mod temperature_ranges;
mod time_windows;
#[cfg(feature = "trial-key-list")]
pub mod trial;
pub mod wire_corrections;
pub mod wire_families;

use std::sync::Arc;

use fusiform_protocol::{
    CatalogTrust, CatalogTrustState, CatalogTrustStatus, CatalogWithdrawnDetail, ToolResponse,
};
use fusiform_store::CatalogStore;
use job_thread::{JobError, JobThread};
use subc_client_rs::HandlerOutcome;
use subc_protocol::manifest::{
    Concurrency, ExecutionMode, ManagementOperation, ManagementOperationKind, ModuleManifest,
    ProviderRole, Tool, TrustTier,
};
use subc_protocol::PROTOCOL_VERSION;

/// Run synchronous request work without blocking the runtime's connection reader.
///
/// Reads and JSON rendering can be slow; keeping them on the blocking pool lets
/// binds, health replies and other connections continue to progress.
pub async fn run_off_reader<F>(work: F) -> HandlerOutcome
where
    F: FnOnce() -> HandlerOutcome + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(outcome) => outcome,
        Err(error) => HandlerOutcome::Error {
            code: "internal".to_string(),
            message: if error.is_panic() {
                format!("catalog request panicked: {error}")
            } else {
                format!("catalog request task did not complete: {error}")
            },
        },
    }
}

pub(crate) const FIRST_CATALOG_PENDING: &str =
    "Model Catalog is downloading its first catalog; try again shortly";

fn first_catalog_pending(signals: &signals::Signals) -> HandlerOutcome {
    catalog_unavailable(
        signals,
        lasting_failure(signals, "download its first catalog")
            .unwrap_or(FIRST_CATALOG_PENDING.into()),
    )
}

/// After some failed tries in a row, "try again shortly" is no longer true. The
/// sentence then says where the reason stands. Before that, `None`.
fn lasting_failure(signals: &signals::Signals, what: &str) -> Option<String> {
    use store_poll::PollFailure;
    if signals.store_poll_failures() < health::FAILURE_STREAK_DEGRADED {
        return None;
    }
    let sign_in = match signals.store_poll_failure_kind() {
        Some(PollFailure::Certificate) => {
            "If this network has a sign-in page, open it in your browser first. "
        }
        _ => "",
    };
    Some(format!(
        "Model Catalog can't {what}. {sign_in}Run `ck models status` to see why."
    ))
}

pub fn catalog_unavailable(
    signals: &signals::Signals,
    message: impl Into<String>,
) -> HandlerOutcome {
    catalog_refusal(signals, "unavailable", message.into(), None)
}

fn catalog_refusal(
    signals: &signals::Signals,
    code: &str,
    message: String,
    detail: Option<serde_json::Value>,
) -> HandlerOutcome {
    let detail = match health::causes(signals, route::now_ms()) {
        Some(causes) => Some(causes.add_to_detail(detail)),
        None => detail,
    };
    match detail {
        Some(detail) => HandlerOutcome::ErrorWithDetail {
            code: code.into(),
            message,
            detail,
        },
        None => HandlerOutcome::Error {
            code: code.into(),
            message,
        },
    }
}

/// Serve and serialize a tool call off the reader runtime. Work that renders many
/// models runs on one thread of its own, everything else on the blocking pool.
pub async fn serve_request(
    store: Arc<CatalogStore>,
    signals: Arc<signals::Signals>,
    body: Vec<u8>,
) -> HandlerOutcome {
    let status_call = route::is_status_call(&body);
    let data_call = route::is_catalog_data_call(&body);
    // A withdrawal and local data that cannot be used are different facts for a
    // reader, so each keeps its own code. A withdrawal wins when both apply.
    let refusal = move |signals: &signals::Signals, trust: Option<&CatalogTrustStatus>| {
        if trust.is_none() {
            if let Some(error) = signals.catalog_trust.error() {
                return Some(catalog_unavailable(signals, error.as_str()));
            }
        }
        if status_call {
            return None;
        }
        if let Some(withdrawn) =
            trust.filter(|s| data_call && s.trust.state == CatalogTrustState::Withdrawn)
        {
            return Some(catalog_withdrawn(signals, withdrawn.trust.clone()));
        }
        if let Some(reason) = signals.catalog_read_refusal() {
            return Some(catalog_unavailable(signals, reason.as_str()));
        }
        // Neither an empty catalog nor an unsigned catalog is safe to cache.
        (signals.store_applied_release().is_none()
            || trust.is_some_and(|s| s.trust.state == CatalogTrustState::FirstReleasePending))
        .then(|| first_catalog_pending(signals))
    };
    if let Some(refusal) = refusal(&signals, signals.catalog_trust.snapshot().as_ref()) {
        return refusal;
    }
    let (scope, label) = route::classify_request(&body);
    let work = move || {
        // Snapshot trust before reading data, so a response already in flight
        // cannot be stamped with the id of a newer, recovered catalog.
        let trust = signals.catalog_trust.snapshot();
        if let Some(refusal) = refusal(&signals, trust.as_ref()) {
            return refusal;
        }
        let response = route::serve_tool_call_from(&store, &body, signals.store_url()).map_err(
            |mut refusal| {
                if refusal.message == route::HISTORY_LOADING {
                    if let Some(lasting) = lasting_failure(&signals, "load its price history") {
                        refusal.message = lasting;
                    }
                }
                refusal
            },
        );
        #[cfg(test)]
        route::serving_regression_tests::after_answer(&store);
        let saved = response
            .as_ref()
            .ok()
            .and_then(|response| route::without_catalog(&body, response));
        let response = response.map(|mut response| {
            if let fusiform_protocol::ToolResponse::Status(status) = &mut response {
                // Only what this process knows. What the store holds came with the counts.
                status.legacy_store_moved_to = signals.legacy_store_moved_to();
                if let Some(published) = &mut status.store {
                    published.last_error = signals.store_poll_error().map(|error| (*error).clone());
                }
                status.bus_published_version = signals.bus_published_version();
                status.bus_publish_failures = signals.bus_publish_failures();
                status.bus_last_error = signals.bus_last_error();
            }
            stamp_trust(
                &mut response,
                if status_call {
                    signals.catalog_trust.snapshot()
                } else {
                    trust
                },
            );
            response
        });
        let outcome = response_outcome(response);
        // The catalog may have been withdrawn or blocked while this was read. A saved
        // write still has to say that it is saved, or its caller would repeat it.
        match refusal(&signals, signals.catalog_trust.snapshot().as_ref()) {
            None => outcome,
            Some(refusal) => saved.map_or(refusal, |saved| response_outcome(Ok(saved))),
        }
    };
    run_request_work(scope, label, work).await
}

/// Adds the trust envelope to a rendered data or status reply.
fn stamp_trust(response: &mut ToolResponse, status: Option<CatalogTrustStatus>) {
    let Some(status) = status else { return };
    let id = match response {
        ToolResponse::Status(reply) => {
            reply.trust = Some(status);
            return;
        }
        ToolResponse::Catalog(reply) => &mut reply.trust_id,
        ToolResponse::History(reply) => &mut reply.trust_id,
        ToolResponse::PlanPrices(reply) => &mut reply.trust_id,
        ToolResponse::QualityGrades(reply) => &mut reply.trust_id,
        ToolResponse::QualityMarks(reply) => &mut reply.trust_id,
        _ => return,
    };
    *id = Some(status.trust.id);
}

fn catalog_withdrawn(signals: &signals::Signals, trust: CatalogTrust) -> HandlerOutcome {
    catalog_refusal(
        signals,
        fusiform_protocol::refusal::CODE_CATALOG_WITHDRAWN,
        "Model Catalog trust was withdrawn; no catalog data was served".into(),
        Some(serde_json::to_value(CatalogWithdrawnDetail { trust }).expect("trust serializes")),
    )
}

fn response_outcome(response: Result<impl serde::Serialize, route::RouteError>) -> HandlerOutcome {
    match response {
        Ok(response) => match serde_json::to_vec(&response) {
            Ok(bytes) => HandlerOutcome::Response(bytes),
            Err(e) => HandlerOutcome::Error {
                code: "internal".to_string(),
                message: format!("catalog response did not serialize: {e}"),
            },
        },
        Err(e) => HandlerOutcome::Error {
            code: e.code.to_string(),
            message: e.message,
        },
    }
}

async fn run_request_work<F>(
    scope: route::CatalogWork,
    label: request_log::RequestLabel,
    work: F,
) -> HandlerOutcome
where
    F: FnOnce() -> HandlerOutcome + Send + 'static,
{
    let pending = request_log::PendingRequest::new(label);
    let work = pending.instrument(work);
    let outcome = if scope != route::CatalogWork::OffReader {
        run_catalog_work(scope, work).await
    } else {
        run_off_reader(work).await
    };
    pending.finish();
    outcome
}

// One page render at a time: two permits measured about 54 MiB of live Rust
// heap on the seeded catalog before SQLite and allocator overhead.
// Acquire before scheduling and move the permit into the work so cancellation
// cannot admit another catalog while the detached job still runs.
static CATALOG_WORK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
/// Always the same thread, so that each page reuses the free memory of the one before.
static CATALOG_THREAD: JobThread = JobThread::new("fusiform-catalog");

async fn run_catalog_work<F>(scope: route::CatalogWork, work: F) -> HandlerOutcome
where
    F: FnOnce() -> HandlerOutcome + Send + 'static,
{
    let permit = CATALOG_WORK
        .acquire()
        .await
        .expect("catalog semaphore is never closed");
    let work = CATALOG_THREAD.run(move || {
        let outcome = work();
        drop(permit);
        if scope == route::CatalogWork::WholeCatalogRead
            && matches!(outcome, HandlerOutcome::Response(_))
        {
            allocator::trim();
        }
        outcome
    });
    work.await.unwrap_or_else(|error| HandlerOutcome::Error {
        code: "internal".to_string(),
        message: match error {
            JobError::Panicked(why) => format!("catalog request panicked: {why}"),
            JobError::Stopped(why) => format!("catalog request did not complete: {why}"),
        },
    })
}

pub use fusiform_protocol::MODULE_ID;

/// The manifest as `ck-fusiform --manifest` prints it: the same value the
/// module registers with, plus the empty top-level `runtime_computed` array the
/// offline manifest format carries.
///
/// Deployment tooling reads this from a staged binary, with no daemon running,
/// and compares `provenance` (the commit the build was made from) with the
/// commit the deployment request names, refusing a build that differs. An
/// empty `runtime_computed` says that nothing in the manifest varies at
/// runtime, which is true here: every field is fixed at compile time.
pub fn manifest_json() -> serde_json::Value {
    let mut value = serde_json::to_value(manifest()).expect("the module manifest serializes");
    value
        .as_object_mut()
        .expect("a serialized manifest is a JSON object")
        .insert(
            "runtime_computed".to_string(),
            serde_json::Value::Array(Vec::new()),
        );
    value
}

/// The `catalog.get` descriptor is shared by the manifest and `tool.catalog`.
pub fn catalog_get_tool() -> Tool {
    Tool {
        name: route::TOOL_GET.to_string(),
        description: Some(
            "Read the model catalog: what models exist, what they can do, what \
             they cost. Optionally at a past instant."
                .to_string(),
        ),
        execution_mode: ExecutionMode::Pure,
        schema: serde_json::json!({
            "type": "object",
            "properties": {
                "source": {"type": "string"},
                "at_ms": {"type": "integer"},
                "fact_prefixes": {"type": "array", "items": {"type": "string"}},
                "include_retired": {"type": "boolean"},
                "provider_id": {"type": "string"},
                "model_id": {"type": "string"},
                // The route validates its closed list of billing planes so an
                // unknown method is refused by name rather than by this schema.
                "auth_method": {"type": "string", "description": "Select a billing plane: apikey, chatgpt, oauth, antigravity, or gateway (Anthropic only). Requires provider_id; current-only."},
                "paged": {"type": "boolean", "default": false},
                "page_token": {"type": "string"}
            },
            "additionalProperties": false
        }),
    }
}

/// The module's manifest: identity, served operations, and capabilities.
///
/// Lives in the library rather than the binary so a test can assert the
/// manifest and the dispatch table against each other. A tool declared here and
/// not dispatched is advertised and broken; a tool dispatched and not declared
/// is unreachable. Neither shows up as a failure without something holding both
/// lists at once.
pub fn manifest() -> ModuleManifest {
    // Builder rather than a struct literal: `ModuleManifest` is
    // `#[non_exhaustive]`, so a field added upstream no longer breaks every
    // construction site in the fleet.
    //
    // Each optional is bound to a local rather than written inline, so that the
    // reasoning above it stays attached to the value it explains. The compiler
    // accepts a wrong value as well as a right one, so only the comment says why.

    // Advertise the ordinary cadence; faster checks are only for recovery.
    let self_signals = Some(vec![subc_protocol::manifest::SelfSignalDeclaration {
        name: "catalog_poll".to_string(),
        kind: subc_protocol::manifest::SelfSignalKind::Poller,
        effect: subc_protocol::manifest::SelfSignalEffect::Observe,
        anchored_to: subc_protocol::manifest::SignalAnchor::FixedInterval,
        cadence: Some(subc_protocol::manifest::SignalCadence::Literal {
            interval_ms: crate::store_poll::POLL_INTERVAL_MS as u64,
        }),
        domain: Some("published-store".to_string()),
        note: Some(
            "Checks the signed store head and applies newer verified releases. Checks about every ten minutes in steady state, and every minute while recovering."
                .to_string(),
        ),
    }]);

    // Populated only from a value the packaging path injected, never from
    // whatever a compiler happened to see.
    //
    // `BUILD_REV` reads `CK_BUILD_REV` through `option_env!`, which captures
    // the environment of WHOEVER COMPILED THE CRATE — so reading it
    // unconditionally would mint a provenance claim out of an accident of
    // the build environment. That is the `version_line` defect generalized:
    // both binaries once reported the wire crate's version because a macro
    // evaluated at its definition site rather than its caller's.
    //
    // `release-build.sh` sets it and REFUSES A DIRTY TREE outright, so there
    // is no best-effort case here to stamp: a fusiform binary either carries
    // a revision its bytes can defend, or carries none. `unknown` is the
    // sentinel an ordinary `cargo build` leaves behind, and it maps to
    // absence rather than to a string that looks like an answer.
    // Built through the owner's constructor rather than by hand, for the reason
    // its own docs give: a helper that constructs a wire type lives in the crate
    // that owns the type. It also validates the form (40 lowercase hex), which a
    // hand-built literal does not — and an abbreviation would otherwise reach
    // the wire looking like an attested commit.
    //
    // DECLARED IN BOTH DIRECTIONS, which is the change subc-protocol 0.18 makes
    // possible. Until now an unstamped build reported `provenance: None`, which
    // conflates "this module states nothing about its build" with "this build
    // carries no commit". The second is a fact and the first is a silence, and
    // keeping those apart is what this catalog exists to do.
    //
    // `NeverDerived` rather than `DeclinedDirty`: `release-build.sh` REFUSES a
    // dirty tree outright rather than building an unstamped binary, so a dirty
    // tree produces no artifact at all here. The sentinel therefore means the
    // packaging path never ran — an ordinary `cargo build` — and `DeclinedDirty`
    // is structurally unreachable for a fusiform binary. If that script ever
    // stamps a dirty tree instead of refusing it, this arm becomes a lie.
    let source = if fusiform_protocol::BUILD_REV == "unknown" {
        subc_protocol::manifest::BuildGitShaSource::NeverDerived
    } else {
        subc_protocol::manifest::BuildGitShaSource::Git {
            revision: fusiform_protocol::BUILD_REV,
            // Clean by construction: the only path that sets `CK_BUILD_REV`
            // refuses to run on a dirty tree, so a stamped binary's bytes match
            // the commit it names.
            tree_state: subc_protocol::manifest::GitTreeState::Clean,
        }
    };

    // `wire_crate_version` arrives FILLED, and that is the helper earning its
    // place rather than a field being minted.
    //
    // Fusiform left it absent for years on sound reasoning: this crate can only
    // see its own CARGO_PKG_VERSION, and naming that as the WIRE crate's
    // version is the `version_line` defect — a macro evaluated where it is
    // defined rather than where it is called. The constructor fills it from
    // `SUBC_PROTOCOL_CRATE_VERSION`, evaluated inside subc-protocol, which is
    // that same rule obeyed rather than broken. The value was never unknowable;
    // it was unknowable HERE.
    //
    // `store_schema_version` stays absent: nothing is passed for it, because
    // this manifest is built before the store is opened.
    let provenance = Some(
        subc_protocol::manifest::build_provenance_from_source(source, None, None)
            // A malformed stamp is a PACKAGING defect, and `option_env!` reads
            // at compile time, so this is deterministic per binary: a build that
            // starts once starts always. Refusing at startup surfaces it at the
            // earliest possible moment.
            //
            // Swallowing it with `.ok()` would be worse than a panic here, and
            // not by a little: an absent provenance now reports `NeverDerived`,
            // so a dropped malformed stamp would claim the packaging path never
            // ran when it ran and produced something wrong.
            .expect("CK_BUILD_REV must be a full 40-character commit or unset"),
    );

    const PLAN_PRICES_DESCRIPTION: &str =
        "What a subscription tier costs per month, curated by hand \
         with a source and a review date. US list, monthly-billed, \
         web subscription. A row with no price carries the reason \
         instead, which is a claim rather than a gap.";
    let own_price_schema = serde_json::json!({"oneOf":[
        {"type":"object","additionalProperties":false,"required":["mode"],
         "properties":{"mode":{"const":"maker"}}},
        {"type":"object","additionalProperties":false,"required":["mode","input","output"],
         "properties":{"mode":{"const":"typed"},
            "input":{"type":"number","minimum":0},"output":{"type":"number","minimum":0},
            "cached_input":{"type":"number","minimum":0},"cache_write":{"type":"number","minimum":0},
            "reasoning":{"type":"number","minimum":0}}}
    ]});
    let provides = vec![ProviderRole::ToolProvider {
        tools: vec![
            catalog_get_tool(),
            Tool {
                name: route::TOOL_HISTORY.to_string(),
                description: Some(
                    "Every recorded era for one fact, with the observation window each \
                         change was seen in."
                        .to_string(),
                ),
                execution_mode: ExecutionMode::Pure,
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "source": {"type": "string"},
                        "provider_id": {"type": "string"},
                        "model_id": {"type": "string"},
                        "fact_key": {"type": "string"},
                        "fact_prefix": {"type": "string"},
                        "served": {"type": "boolean"}
                    },
                    "required": ["provider_id", "model_id"],
                    "oneOf": [
                        {"required": ["fact_key"], "not": {"required": ["fact_prefix"]}},
                        {"required": ["fact_prefix"], "not": {"required": ["fact_key"]}}
                    ],
                    "additionalProperties": false
                }),
            },
            Tool {
                name: route::TOOL_STATUS.to_string(),
                description: Some(
                    "What fusiform has been doing: recent polls including the ones that \
                         changed nothing, catalog version, and row counts."
                        .to_string(),
                ),
                execution_mode: ExecutionMode::Pure,
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "source": {"type": "string"},
                        "polls": {"type": "integer"}
                    },
                    "additionalProperties": false
                }),
            },
            Tool {
                name: route::TOOL_CORRECT.to_string(),
                description: Some(
                    "Record that fusiform's own record was wrong over a past window. \
                         Marks the window so reads inside it refuse; never changes what the \
                         catalog currently says. Previews unless dry_run is false."
                        .to_string(),
                ),
                // Declared honestly so the
                // daemon can fence it: calling it Pure would tell the
                // supervisor a write is safe to replay.
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "source": {"type": "string"},
                        "provider_id": {"type": "string"},
                        "model_id": {"type": "string"},
                        "fields": {"type": "array", "items": {"type": "object"}},
                        "affected_from_ms": {"type": "integer"},
                        "affected_until_ms": {"type": "integer"},
                        "reason": {"type": "string"},
                        "dry_run": {"type": "boolean"}
                    },
                    // No wildcard form: a correction makes reads inside its
                    // window refuse, so one naming every model would be a
                    // catalog kill switch. Both ids are required.
                    "required": [
                        "provider_id", "model_id", "fields",
                        "affected_from_ms", "affected_until_ms", "reason"
                    ],
                    "additionalProperties": false
                }),
            },
            Tool {
                name: route::TOOL_MARK_ARTIFACT.to_string(),
                description: Some(
                    "Record that one poll's eras describe fusiform changing its own \
                         representation rather than the upstream changing its data, so \
                         last_changed_at stops reporting that poll as a change. Previews \
                         unless dry_run is false."
                        .to_string(),
                ),
                // The second writer. Declared Mutating for the same reason as
                // a correction: telling the supervisor a write is Pure would
                // make it safe to replay, and replaying a mark is how one poll
                // becomes several.
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "observation_id": {"type": "integer"},
                        "reason": {"type": "string"},
                        "dry_run": {"type": "boolean"}
                    },
                    // One observation, named. No pattern form and no range: a
                    // mark excludes eras from every derivation that honours it
                    // and leaves nothing behind to argue with, so a rule that
                    // selects several polls is a rule that eventually selects
                    // the wrong one.
                    "required": ["observation_id", "reason"],
                    "additionalProperties": false
                }),
            },
            Tool {
                name: route::TOOL_RETRACT_ARTIFACT.to_string(),
                description: Some(
                    "Take back an artifact mark, so last_changed_at counts that \
                         poll's eras again. The mark stays on the record and a \
                         retraction follows it. Previews unless dry_run is false."
                        .to_string(),
                ),
                // The third writer, and Mutating for the same reason: a replayed
                // retraction would append a second withdrawal of a claim already
                // withdrawn.
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "observation_id": {"type": "integer"},
                        "reason": {"type": "string"},
                        "dry_run": {"type": "boolean"}
                    },
                    "required": ["observation_id", "reason"],
                    "additionalProperties": false
                }),
            },
            Tool {
                name: route::TOOL_PLAN_PRICES.to_string(),
                description: Some(PLAN_PRICES_DESCRIPTION.to_string()),
                // Pure, matching every other read here: it answers from the
                // store and writes nothing. The curated file is applied at
                // startup rather than on this path, so a replayed call is free.
                execution_mode: ExecutionMode::Pure,
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "provider_id": {"type": "string"},
                        "at_ms": {"type": "integer"}
                    },
                    "additionalProperties": false
                }),
            },
            Tool {
                name: route::TOOL_QUALITY_GRADE.to_string(),
                description: Some("Set live operator quality: elo and eq for chat, or kind and grade for media, search or decision engines. Catalog keys require the matching modality, model.type=search for search, or model.kind=decision for decision; local:provider/model keys accept task grades only and never join catalog rows. Previews unless dry_run is false.".into()),
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type":"object",
                    "properties": {
                        "model":{"type":"string"}, "elo":{"type":"number", "exclusiveMinimum":0},
                        "eq":{"type":"number", "exclusiveMinimum":0}, "reason":{"type":"string"},
                        "grade":{"type":"number", "exclusiveMinimum":0},
                        "graded_effort":{"type":"string", "minLength":1},
                        "effort_grade":{"type":"string", "minLength":1},
                        "kind":{"type":"string", "enum":["transcription","speech","image","video","search","decision"]},
                        "dry_run":{"type":"boolean", "default":true}
                    },
                    "required":["model","reason"], "additionalProperties":false,
                    "oneOf":[
                        {"required":["elo","eq"], "not":{"anyOf":[{"required":["grade"]},{"required":["kind"]},{"required":["graded_effort","effort_grade"]}]}},
                        {"required":["kind","grade"], "not":{"anyOf":[{"required":["elo"]},{"required":["eq"]},{"required":["graded_effort"]},{"required":["effort_grade"]}]}}
                    ]
                }),
            },
            Tool {
                name: route::TOOL_QUALITY_WITHDRAW.to_string(),
                description: Some("Withdraw a current operator quality grade: kind selects one task; omitted kind withdraws ELO/EQ. History is retained. Previews unless dry_run is false.".into()),
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type":"object",
                    "properties": {
                        "model":{"type":"string"}, "reason":{"type":"string"},
                        "kind":{"type":"string", "enum":["transcription","speech","image","video","search","decision"]},
                        "effort_grade":{"type":"string", "minLength":1},
                        "dry_run":{"type":"boolean", "default":true}
                    },
                    "required":["model","reason"], "additionalProperties":false,
                    "not":{"required":["kind","effort_grade"]}
                }),
            },
            Tool {
                name: route::TOOL_QUALITY_GRADES.to_string(),
                description: Some("List current quality grades, optionally filtered by key prefix (local: for local engines), or one model key's full history newest first including withdrawals. Prefix and model are exclusive.".into()),
                execution_mode: ExecutionMode::Pure,
                schema: serde_json::json!({
                    "type":"object", "properties":{"model":{"type":"string"},"prefix":{"type":"string"}},
                    "not":{"required":["model","prefix"]},
                    "additionalProperties":false
                }),
            },
            Tool {
                name: route::TOOL_QUALITY_DECOMMISSION.to_string(),
                description: Some("Mark a served key unroutable. Previews unless dry_run is false; history is retained.".into()),
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type":"object", "properties": {
                        "model":{"type":"string"}, "reason":{"type":"string"}, "withdraw":{"type":"boolean", "default":false},
                        "dry_run":{"type":"boolean", "default":true}
                    }, "required":["model","reason"], "additionalProperties":false
                }),
            },
            Tool {
                name: route::TOOL_QUALITY_RESTORE.to_string(),
                description: Some("Restore a served key to routing eligibility. Previews unless dry_run is false; history is retained.".into()),
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type":"object", "properties": {
                        "model":{"type":"string"}, "reason":{"type":"string"}, "withdraw":{"type":"boolean", "default":false},
                        "dry_run":{"type":"boolean", "default":true}
                    }, "required":["model","reason"], "additionalProperties":false
                }),
            },
            Tool {
                name: route::TOOL_QUALITY_MARKS.to_string(),
                description: Some("List current decommissioned keys, or one key's mark history newest first, including restorations.".into()),
                execution_mode: ExecutionMode::Pure,
                schema: serde_json::json!({
                    "type":"object", "properties":{"model":{"type":"string"}}, "additionalProperties":false
                }),
            },
            Tool {
                name: fusiform_protocol::TOOL_OWN_SAVE.into(),
                description: Some("Replace a private provider's full model set. Omitted models retire. Previews unless dry_run is false.".into()),
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type":"object", "additionalProperties":false,
                    "required":["name","wire_family","models"],
                    "properties":{
                        "provider_id":{"type":"string"}, "name":{"type":"string","minLength":1},
                        "request_id":{"type":"string","minLength":1,
                            "maxLength":fusiform_protocol::OWN_REQUEST_ID_MAX_LEN},
                        "wire_family":{"type":"string","minLength":1},
                        "costs_nothing":{"type":"boolean","default":false},
                        "dry_run":{"type":"boolean","default":true},
                        "models":{"type":"array","items":{
                            "type":"object","additionalProperties":false,
                            "required":["id","context","tool_call"],
                            "properties":{
                                "id":{"type":"string","minLength":1}, "name":{"type":"string"},
                                "context":{"type":"integer","minimum":1},
                                "output":{"type":"integer","minimum":1}, "tool_call":{"type":"boolean"},
                                "input":{"type":"array","items":{"type":"string"}}, "canonical_id":{"type":"string"},
                                "price":own_price_schema
                            }
                        }}
                    }
                }),
            },
            Tool {
                name: fusiform_protocol::TOOL_OWN_REMOVE.into(),
                description: Some("Retire every model of a private provider. Previews unless dry_run is false.".into()),
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type":"object","additionalProperties":false,"required":["provider_id"],
                    "properties":{"provider_id":{"type":"string"},"dry_run":{"type":"boolean","default":true}}
                }),
            },
            Tool {
                name: fusiform_protocol::TOOL_RECOGNIZE.into(),
                description: Some("Find published maker model candidates for server ids, without saving anything.".into()),
                execution_mode: ExecutionMode::Pure,
                schema: serde_json::json!({
                    "type":"object","additionalProperties":false,"required":["ids","own_server"],
                    "properties":{"ids":{"type":"array","items":{"type":"string"}},"own_server":{"type":"boolean"}}
                }),
            },
            Tool {
                name: fusiform_protocol::TOOL_QUALITY_WORKLOAD.to_string(),
                description: Some("Set a workload's default and optional minimum effort, exclude the model from the workload, or withdraw the judgment. Previews unless dry_run is false.".into()),
                execution_mode: ExecutionMode::Mutating,
                schema: serde_json::json!({
                    "type":"object",
                    "properties":{
                        "model":{"type":"string"}, "workload":{"type":"string", "enum":fusiform_protocol::WORKLOADS},
                        "effort_default":{"type":"string", "minLength":1}, "effort_minimum":{"type":"string", "minLength":1},
                        "exclude":{"type":"boolean", "default":false},
                        "withdraw":{"type":"boolean", "default":false}, "reason":{"type":"string"},
                        "dry_run":{"type":"boolean", "default":true}
                    },
                    "required":["model","workload","reason"], "additionalProperties":false,
                    "if":{"anyOf":[
                        {"required":["withdraw"],"properties":{"withdraw":{"const":true}}},
                        {"required":["exclude"],"properties":{"exclude":{"const":true}}}
                    ]},
                    "then":{"not":{"anyOf":[
                        {"required":["effort_default"]}, {"required":["effort_minimum"]},
                        {"required":["exclude","withdraw"],"properties":{"exclude":{"const":true},"withdraw":{"const":true}}}
                    ]}},
                    "else":{"required":["effort_default"]}
                }),
            },
        ],
        // EMPTY, and that is a claim rather than an omission.
        //
        // Ruled by SUBC from BindIdentity's own doc: identity_scope is the set
        // of bind keys a provider PARTITIONS its answers or state by, not the
        // set it accepts — every bind carries all of them regardless. So an
        // empty vec says "the answer does not depend on the caller", which is
        // exactly true here and is the property this catalog exists to have.
        //
        // Two projects asking what models exist must get the same answer. The
        // catalog describes the world, not a workspace. Declaring [Project,
        // Session] said the opposite, in the same direction as the storage
        // binding deleted in dcdf804 — and for the same reason: a value chosen
        // to fill a field, before anyone had written down what the field meant.
        identity_scope: Vec::new(),
        concurrency: Concurrency::ModuleManaged,
        // False, and it was true here for eleven commits while nothing in
        // this repository ever called push. A manifest is a claim the
        // daemon and every operator reads; declaring a capability fusiform
        // does not exercise is the same defect as a comment describing code
        // that is not there, with a wider audience.
        //
        // Fusiform is pull-only. The transport now exists — subc-client-rs
        // 0.3.0 surfaces push frames to consumers — but fusiform emits
        // none, so this stays false until it does.
        emits_push: false,
        sub_supervises: true,
    }, ProviderRole::ManagementSurface {
        // Only what phones need, because every other reader calls the tools.
        // `catalog.get` must stay off this list: Automations looks an operation
        // up by module and name, and refuses a name declared on both surfaces.
        // For `plan.prices` that costs nothing, because this module serves
        // automations nothing but `catalog.get`.
        operations: vec![ManagementOperation {
            name: route::TOOL_PLAN_PRICES.to_string(),
            // Connected Devices reads here whether an operation can write.
            kind: ManagementOperationKind::Query,
            description: Some(PLAN_PRICES_DESCRIPTION.to_string()),
        }],
        config_schema: serde_json::json!({}),
        observability: Vec::new(),
        identity_scope: Vec::new(),
        concurrency: Concurrency::ModuleManaged,
    }];

    // Connected Devices (module `callosum`) relays to the phone only the
    // operations a module names here. The phone's plan picker for sign-ins
    // reads `plan.prices`, so it is the one operation offered. The surface is
    // `management` because the wire between devices allows no dot in a tool's
    // name, so a phone drops an entry that names the tool. It is safe to offer
    // because it is a query: it reads curated prices and writes nothing.
    // Callosum owns this entry's schema; the daemon checks only its size and
    // shape at registration.
    let mut callosum = serde_json::Map::new();
    callosum.insert("version".to_string(), serde_json::json!(1));
    callosum.insert(
        "phone_operations".to_string(),
        serde_json::json!([{
            "surface": "management",
            "name": route::TOOL_PLAN_PRICES,
            "audience": ["phone"],
            "title": "Subscription plans",
            "description": "The subscription plans each provider sells and what they \
                            cost, to choose the plan of a sign-in.",
        }]),
    );
    let provider_declarations = Some(std::collections::BTreeMap::from([(
        "callosum".to_string(),
        callosum,
    )]));

    // `consumes` is the builder's default. Fusiform requests no consumer roles,
    // and an explicit empty vec would assert nothing the default does not.
    ModuleManifest::builder(MODULE_ID.to_string(), env!("CARGO_PKG_VERSION").to_string())
        .display_name(Some("Model Catalog".to_owned()))
        .expect("valid module display name")
        // The project's own name, shown under the readable display name on
        // the desktop Settings page. `display_name` stays "Model Catalog".
        .module_name(Some("Fusiform".to_owned()))
        .expect("valid module name")
        // Lucide icon for the module's row on the desktop Settings page.
        .icon("library")
        .expect("valid module icon")
        // Only an explicit `false` tells readers such as Connected Devices that
        // no third-party code runs inside this process: fusiform loads no
        // plugins or user scripts. Absence would leave the question open.
        .hosts_third_party_code(false)
        .protocol_ver(PROTOCOL_VERSION)
        // Declared because it is TRUE, not because a signature demanded it.
        //
        // Under 0.18 the compiler kept this field present. Under 0.19 it is an
        // optional setter, so nothing defends it but the test below — measured,
        // not assumed: deleting this line built clean and passed the whole
        // binary. An unread value that a reader is invited to tidy away is one
        // tidy from gone with every gate green.
        .trust_tier(Some(TrustTier::FirstParty))
        // BINDINGS DELETED, and this is the case 0.19 was made for.
        //
        // The block declared `StorageScope::Project`, and the comment beside it
        // admitted the problem: that is the enum's only variant, it decides
        // nothing (the daemon resolves every module to one database at
        // <data_home>/cortexkit/<module_id>/store.db under `isolation: module`
        // regardless), and it READS as though this catalog were partitioned per
        // project. For fusiform that reading is false — the catalog describes
        // the world, so two projects asking what models exist must get the same
        // answer.
        //
        // So the only value the type could express was one this module would
        // have to footnote to stop it being wrong. Absent is the honest form,
        // and a footnote is not a substitute for not making the claim.
        //
        // Nothing is lost operationally: the StorageDescriptor arrives from the
        // daemon in HELLO_ACK, constructed by its own policy, never derived
        // from anything a module claims here.
        // The daemon owner asks modules that ignore the route's project to
        // declare this capability. Fusiform reads no project field from
        // route.bind: the catalog is the same for every caller.
        .capabilities(Some(subc_protocol::manifest::CapabilityDeclarations {
            provides: vec![
                subc_protocol::scope::BIND_NO_PROJECT_CAPABILITY.to_string(),
                subc_protocol::scope::FLOW_SCOPES_CAPABILITY.to_string(),
                cortexkit_role_tool_provider::PROVIDES.to_string(),
                "doctor/v1".to_string(),
                "own-models/v1".to_string(),
            ],
            requires: Vec::new(),
            must_never_reach: Vec::new(),
        }))
        .self_signals(self_signals)
        .provenance(provenance)
        .provides(provides)
        .provider_declarations(provider_declarations)
        .build()
}

#[cfg(test)]
pub(crate) fn test_tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in(crate::files::test_root()).unwrap()
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn catalog_get_admission_depends_on_scope() {
        for body in [
            b"".as_slice(),
            br#"{"name":"catalog.get","arguments":{}}"#,
            br#"{"name":"catalog.get","arguments":{"paged":true}}"#,
        ] {
            assert_eq!(
                route::classify_request(body).0,
                route::CatalogWork::WholeCatalogRead
            );
        }
        assert_eq!(
            route::classify_request(br#"{"name":"catalog.get","arguments":{"provider_id":"openai","auth_method":"chatgpt"}}"#).0,
            route::CatalogWork::Limited,
        );
        for body in [
            br#"{"name":"catalog.get","arguments":{"provider_id":"openai","model_id":"gpt-4o"}}"#
                .as_slice(),
            br#"{"name":"catalog.history","arguments":{}}"#,
            br#"{"name":"catalog.status","arguments":{}}"#,
            br#"{"name":"plan.prices","arguments":{}}"#,
            br#"{"name":"quality.grades","arguments":{}}"#,
            br#"{"name":"quality.marks","arguments":{}}"#,
        ] {
            assert_eq!(
                route::classify_request(body).0,
                route::CatalogWork::OffReader
            );
        }
    }

    #[test]
    fn quality_writes_and_previews_that_render_the_catalog_need_admission() {
        use serde_json::json;

        for (name, args) in [
            ("quality.decommission", json!({})),
            ("quality.restore", json!({})),
            ("quality.grade", json!({"elo":1200,"eq":1300})),
            ("quality.withdraw", json!({})),
            (
                "quality.grade",
                json!({"elo":1200,"eq":1300,"effort_grade":"high"}),
            ),
            ("quality.withdraw", json!({"effort_grade":"high"})),
            (
                "quality.workload",
                json!({"workload":"code","effort_default":"high"}),
            ),
        ] {
            for dry_run in [true, false] {
                let mut args = args.clone();
                args["model"] = json!("lab/model");
                args["reason"] = json!("review");
                args["dry_run"] = json!(dry_run);
                let body = serde_json::to_vec(&json!({"name": name, "arguments": args})).unwrap();
                assert_eq!(
                    route::classify_request(&body).0,
                    route::CatalogWork::Limited,
                    "{name} {args}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn at_most_one_catalog_job_runs_through_completion() {
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let live = live.clone();
            let peak = peak.clone();
            tasks.push(tokio::spawn(async move {
                run_catalog_work(route::CatalogWork::Limited, move || {
                    let count = live.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(count, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    live.fetch_sub(1, Ordering::SeqCst);
                    HandlerOutcome::Response(Vec::new())
                })
                .await
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    /// Every thread keeps free memory of its own, so rendering pages on the threads of
    /// a pool in turn would keep the memory of a page in each of them.
    #[tokio::test]
    async fn catalog_work_always_runs_on_its_own_thread() {
        let mut threads = Vec::new();
        for _ in 0..3 {
            let (send, receive) = tokio::sync::oneshot::channel();
            run_catalog_work(route::CatalogWork::Limited, move || {
                let thread = std::thread::current();
                let _ = send.send((thread.id(), thread.name().map(str::to_owned)));
                HandlerOutcome::Response(Vec::new())
            })
            .await;
            threads.push(receive.await.unwrap());
        }
        assert_eq!(threads[0].1.as_deref(), Some("fusiform-catalog"));
        assert!(threads.iter().all(|thread| *thread == threads[0]));
    }

    #[tokio::test]
    async fn a_panic_in_catalog_work_is_an_internal_error_and_admits_the_next() {
        let failed = run_catalog_work(route::CatalogWork::Limited, || panic!("test failure"));
        let HandlerOutcome::Error { code, message } = failed.await else {
            panic!("a panic is an error");
        };
        assert_eq!(code, "internal");
        assert!(message.contains("request panicked"), "{message}");
        let next = run_catalog_work(route::CatalogWork::Limited, || {
            HandlerOutcome::Response(Vec::new())
        });
        assert!(matches!(next.await, HandlerOutcome::Response(_)));
    }
}
