//! Rebuild a stored catalog that does not match its signed releases.
//!
//! The full check has verified every signed release and its signer at this
//! point, and has built a store from them. That store replaces the content of
//! the damaged one, so that a changed row does not stop the catalog for good.

use std::{fs, io::Read, path::Path};

use fusiform_store::{
    utc_minute, CatalogStore, ReplaceOptions, SignedFingerprint, STORAGE_VERSION,
};
use serde::{Deserialize, Serialize};

use super::{applied_proof::Difference, applied_record::AppliedRecord, PollError, Progress};

const COUNT_FILE: &str = "catalog-rebuilds.json";

/// How often a fault made a rebuild necessary. A program that keeps changing
/// the rows shows up as a growing number.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Count {
    rebuilds: u64,
    last_ms: i64,
}

fn count_one(store: &Path) -> Count {
    let path = store.with_file_name(COUNT_FILE);
    let known: Count = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let count = Count {
        rebuilds: known.rebuilds.saturating_add(1),
        last_ms: crate::route::now_ms(),
    };
    let save = || {
        let dir = path.parent().unwrap_or(Path::new("."));
        let file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file(), &count)?;
        crate::enrollment::set_private(file.path())?;
        file.as_file().sync_all()?;
        file.persist(&path)?;
        crate::enrollment::sync_directory(dir);
        Ok::<_, std::io::Error>(())
    };
    if let Err(error) = save() {
        eprintln!("fusiform: could not count the rebuild of the stored catalog: {error}");
    }
    count
}

/// What a rebuild has to reach, so that a cut or restored set of signed files
/// can't quietly bring back an older catalog.
pub(super) struct Rules {
    /// The highest release this computer is known to have applied.
    known_release: u64,
    /// Why the key list in use is not the newest one accepted here.
    older_list: Option<String>,
    /// The storage version that wrote the rows, if it is another one.
    upgraded_from: Option<u32>,
}

impl Rules {
    pub(super) fn new(
        record: Option<&AppliedRecord>,
        applied: u64,
        list: Option<(&str, u64)>,
        accepted_seq: u64,
    ) -> Self {
        let newest = list.map(|(root, seq)| {
            let recorded = record
                .filter(|record| record.root_id == root)
                .map_or(0, |record| record.list_seq);
            (seq, recorded.max(accepted_seq))
        });
        Self {
            known_release: record.map_or(0, |record| record.release).max(applied),
            older_list: newest
                .filter(|(seq, newest)| seq < newest)
                .map(|(seq, newest)| {
                    format!("the key list has sequence {seq}, and this computer accepted {newest}")
                }),
            upgraded_from: record
                .map(|record| record.storage_version)
                .filter(|&version| version != STORAGE_VERSION),
        }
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
    let refuse = |why: String| {
        PollError::Unproven(format!(
            "{reason}; not rebuilt from the signed files, because {why}"
        ))
    };
    if let Some(why) = &rules.older_list {
        return Err(refuse(why.clone()));
    }
    if head < rules.known_release {
        return Err(refuse(format!(
            "they end at release {head}, and this computer had applied release {}",
            rules.known_release
        )));
    }
    let failed = |error: String| {
        PollError::Damaged(format!(
            "{reason}; could not rebuild the stored catalog: {error}"
        ))
    };
    if head > cursor {
        difference
            .rebuilt
            .extend_replay(later, head, &mut difference.provenance)
            .map_err(|error| failed(error.to_string()))?;
    }
    let count = rules.upgraded_from.is_none().then(|| {
        eprintln!(
            "WARN fusiform: {reason}; rebuilding the stored catalog from its signed releases"
        );
        count_one(store.path())
    });
    let replaced = store
        .replace_with(
            &difference.rebuilt,
            &difference.provenance,
            &ReplaceOptions {
                keep_old: count.is_some(),
                free_space: store
                    .path()
                    .parent()
                    .and_then(|dir| fs2::available_space(dir).ok()),
                progress: &|_| progress(),
            },
        )
        .map_err(|error| failed(error.to_string()))?;
    let fingerprint = store
        .compare_signed_history(&difference.rebuilt, &difference.provenance, head)
        .map_err(|error| failed(error.to_string()))?
        .map_err(|again| failed(format!("it still differs: {again}")))?;
    for row in &replaced.dropped {
        eprintln!("WARN fusiform: dropped a local row during the rebuild: {row}");
    }
    let mut notes = Vec::new();
    if let Some(count) = count {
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
    } else if let Some(version) = rules.upgraded_from {
        eprintln!(
            "fusiform: rebuilt the stored catalog for storage version {STORAGE_VERSION} (was {version})"
        );
    }
    // Losing a person's own grades is worth a report even during an upgrade.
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
