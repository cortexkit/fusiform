//! The mechanical signals the health path reads.
//!
//! Values here are lock-free snapshots or set-once startup records stamped by
//! the code that does the work, and read by status and [`crate::health`]. That shape is
//! the whole point: asking a component how it is doing gets an opinion, and a
//! wedged component's opinion is that it is fine. A counter that only advances
//! when a poll actually completes cannot say a poll completed.
//!
//! Three rules this module exists to enforce, from the fleet's health-path
//! contract:
//!
//! - **Mechanical signals, never self-opinion.** Nothing writes "I am healthy".
//!   The loop stamps what it DID; health arithmetic decides what that means.
//! - **No blocking lock, no disk, no subprocess on the health path.** A health
//!   reply that touches the store queues behind whatever is degrading the
//!   store, which is exactly the condition being probed. Atomics cannot queue.
//! - **Degraded is not dispatch-impaired.** Fusiform whose fetches are failing
//!   is degraded — it is serving history that is getting older. Fusiform that
//!   cannot answer a read is impaired. Collapsing the two either hides a real
//!   outage or pages someone for a stale catalog.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use fusiform_core::FailureClass;
use fusiform_store::CatalogStore;
use tokio::time::Instant;

use crate::store_poll::PollFailure;

/// No known failure class.
const CLASS_NONE: u64 = 0;

/// A model count that has not yet been read from the catalog.
const UNKNOWN_COUNT: i64 = -1;

/// Encode a failure class for atomic storage.
///
/// Exhaustive rather than defaulted: a new class must choose its encoding here
/// instead of silently sharing one with an existing class, which would make two
/// different outages read identically in health.
const fn encode_class(class: FailureClass) -> u64 {
    match class {
        FailureClass::Network => 1,
        FailureClass::HttpStatus => 2,
        FailureClass::Parse => 3,
        FailureClass::Implausible => 4,
        FailureClass::Transient => 5,
    }
}

const fn decode_class(value: u64) -> Option<FailureClass> {
    match value {
        1 => Some(FailureClass::Network),
        2 => Some(FailureClass::HttpStatus),
        3 => Some(FailureClass::Parse),
        4 => Some(FailureClass::Implausible),
        5 => Some(FailureClass::Transient),
        // CLASS_NONE, and any value this build does not know. An unrecognised
        // encoding reports "no class" rather than guessing one, because a wrong
        // cause sends an operator somewhere specific and wrong.
        _ => None,
    }
}

/// Counters stamped by the poll loop, read by the health path.
///
/// `Default` is written out rather than derived, because the derived one is
/// WRONG here and silently so. `AtomicI64::default()` is zero, and zero is a
/// real instant — the unix epoch — so a derived `Signals` claims fusiform last
/// wrote in 1970 rather than never. A probe caught this reporting
/// `last_write_age_ms` as the entire age of the clock where production, built
/// with `new()`, correctly reports null.
///
/// The two constructors disagreeing is the defect rather than either value
/// being wrong on its own: every test used `Default` and production used
/// `new()`, so the sentinel under test was never the sentinel that ships.
#[derive(Debug)]
pub struct Signals {
    pub catalog_trust: crate::catalog_trust::TrustManager,
    store_url: OnceLock<String>,
    store_poll_failure: arc_swap::ArcSwapOption<StorePollFailure>,
    catalog_read_refusal: arc_swap::ArcSwapOption<String>,
    /// Whether the vault said so when it was last asked for the catalog's record.
    vault_locked: AtomicBool,
    catalog_reads_opened: tokio::sync::Notify,
    daemon_reconnect: tokio::sync::Notify,
    /// The stored catalog disagreed with this module's own record of it.
    catalog_fault: arc_swap::ArcSwapOption<(std::sync::Arc<String>, bool)>,
    /// When the poller last verified the published head, even if it wrote nothing.
    last_store_head_check_ms: AtomicI64,
    /// The online cadence selected after the last poll.
    store_poll_interval_ms: AtomicI64,
    last_store_replay_progress_ms: AtomicI64,
    /// Zero until a release is known. Adopted from the store at startup, so
    /// the metric describes the catalog rather than resetting per process.
    store_applied_release: AtomicU64,
    /// The instant of the newest signed change in the store, in unix ms.
    newest_signed_change_ms: AtomicI64,
    /// The store holds only the current catalog so far.
    history_loading: AtomicBool,
    /// Why the last download of the missing history failed. A check of the head says
    /// nothing about it, so only the arrival of the history clears it.
    history_failure: arc_swap::ArcSwapOption<String>,
    /// The poller is reading curation again that an older build skipped.
    curation_replaying: AtomicBool,
    /// The last try of that failed.
    curation_replay_failed: AtomicBool,
    curation_skipped: arc_swap::ArcSwapOption<fusiform_protocol::CurationSkippedWire>,
    /// Advances once per poll that committed to SQLite: a direct observation
    /// or failure, or a store release batch.
    ///
    /// Not attempts, despite what this was called for most of its life. A tick
    /// that fails inside the store increments nothing here, and a probe caught
    /// it reading 1 after eleven attempts.
    polls_recorded: AtomicU64,
    /// How many ticks STARTED.
    ///
    /// Independent of the counter above by construction: stamped at the top of
    /// a tick, before the store is touched. That independence is what makes
    /// the pair a usable identity — see [`Signals::attempt_ledger`].
    attempts: AtomicU64,
    /// When the loop last ATTEMPTED a poll, in unix ms, whatever the outcome.
    ///
    /// The counters above answer "how many", and health is called fresh on
    /// every probe with no memory of the last one — so a counter alone can
    /// never say the loop STOPPED advancing it. That needs an instant.
    ///
    /// Distinct from `last_observation_ms` on purpose, and the difference is
    /// the whole point: an attempt that failed advances this and not that. A
    /// loop that is alive and failing keeps this current; a loop that has
    /// stopped leaves both behind, and only this one can tell them apart.
    last_attempt_ms: AtomicI64,
    /// When the last poll that OBSERVED something finished, in unix ms.
    ///
    /// Observed, not succeeded: a 304 observed that the content is unchanged
    /// and counts. A failed poll does not, which is what makes this the age of
    /// fusiform's knowledge rather than the age of its last request.
    last_observation_ms: AtomicI64,
    /// Consecutive failed polls. Reset on any observation.
    consecutive_failures: AtomicU64,
    /// Failed polls, including recovered failures. Signed-store mode counts
    /// only this process's failures, not the publisher's imported polls.
    failures_ever: AtomicU64,
    /// When the most recent failure was, with the same scope as `failures_ever`.
    last_failure_ms: AtomicI64,
    /// What the most recent failure WAS, encoded as a small integer.
    ///
    /// A count of failures says a module is failing; it does not say whether
    /// the upstream is unreachable, answering with an error status, or serving
    /// a body that will not parse. Those have different operators and different
    /// fixes, and the class is already computed at the failure site — recording
    /// only the count throws it away at the one place it is free to keep.
    ///
    /// Recording a cause and surfacing a cause are different features, and the
    /// first alone produces a perfect record of an outage nobody knows about:
    /// a sibling module ran three days with one of its data sources failing
    /// every poll, the reason sitting in a store row the whole time, while the
    /// health surface its operator actually watched said only that something
    /// was wrong.
    ///
    /// An integer rather than a lock-protected enum because this is read on the
    /// health path, which may not block.
    last_failure_class: AtomicU64,
    /// When the store last accepted a write, in unix ms.
    last_write_ms: AtomicI64,
    /// Current catalog counts, refreshed after changed polls and at startup.
    ///
    /// These stay in atomics so a health request never waits for the store.
    model_count: AtomicI64,
    models_priced: AtomicI64,
    /// Held while the counts are read from the store and published here, so that the
    /// ones read last are also the ones published last. Health never takes it.
    counting: Mutex<()>,
    /// Whether the store has been opened. Read as a dispatch-capability signal:
    /// a module that never opened its store cannot answer a read.
    store_open: AtomicU64,
    /// Zero, or what [`Signals::store_start_failed`] said last.
    store_start: AtomicU64,
    store_open_denied: AtomicBool,
    /// When health was last asked, by the wall clock and by [`Signals::process_elapsed_ns`].
    health_asked_ms: AtomicI64,
    health_asked_ns: AtomicU64,
    /// The poll loop's silence counts from here at the earliest, in unix ms.
    silence_from_ms: AtomicI64,
    /// Set when a startup adoption read FAILED, as distinct from finding
    /// nothing.
    ///
    /// Both leave the signal empty, and health renders an empty age as "no
    /// observation yet; started recently" — true and reassuring for a fresh
    /// install, FALSE and equally reassuring when the read failed. Without
    /// this flag the two are indistinguishable at the only surface an operator
    /// reads, and the sole existing signal is a stderr line in a shared sink
    /// measured at 12.4M lines, of which 1,116 are fusiform's.
    ///
    /// That is the absent-versus-unknown collapse fusiform exists to prevent,
    /// occurring in fusiform's own health.
    adoption_failed: AtomicU64,
    /// Set when the backup enrollment descriptor could not be written beside
    /// the store at startup.
    ///
    /// Without it the only trace is a stderr line, and the consequence — engram
    /// silently not backing up this store — is invisible until a restore is
    /// needed and there is nothing to restore. Serving is unaffected, so health
    /// reports Degraded rather than Failing.
    catalog_write_failed: AtomicU64,
    restore_ack_pending: AtomicBool,
    restore_refusal: std::sync::OnceLock<crate::restore::Refusal>,
    /// Published once after the startup page check; health never waits for it.
    store_quick_check: arc_swap::ArcSwapOption<StoreQuickCheck>,
    legacy_store_moved_to: OnceLock<String>,
    bus_published_version: AtomicI64,
    bus_publish_failures: AtomicU64,
    bus_last_error: arc_swap::ArcSwapOption<String>,
    process_start: Instant,
    /// Monotonic nanoseconds since process start, or BUS_NOT_DOWN.
    bus_unreachable_since: AtomicU64,
}

/// The startup check's observation, not a claim about later writes.
#[derive(Debug)]
pub struct StoreQuickCheck {
    pub result: String,
    pub checked_at_ms: i64,
    pub duration_ms: u64,
}

/// A value meaning "never happened", chosen so ordinary arithmetic on it is
/// obviously wrong rather than subtly plausible.
const NEVER: i64 = i64::MIN;
// No outage to count while the publisher is connected or hasn't started yet.
const BUS_NOT_DOWN: u64 = u64::MAX;

const START_RETRIED: u64 = 1;
const START_GIVEN_UP: u64 = 2;

/// The daemon asks for health twice a minute. A longer pause means that the computer
/// slept, or that nobody watched.
const HEALTH_PAUSE_MS: i64 = 2 * 60_000;
/// By how much the wall clock can differ from the monotonic one between two questions
/// before that counts as sleep or as a clock that was set.
const CLOCK_JUMP_MS: i64 = 60_000;

impl Default for Signals {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct StorePollFailure {
    error: std::sync::Arc<String>,
    cause: Option<cortexkit_causes::Cause>,
    kind: PollFailure,
    streak: u64,
    /// The part of the streak that health counts, see [`Signals::counted_poll_failures`].
    counted: u64,
    trust_blocked: bool,
}

impl Signals {
    pub fn new() -> Self {
        Self {
            catalog_trust: crate::catalog_trust::TrustManager::default(),
            store_url: OnceLock::new(),
            store_poll_failure: arc_swap::ArcSwapOption::empty(),
            catalog_read_refusal: arc_swap::ArcSwapOption::empty(),
            vault_locked: AtomicBool::new(false),
            catalog_reads_opened: tokio::sync::Notify::new(),
            daemon_reconnect: tokio::sync::Notify::new(),
            catalog_fault: arc_swap::ArcSwapOption::empty(),
            last_store_head_check_ms: AtomicI64::new(NEVER),
            store_poll_interval_ms: AtomicI64::new(crate::store_poll::RETRY_INTERVAL_MS),
            last_store_replay_progress_ms: AtomicI64::new(NEVER),
            store_applied_release: AtomicU64::new(0),
            newest_signed_change_ms: AtomicI64::new(NEVER),
            history_loading: AtomicBool::new(false),
            history_failure: arc_swap::ArcSwapOption::empty(),
            curation_replaying: AtomicBool::new(false),
            curation_replay_failed: AtomicBool::new(false),
            curation_skipped: arc_swap::ArcSwapOption::empty(),
            polls_recorded: AtomicU64::new(0),
            attempts: AtomicU64::new(0),
            last_attempt_ms: AtomicI64::new(NEVER),
            last_observation_ms: AtomicI64::new(NEVER),
            consecutive_failures: AtomicU64::new(0),
            failures_ever: AtomicU64::new(0),
            last_failure_ms: AtomicI64::new(NEVER),
            last_failure_class: AtomicU64::new(CLASS_NONE),
            last_write_ms: AtomicI64::new(NEVER),
            model_count: AtomicI64::new(UNKNOWN_COUNT),
            models_priced: AtomicI64::new(UNKNOWN_COUNT),
            counting: Mutex::new(()),
            store_open: AtomicU64::new(0),
            store_start: AtomicU64::new(0),
            store_open_denied: AtomicBool::new(false),
            health_asked_ms: AtomicI64::new(NEVER),
            health_asked_ns: AtomicU64::new(0),
            silence_from_ms: AtomicI64::new(NEVER),
            adoption_failed: AtomicU64::new(0),
            catalog_write_failed: AtomicU64::new(0),
            restore_ack_pending: AtomicBool::new(false),
            restore_refusal: std::sync::OnceLock::new(),
            store_quick_check: arc_swap::ArcSwapOption::empty(),
            legacy_store_moved_to: OnceLock::new(),
            bus_published_version: AtomicI64::new(NEVER),
            bus_publish_failures: AtomicU64::new(0),
            bus_last_error: arc_swap::ArcSwapOption::empty(),
            process_start: Instant::now(),
            bus_unreachable_since: AtomicU64::new(BUS_NOT_DOWN),
        }
    }

    /// Use daemon startup as the origin of monotonic bus timestamps.
    pub fn with_process_start(mut self, process_start: Instant) -> Self {
        self.process_start = process_start;
        self
    }

    /// Keep the configured URL even while requests are served from the seed.
    pub fn for_store(url: String) -> Self {
        let signals = Self::new();
        signals.set_store_url(url);
        signals
    }

    pub fn set_store_url(&self, url: String) {
        let _ = self.store_url.set(url);
    }

    pub fn store_url(&self) -> Option<&str> {
        self.store_url.get().map(String::as_str)
    }

    pub fn record_legacy_store_moved_to(&self, name: String) {
        let _ = self.legacy_store_moved_to.set(name);
    }

    pub(crate) fn legacy_store_moved_to(&self) -> Option<String> {
        self.legacy_store_moved_to.get().cloned()
    }

    pub fn store_poll_result(&self, error: Option<String>) {
        self.record_store_poll_result(error, false, None);
    }

    pub(crate) fn store_poll_error_with_cause(
        &self,
        error: String,
        cause: cortexkit_causes::Cause,
        trust_blocked: bool,
    ) {
        self.record_store_poll_result(Some(error), trust_blocked, Some(cause));
    }

    pub(crate) fn store_trust_poll_failure(&self, error: String) {
        self.record_store_poll_result(Some(error), true, None);
    }

    fn record_store_poll_result(
        &self,
        error: Option<String>,
        trust_blocked: bool,
        cause: Option<cortexkit_causes::Cause>,
    ) {
        if error.is_some() {
            // Signed-store poll errors carry detail, not a models.dev failure class.
            self.record_poll_failure(None);
        }
        let streak = self.store_poll_failures().saturating_add(1);
        let counted = self.counted_poll_failures().saturating_add(1);
        self.set_store_poll_failure(error, streak, counted, trust_blocked, cause);
    }

    /// The poll verified the published head, and could not download the history that is
    /// missing here. So the failures before it to reach the head are over.
    pub(crate) fn history_poll_failure(&self, error: String) {
        self.record_poll_failure(None);
        self.history_failure
            .store(Some(std::sync::Arc::new(error.clone())));
        let streak = self.store_poll_failures().saturating_add(1);
        self.set_store_poll_failure(Some(error), streak, 0, false, None);
    }

    /// The store or its poller did not start. `tries_again` says whether the module
    /// goes on trying by itself.
    pub fn store_start_failed(&self, tries_again: bool) {
        let state = if tries_again {
            START_RETRIED
        } else {
            START_GIVEN_UP
        };
        self.store_start.store(state, Ordering::Relaxed);
    }

    pub(crate) fn store_start_is_retried(&self) -> bool {
        self.store_start.load(Ordering::Relaxed) == START_RETRIED
    }

    pub(crate) fn store_start_was_given_up(&self) -> bool {
        self.store_start.load(Ordering::Relaxed) == START_GIVEN_UP
    }

    pub fn store_startup_status(&self, detail: String) {
        self.store_startup_status_with_cause(detail, None);
    }

    pub fn store_startup_status_with_cause(
        &self,
        detail: String,
        cause: Option<cortexkit_causes::Cause>,
    ) {
        self.set_store_poll_failure(Some(detail), 0, 0, false, cause);
    }

    pub fn record_store_open_denied(&self, denied: bool) {
        self.store_open_denied.store(denied, Ordering::Relaxed);
    }

    pub(crate) fn store_open_was_denied(&self) -> bool {
        self.store_open_denied.load(Ordering::Relaxed)
    }

    pub fn record_restore_refusal(&self, refusal: crate::restore::Refusal) {
        self.record_restore_refusal_with_cause(refusal, None);
    }

    pub fn record_restore_refusal_with_cause(
        &self,
        refusal: crate::restore::Refusal,
        cause: Option<cortexkit_causes::Cause>,
    ) {
        let _ = self.restore_refusal.set(refusal);
        self.store_startup_status_with_cause(refusal.detail().into(), cause);
        self.store_start_failed(false);
    }

    pub(crate) fn restore_refusal(&self) -> Option<crate::restore::Refusal> {
        self.restore_refusal.get().copied()
    }

    pub fn set_restore_ack_pending(&self, pending: bool) {
        self.restore_ack_pending.store(pending, Ordering::Relaxed);
    }

    pub(crate) fn restore_ack_pending(&self) -> bool {
        self.restore_ack_pending.load(Ordering::Relaxed)
    }

    fn set_store_poll_failure(
        &self,
        error: Option<String>,
        streak: u64,
        counted: u64,
        trust_blocked: bool,
        cause: Option<cortexkit_causes::Cause>,
    ) {
        self.store_poll_failure.store(error.map(|error| {
            std::sync::Arc::new(StorePollFailure {
                kind: PollFailure::of(&error, trust_blocked),
                error: std::sync::Arc::new(error),
                cause,
                streak,
                counted,
                trust_blocked,
            })
        }));
    }

    pub fn store_poll_error(&self) -> Option<std::sync::Arc<String>> {
        self.store_poll_issue().map(|(error, _)| error)
    }

    pub(crate) fn store_cause(&self) -> Option<cortexkit_causes::Cause> {
        self.store_poll_failure
            .load()
            .as_ref()
            .and_then(|f| f.cause.clone())
    }

    /// The module's connection to the daemon came back.
    pub fn record_daemon_reconnect(&self) {
        self.daemon_reconnect.notify_one();
    }

    pub(crate) async fn daemon_reconnected(&self) {
        self.daemon_reconnect.notified().await;
    }

    pub(crate) fn set_catalog_read_refusal(&self, reason: Option<String>) {
        let opens = reason.is_none();
        let before = self
            .catalog_read_refusal
            .swap(reason.map(std::sync::Arc::new));
        if opens && before.is_some() {
            self.catalog_reads_opened.notify_one();
        }
    }

    pub(crate) fn set_vault_locked(&self, locked: bool) {
        self.vault_locked.store(locked, Ordering::Relaxed);
    }

    pub(crate) fn vault_is_locked(&self) -> bool {
        self.vault_locked.load(Ordering::Relaxed)
    }

    pub(crate) async fn catalog_reads_opened(&self) {
        self.catalog_reads_opened.notified().await;
    }

    pub(crate) fn set_catalog_fault_observation(&self, fault: Option<String>, reloaded: bool) {
        self.catalog_fault
            .store(fault.map(|fault| std::sync::Arc::new((std::sync::Arc::new(fault), reloaded))));
    }

    #[cfg(test)]
    pub(crate) fn set_catalog_fault(&self, fault: Option<String>) {
        self.set_catalog_fault_observation(fault, false);
    }

    #[cfg(test)]
    pub(crate) fn catalog_fault(&self) -> Option<std::sync::Arc<String>> {
        self.catalog_fault_observation().map(|(detail, _)| detail)
    }

    pub(crate) fn catalog_fault_observation(&self) -> Option<(std::sync::Arc<String>, bool)> {
        self.catalog_fault
            .load()
            .as_ref()
            .map(|fault| (**fault).clone())
    }

    pub(crate) fn catalog_read_refusal(&self) -> Option<std::sync::Arc<String>> {
        self.catalog_read_refusal.load_full()
    }

    pub(crate) fn store_poll_issue(&self) -> Option<(std::sync::Arc<String>, bool)> {
        self.store_poll_failure
            .load()
            .as_ref()
            .map(|f| (f.error.clone(), f.trust_blocked))
    }

    /// What the text of [`Self::store_poll_error`] is about.
    pub(crate) fn store_poll_failure_kind(&self) -> Option<PollFailure> {
        self.store_poll_failure.load().as_ref().map(|f| f.kind)
    }

    /// Clear a resolved failure before the rest of the poll has finished.
    pub(crate) fn clear_store_poll_failure(&self, kind: PollFailure) {
        let current = self.store_poll_failure.load();
        if current.as_ref().is_some_and(|failure| failure.kind == kind) {
            self.store_poll_failure.compare_and_swap(&*current, None);
        }
    }

    pub(crate) fn store_poll_failures(&self) -> u64 {
        self.store_poll_failure
            .load()
            .as_ref()
            .map_or(0, |f| f.streak)
    }

    /// Failed polls in a row, without those that only could not download the missing
    /// history of a current catalog.
    pub(crate) fn counted_poll_failures(&self) -> u64 {
        self.store_poll_failure
            .load()
            .as_ref()
            .map_or(0, |f| f.counted)
    }

    pub(crate) fn store_head_checked(&self, at_ms: i64) {
        self.last_store_head_check_ms
            .store(at_ms, Ordering::Relaxed);
    }

    pub(crate) fn set_store_poll_interval_ms(&self, interval_ms: i64) {
        self.store_poll_interval_ms
            .store(interval_ms, Ordering::Relaxed);
    }

    pub(crate) fn store_poll_interval_ms(&self) -> i64 {
        self.store_poll_interval_ms.load(Ordering::Relaxed)
    }

    pub(crate) fn store_head_check_age_ms(&self, now_ms: i64) -> Option<i64> {
        let at = self.last_store_head_check_ms.load(Ordering::Relaxed);
        (at != NEVER).then(|| now_ms.saturating_sub(at))
    }

    pub(crate) fn store_replay_progress(&self, at_ms: i64) {
        self.last_store_replay_progress_ms
            .store(at_ms, Ordering::Relaxed);
    }

    pub(crate) fn store_replay_progress_age_ms(&self, now_ms: i64) -> Option<i64> {
        let at = self.last_store_replay_progress_ms.load(Ordering::Relaxed);
        (at != NEVER).then(|| now_ms.saturating_sub(at))
    }

    pub fn record_store_applied_release(&self, release: u64) {
        // Pairs with the load below: `history_loading` was set before.
        self.store_applied_release.store(release, Ordering::Release);
    }

    pub fn store_applied_release(&self) -> Option<u64> {
        let release = self.store_applied_release.load(Ordering::Acquire);
        // Persisted release numbers start at one.
        (release != 0).then_some(release)
    }

    pub(crate) fn record_newest_signed_change(&self, at_ms: i64) {
        self.newest_signed_change_ms.store(at_ms, Ordering::Relaxed);
    }

    /// How far this computer's clock is behind what signed releases have said, or a
    /// negative number.
    pub(crate) fn clock_behind_ms(&self, now_ms: i64) -> Option<i64> {
        let at = self.newest_signed_change_ms.load(Ordering::Relaxed);
        (at != NEVER).then(|| at.saturating_sub(now_ms))
    }

    pub(crate) fn set_history_loading(&self, loading: bool) {
        self.history_loading.store(loading, Ordering::Relaxed);
        if !loading {
            self.history_failure.store(None);
        }
    }

    /// Why the history could not be downloaded, as long as it is missing.
    pub(crate) fn history_failure(&self) -> Option<std::sync::Arc<String>> {
        let failure = self.history_failure.load_full();
        failure.filter(|_| self.history_is_loading())
    }

    pub(crate) fn history_is_loading(&self) -> bool {
        self.history_loading.load(Ordering::Relaxed)
    }

    /// The poller verified the published head, and reads the curation again from the
    /// first entry that an older build skipped. A stored poll failure is cleared,
    /// because the head was reached, unless it was a replay that failed.
    pub(crate) fn curation_replay_began(&self) {
        if !self.curation_replay_failed.load(Ordering::Relaxed) {
            self.store_poll_failure.store(None);
        }
        self.curation_replaying.store(true, Ordering::Relaxed);
    }

    /// The poll is over. Without a replay in it, only a success says something about one.
    pub(crate) fn curation_replay_ended(&self, succeeded: bool) {
        let replayed = self.curation_replaying.swap(false, Ordering::Relaxed);
        if succeeded || replayed {
            self.curation_replay_failed
                .store(!succeeded, Ordering::Relaxed);
        }
    }

    pub(crate) fn curation_is_replaying(&self) -> bool {
        self.curation_replaying.load(Ordering::Relaxed)
    }

    pub(crate) fn set_curation_skipped(
        &self,
        report: Option<fusiform_protocol::CurationSkippedWire>,
    ) {
        self.curation_skipped.store(report.map(std::sync::Arc::new));
    }

    pub(crate) fn curation_skipped(
        &self,
    ) -> Option<std::sync::Arc<fusiform_protocol::CurationSkippedWire>> {
        self.curation_skipped.load_full()
    }

    /// Stamp only acknowledged publications, never queued attempts.
    pub fn bus_published(&self, version: i64) {
        self.bus_published_version
            .fetch_max(version, Ordering::Relaxed);
    }

    pub fn bus_publish_failed(&self, error: &impl std::fmt::Display) {
        self.bus_last_error
            .store(Some(std::sync::Arc::new(error.to_string())));
        self.bus_publish_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn bus_published_version(&self) -> Option<i64> {
        let version = self.bus_published_version.load(Ordering::Relaxed);
        (version != NEVER).then_some(version)
    }

    pub fn bus_publish_failures(&self) -> u64 {
        self.bus_publish_failures.load(Ordering::Relaxed)
    }

    /// Keep the last observed error even after recovery, like the failure count.
    pub fn bus_last_error(&self) -> Option<String> {
        self.bus_last_error.load().as_deref().cloned()
    }

    pub(crate) fn bus_connected(&self) {
        self.bus_unreachable_since
            .store(BUS_NOT_DOWN, Ordering::Relaxed);
    }

    pub(crate) fn bus_disconnected(&self) {
        self.bus_reconnecting(Duration::ZERO);
    }

    pub(crate) fn bus_reconnecting(&self, reported_age: Duration) {
        let since = self
            .process_elapsed_ns(Instant::now())
            .saturating_sub(u64::try_from(reported_age.as_nanos()).unwrap_or(u64::MAX));
        // A replacement may know the outage started earlier, but only a
        // connected state can clear an outage we've already been counting.
        self.bus_unreachable_since
            .fetch_min(since, Ordering::Relaxed);
    }

    pub(crate) fn bus_unreachable_age(&self, now: Instant) -> Option<Duration> {
        let since = self.bus_unreachable_since.load(Ordering::Relaxed);
        (since != BUS_NOT_DOWN)
            .then(|| Duration::from_nanos(self.process_elapsed_ns(now).saturating_sub(since)))
    }

    fn process_elapsed_ns(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.process_start)
            .as_nanos()
            .min(u128::from(BUS_NOT_DOWN - 1)) as u64
    }

    /// Stamp a completed poll that observed something.
    pub fn observed(&self, at_ms: i64) {
        self.poll_recorded();
        self.last_attempt_ms.store(at_ms, Ordering::Relaxed);
        self.last_observation_ms.store(at_ms, Ordering::Relaxed);
        self.consecutive_failures.store(0, Ordering::Relaxed);
        // The class is NOT cleared here, and the removal of that line is the
        // fix rather than an omission.
        //
        // It used to be, with a good reason: "a class outliving its streak
        // would have health explaining a failure that is no longer happening".
        // Correct while the field described the STREAK. 785ea37 made it
        // DURABLE — adopted from the store so a healed failure keeps its cause
        // — and this line kept the old meaning, so the first successful poll
        // after startup erased the class the adoption had just stamped.
        //
        // Measured in production: `ck models status` showed "(network)" from
        // the store while `ck health` showed `last_failure_class: null`, two
        // surfaces disagreeing about one fact. Neither adoption nor the
        // mapping was wrong; a SECOND WRITER with the old semantics undid the
        // first, thirty minutes later.
        //
        // The original concern is answered by a different field:
        // `process_consecutive_failures` says whether a failure is happening
        // NOW, and health's degraded sentence is gated on the streak rather
        // than on the class. So the class can describe the last failure
        // whenever it happened, which is what an operator asks after the fact.
    }

    /// Cache the catalog counts so health can report them without reading the store.
    pub fn set_model_counts(&self, model_count: usize, models_priced: usize) {
        self.model_count.store(
            i64::try_from(model_count).unwrap_or(i64::MAX),
            Ordering::Relaxed,
        );
        self.models_priced.store(
            i64::try_from(models_priced).unwrap_or(i64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Return cached catalog totals, or `None` before the first successful count.
    pub fn model_counts(&self) -> (Option<u64>, Option<u64>) {
        (
            u64::try_from(self.model_count.load(Ordering::Relaxed)).ok(),
            u64::try_from(self.models_priced.load(Ordering::Relaxed)).ok(),
        )
    }

    /// Adopt everything the store knows that a restart would otherwise erase.
    ///
    /// Called after applying a new signed store head. A start runs the two parts by
    /// themselves. This lives here rather than in `main` so a test can drive the real
    /// startup path:
    /// when this logic sat in the binary, a test could only reproduce it, and a
    /// mutation deleting the call from `main` reddened nothing. A signal whose
    /// only writer is unreachable from the test suite can be silently removed —
    /// the same defect this module hit with the attempt heartbeat.
    ///
    /// Errors are logged rather than returned. The store opened; a read failing
    /// here is not fatal because the loop will write its own values shortly, but
    /// it must not silently pass as a fresh install.
    pub fn adopt_from_store(&self, store: &CatalogStore, source: fusiform_core::SourceId) {
        self.adopt_records(store, source);
        self.adopt_counts(store, source);
    }

    /// The part of [`Signals::adopt_from_store`] that reads single rows. Polls write
    /// the same signals, so this must be over before one begins.
    pub fn adopt_records(&self, store: &CatalogStore, source: fusiform_core::SourceId) {
        if self.store_url().is_some() {
            let report = store
                .curation_skip_state()
                .map_err(|error| error.to_string())
                .and_then(|state| {
                    state
                        .and_then(|state| state.latest_report)
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|error| error.to_string())
                });
            match report {
                Ok(report) => self.set_curation_skipped(report),
                Err(e) => {
                    self.adoption_failed();
                    tracing::warn!(error = %e, "could not read curation skips from the store");
                }
            }
        }
        match store.has_complete_history() {
            Ok(complete) => self.set_history_loading(!complete),
            Err(error) => {
                self.adoption_failed();
                tracing::warn!(error = %error, "could not read whether the history is complete");
            }
        }

        // The read right below fails with the same database, and says so in the log.
        match store.newest_signed_change() {
            Ok(Some(at)) => self.record_newest_signed_change(at.0),
            Ok(None) => {}
            Err(_) => self.adoption_failed(),
        }

        // The catalog's real age. Without it the staleness clock restarts with
        // the process, and a module whose upstream has been unreachable for
        // hours reports healthy the moment it restarts — which is precisely
        // when an operator is looking, because a restart is what they try when
        // something seems wrong.
        match store.last_confirming_observation(source) {
            Ok(Some(at)) => self.adopt_last_observation(at.0),
            // A genuinely fresh install: "no observation yet" is the true
            // answer, and health treats it as Ok rather than stale.
            Ok(None) => {}
            // Names what health will now SAY, not just what failed here.
            //
            // The read failing leaves the staleness clock empty, so health
            // reports observation_age_ms as null and calls it Ok — which is the
            // exact false-fresh-install reading this adoption exists to
            // prevent. An operator who sees only "could not read" has no reason
            // to distrust the health line that follows it.
            Err(e) => {
                self.adoption_failed();
                tracing::warn!(
                    error = %e,
                    "could not read the last observation at startup, so health will report observation_age_ms as null and look like a fresh install until the next poll"
                );
            }
        }
    }

    /// The part of [`Signals::adopt_from_store`] that can read the whole history. It
    /// may run beside the polls. Until it ends, health reports what it reads as
    /// unknown.
    pub fn adopt_counts(&self, store: &CatalogStore, source: fusiform_core::SourceId) {
        let _counting = self.counting.lock().unwrap_or_else(PoisonError::into_inner);
        // A failed summary read must not stop adoption of the metrics that can
        // still be read independently.
        let summary = store.catalog_aggregates(source).ok();
        match summary.map_or_else(
            || store.catalog_counts(source, None),
            |s| Ok((s.model_count, s.models_priced)),
        ) {
            Ok((models, priced)) => {
                self.set_model_counts(models, priced);
            }
            Err(e) => {
                self.adoption_failed();
                tracing::warn!(
                    error = %e,
                    "could not count catalog models at startup, so health will report model_count and models_priced as null until a later catalog count succeeds"
                );
            }
        }

        // The instant the catalog last changed, for the same reason. This one
        // was missed when the observation clock was fixed: two adjacent metrics
        // of the same shape, one adopted across a restart and one not, so
        // production reported `last_write_age_ms: null` — never written —
        // beside a store holding 68,000 eras.
        match summary.map_or_else(
            || store.newest_era_boundary(source),
            |s| Ok(s.newest_era_boundary),
        ) {
            Ok(Some(at)) => self.adopt_last_write(at.0),
            // No eras at all, so null is then the true answer.
            Ok(None) => {}
            Err(e) => {
                self.adoption_failed();
                tracing::warn!(
                    error = %e,
                    "could not read the newest era at startup, so health will report last_write_age_ms as null — which reads as 'never written' rather than 'not adopted'"
                );
            }
        }

        // A signed-store archive contains the publisher's observation history.
        // It belongs in catalog.status, not this process's poll health.
        if self.store_url().is_some() {
            return;
        }
        // For direct polling, the stored history keeps healed failures visible
        // across a restart.
        match summary.map_or_else(|| store.failure_history(source), |s| Ok(s.failure_history)) {
            Ok((count, at, class)) => {
                // The class of the last failure, even after the streak cleared.
                //
                // `last_failure_class` is stamped by the streak and clears with
                // it, so a healed failure reported a count and an age with a
                // NULL class — measured live: "failures_ever: 1,
                // last_failure_age_ms: 84628131, last_failure_class: null".
                // Something went wrong, 23 hours ago, kind unknown.
                //
                // Adopted only when the current streak is empty, so a live
                // failure's class always wins over history.
                if self.consecutive_failures() == 0 {
                    if let Some(c) = class {
                        self.last_failure_class
                            .store(encode_class(c), Ordering::Relaxed);
                    }
                }
                self.failures_ever.store(count as u64, Ordering::Relaxed);
                if let Some(at) = at {
                    self.last_failure_ms.store(at.0, Ordering::Relaxed);
                }
            }
            Err(e) => {
                self.adoption_failed();
                tracing::warn!(
                    error = %e,
                    "could not read the failure history at startup, so health will report failures_ever as 0 — which reads as 'never failed' rather than 'not adopted'"
                );
            }
        }
    }

    /// No count ends before `meanwhile` does.
    #[cfg(test)]
    pub(crate) fn hold_counts_for_tests(&self, meanwhile: impl FnOnce()) {
        let _counting = self.counting.lock().unwrap();
        meanwhile();
    }

    /// Adopt the last observation instant recorded in the store.
    ///
    /// Called once when the store opens, before the poll loop starts. Without
    /// it the staleness clock restarts with the process, and a module whose
    /// upstream has been unreachable for hours reports healthy the moment it is
    /// restarted — which is exactly when an operator is looking, because a
    /// restart is what they try when something seems wrong.
    ///
    /// This does NOT make the health path touch the store. The read happens at
    /// open time, on the startup path, and only the resulting instant is
    /// stamped into an atomic; health reads only the cached instant.
    ///
    /// Deliberately does not touch `poll_attempts`: that counter is a heartbeat
    /// for THIS process's loop, and priming it would claim polls this process
    /// never made. Nor does it touch `consecutive_failures`, because a restart
    /// genuinely does clear the streak — the new process has failed nothing yet
    /// and the staleness clock is the signal that survives.
    pub fn adopt_last_observation(&self, at_ms: i64) {
        self.last_observation_ms.store(at_ms, Ordering::Relaxed);
    }

    /// Adopt the instant the catalog last changed, from the store.
    ///
    /// Same reasoning as `adopt_last_observation` and found the same way: the
    /// write clock is an atomic, so a restart empties it, and a module holding
    /// 68,000 eras reported `last_write_age_ms: null` — "fusiform has never
    /// written anything" — minutes after a placement.
    ///
    /// Null is a strong claim, not a missing value. It is the correct answer
    /// for a genuinely fresh install and a false one for a restart, and those
    /// two were indistinguishable in the metric an operator reads.
    ///
    /// The instant is the newest ERA BOUNDARY rather than a recorded write
    /// time, because that is what an operator means by "when did the catalog
    /// last change" — and it is a property of history rather than a number
    /// someone had to remember to record, so it is correct for eras written
    /// before this existed.
    pub fn adopt_last_write(&self, at_ms: i64) {
        self.last_write_ms.store(at_ms, Ordering::Relaxed);
    }

    /// Stamp a poll that observed nothing, even if the store is unavailable.
    pub fn failed(&self, class: FailureClass) {
        self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
        self.record_poll_failure(Some(class));
    }

    fn record_poll_failure(&self, class: Option<FailureClass>) {
        // Keep healed failures visible after the streak resets. The poll loop
        // stamps the attempt time before anything can fail.
        self.failures_ever.fetch_add(1, Ordering::Relaxed);
        self.last_failure_class
            .store(class.map_or(CLASS_NONE, encode_class), Ordering::Relaxed);
        self.last_failure_ms.store(
            self.last_attempt_ms.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }

    /// Stamp that the loop attempted a poll, whatever came of it.
    ///
    /// Called at the TOP of a tick rather than after it, so a fetch that hangs
    /// for its full timeout still counts as the loop being alive. Stamping
    /// after would make a slow upstream look like a dead loop.
    pub fn attempted(&self, at_ms: i64) {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        self.last_attempt_ms.store(at_ms, Ordering::Relaxed);
    }

    /// Ticks that started, and ticks that reached a verdict.
    ///
    /// A CONSERVATION IDENTITY, and its value comes entirely from the two
    /// numbers having independent sources: attempts are stamped at the top of a
    /// tick before anything can fail, verdicts are counted when one is
    /// recorded. A total derived from its own parts always balances and proves
    /// nothing.
    ///
    /// They diverge when a tick STARTED and recorded nothing, which happens
    /// only when the store itself failed — every fetch result is an outcome
    /// rather than an error. That state has no other signal today: no
    /// observation row, no failure streak, nothing an operator can see.
    pub fn attempt_ledger(&self) -> (u64, u64) {
        (
            self.attempts.load(Ordering::Relaxed),
            self.polls_recorded.load(Ordering::Relaxed),
        )
    }

    /// Health is asked now. The loop stood still together with a sleeping computer, and
    /// times from before the clock was set say nothing, so its silence then counts from
    /// now. On most systems the monotonic clock stops during sleep, on Windows it
    /// doesn't, so a long pause between two questions counts too.
    pub(crate) fn health_asked(&self, now_ms: i64, now: Instant) {
        let now_ns = self.process_elapsed_ns(now);
        let before_ms = self.health_asked_ms.swap(now_ms, Ordering::Relaxed);
        let before_ns = self.health_asked_ns.swap(now_ns, Ordering::Relaxed);
        let monotonic = (now_ns.saturating_sub(before_ns) / 1_000_000) as i64;
        let jump = now_ms.saturating_sub(before_ms).saturating_sub(monotonic);
        if before_ms == NEVER
            || monotonic > HEALTH_PAUSE_MS
            || jump.saturating_abs() > CLOCK_JUMP_MS
        {
            self.silence_from_ms.store(now_ms, Ordering::Relaxed);
        }
    }

    /// How long the loop was silent while somebody watched, if its last sign of life
    /// is `age` old by the wall clock.
    pub(crate) fn watched_silence_ms(&self, age: i64, now_ms: i64) -> i64 {
        let from = self.silence_from_ms.load(Ordering::Relaxed);
        if from == NEVER {
            return age;
        }
        let watched = now_ms.saturating_sub(from);
        // The clock was set back, so the last sign of life seems to lie ahead.
        if age < -CLOCK_JUMP_MS {
            watched
        } else {
            age.min(watched)
        }
    }

    /// How long since the loop last attempted a poll. `None` if it never has.
    pub fn attempt_age_ms(&self, now_ms: i64) -> Option<i64> {
        match self.last_attempt_ms.load(Ordering::Relaxed) {
            NEVER => None,
            at => Some(now_ms - at),
        }
    }

    /// The class of the most recent failure, if it had a known class.
    pub fn last_failure_class(&self) -> Option<FailureClass> {
        decode_class(self.last_failure_class.load(Ordering::Relaxed))
    }

    /// Stamp a durable write.
    pub fn wrote(&self, at_ms: i64) {
        self.last_write_ms.store(at_ms, Ordering::Relaxed);
    }

    /// Record that the store is open and usable.
    pub fn store_opened(&self) {
        self.store_open.store(1, Ordering::Relaxed);
    }

    /// Keep a newer database's check even if the startup scan finishes later.
    pub fn record_store_quick_check(&self, result: String, checked_at_ms: i64, duration_ms: u64) {
        self.store_quick_check.compare_and_swap(
            &None::<std::sync::Arc<StoreQuickCheck>>,
            Some(std::sync::Arc::new(StoreQuickCheck {
                result,
                checked_at_ms,
                duration_ms,
            })),
        );
    }

    /// The database was replaced, so the startup check says nothing about it.
    pub(crate) fn replace_store_quick_check(
        &self,
        result: String,
        checked_at_ms: i64,
        duration_ms: u64,
    ) {
        self.store_quick_check
            .store(Some(std::sync::Arc::new(StoreQuickCheck {
                result,
                checked_at_ms,
                duration_ms,
            })));
    }

    /// Read without waiting for an in-progress check or touching the store.
    pub fn store_quick_check(&self) -> Option<std::sync::Arc<StoreQuickCheck>> {
        self.store_quick_check.load_full()
    }

    /// How many polls reached a verdict, successful or failed.
    pub fn polls_recorded(&self) -> u64 {
        self.polls_recorded.load(Ordering::Relaxed)
    }

    pub(crate) fn poll_recorded(&self) {
        self.polls_recorded.fetch_add(1, Ordering::Relaxed);
    }

    /// How many polls have ever failed, and how long ago the last one was.
    ///
    /// Survives recovery, and in direct-poll mode also survives restart.
    /// Signed-store mode counts only failures observed by this process.
    pub fn failure_history(&self, now_ms: i64) -> (u64, Option<i64>) {
        let at = self.last_failure_ms.load(Ordering::Relaxed);
        let age = (at != NEVER).then(|| now_ms.saturating_sub(at));
        (self.failures_ever.load(Ordering::Relaxed), age)
    }

    pub fn consecutive_failures(&self) -> u64 {
        self.consecutive_failures.load(Ordering::Relaxed)
    }

    /// Record that a startup read failed, so an empty signal means UNKNOWN
    /// rather than absent.
    pub fn adoption_failed(&self) {
        self.adoption_failed.store(1, Ordering::Relaxed);
    }

    /// Whether any startup adoption read failed.
    pub fn adoption_did_fail(&self) -> bool {
        self.adoption_failed.load(Ordering::Relaxed) == 1
    }

    /// Record that the backup enrollment descriptor could not be written.
    pub fn catalog_write_failed(&self) {
        self.catalog_write_failed.store(1, Ordering::Relaxed);
    }

    /// Whether writing the backup enrollment descriptor failed at startup.
    pub fn catalog_write_did_fail(&self) -> bool {
        self.catalog_write_failed.load(Ordering::Relaxed) == 1
    }

    pub fn store_is_open(&self) -> bool {
        self.store_open.load(Ordering::Relaxed) == 1
    }

    /// How long since fusiform last observed the upstream, in ms.
    ///
    /// `None` when it never has — which is a different state from "a long time
    /// ago", and the difference decides whether a fresh install is broken or
    /// simply new.
    pub fn observation_age_ms(&self, now_ms: i64) -> Option<i64> {
        match self.last_observation_ms.load(Ordering::Relaxed) {
            NEVER => None,
            at => Some(now_ms.saturating_sub(at)),
        }
    }

    pub fn last_write_age_ms(&self, now_ms: i64) -> Option<i64> {
        match self.last_write_ms.load(Ordering::Relaxed) {
            NEVER => None,
            at => Some(now_ms.saturating_sub(at)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_observed_is_not_observed_long_ago() {
        let s = Signals::new();
        // The distinction that decides whether a fresh install looks broken.
        assert_eq!(s.observation_age_ms(1_000_000), None);
        s.observed(999_000);
        assert_eq!(s.observation_age_ms(1_000_000), Some(1_000));
    }

    #[test]
    fn a_failed_poll_advances_the_heartbeat_without_refreshing_knowledge() {
        let s = Signals::new();
        s.observed(1_000);
        assert_eq!(s.polls_recorded(), 1);

        s.failed(FailureClass::Network);
        s.failed(FailureClass::Network);
        assert_eq!(s.polls_recorded(), 1);
        s.poll_recorded();
        s.poll_recorded();
        // The failures count once their observations have persisted.
        assert_eq!(s.polls_recorded(), 3);
        // But knowledge is still as old as the last real observation, which is
        // the distinction that keeps a failing fetcher from looking healthy.
        assert_eq!(s.observation_age_ms(5_000), Some(4_000));
        assert_eq!(s.consecutive_failures(), 2);
    }

    #[test]
    fn counts_are_published_in_the_order_they_were_read() {
        use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: path.to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let signals = Signals::new();
        std::thread::scope(|threads| {
            let other = signals.counting.lock().unwrap();
            let count =
                threads.spawn(|| signals.adopt_counts(&store, fusiform_core::SourceId::ModelsDev));
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(signals.model_counts(), (None, None));
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "INSERT INTO era (source, provider_id, model_id, fact_key, value_json, \
                     boundary_at_ms, boundary_kind) \
                     VALUES ('models.dev', 'zeta', 'mini', 'existence', '\"present\"', 5, 'asserted')",
                    [],
                )
                .unwrap();
            drop(other);
            count.join().unwrap();
        });
        assert_eq!(signals.model_counts(), (Some(1), Some(0)));
    }

    #[test]
    fn an_observation_clears_the_failure_streak() {
        let s = Signals::new();
        s.failed(FailureClass::Network);
        s.failed(FailureClass::Network);
        s.failed(FailureClass::Network);
        assert_eq!(s.consecutive_failures(), 3);
        s.observed(10_000);
        assert_eq!(s.consecutive_failures(), 0);
    }

    #[test]
    fn clearing_a_vault_failure_keeps_other_poll_failures() {
        for error in [
            "v1/head: download failed after 0 decoded bytes: no route to host",
            "the model store sent an older signing key list than the one in use",
        ] {
            let s = Signals::for_store("https://models.example/".into());
            for _ in 0..2 {
                s.store_trust_poll_failure(error.into());
            }
            s.clear_store_poll_failure(PollFailure::Vault);
            assert_eq!(
                s.store_poll_error().as_deref().map(String::as_str),
                Some(error)
            );
            assert_eq!(s.store_poll_failures(), 2);
        }
    }
}
