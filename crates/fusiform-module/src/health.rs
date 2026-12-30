//! Health, derived mechanically.
//!
//! This module contains no I/O and takes no blocking lock. It reads in-memory
//! signals, because a health reply that queues behind a degraded resource is
//! useless exactly when it is needed.
//!
//! # What the statuses mean here
//!
//! The distinction fusiform has to get right is between being STALE and being
//! BROKEN, because they have different responses and only one is urgent.
//!
//! - **Ok** — fusiform observed the upstream recently enough that its catalog
//!   is current, and it can answer reads.
//! - **Degraded** — fusiform can answer reads, but its knowledge is aging, a
//!   startup check failed, or bus notifications are unavailable. Serving
//!   continues and the detail names the problem. This is not a dispatch outage;
//!   escalating it as one trains an operator to ignore it.
//! - **Failing** — fusiform cannot do its job at all: no store, so no read can
//!   be answered. This is dispatch impairment and is the only state that should
//!   wake anyone.
//!
//! Fusiform is unusual among modules in that stale data is its main failure
//! mode and is *not* an outage — a catalog nobody can read is far worse than
//! one that is six hours old.
//!
//! # Who reads what
//!
//! `status` is for programs and `detail` for engineers. A person sees only `summary`,
//! so each report that isn't `Ok` has one, chosen by its [`Reason`].

use std::{sync::Arc, time::Duration};

use cortexkit_causes::{Cause, Causes, Group, Value, MAX_CAUSES, MAX_SAFE_INTEGER};
use fusiform_protocol::CatalogTrustState;
use fusiform_store::CatalogError;
use subc_protocol::session::{HealthAnswer, HealthReport, HealthStatus};

use crate::{restore::Refusal, signals::Signals, store_poll::PollFailure};

// A short failure streak is tolerated while the last verified head is fresh.
pub(crate) const FAILURE_STREAK_DEGRADED: u64 = 4;

// A signed-store poll can verify many releases in one attempt, so allow ten
// minutes of catch-up work in addition to two regular polling intervals.
const STORE_LOOP_SILENT_AFTER_MS: i64 = 2 * crate::store_poll::RETRY_INTERVAL_MS + 10 * 60_000;
const STORE_HEAD_STALE_AFTER_MS: i64 = 4 * crate::store_poll::RETRY_INTERVAL_MS;

// Allow a ck-bus restart to finish without briefly degrading the module.
const BUS_UNREACHABLE_AFTER: Duration = Duration::from_secs(60);
const BUS_UNREACHABLE_DETAIL: &str =
    "bus_unreachable: catalog change notifications cannot reach ck-bus; catalog reads are unaffected";

/// Two computers never agree to the minute, and a reader loses nothing by it.
pub(crate) const CLOCK_BEHIND_AFTER_MS: i64 = 60 * 60_000;

const HISTORY_LOADING_DETAIL: &str =
    "the price history is still loading; current models and prices are served";

const CURATION_REPLAY_DETAIL: &str =
    "the catalog is being brought up to date after an update of the program; \
     models and prices stay available";

/// What health says when the backup enrollment descriptor was not written.
pub const CATALOG_WRITE_FAILED_DETAIL: &str =
    "the backup enrollment descriptor (engram-catalog.json) could not be \
     written beside the store, so engram is not backing up this module's \
     store. Serving is unaffected; `ck module logs fusiform` has the path and \
     the error. Restart once it is fixed";

/// Keeps the English sentence and structured cause together for each reason.
macro_rules! reasons {
    ($facts:ident; $($(#[$note:meta])* $reason:ident
        $(($kind:ty, $binding:ident = $first:expr $(, $next:expr)*))? => $summary:expr, $cause:expr;)+) => {
        /// Why a report isn't `Ok`, or why it is and still has something to say.
        ///
        /// If several apply, a person sees the first one in this order: what makes the
        /// others moot, then what a person can do something about, then the rest.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        enum Reason {
            $($(#[$note])* $reason $(($kind))?,)+
        }

        impl Reason {
            #[cfg(test)]
            const ALL: &[Self] = &[$(Self::$reason $(($first))?, $($(Self::$reason($next),)*)?)+];

            /// The rules for it are those of [`HealthReport::summary`]. The daemon
            /// drops a sentence that breaks one.
            fn summary(self) -> &'static str {
                match self {
                    $(Self::$reason $(($binding))? => $summary,)+
                }
            }

            fn cause(self, $facts: &CauseFacts) -> Cause {
                match self {
                    $(Self::$reason $(($binding))? => $cause,)+
                }
            }
        }
    };
}

reasons! {
    facts;
    /// The store didn't open for want of room.
    ClosedDiskFull => "The disk is full, so Model Catalog can't start and offers no models. Please make some room. It then starts by itself within a minute.",
        Cause::new("disk_full_closed", Group::DISK);
    RestoreRefused(Refusal, refusal = Refusal::UpdateRequired, Refusal::OtherModule, Refusal::FolderUnreadable) =>
        refusal.detail(), match refusal {
            Refusal::UpdateRequired => Cause::new("restore_needs_update", Group::UPDATE),
            Refusal::NoRoom => Cause::new("disk_full_closed", Group::DISK),
            Refusal::OtherModule | Refusal::FolderUnreadable => Cause::new("restore_unreadable", Group::DISK),
        };
    ClosedNewerStore => "Model Catalog is older than the data on this computer, so it can't start and offers no models. To install the newest version, run `ck upgrade`",
        Cause::new("data_from_newer_version", Group::UPDATE);
    /// The store didn't open, and the module goes on trying.
    ClosedRetrying => "Model Catalog can't open its data and offers no models. It keeps trying by itself. If this lasts, please check that the disk has free space, or restart the computer.",
        Cause::new("data_wont_open", Group::DISK);
    /// The store is damaged, whether it still opens or not.
    ClosedDamaged => "Model Catalog's data is damaged. Stop it, move its store.db files to another folder and start it again. Only your own grades, marks and corrections then have to come from a backup.",
        if facts.store_open {
            Cause::new("data_damaged", Group::DISK)
        } else {
            Cause::new("data_damaged_closed", Group::DISK)
        };
    ClosedForGood => "Model Catalog can't open its data and offers no models. Please check that your account may open and change its files. Then run `ck module restart fusiform`",
        if facts.open_denied {
            Cause::new("cannot_read_data", Group::DISK)
        } else {
            Cause::new("could_not_start", Group::DEFECT)
        };
    Opening => "Model Catalog is starting. Its models are there in a moment.",
        Cause::new("starting", Group::WAIT);
    DiskFull => "The disk is too full for new models and prices. Please make some room. Model Catalog then goes on by itself.",
        Cause::new("disk_full", Group::DISK);
    CertificateDate => "Model Catalog can't connect because the date or time of this computer may be wrong. Please set the clock. It then connects by itself.",
        Cause::new("clock_or_certificate_date", Group::CONNECTION);
    Certificate => "Model Catalog can't connect securely. If this network has a sign-in page, please open it in your browser. On a company network, your IT department can help.",
        Cause::new("connection_not_secure", Group::CONNECTION);
    Proxy => "Model Catalog can't get through this network's proxy. Please check the proxy address in the settings of CortexKit. On a company network, your IT department can help.",
        Cause::new("proxy_unreachable", Group::CONNECTION);
    NoConnection => "Model Catalog can't reach its server. Please check your internet connection. If other websites work, just wait: it keeps trying by itself.",
        Cause::new("server_unreachable", Group::CONNECTION);
    /// The server, or something in between, sent something else.
    WrongAnswer => "Model Catalog gets no usable answer from its server. If this network has a sign-in page, please open it in your browser. Otherwise just wait: it keeps trying by itself.",
        Cause::new("server_answer_unusable", Group::CONNECTION);
    Withdrawn => "This catalog was withdrawn for safety, so no models are offered. A corrected one is loaded by itself once it is there.",
        Cause::new("catalog_withdrawn", Group::OTHER);
    VaultLocked => "The Credential Vault is locked, so Model Catalog can't check its catalog and offers no models. Please sign in at this computer or unlock the vault. The models then come back by themselves.",
        Cause::new("vault_locked", Group::VAULT_LOCKED);
    VaultNotAnswering => "Model Catalog is waiting for the Credential Vault. The models are there as soon as it answers. If this lasts, run `ck module restart claustrum`",
        Cause::new("vault_not_answering", Group::WAIT);
    /// A rebuild needs the internet, so it comes after everything about the network.
    Damaged => "Model Catalog's data may be damaged. Stop it, move its store.db files to another folder and start it again. Only your own grades, marks and corrections then have to come from a backup.",
        Cause::new("data_damaged", Group::DISK);
    LoopStopped => "Model Catalog has stopped looking for new models and prices. The ones you have stay available. To start it again, run `ck module restart fusiform`",
        Cause::new("checks_stopped", Group::DEFECT);
    ReplayStopped => "An update of the catalog takes longer than usual. Your models stay available. If this lasts for more than 15 minutes, run `ck module restart fusiform`",
        Cause::new("catalog_update_slow", Group::WAIT);
    /// A trust file can't be read or written.
    TrustFile => "Model Catalog can't save one of its files. Please check that your account may change the files in its data folder. It keeps trying by itself.",
        if facts.trust_file_failure {
            Cause::new("file_not_saved", Group::DISK)
        } else {
            Cause::new("catalog_trust_problem", Group::OTHER)
        };
    RestoreNotConfirmed => "Model Catalog has taken over the data from the backup but can't delete the note restored.json. Please check that your account may change the files in its data folder. It keeps trying by itself.",
        Cause::new("restore_not_confirmed", Group::DISK);
    NoBackup => "Your own grades, marks and corrections aren't backed up at the moment. Please check that the disk has free space. Then run `ck module restart fusiform`",
        Cause::new("own_entries_not_backed_up", Group::DISK);
    Reinstalled => "Model Catalog found a fault in its data and loaded the catalog again. Please check that your own grades are complete: run `ck models grades`",
        if facts.reloaded {
            Cause::new("catalog_reloaded", Group::OTHER)
        } else {
            Cause::new("catalog_problem", Group::OTHER)
        };
    ClockBehind => "The clock of this computer is behind, so new prices can start too late here. Please set the clock.",
        Cause::new("clock_behind", Group::SETTINGS).with_value("behind", Value::duration(facts.behind));
    /// Nothing may be read until the catalog is proven or installed again.
    Installing => "Model Catalog is checking and loading its catalog. Until that is done, no models are offered. If this lasts for more than 15 minutes, run `ck module restart fusiform`",
        if facts.reads_refused {
            Cause::new("catalog_installing", Group::WAIT)
        } else {
            Cause::new("catalog_rechecking", Group::WAIT)
        };
    /// The newest release isn't what was signed, or can't be used for another reason.
    UpdateRefused => "Model Catalog couldn't use the newest update of the catalog. It keeps trying by itself. If this lasts for more than a day, run `ck upgrade`",
        Cause::new("catalog_update_unusable", Group::UPDATE);
    FirstCatalog => "Model Catalog is loading its first catalog. The models are usually there within a minute.",
        Cause::new("first_catalog_loading", Group::WAIT);
    /// The published head wasn't checked for a while, and nothing failed.
    Checking => "Model Catalog is looking for new models and prices. The ones you have stay available, and you don't need to do anything.",
        Cause::new("checking", Group::WAIT);
    BusUnreachable => "News about models and prices can reach other parts of CortexKit a little later at the moment. You don't need to do anything.",
        Cause::new("news_delayed", Group::WAIT);
    /// Not a problem, so it comes after everything that is one.
    HistoryDelayed => "The current models and prices are here, but the price history hasn't arrived yet. Model Catalog keeps trying by itself.",
        Cause::new("price_history_delayed", Group::WAIT);
}

struct CauseFacts {
    store_open: bool,
    open_denied: bool,
    reads_refused: bool,
    reloaded: bool,
    trust_file_failure: bool,
    behind: u64,
}

/// Which sentence fits a failed poll.
fn poll_reason(kind: PollFailure) -> Reason {
    match kind {
        PollFailure::DiskFull => Reason::DiskFull,
        PollFailure::Certificate => Reason::Certificate,
        PollFailure::CertificateDate => Reason::CertificateDate,
        PollFailure::Proxy => Reason::Proxy,
        PollFailure::Timeout | PollFailure::Connection => Reason::NoConnection,
        PollFailure::HttpStatus | PollFailure::Unreadable => Reason::WrongAnswer,
        PollFailure::Signature | PollFailure::KeyList | PollFailure::Other => Reason::UpdateRefused,
        PollFailure::Vault => Reason::VaultNotAnswering,
    }
}

/// Why no store is open.
fn closed_reason(signals: &Signals) -> Reason {
    if let Some(refusal) = signals.restore_refusal() {
        return match refusal {
            Refusal::NoRoom => Reason::ClosedDiskFull,
            refusal => Reason::RestoreRefused(refusal),
        };
    }
    let error = signals.store_poll_error();
    let error = error.as_deref().map_or("", String::as_str);
    let says = |parts: &[&str]| parts.iter().any(|part| error.contains(part));
    if fusiform_store::names_full_disk(error) {
        Reason::ClosedDiskFull
    } else if signals.store_start_is_retried() {
        Reason::ClosedRetrying
    } else if !signals.store_start_was_given_up() {
        Reason::Opening
    } else if says(&["newer version"]) {
        Reason::ClosedNewerStore
    } else if says(&["malformed", "not a database"]) {
        Reason::ClosedDamaged
    } else {
        Reason::ClosedForGood
    }
}

/// Why the published head was not verified lately.
fn unchecked_reason(signals: &Signals) -> Reason {
    let failure = signals.store_poll_failure_kind();
    match failure.filter(|_| signals.counted_poll_failures() > 0) {
        Some(kind) => poll_reason(kind),
        None if signals.store_start_was_given_up() => Reason::LoopStopped,
        None if signals.catalog_read_refusal().is_some() => Reason::Installing,
        None if signals.store_applied_release().is_none() => Reason::FirstCatalog,
        None => Reason::Checking,
    }
}

/// The report for the daemon, which also notes that somebody asked.
pub fn asked(signals: &Signals, now_ms: i64) -> HealthAnswer {
    signals.health_asked(now_ms, tokio::time::Instant::now());
    answer(signals, now_ms)
}

/// The only way in which a report stops being `Ok`, so that it always has a reason.
fn degrade(report: &mut HealthReport, reasons: &mut Vec<Reason>, reason: Reason) {
    reasons.push(reason);
    if report.status == HealthStatus::Ok {
        report.status = HealthStatus::Degraded;
    }
}

/// Build a health report from mechanical signals alone.
///
/// `now_ms` is the wall time for catalog history. Bus outage age uses the
/// monotonic clock so wall time corrections cannot advance or postpone it.
pub fn report(signals: &Signals, now_ms: i64) -> HealthReport {
    evaluate(signals, now_ms).0
}

/// Build the wire answer from one evaluation so the causes match its summary.
fn answer(signals: &Signals, now_ms: i64) -> HealthAnswer {
    let (report, reasons, facts) = evaluate(signals, now_ms);
    HealthAnswer::new(report).with_causes(ordered_causes(reasons, &facts, signals.store_cause()))
}

/// Facts for tool refusals, without recording a health request.
pub fn causes(signals: &Signals, now_ms: i64) -> Option<Causes> {
    let (_, reasons, facts) = evaluate(signals, now_ms);
    ordered_causes(reasons, &facts, signals.store_cause())
}

/// A library cause is available only while the original store error still exists.
pub fn store_cause(error: &CatalogError) -> Option<Cause> {
    match error {
        CatalogError::Store(error) => Some(error.cause(crate::MODULE_ID)),
        _ => None,
    }
}

fn ordered_causes(
    mut reasons: Vec<Reason>,
    facts: &CauseFacts,
    store: Option<Cause>,
) -> Option<Causes> {
    reasons.sort_unstable();
    reasons.dedup();
    let mut own = reasons.into_iter().map(|reason| reason.cause(facts));
    let first = own.next()?;
    Causes::new(
        std::iter::once(first)
            .chain(store)
            .chain(own)
            .take(MAX_CAUSES)
            .collect(),
    )
    .ok()
}

fn evaluate(signals: &Signals, now_ms: i64) -> (HealthReport, Vec<Reason>, CauseFacts) {
    let (mut report, trouble) = serving_report(signals, now_ms);
    let mut reasons = Vec::from_iter(trouble);
    if let Some((error, trust_blocked)) = signals.store_poll_issue() {
        report.detail = Some(format!("published store: {error}"));
        // A key-list refusal defers new releases, even when the last head
        // check is recent enough to tolerate an ordinary transient failure.
        if trust_blocked {
            let kind = signals.store_poll_failure_kind();
            let reason = poll_reason(kind.unwrap_or(PollFailure::KeyList));
            degrade(&mut report, &mut reasons, reason);
        }
    }
    for (applies, note) in [
        (
            signals.history_is_loading() && signals.catalog_read_refusal().is_none(),
            HISTORY_LOADING_DETAIL,
        ),
        (replays_curation(signals), CURATION_REPLAY_DETAIL),
    ] {
        if applies {
            report.detail = Some(match report.detail.take() {
                Some(detail) if detail != note => format!("{detail}; {note}"),
                _ => note.to_string(),
            });
        }
    }
    // Whatever the poller does meanwhile, nobody may use the catalog now.
    let trust = signals.catalog_trust.snapshot().map(|status| status.trust);
    let first_catalog = signals.store_applied_release().is_none()
        || trust
            .as_ref()
            .is_some_and(|trust| trust.state == CatalogTrustState::FirstReleasePending);
    let trust_error = signals.catalog_trust.error();
    let read_gate = signals.catalog_read_refusal().is_some();
    let store_open = signals.store_is_open();
    let reads_refused = !store_open
        || read_gate
        || first_catalog
        || (trust.is_none() && trust_error.is_some())
        || trust
            .as_ref()
            .is_some_and(|trust| trust.state == CatalogTrustState::Withdrawn);
    let withdrawn = trust.filter(|trust| trust.state == CatalogTrustState::Withdrawn);
    let withdrawn =
        withdrawn.map(|trust| Arc::new(format!("the catalog is withdrawn: {}", trust.reason)));
    // While reads are refused, a fault is about to be repaired. Otherwise it was, unless
    // the last poll failed and says why not.
    let fault_reason = if read_gate {
        Reason::Installing
    } else if signals.counted_poll_failures() > 0 {
        unchecked_reason(signals)
    } else {
        Reason::Reinstalled
    };
    let file_error = signals.catalog_trust.file_error();
    let trust_reason = match &file_error {
        Some((error, _)) if fusiform_store::names_full_disk(error) => Reason::DiskFull,
        Some(_) => Reason::TrustFile,
        None => Reason::Installing,
    };
    let fault = signals.catalog_fault_observation();
    for (error, reason) in [
        (withdrawn, Reason::Withdrawn),
        (
            fault.as_ref().map(|(detail, _)| detail.clone()),
            fault_reason,
        ),
        (trust_error, trust_reason),
    ] {
        let Some(error) = error else { continue };
        report.detail = Some(match report.detail.take() {
            Some(detail) => format!("{detail}; also, {error}"),
            None => error.to_string(),
        });
        degrade(&mut report, &mut reasons, reason);
    }

    // A failed enrollment write is checked AFTER everything about serving, and
    // can only lower Ok to Degraded, never raise anything to Failing.
    //
    // It does not affect a single read, so it must not mask or outrank a
    // serving problem: an operator told about backups while the loop is dead
    // is being told the less urgent of two things. But it must not disappear
    // behind one either, because the only other trace is a stderr line and the
    // consequence — no backups — is discovered only when a restore is needed.
    // So when serving is already unhealthy, the catalog is named in the same
    // detail rather than replacing it.
    if signals.catalog_write_did_fail() {
        report.detail = Some(match report.detail.take() {
            Some(d) if report.status != HealthStatus::Ok => {
                format!("{d}; also, {CATALOG_WRITE_FAILED_DETAIL}")
            }
            _ => CATALOG_WRITE_FAILED_DETAIL.to_string(),
        });
        degrade(&mut report, &mut reasons, Reason::NoBackup);
    }
    // A page check cannot establish that dispatch is impaired. Keep serving
    // problems first, but do not hide a failed check behind one of them.
    if let Some(check) = signals.store_quick_check().filter(|c| c.result != "ok") {
        let detail = format!(
            "store quick_check returned: {}. Serving and polling continue; \
             investigate the reported check result and, if store damage is confirmed, \
             stop the module, move store.db and the files beside it that begin with \
             store.db- aside, and start it again or put a backup in their place",
            check.result
        );
        report.detail = Some(match report.detail.take() {
            Some(d) if report.status != HealthStatus::Ok => format!("{d}; also, {detail}"),
            _ => detail,
        });
        degrade(&mut report, &mut reasons, Reason::Damaged);
    }
    let bus_age = signals.bus_unreachable_age(tokio::time::Instant::now());
    if let Some(metrics) = &mut report.metrics {
        metrics["process_bus_unreachable_age_ms"] =
            serde_json::json!(bus_age.map(|age| age.as_millis()));
    }
    if bus_age.is_some_and(|age| age >= BUS_UNREACHABLE_AFTER) {
        report.detail = Some(match report.detail.take() {
            Some(d) if report.status != HealthStatus::Ok => {
                format!("{d}; also, {BUS_UNREACHABLE_DETAIL}")
            }
            _ => BUS_UNREACHABLE_DETAIL.to_string(),
        });
        degrade(&mut report, &mut reasons, Reason::BusUnreachable);
    }
    // Reads are answered as of the newest signed change then, so nothing is missing.
    // But a price that starts later starts late here, and only a person can set the
    // clock. That is a note and not a fault: `ck upgrade` waits until a module that was
    // `ok` says so again, and takes the update back otherwise, so such a computer could
    // never be updated. The note comes last, so that it is added to every problem.
    let behind = signals.clock_behind_ms(now_ms);
    if let Some(behind) = behind.filter(|behind| *behind > CLOCK_BEHIND_AFTER_MS) {
        let detail = format!(
            "this computer's clock is about {} behind the newest signed release; set the \
             clock. Models and prices are served as of that release",
            hours(behind)
        );
        report.detail = Some(match report.detail.take() {
            Some(d) if report.status != HealthStatus::Ok => format!("{d}; also, {detail}"),
            _ => detail,
        });
        reasons.push(Reason::ClockBehind);
    }
    // The models and prices of now are there, and nobody has to do anything. So this is
    // a note too, or every setup behind a slow or filtered network would end with a
    // problem. A failure that has to do with the served catalog was counted above.
    if let Some(error) = signals.history_failure().filter(|_| !reads_refused) {
        report.detail = Some(match report.detail.take() {
            // The last poll failed with the same error.
            Some(detail) if detail.contains(error.as_str()) => detail,
            Some(detail) => {
                format!("{detail}; also, the price history could not be downloaded: {error}")
            }
            None => format!("the price history could not be downloaded: {error}"),
        });
        reasons.push(Reason::HistoryDelayed);
    }
    if signals.restore_ack_pending() {
        let reason = Reason::RestoreNotConfirmed;
        let note = reason.summary();
        report.detail = Some(match report.detail.take() {
            Some(detail) => format!("{detail}; {note}"),
            None => note.into(),
        });
        degrade(&mut report, &mut reasons, reason);
    }
    if reads_refused && signals.vault_is_locked() {
        // These only follow from it, and what they advise wouldn't help.
        reasons.retain(|reason| {
            !matches!(
                reason,
                Reason::Installing
                    | Reason::FirstCatalog
                    | Reason::UpdateRefused
                    | Reason::VaultNotAnswering
            )
        });
        degrade(&mut report, &mut reasons, Reason::VaultLocked);
    }
    report.summary = reasons.iter().min().map(|reason| reason.summary().into());
    // A verified, recent head can keep the English report quiet even while
    // reads wait for proof or for the first catalog. Keep the refusal factual.
    if reasons.is_empty() {
        if read_gate {
            reasons.push(Reason::Installing);
        } else if first_catalog {
            reasons.push(Reason::FirstCatalog);
        }
    }
    let facts = CauseFacts {
        store_open,
        open_denied: signals.store_open_was_denied(),
        reads_refused,
        reloaded: fault.is_some_and(|(_, reloaded)| reloaded),
        trust_file_failure: file_error.is_some_and(|(_, file_io)| file_io),
        behind: behind
            .unwrap_or_default()
            .max(0)
            .unsigned_abs()
            .min(MAX_SAFE_INTEGER),
    };
    (report, reasons, facts)
}

/// More than an hour, in the unit that a person would use.
fn hours(ms: i64) -> String {
    let hours = (ms + 30 * 60_000) / (60 * 60_000);
    match hours {
        1 => "1 hour".into(),
        2..48 => format!("{hours} hours"),
        _ => format!("{} days", (hours + 12) / 24),
    }
}

/// Whether the poller derives the stored curation again while the catalog is served.
/// The result takes its place in one transaction, so reads answer from what is
/// stored until then, unless something else forbids them.
fn replays_curation(signals: &Signals) -> bool {
    signals.curation_is_replaying() && signals.catalog_read_refusal().is_none()
}

/// Health as far as serving catalog reads is concerned, and why it isn't `Ok`.
fn serving_report(signals: &Signals, now_ms: i64) -> (HealthReport, Option<Reason>) {
    let report = |status, detail, reason| {
        let report = HealthReport {
            status,
            detail: Some(detail),
            metrics: Some(metrics(signals, now_ms)),
            summary: None,
        };
        (report, reason)
    };
    let ok = |detail| report(HealthStatus::Ok, detail, None);
    let degraded = |reason, detail| report(HealthStatus::Degraded, detail, Some(reason));
    // Dispatch impairment first: without a store, nothing else is meaningful.
    // A module reporting "degraded, catalog is stale" while unable to answer
    // any read at all would be describing the less important of its two
    // problems.
    if !signals.store_is_open() {
        let detail = "store is not open; no read can be answered".to_string();
        return report(HealthStatus::Failing, detail, Some(closed_reason(signals)));
    }

    // The published head counts as checked only after the replay, which can take
    // minutes. Each verified release shows meanwhile that it goes on. A replay that
    // failed before is judged like every other failure, also while it is tried again.
    if replays_curation(signals) && signals.counted_poll_failures() == 0 {
        let age = signals.store_replay_progress_age_ms(now_ms).unwrap_or(0);
        return if age > STORE_HEAD_STALE_AFTER_MS {
            let minutes = age / 60_000;
            let detail =
                format!("the update of the catalog has made no progress in {minutes} minutes");
            degraded(Reason::ReplayStopped, detail)
        } else {
            ok(CURATION_REPLAY_DETAIL.to_string())
        };
    }

    let mut checked_age = signals.store_head_check_age_ms(now_ms);
    let serving_pinned = signals.catalog_read_refusal().is_none()
        && signals.catalog_trust.snapshot().is_some_and(|status| {
            status.trust.state == CatalogTrustState::Verified
                && status.trust.key_list_seq == 0
                && status.proof_pending
        });
    if signals.history_is_loading() {
        // The head is not checked again while the history is replayed, which can take
        // minutes. Each release that was verified meanwhile shows that it goes on.
        let progress = signals.store_replay_progress_age_ms(now_ms);
        checked_age = checked_age.map(|age| progress.map_or(age, |progress| progress.min(age)));
    }
    let failures = signals.counted_poll_failures();
    let cadence = if failures == 0 {
        signals.store_poll_interval_ms()
    } else {
        crate::store_poll::RETRY_INTERVAL_MS
    };
    // Allow the extra wait for the next scheduled check, not extra time for
    // a check to fail or for a replay to make progress.
    let extra_wait = cadence - crate::store_poll::RETRY_INTERVAL_MS;
    let attempt_age = signals.attempt_age_ms(now_ms);
    let checking = attempt_age
        .zip(checked_age)
        .is_some_and(|(attempt, head)| attempt < head);
    let silence_limit = STORE_LOOP_SILENT_AFTER_MS + if checking { 0 } else { extra_wait };
    // A long catch-up can be active before the head is verified. Measure
    // silence since the most recent attempt, verified release or head.
    let activity_age = attempt_age
        .into_iter()
        .chain(checked_age)
        .chain(signals.store_replay_progress_age_ms(now_ms))
        .min()
        .map(|age| signals.watched_silence_ms(age, now_ms));
    match activity_age {
        Some(age) if age > silence_limit => degraded(
            Reason::LoopStopped,
            format!(
                "the published store poll loop has had no activity in {} minutes \
                 (cadence is {} {}); check for a stuck catch-up or restart the module",
                age / 60_000,
                cadence / 60_000,
                if cadence == 60_000 {
                    "minute"
                } else {
                    "minutes"
                },
            ),
        ),
        _ => match checked_age {
            Some(age) if age > STORE_HEAD_STALE_AFTER_MS + extra_wait => degraded(
                unchecked_reason(signals),
                format!(
                    "published head was last verified {} minutes ago",
                    age / 60_000
                ),
            ),
            Some(_) if failures >= FAILURE_STREAK_DEGRADED => degraded(
                unchecked_reason(signals),
                format!("{failures} consecutive published store poll failures"),
            ),
            Some(age) => ok(format!(
                "published head verified {} minutes ago",
                age / 60_000
            )),
            None if serving_pinned && failures < FAILURE_STREAK_DEGRADED => {
                ok("the stored catalog is serving while its signed history is checked".into())
            }
            None => degraded(
                unchecked_reason(signals),
                "waiting for verified store head".to_string(),
            ),
        },
    }
}

/// The metrics an operator reads.
///
/// # Metric scopes
///
/// A `process_` prefix means the value counts what THIS PROCESS has done since
/// it started. Catalog-history metrics survive a restart by being adopted from
/// the store. `store_open` describes the current handle; `store_quick_check`
/// describes the store's pages at its own `checked_at_ms`, measured anew at
/// startup rather than adopted from history. For a signed store, the failure
/// count, age and class refer to local polls rather than the imported history.
///
/// The distinction is not pedantry. Before it, `poll_attempts` read `1` on a
/// module that had been running all day against a store holding fourteen
/// observations — true of the process, and read as a statement about fusiform.
/// It sat in the same flat object as `observation_age_ms`, which describes the
/// catalog, with nothing to say they answer different questions.
///
/// SUBC's rule, from the null-write-age defect one field over: a process-scoped
/// and a subject-scoped metric need different names or different values, never
/// the same field. The counters cannot be adopted from the store — the
/// conservation identity only holds within one process, since a restart resets
/// both halves together — so the name is what has to carry it.
fn metrics(signals: &Signals, now_ms: i64) -> serde_json::Value {
    let (attempts, recorded) = signals.attempt_ledger();
    let (failures_ever, last_failure_age) = signals.failure_history(now_ms);
    let (model_count, models_priced) = signals.model_counts();
    serde_json::json!({
        // Both halves of the conservation identity, so an operator can see the
        // divergence rather than take health's word for it. Named for what
        // they count: ticks that started, and ticks that committed to SQLite.
        "process_poll_attempts": attempts,
        "process_polls_recorded": recorded,
        // Lifetime difference, including in-flight ticks and store-mode
        // checks that verified the same head and had nothing to persist.
        "process_polls_unrecorded": attempts.saturating_sub(recorded),
        // Deliberately process-scoped and deliberately NOT adopted: a restart
        // genuinely does clear the streak, because the new process has failed
        // nothing yet. The staleness clock is the signal that survives an
        // outage across a restart, and it is a catalog-scoped one.
        "process_consecutive_failures": signals.consecutive_failures(),
        // Keep healed failures visible after the streak resets. For signed
        // stores these describe the local poller, not the archive's publisher.
        "failures_ever": failures_ever,
        "last_failure_age_ms": last_failure_age,
        // Present so a machine reading health can branch on the cause without
        // parsing the detail sentence.
        "last_failure_class": signals.last_failure_class().map(fusiform_store::failure_class_word),
        // Catalog history: adopted from the store at startup, so
        // these describe the catalog rather than the process reading it.
        "observation_age_ms": signals.observation_age_ms(now_ms),
        "last_write_age_ms": signals.last_write_age_ms(now_ms),
        "model_count": model_count,
        "models_priced": models_priced,
        "store_open": signals.store_is_open(),
        "process_bus_published_version": signals.bus_published_version(),
        "process_bus_publish_failures": signals.bus_publish_failures(),
        "process_bus_last_error": signals.bus_last_error(),
        // A fresh observation of the store at startup, not adopted history.
        "store_quick_check": signals.store_quick_check().map(|check| serde_json::json!({
            "result": check.result,
            "checked_at_ms": check.checked_at_ms,
            "duration_ms": check.duration_ms,
        })),
        // Process-scoped: set when THIS process failed to write the backup
        // enrollment descriptor at startup, and cleared only by a restart that
        // writes it.
        "process_backup_catalog_write_failed": signals.catalog_write_did_fail(),
        // How long since the loop last ATTEMPTED, distinct from how long since
        // it last observed. A failing loop keeps this current while
        // observation_age_ms grows; a stopped loop leaves both behind.
        //
        // Process-scoped, and correctly so: the stopped-loop check it feeds is
        // asking whether THIS process's loop is running, which is not a
        // property of the catalog. Null right after a restart is the honest
        // answer — nothing has attempted yet — and the check does not fire on
        // null, so a fresh process is never called stopped.
        //
        // An earlier version of this comment said it was adopted from the
        // observation clock at startup. It is not, and the scope test caught
        // that within a minute of the sentence being written.
        "process_attempt_age_ms": signals.attempt_age_ms(now_ms),
        "store_applied_release": signals.store_applied_release(),
        "curation_skipped_count": signals.curation_skipped().map_or(0, |report| report.count),
        "process_store_poll_failures": signals.store_poll_failures(),
        "process_store_poll_error": signals.store_poll_error().as_deref(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_store() -> Signals {
        let s = Signals::for_store("https://models.example/".into());
        s.store_opened();
        s.store_head_checked(0);
        s
    }

    const NO_HISTORY_FILE: &str =
        "v1/history/base.json: download failed after 0 decoded bytes: connection refused";

    /// A new computer that serves the current catalog.
    fn loading_history() -> Signals {
        let signals = open_store();
        signals.record_store_applied_release(7);
        signals.set_history_loading(true);
        signals
    }

    fn failing(error: &str, times: u64) -> Signals {
        let signals = open_store();
        for _ in 0..times {
            signals.store_poll_result(Some(error.into()));
        }
        signals
    }

    fn closed(error: &str, tries_again: bool) -> Signals {
        let signals = Signals::new();
        signals.store_startup_status(format!("store did not open: {error}"));
        signals.store_start_failed(tries_again);
        signals
    }

    /// A state in which nothing else is wrong. Without a wildcard, so that a new reason
    /// needs one too.
    fn only(reason: Reason) -> (Signals, i64) {
        const FAILED: &str = "v1/head: download failed after 0 decoded bytes: ";
        const HOUR: i64 = 60 * 60_000;
        let signals = match reason {
            Reason::ClosedDiskFull => closed("database or disk is full", true),
            Reason::RestoreRefused(refusal) => {
                let signals = Signals::new();
                signals.record_restore_refusal(refusal);
                signals
            }
            Reason::ClosedNewerStore => closed("A newer version wrote rows", false),
            Reason::ClosedRetrying => closed("disk I/O error", true),
            Reason::ClosedDamaged => closed("file is not a database", false),
            Reason::ClosedForGood => closed("Permission denied", false),
            Reason::Opening => Signals::new(),
            Reason::DiskFull => failing("commit: database or disk is full", 4),
            Reason::CertificateDate => failing(
                "The certificate of a.b has expired or isn't valid yet; check this computer's clock.",
                4,
            ),
            Reason::Certificate => {
                failing("The certificate of a.b isn't trusted by this computer.", 4)
            }
            Reason::Proxy => failing("The proxy couldn't be reached.", 4),
            Reason::NoConnection => failing(FAILED.trim_end(), 4),
            Reason::WrongAnswer => failing(
                &format!("{FAILED}HTTP status server error (503 Service Unavailable)"),
                4,
            ),
            Reason::Withdrawn => {
                let signals = open_store();
                signals.catalog_trust.withdrawn_for_tests();
                signals
            }
            Reason::Damaged => {
                let signals = open_store();
                signals.record_store_quick_check("Page 17: free space corruption".into(), 0, 3);
                signals
            }
            Reason::LoopStopped => return (open_store(), STORE_LOOP_SILENT_AFTER_MS + 1),
            Reason::ReplayStopped => {
                let signals = open_store();
                signals.store_replay_progress(0);
                signals.curation_replay_began();
                return (signals, STORE_HEAD_STALE_AFTER_MS + 1);
            }
            Reason::TrustFile => {
                let signals = open_store();
                let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
                signals.catalog_trust.record_result(Err(denied));
                signals
            }
            Reason::NoBackup => {
                let signals = open_store();
                signals.catalog_write_failed();
                signals
            }
            Reason::RestoreNotConfirmed => {
                let signals = open_store();
                signals.set_restore_ack_pending(true);
                signals
            }
            Reason::Reinstalled => {
                let signals = open_store();
                signals.set_catalog_fault_observation(Some("the catalog was installed again".into()), true);
                signals
            }
            Reason::ClockBehind => {
                let signals = open_store();
                signals.record_newest_signed_change(2 * HOUR);
                signals
            }
            Reason::Installing => {
                let signals = Signals::new();
                signals.store_opened();
                signals.record_store_applied_release(7);
                signals.set_catalog_read_refusal(Some("waiting for proof".into()));
                signals
            }
            Reason::VaultLocked => {
                let signals = Signals::new();
                signals.store_opened();
                signals.record_store_applied_release(7);
                signals.set_catalog_read_refusal(Some("waiting for the vault".into()));
                signals.store_trust_poll_failure("no vault: vault_locked".into());
                signals.set_vault_locked(true);
                signals
            }
            Reason::VaultNotAnswering => {
                let signals = Signals::new();
                signals.store_opened();
                signals.record_store_applied_release(7);
                signals.set_catalog_read_refusal(Some("waiting for the vault".into()));
                signals.store_trust_poll_failure(
                    "the stored catalog cannot be checked without the vault: route.open reply deadline elapsed".into(),
                );
                signals
            }
            Reason::UpdateRefused => failing("v1/head signature: wrong", 4),
            Reason::FirstCatalog => {
                let signals = Signals::new();
                signals.store_opened();
                signals
            }
            Reason::Checking => {
                let signals = open_store();
                signals.record_store_applied_release(7);
                signals.store_replay_progress(STORE_HEAD_STALE_AFTER_MS + 1);
                return (signals, STORE_HEAD_STALE_AFTER_MS + 1);
            }
            Reason::BusUnreachable => {
                // No outage counts from before the start of the process.
                let started = tokio::time::Instant::now().checked_sub(BUS_UNREACHABLE_AFTER);
                let signals = open_store().with_process_start(started.expect("a clock that runs"));
                signals.bus_reconnecting(BUS_UNREACHABLE_AFTER);
                signals
            }
            Reason::HistoryDelayed => {
                let signals = loading_history();
                signals.history_poll_failure(NO_HISTORY_FILE.into());
                signals
            }
        };
        (signals, 0)
    }

    #[test]
    fn health_sentences_and_details_stay_compatible() {
        let expected = include_str!("../fixtures/health-reasons.txt")
            .trim_end_matches('\n')
            .split("\n\n");
        assert_eq!(expected.clone().count(), Reason::ALL.len());
        for (&reason, expected) in Reason::ALL.iter().zip(expected) {
            let (signals, now) = only(reason);
            let report = report(&signals, now);
            let actual = format!(
                "{reason:?} {:?}\n{}\n{}",
                report.status,
                report.summary.unwrap(),
                report.detail.unwrap(),
            );
            assert_eq!(actual, expected, "{reason:?}");
        }
    }

    #[test]
    fn a_restore_with_no_room_uses_the_closed_full_disk_reason() {
        let signals = Signals::new();
        signals.record_restore_refusal(Refusal::NoRoom);
        let report = report(&signals, 0);
        assert_eq!(report.status, HealthStatus::Failing);
        assert_eq!(
            report.summary.as_deref(),
            Some(Reason::ClosedDiskFull.summary())
        );
        assert_eq!(
            causes(&signals, 0).unwrap().first().code,
            "disk_full_closed"
        );
    }

    #[test]
    fn each_reason_tells_a_person_what_to_do() {
        for reason in Reason::ALL {
            let (signals, now) = only(*reason);
            let report = report(&signals, now);
            assert_eq!(
                report.status,
                match reason {
                    Reason::ClosedDiskFull
                    | Reason::RestoreRefused(_)
                    | Reason::ClosedNewerStore
                    | Reason::ClosedRetrying
                    | Reason::ClosedDamaged
                    | Reason::ClosedForGood
                    | Reason::Opening => HealthStatus::Failing,
                    Reason::ClockBehind | Reason::HistoryDelayed => HealthStatus::Ok,
                    _ => HealthStatus::Degraded,
                },
                "{reason:?}: {report:?}"
            );
            let summary = report
                .summary
                .expect("a report that isn't ok has a sentence");
            assert_eq!(summary, reason.summary(), "{reason:?}");

            // What the daemon demands, or it drops the sentence.
            let max = subc_protocol::session::HEALTH_SUMMARY_MAX_CHARS;
            assert!(summary.chars().count() <= max, "{reason:?} is too long");
            assert!(!summary.contains(|c: char| c.is_control() || "{[".contains(c)));
            if let Some((_, command)) = summary.split_once('`') {
                let command = command.strip_suffix('`').expect("the command comes last");
                assert!(command.starts_with("ck "), "{summary}");
                assert!(!command.contains('`'), "{summary}");
            }
            // Files of this repository, which nobody has who only uses the program.
            assert!(!summary.contains("docs/") && !summary.contains(".md"));
        }
        assert_eq!(report(&open_store(), 0).summary, None);
        assert_eq!(report(&failing("no answer", 1), 0).summary, None);
    }

    #[test]
    fn causes_cover_every_reason_and_fit_the_published_list() {
        use std::collections::BTreeSet;

        let list: cortexkit_causes::CauseList = serde_json::from_slice(crate::CAUSES_JSON).unwrap();
        list.check().unwrap();
        let mut sent = BTreeSet::new();
        let mut check = |cause: Cause| {
            cause.check().unwrap();
            list.allows(&cause).unwrap();
            sent.insert(cause.code);
        };
        for &reason in Reason::ALL {
            let (signals, now) = only(reason);
            let (_, reasons, facts) = evaluate(&signals, now);
            assert!(reasons.contains(&reason), "{reason:?}: {reasons:?}");
            for cause in causes(&signals, now).unwrap() {
                check(cause);
            }
            check(reason.cause(&facts));
        }

        let denied = closed("Permission denied", false);
        denied.record_store_open_denied(true);
        check(causes(&denied, 0).unwrap().first().clone());

        let serving = open_store();
        serving.record_store_applied_release(7);
        let (_, _, facts) = evaluate(&serving, 0);
        check(Reason::Installing.cause(&facts));
        check(Reason::ClosedDamaged.cause(&facts));
        serving.set_catalog_fault(Some("the catalog was not proven".into()));
        check(causes(&serving, 0).unwrap().first().clone());
        serving.set_catalog_fault(None);
        serving
            .catalog_trust
            .record_result(Err(std::io::Error::other("could not start checking trust")));
        check(causes(&serving, 0).unwrap().first().clone());
        assert_eq!(
            sent,
            list.causes.into_iter().map(|cause| cause.code).collect()
        );
    }

    #[test]
    fn causes_keep_summary_priority_and_limit_the_list() {
        let (signals, _) = only(Reason::BusUnreachable);
        let now = STORE_LOOP_SILENT_AFTER_MS + 1;
        signals.store_trust_poll_failure("v1/head signature: wrong".into());
        signals.catalog_trust.withdrawn_for_tests();
        signals.set_catalog_read_refusal(Some("waiting for proof".into()));
        signals.set_catalog_fault(Some("waiting for proof".into()));
        signals
            .catalog_trust
            .record_result(Err(std::io::ErrorKind::PermissionDenied.into()));
        signals.catalog_write_failed();
        signals.record_store_quick_check("Page 17".into(), 0, 3);
        signals.record_newest_signed_change(now + 2 * CLOCK_BEHIND_AFTER_MS);

        let causes = causes(&signals, now).unwrap();
        let codes: Vec<_> = causes
            .as_slice()
            .iter()
            .map(|cause| cause.code.as_str())
            .collect();
        assert_eq!(
            codes,
            [
                "catalog_withdrawn",
                "data_damaged",
                "checks_stopped",
                "file_not_saved",
                "own_entries_not_backed_up",
                "clock_behind",
                "catalog_installing",
                "catalog_update_unusable",
            ]
        );
        assert_eq!(
            report(&signals, now).summary.as_deref(),
            Some(Reason::Withdrawn.summary())
        );
        assert_eq!(
            causes.as_slice()[5].values["behind"],
            Value::duration(7_200_000)
        );

        let healthy = open_store();
        healthy.record_store_applied_release(1);
        assert!(super::causes(&healthy, 0).is_none());
    }

    #[tokio::test]
    async fn causes_samples_match_live_health_and_refusals() {
        use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
        use serde_json::json;
        use sha2::{Digest, Sha256};
        use std::{fmt::Write as _, fs, path::Path};
        use subc_client_rs::HandlerOutcome;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            fusiform_store::CatalogStore::open_for_store(&StorageDescriptor {
                module_id: "fusiform".into(),
                storage_namespace: "default".into(),
                isolation: Isolation::Module,
                backend: StorageBackend::Sqlite {
                    path: dir.path().join("store.db").to_string_lossy().into(),
                },
            })
            .unwrap(),
        );
        let first = Arc::new(only(Reason::FirstCatalog).0);
        let withdrawn = Arc::new(only(Reason::Withdrawn).0);
        withdrawn.store_head_checked(crate::route::now_ms());
        withdrawn.record_store_applied_release(1);

        let health_sample =
            |signals: &Signals| serde_json::to_value(super::answer(signals, 0)).unwrap();
        let two = only(Reason::Damaged).0;
        two.catalog_write_failed();
        let clock = only(Reason::ClockBehind).0;
        let mut samples = std::collections::BTreeMap::from([
            ("health-first-catalog.json", health_sample(&first)),
            ("health-two-causes.json", health_sample(&two)),
            ("health-clock-behind.json", health_sample(&clock)),
        ]);
        for (name, code, expected, signals) in [
            (
                "refusal-first-catalog.json",
                "unavailable",
                "first_catalog_loading",
                first,
            ),
            (
                "refusal-withdrawn.json",
                "catalog_withdrawn",
                "catalog_withdrawn",
                withdrawn,
            ),
        ] {
            let body = br#"{"name":"catalog.get","arguments":{}}"#.to_vec();
            let outcome = crate::serve_request(store.clone(), signals.clone(), body).await;
            let HandlerOutcome::ErrorWithDetail {
                code: actual,
                message,
                detail,
            } = outcome
            else {
                panic!("expected a refusal for {expected}, got {outcome:?}");
            };
            assert_eq!(actual, code);
            let sent = Causes::from_detail(&detail).unwrap();
            assert_eq!(sent.first().code, expected);
            assert_eq!(Some(sent), causes(&signals, crate::route::now_ms()));
            samples.insert(
                name,
                json!({"code":actual, "message":message, "detail":detail}),
            );
        }

        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/causes-v1");
        let update = std::env::var_os("UPDATE_CAUSES_VECTORS").is_some();
        let mut sums = String::new();
        for (name, value) in samples {
            let bytes = format!("{}\n", serde_json::to_string_pretty(&value).unwrap());
            if update {
                fs::write(path.join(name), &bytes).unwrap();
            }
            assert_eq!(
                fs::read_to_string(path.join(name)).unwrap(),
                bytes,
                "{name}"
            );
            writeln!(sums, "{:x}  {name}", Sha256::digest(bytes.as_bytes())).unwrap();
        }
        if update {
            fs::write(path.join("SHA256SUMS"), &sums).unwrap();
        }
        assert_eq!(fs::read_to_string(path.join("SHA256SUMS")).unwrap(), sums);
    }

    #[test]
    fn of_several_reasons_a_person_sees_the_one_to_act_on_first() {
        let (signals, _) = only(Reason::BusUnreachable);
        signals.store_trust_poll_failure("v1/head: download failed after 0 decoded bytes".into());
        let sentence = |signals: &Signals| report(signals, 0).summary.unwrap();
        signals.catalog_write_failed();
        signals.record_newest_signed_change(2 * 60 * 60_000);
        // Without the internet, nothing would take the place of the damaged data.
        signals.record_store_quick_check("Page 17".into(), 0, 3);
        assert_eq!(sentence(&signals), Reason::NoConnection.summary());
        signals.store_poll_result(None);
        assert_eq!(sentence(&signals), Reason::Damaged.summary());
        signals.replace_store_quick_check("ok".into(), 0, 3);
        assert_eq!(sentence(&signals), Reason::NoBackup.summary());
        let (bus, _) = only(Reason::BusUnreachable);
        bus.record_newest_signed_change(2 * 60 * 60_000);
        assert_eq!(sentence(&bus), Reason::ClockBehind.summary());

        // The first failure of a new computer is named at once.
        let (new, _) = only(Reason::FirstCatalog);
        new.store_poll_result(Some("The proxy couldn't be reached.".into()));
        assert_eq!(sentence(&new), Reason::Proxy.summary());
    }

    /// Health is asked twice a minute, and the loop runs once a minute, as long as
    /// nothing stops it.
    struct Day {
        signals: Signals,
        started: tokio::time::Instant,
        wall: i64,
        monotonic: i64,
    }

    impl Day {
        const HOUR: i64 = 60 * 60_000;

        fn new() -> Self {
            let started = tokio::time::Instant::now();
            let day = Self {
                signals: Signals::for_store("https://models.example/".into())
                    .with_process_start(started),
                started,
                wall: 1_000 * Self::HOUR,
                monotonic: 0,
            };
            day.signals.store_opened();
            day
        }

        fn ask(&self) -> HealthReport {
            let monotonic = Duration::from_millis(self.monotonic as u64);
            self.signals
                .health_asked(self.wall, self.started + monotonic);
            report(&self.signals, self.wall)
        }

        fn half_a_minute(&mut self) -> HealthReport {
            self.wall += 30_000;
            self.monotonic += 30_000;
            self.ask()
        }

        fn works(&mut self, minutes: i64) {
            for _ in 0..minutes {
                self.half_a_minute();
                self.signals.attempted(self.wall + 30_000);
                self.signals.store_head_checked(self.wall + 30_000);
                let report = self.half_a_minute();
                assert_eq!(report.status, HealthStatus::Ok, "{report:?}");
            }
        }

        /// How long health takes to say that the loop is stuck.
        fn until_stuck(&mut self) -> i64 {
            let from = self.monotonic;
            loop {
                let detail = self.half_a_minute().detail.unwrap();
                let passed = self.monotonic - from;
                if detail.contains("no activity") {
                    return passed;
                }
                assert!(passed < Self::HOUR, "{detail}");
            }
        }
    }

    #[test]
    fn a_computer_that_slept_does_not_make_the_loop_look_stuck() {
        // The monotonic clock stops during sleep on Linux and macOS, and not on Windows.
        for monotonic in [5_000, 10 * Day::HOUR] {
            let mut day = Day::new();
            day.works(20);
            day.wall += 10 * Day::HOUR;
            day.monotonic += monotonic;
            let woke = day.ask();
            let detail = woke.detail.unwrap();
            assert!(!detail.contains("no activity"), "{detail}");
            assert_eq!(woke.status, HealthStatus::Degraded, "the head is old");
            assert_ne!(woke.summary.unwrap(), Reason::LoopStopped.summary());
            day.works(20);
        }
    }

    #[test]
    fn a_stuck_loop_is_reported_as_fast_as_ever() {
        let limit = STORE_LOOP_SILENT_AFTER_MS..=STORE_LOOP_SILENT_AFTER_MS + 60_000;
        // How the wall clock jumps before the loop stops: not at all, by a night, and
        // back by two days because somebody set it.
        for jump in [0, 10 * Day::HOUR, -48 * Day::HOUR] {
            let mut day = Day::new();
            day.works(20);
            day.wall += jump;
            let passed = day.until_stuck();
            assert!(
                limit.contains(&passed),
                "{passed} ms after a jump of {jump}"
            );
            let summary = day.ask().summary.unwrap();
            assert_eq!(summary, Reason::LoopStopped.summary());
        }
    }

    #[test]
    fn store_applied_release_metric_names_the_current_release() {
        let signals = Signals::for_store("https://models.example/".into());
        assert_eq!(
            metrics(&signals, 0).get("store_applied_release"),
            Some(&serde_json::Value::Null)
        );
        signals.record_store_applied_release(7);
        signals.store_poll_result(Some("published head unavailable".into()));
        assert_eq!(metrics(&signals, 0)["store_applied_release"], 7);
    }

    #[test]
    fn a_store_catchup_verifying_releases_is_not_a_silent_loop() {
        let signals = Signals::for_store("https://example.test/".into());
        signals.store_opened();
        signals.attempted(0);
        let now = STORE_LOOP_SILENT_AFTER_MS + 1;
        let detail = |now| report(&signals, now).detail.unwrap();
        assert!(detail(now).contains("no activity"));
        signals.store_replay_progress(now);
        assert_eq!(detail(now), "waiting for verified store head");
        assert!(detail(now + STORE_LOOP_SILENT_AFTER_MS + 1).contains("no activity"));
    }

    #[test]
    fn a_history_that_takes_longer_than_a_head_stays_fresh_is_ok() {
        let signals = open_store();
        signals.attempted(0);
        let now = STORE_HEAD_STALE_AFTER_MS + 1;
        assert_eq!(report(&signals, now).status, HealthStatus::Degraded);
        signals.set_history_loading(true);
        assert_eq!(report(&signals, now).status, HealthStatus::Degraded);
        signals.store_replay_progress(now);
        let ok = report(&signals, now);
        assert_eq!(ok.status, HealthStatus::Ok, "{ok:?}");
        assert!(ok.detail.unwrap().contains(HISTORY_LOADING_DETAIL));
        let stuck = report(&signals, 2 * now);
        assert_eq!(stuck.status, HealthStatus::Degraded);
    }

    #[test]
    fn a_history_that_cannot_be_downloaded_is_a_note_until_it_is_there() {
        let signals = loading_history();
        let state = |signals: &Signals| {
            let report = report(signals, 0);
            (report.status, report.summary)
        };
        let ok = (HealthStatus::Ok, None);
        let note = Some(Reason::HistoryDelayed.summary().to_owned());
        let delayed = (HealthStatus::Ok, note);
        assert_eq!(state(&signals), ok, "nothing failed yet");
        for _ in 0..3 * FAILURE_STREAK_DEGRADED {
            signals.history_poll_failure(NO_HISTORY_FILE.into());
            assert_eq!(state(&signals), delayed);
        }
        let causes = causes(&signals, 0).unwrap();
        assert_eq!(causes.as_slice().len(), 1);
        assert_eq!(causes.first().code, "price_history_delayed");

        // Another release was taken over, and the head was checked. The history is still
        // missing, and the reason stays in the detail.
        signals.store_poll_result(None);
        signals.store_head_checked(0);
        assert_eq!(state(&signals), delayed);
        let detail = report(&signals, 0).detail.unwrap();
        assert!(detail.contains(NO_HISTORY_FILE), "{detail}");

        // The failures of the history don't count for the head, which can fail for a moment.
        signals.history_poll_failure(NO_HISTORY_FILE.into());
        for failure in 1..=FAILURE_STREAK_DEGRADED {
            assert_eq!(state(&signals), delayed, "{failure}");
            signals.store_poll_result(Some("v1/head: HTTP 503".into()));
        }
        let head = Some(Reason::WrongAnswer.summary().to_owned());
        assert_eq!(state(&signals), (HealthStatus::Degraded, head));
        // The head could be reached again before the history failed again.
        signals.history_poll_failure(NO_HISTORY_FILE.into());
        assert_eq!(state(&signals), delayed);

        // With another problem, that one is named first.
        signals.catalog_write_failed();
        let backup = Some(Reason::NoBackup.summary().to_owned());
        assert_eq!(state(&signals), (HealthStatus::Degraded, backup));

        let signals = only(Reason::HistoryDelayed).0;
        signals.set_catalog_read_refusal(Some("withdrawn".into()));
        assert_ne!(state(&signals), delayed, "nothing is served");
        signals.set_catalog_read_refusal(None);
        assert_eq!(state(&signals), delayed);
        signals.set_history_loading(false);
        signals.store_poll_result(None);
        assert_eq!(state(&signals), ok, "the history is there");
    }

    #[test]
    fn a_curation_replay_is_ok_until_it_fails_or_stops() {
        let signals = Signals::for_store("https://example.test/".into());
        signals.store_opened();
        signals.store_startup_status("waiting for verified store head".into());
        signals.attempted(0);
        assert_eq!(report(&signals, 0).status, HealthStatus::Degraded);

        signals.store_replay_progress(0);
        signals.curation_replay_began();
        let running = report(&signals, STORE_HEAD_STALE_AFTER_MS);
        assert_eq!(running.status, HealthStatus::Ok, "{running:?}");
        assert_eq!(running.detail.unwrap(), CURATION_REPLAY_DETAIL);
        let stopped = report(&signals, STORE_HEAD_STALE_AFTER_MS + 1);
        assert_eq!(stopped.status, HealthStatus::Degraded);
        assert!(stopped
            .detail
            .unwrap()
            .contains("no progress in 4 minutes; the catalog is being"));
        signals.store_replay_progress(STORE_HEAD_STALE_AFTER_MS + 1);
        let goes_on = report(&signals, STORE_HEAD_STALE_AFTER_MS + 1);
        assert_eq!(goes_on.status, HealthStatus::Ok);

        // Nobody may read the catalog now, so the sentence would be false.
        signals.set_catalog_read_refusal(Some("withdrawn".into()));
        let refused = report(&signals, 0);
        assert_eq!(refused.status, HealthStatus::Degraded);
        assert!(!refused.detail.unwrap().contains("stay available"));
        signals.set_catalog_read_refusal(None);

        signals.store_poll_result(Some("v1/head: HTTP 503".into()));
        signals.curation_replay_ended(false);
        let failed = report(&signals, 0);
        assert_eq!(failed.status, HealthStatus::Degraded);
        assert_eq!(failed.detail.unwrap(), "published store: v1/head: HTTP 503");
        signals.curation_replay_began();
        let again = report(&signals, 0);
        assert_eq!(again.status, HealthStatus::Degraded);
        assert!(again.detail.unwrap().contains("HTTP 503; the catalog is"));

        signals.store_head_checked(0);
        signals.store_poll_result(None);
        signals.curation_replay_ended(true);
        let done = report(&signals, 0);
        assert_eq!(done.status, HealthStatus::Ok);
        assert_eq!(
            done.detail.unwrap(),
            "published head verified 0 minutes ago"
        );

        // A head that could not be reached before says nothing about the replay.
        signals.store_poll_result(Some("v1/head: HTTP 503".into()));
        signals.curation_replay_ended(false);
        signals.curation_replay_began();
        assert_eq!(report(&signals, 0).status, HealthStatus::Ok);
    }

    #[test]
    fn one_transient_store_poll_failure_is_not_degraded() {
        let now = 10_000_000;
        let store = Signals::for_store("https://example.test/".into());
        store.store_opened();
        store.attempted(now - 61_000);
        store.store_head_checked(now - 60_000);
        store.attempted(now - 1_000);
        let error = "v1/releases/7: HTTP status client error (404 Not Found)";
        store.store_poll_result(Some(error.into()));
        let store_report = report(&store, now);
        assert_eq!(store_report.status, HealthStatus::Ok, "{store_report:?}");
        assert_eq!(
            store_report.detail.unwrap(),
            format!("published store: {error}")
        );
        let metrics = store_report.metrics.unwrap();
        assert_eq!(metrics["process_store_poll_failures"], 1);
        assert_eq!(metrics["process_store_poll_error"], error);
    }

    #[test]
    fn store_health_degrades_for_bootstrap_staleness_and_failure_streaks() {
        let now = 10_000_000;
        let store = Signals::for_store("https://example.test/".into());
        store.store_opened();
        store.attempted(now);
        assert_eq!(report(&store, now).status, HealthStatus::Degraded);
        assert_eq!(metrics(&store, now)["process_store_poll_failures"], 0);

        store.store_head_checked(now);
        store.store_poll_result(None);
        for failure in 1..=FAILURE_STREAK_DEGRADED {
            store.store_poll_result(Some("upstream unavailable".into()));
            assert_eq!(
                report(&store, now).status,
                if failure < FAILURE_STREAK_DEGRADED {
                    HealthStatus::Ok
                } else {
                    HealthStatus::Degraded
                }
            );
        }
        store.store_poll_result(None);
        let recovered = report(&store, now);
        assert_eq!(recovered.status, HealthStatus::Ok);
        let metrics = recovered.metrics.unwrap();
        assert_eq!(metrics["process_store_poll_failures"], 0);
        assert_eq!(metrics["process_store_poll_error"], serde_json::Value::Null);

        let stale = now + STORE_HEAD_STALE_AFTER_MS + 1;
        store.attempted(stale);
        store.store_replay_progress(stale);
        let report = report(&store, stale);
        assert_eq!(report.status, HealthStatus::Degraded);
        assert!(report.detail.unwrap().contains("last verified 4 minutes"));
    }

    #[test]
    fn a_healthy_ten_minute_wait_does_not_hide_a_failed_check() {
        let signals = open_store();
        signals.record_store_applied_release(1);
        signals.set_store_poll_interval_ms(crate::store_poll::POLL_INTERVAL_MS);
        let now = 600_000;
        assert_eq!(report(&signals, now).status, HealthStatus::Ok);
        let silent = report(&signals, 21 * 60_000 + 1);
        assert!(silent.detail.unwrap().contains("cadence is 10 minutes"));

        signals.attempted(now);
        let stuck = report(&signals, now + 12 * 60_000 + 1);
        assert!(stuck.detail.unwrap().contains("no activity in 12 minutes"));
        signals.store_poll_result(Some("v1/head: HTTP 503".into()));
        let failed = report(&signals, now);
        assert_eq!(failed.status, HealthStatus::Degraded);
        assert!(failed.detail.unwrap().contains("HTTP 503"));
    }

    #[test]
    fn no_store_is_failing_regardless_of_everything_else() {
        let s = Signals::new();
        // Even with a perfectly fresh observation: a catalog nobody can read is
        // worse than a stale one.
        s.observed(1_000);
        let r = report(&s, 1_100);
        assert_eq!(r.status, HealthStatus::Failing);
        assert!(r.detail.unwrap().contains("store"));
    }

    #[test]
    fn store_quick_check_failure_is_degraded_with_the_sqlite_result() {
        let s = open_store();
        s.observed(0);
        s.record_store_quick_check("Page 17: free space corruption".into(), 100, 3);
        let r = report(&s, 1_000);
        assert_eq!(r.status, HealthStatus::Degraded);
        let detail = r.detail.unwrap();
        assert!(
            detail.contains("Page 17: free space corruption"),
            "{detail}"
        );
        assert!(detail.contains("Serving and polling continue"), "{detail}");
        assert!(detail.contains("if store damage is confirmed"), "{detail}");
        assert!(detail.contains("put a backup in their place"), "{detail}");
        assert!(!detail.contains("docs/"), "{detail}");
    }

    #[test]
    fn store_quick_check_failure_keeps_the_serving_problem_first() {
        let s = open_store();
        s.observed(0);
        s.record_store_quick_check("Page 17: free space corruption".into(), 100, 3);
        let r = report(&s, STORE_LOOP_SILENT_AFTER_MS + 1);
        assert_eq!(r.status, HealthStatus::Degraded);
        let detail = r.detail.unwrap();
        assert!(
            detail.starts_with("the published store poll loop has had no activity"),
            "{detail}"
        );
        assert!(
            detail.contains("Page 17: free space corruption"),
            "{detail}"
        );

        let none = Signals::new();
        none.record_store_quick_check("check could not run".into(), 100, 3);
        let r = report(&none, 1_000);
        assert_eq!(r.status, HealthStatus::Failing);
        let detail = r.detail.unwrap();
        assert!(detail.starts_with("store is not open"), "{detail}");
        assert!(detail.contains("check could not run"), "{detail}");
    }

    #[test]
    fn store_quick_check_ok_leaves_status_and_detail_unchanged() {
        for (s, now) in [
            (open_store(), 1_000),
            (open_store(), STORE_LOOP_SILENT_AFTER_MS + 1),
            (Signals::new(), 1_000),
        ] {
            s.observed(0);
            let before = report(&s, now);
            s.record_store_quick_check("ok".into(), 100, 3);
            let after = report(&s, now);
            assert_eq!(after.status, before.status);
            assert_eq!(after.detail, before.detail);
        }
    }

    #[test]
    fn a_clock_that_is_behind_is_named_from_one_hour_on() {
        const HOUR: i64 = 60 * 60_000;
        let signals = open_store();
        let quiet = report(&signals, 0);
        signals.record_newest_signed_change(50 * HOUR);
        for now in [50 * HOUR - 5 * 60_000, 49 * HOUR, 90 * HOUR] {
            signals.store_head_checked(now);
            let report = report(&signals, now);
            assert_eq!(report.status, HealthStatus::Ok, "{report:?}");
            assert_eq!(report.detail, quiet.detail);
        }
        for (now, behind) in [
            (49 * HOUR - 1, "about 1 hour behind"),
            (45 * HOUR, "about 5 hours behind"),
            (0, "about 2 days behind"),
        ] {
            signals.store_head_checked(now);
            let report = report(&signals, now);
            assert_eq!(
                report.status,
                HealthStatus::Ok,
                "`ck upgrade` waits for this"
            );
            let detail = report.detail.unwrap();
            assert!(detail.starts_with("this computer's clock"), "{detail}");
            assert!(detail.contains(behind), "{detail}");
            assert!(detail.contains("set the clock"), "{detail}");
        }

        // A problem with serving comes first, and a missing store stays the worst.
        let silent = STORE_LOOP_SILENT_AFTER_MS + 1;
        let detail = report(&signals, silent).detail.unwrap();
        assert!(detail.starts_with("the published store poll"), "{detail}");
        assert!(detail.contains("also, this computer's clock"), "{detail}");
        let none = Signals::new();
        none.record_newest_signed_change(50 * HOUR);
        assert_eq!(report(&none, 0).status, HealthStatus::Failing);
    }

    #[test]
    fn store_quick_check_metric_is_null_or_the_recorded_observation() {
        let s = Signals::new();
        let metrics = report(&s, 2_000).metrics.unwrap();
        assert_eq!(
            metrics.get("store_quick_check"),
            Some(&serde_json::Value::Null)
        );

        s.store_opened();
        s.record_store_quick_check("ok".into(), 1_750, 3);
        let metrics = report(&s, 2_000).metrics.unwrap();
        assert_eq!(
            metrics["store_quick_check"],
            serde_json::json!({"result": "ok", "checked_at_ms": 1_750, "duration_ms": 3})
        );
        println!("health metrics sample: {metrics}");
    }

    #[test]
    fn store_quick_check_keeps_the_first_startup_observation() {
        let s = open_store();
        s.record_store_quick_check("first check failed".into(), 100, 3);
        s.record_store_quick_check("ok".into(), 200, 4);
        let metrics = report(&s, 1_000).metrics.unwrap();
        assert_eq!(
            metrics["store_quick_check"],
            serde_json::json!({"result": "first check failed", "checked_at_ms": 100, "duration_ms": 3})
        );
    }

    #[test]
    fn store_quick_check_keeps_a_replacement_observation_over_a_late_startup_result() {
        let s = open_store();
        s.replace_store_quick_check("ok".into(), 200, 4);
        s.record_store_quick_check("old database check failed".into(), 100, 30);
        let metrics = report(&s, 1_000).metrics.unwrap();
        assert_eq!(
            metrics["store_quick_check"],
            serde_json::json!({"result": "ok", "checked_at_ms": 200, "duration_ms": 4})
        );
    }

    #[test]
    fn the_report_always_carries_the_numbers_it_was_derived_from() {
        let s = open_store();
        s.attempted(1_000);
        s.observed(1_000);
        s.wrote(1_100);
        let r = report(&s, 2_000);
        let m = r.metrics.expect("metrics must always be present");
        // Both halves of the ledger, and their difference. A tick that started
        // and recorded a verdict contributes one to each, so the difference is
        // zero on a healthy module.
        assert_eq!(m["process_poll_attempts"], 1);
        assert_eq!(m["process_polls_recorded"], 1);
        assert_eq!(m["process_polls_unrecorded"], 0);
        assert_eq!(m["observation_age_ms"], 1_000);
        assert_eq!(m["last_write_age_ms"], 900);
        assert!(m["model_count"].is_null());
        assert!(m["models_priced"].is_null());
        assert_eq!(m["store_open"], true);
    }

    #[test]
    fn counted_catalog_totals_are_reported_as_integers() {
        let signals = Signals::new();
        signals.set_model_counts(12, 9);

        let metrics = report(&signals, 2_000).metrics.unwrap();
        assert_eq!(metrics["model_count"], 12);
        assert_eq!(metrics["models_priced"], 9);
    }

    /// A descriptor that could not be written is Degraded, never Failing, and
    /// the detail names the catalog so an operator knows it is about backups.
    #[test]
    fn a_failed_catalog_write_is_degraded_not_failing() {
        let s = open_store();
        s.observed(0);
        assert_eq!(report(&s, 1_000).status, HealthStatus::Ok);

        s.catalog_write_failed();
        let r = report(&s, 1_000);
        assert_eq!(r.status, HealthStatus::Degraded);
        let detail = r.detail.unwrap_or_default();
        assert!(detail.contains("engram-catalog.json"), "{detail}");
        let m = r.metrics.expect("metrics must always be present");
        assert_eq!(m["process_backup_catalog_write_failed"], true);
    }

    /// When serving is already unhealthy, the catalog failure is added to the
    /// detail rather than hiding the serving problem or being hidden by it.
    #[test]
    fn a_failed_catalog_write_does_not_mask_a_serving_problem() {
        let s = open_store();
        s.observed(0);
        s.catalog_write_failed();
        let r = report(&s, STORE_LOOP_SILENT_AFTER_MS + 1);
        assert_eq!(r.status, HealthStatus::Degraded);
        let detail = r.detail.unwrap_or_default();
        // The serving problem (here, a silent release poller) still
        // leads the detail.
        assert!(
            detail.starts_with("the published store poll loop has had no activity"),
            "{detail}"
        );
        assert!(detail.contains("engram-catalog.json"), "{detail}");

        // And it never turns a missing store into anything but Failing.
        let none = Signals::new();
        none.catalog_write_failed();
        assert_eq!(report(&none, 1_000).status, HealthStatus::Failing);
    }

    #[test]
    fn health_never_reports_its_own_opinion() {
        // The structural property: every input to `report` is a counter or a
        // timestamp stamped by the code that did the work. There is no field a
        // component can set to assert it is fine, so a wedged component cannot
        // claim health — it can only fail to advance a counter, which this
        // reads as degraded.
        let s = open_store();
        s.observed(0);
        let healthy = report(&s, 1_000).status;
        assert_eq!(healthy, HealthStatus::Ok);

        // Time passing alone flips it, with nothing else changing.
        let stale = report(&s, STORE_LOOP_SILENT_AFTER_MS + 1).status;
        assert_eq!(stale, HealthStatus::Degraded);
    }
}
