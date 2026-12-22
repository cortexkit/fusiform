//! Rebuild a stored catalog that does not match its signed releases.
//!
//! The full check has verified every signed release and its signer at this
//! point, and has built a store from them. That store replaces the content of
//! the damaged one, so that a changed row does not stop the catalog for good.

use std::{
    cell::Cell,
    fs,
    io::Read,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use fusiform_store::{
    utc_minute, CatalogError, CatalogStore, ReplaceOptions, ReplaceStep, SignedFingerprint,
    STORAGE_VERSION,
};
use serde::{Deserialize, Serialize};

use super::{
    applied_proof::Difference, applied_record::StartRecord, PollError, Progress, ProgressEvent,
};
use crate::files;

const COUNT_FILE: &str = "catalog-rebuilds.json";

/// How often a fault made a rebuild necessary. A program that keeps changing
/// the rows shows up as a growing number.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Count {
    rebuilds: u64,
    last_ms: i64,
}

impl Count {
    fn read(store: &Path) -> Self {
        fs::read(store.with_file_name(COUNT_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn next(self) -> Self {
        Self {
            rebuilds: self.rebuilds.saturating_add(1),
            last_ms: crate::route::now_ms(),
        }
    }

    fn save(self, store: &Path) {
        if let Err(error) = files::replace_json(&store.with_file_name(COUNT_FILE), &self) {
            eprintln!("fusiform: could not count the rebuild of the stored catalog: {error}");
        }
    }
}

const FIRST_RETRY: Duration = Duration::from_secs(10 * 60);
const LATER_RETRY: Duration = Duration::from_secs(60 * 60);

type FreeSpace = dyn Fn(&Path) -> Option<u64> + Send + Sync;

/// The clock and the disk, which tests replace.
#[derive(Clone)]
pub(super) struct Machine {
    pub(super) now: Arc<dyn Fn() -> Instant + Send + Sync>,
    pub(super) free_space: Arc<FreeSpace>,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            now: Arc::new(Instant::now),
            free_space: Arc::new(|store| fs2::available_space(store.parent()?).ok()),
        }
    }
}

/// When a failed check or rebuild is tried again. Each try repeats the whole
/// check, which costs the better part of a minute of CPU time.
#[derive(Default)]
pub(super) struct Retry {
    due: Option<Instant>,
    /// Free bytes without which the next try fails again.
    needs: Option<u64>,
    pub(super) failures: u32,
}

impl Retry {
    /// Returns how long the next try waits.
    pub(super) fn failed(&mut self, now: Instant, needs: Option<u64>) -> Duration {
        // A poll that fails with the local files and then with the published ones
        // is one try.
        if self.due.is_none() {
            self.failures += 1;
        }
        let wait = if self.failures == 1 {
            FIRST_RETRY
        } else {
            LATER_RETRY
        };
        self.due = Some(now + wait);
        self.needs = needs;
        wait
    }

    /// Whether a try that was put off is due now. That also ends the wait.
    pub(super) fn take_due(&mut self, machine: &Machine, store: &Path) -> bool {
        let due = self.due.is_some() && self.ready(machine, store);
        if due {
            self.due = None;
        }
        due
    }

    /// A due try with too little room stays due, so that it starts as soon as
    /// there is enough.
    pub(super) fn ready(&self, machine: &Machine, store: &Path) -> bool {
        self.due.is_none_or(|due| (machine.now)() >= due)
            && self
                .needs
                .is_none_or(|needs| (machine.free_space)(store).is_none_or(|free| free >= needs))
    }
}

fn folder_size(folder: &Path) -> u64 {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .map(|file| file.len())
        .sum()
}

/// How a rebuild is reported, and what it runs on.
#[derive(Clone)]
pub(super) struct Rules {
    cause: Cause,
    machine: Machine,
}

/// Why stored rows can differ from the ones this build would write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cause {
    /// Something changed them.
    Fault,
    /// The build that wrote them stored releases in this other version.
    Upgrade(u32),
    /// The key list does not approve all of the stored releases.
    Unapproved,
    /// This computer never recorded a proven catalog, so most likely a build
    /// from before the record wrote them in an older form.
    FirstCheck,
}

impl Rules {
    /// `unapproved` is set for releases that the key list or the signed history
    /// refuses, `went_back` if this computer had already replaced them once.
    pub(super) fn new(
        record: &StartRecord,
        unapproved: bool,
        went_back: bool,
        machine: Machine,
    ) -> Self {
        let cause = match record {
            _ if unapproved && went_back => Cause::Fault,
            _ if unapproved => Cause::Unapproved,
            StartRecord::Known(record) if record.storage_version != STORAGE_VERSION => {
                Cause::Upgrade(record.storage_version)
            }
            StartRecord::Known(_) | StartRecord::Unknown => Cause::Fault,
            StartRecord::Never => Cause::FirstCheck,
        };
        Self { cause, machine }
    }
}

/// The rebuilt store, and what health has to say about it.
pub(super) struct Rebuilt {
    pub(super) fingerprint: SignedFingerprint,
    pub(super) fault: Option<String>,
}

/// Replace the content of `store`. `cursor` is the release that was compared,
/// and `later` holds the verified releases after it, up to `head`.
pub(super) fn rebuild(
    store: &CatalogStore,
    mut difference: Difference,
    later: impl Read,
    (cursor, head): (u64, u64),
    rules: &Rules,
    progress: &Progress,
) -> Result<Rebuilt, PollError> {
    let reason = std::mem::take(&mut difference.reason);
    let failed = |error: CatalogError, needs: Option<u64>| PollError::Waiting {
        reason: format!("{reason}; could not rebuild the stored catalog: {error}"),
        needs,
    };
    if head > cursor {
        difference
            .rebuilt
            .extend_replay(later, head, &mut difference.provenance)
            .map_err(|error| failed(error, None))?;
    }
    if rules.cause == Cause::Fault {
        eprintln!(
            "WARN fusiform: {reason}; rebuilding the stored catalog from its signed releases"
        );
    }
    let before = Count::read(store.path());
    let stopped = |error: std::io::Error| failed(CatalogError::Invariant(error.to_string()), None);
    files::point(store.path(), "swap").map_err(stopped)?;
    // Saved right before the swap: a crash can count one too many, never too few.
    let counted = Cell::new(None);
    let replaced = store
        .replace_with(
            &difference.rebuilt,
            &difference.provenance,
            &ReplaceOptions {
                keep_old: !matches!(rules.cause, Cause::Upgrade(_)),
                free_space: (rules.machine.free_space)(store.path()),
                progress: &|step| {
                    if step == ReplaceStep::BeforeSwap && rules.cause == Cause::Fault {
                        let count = before.next();
                        count.save(store.path());
                        counted.set(Some(count));
                    }
                    progress(ProgressEvent::Verified);
                },
            },
        )
        .map_err(|error| {
            if counted.get().is_some() {
                before.save(store.path());
            }
            let needs = match &error {
                // The next check builds its scratch store first.
                CatalogError::NoSpace { needed, .. } => {
                    Some(needed + difference.rebuilt.path().parent().map_or(0, folder_size))
                }
                _ => None,
            };
            failed(error, needs)
        })?;
    files::point(store.path(), "after swap").map_err(stopped)?;
    let fingerprint = store
        .compare_signed_history(&difference.rebuilt, &difference.provenance, head)
        .map_err(|error| failed(error, None))?
        .map_err(|again| {
            let error = CatalogError::Invariant(format!("it still differs: {again}"));
            failed(error, None)
        })?;
    for row in &replaced.dropped {
        eprintln!("WARN fusiform: dropped a local row during the rebuild: {row}");
    }
    let mut notes = Vec::new();
    if let Some(count) = counted.get() {
        let times = if count.rebuilds == 1 { "time" } else { "times" };
        notes.push(format!(
            "stored catalog did not match its signed releases ({reason}) and was rebuilt from them \
             (rebuilt {} {times}, last {})",
            count.rebuilds,
            utc_minute(count.last_ms)
        ));
        if !replaced.dropped.is_empty() {
            notes.push(format!("local rows dropped: {}", replaced.dropped.len()));
        }
        if let Some(error) = &replaced.copy_error {
            notes.push(format!("the old database was not kept: {error}"));
        }
    }
    match rules.cause {
        Cause::Fault => (),
        Cause::Upgrade(version) => eprintln!(
            "fusiform: rebuilt the stored catalog for storage version {STORAGE_VERSION} (was {version})"
        ),
        Cause::Unapproved => {
            eprintln!("fusiform: replaced the stored catalog with the approved history ({reason})");
        }
        Cause::FirstCheck => eprintln!(
            "fusiform: rebuilt the stored catalog at its first check on this computer ({reason})"
        ),
    }
    // Losing a person's own grades is worth a report without a fault too.
    if !replaced.lost.is_empty() {
        notes.push(format!(
            "rebuilding lost rows made on this computer: {}",
            replaced.lost.join(", ")
        ));
    }
    let fault = (!notes.is_empty()).then(|| notes.join("; "));
    if let Some(fault) = &fault {
        eprintln!("WARN fusiform: {fault}");
    }
    Ok(Rebuilt { fingerprint, fault })
}
