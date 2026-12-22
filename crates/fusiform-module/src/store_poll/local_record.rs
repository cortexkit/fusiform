//! What this computer knows about the releases it applied: each signed document
//! with its signature, the cutoffs proven for them, the last signed history that
//! named them, and an open conflict.
//!
//! The file is a list of JSON lines, because it grows by one release with every
//! update. A line counts as a whole or not at all, so one save is one line. It is
//! written before the database commit it describes. After a crash in between, it
//! names releases that are not stored yet, and nothing takes them for stored.

use std::{
    borrow::Cow,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use fusiform_release::{verify_envelope, Hash, HistoryAttestation, ReleaseEnvelope, Signatures};
use fusiform_store::StoreRelease;
use serde::{Deserialize, Serialize};

use super::model_keys::{Checkpoint, ModelKeys};
use crate::files;

const FILE: &str = "applied-catalog.jsonl";
const FORMAT: &str = "cortexkit-applied-releases/v1";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Identity {
    pub(super) envelope: ReleaseEnvelope,
    pub(super) signature: Signatures,
}

impl Identity {
    pub(super) fn new(envelope: &ReleaseEnvelope, signature: &Signatures) -> Self {
        Self {
            envelope: envelope.clone(),
            signature: signature.clone(),
        }
    }

    pub(super) fn matches(&self, row: &StoreRelease) -> bool {
        self.envelope.release == row.release
            && self.envelope.state_hash.to_string() == row.state_hash
            && self.envelope.curation_hash.to_string() == row.curation_hash
    }

    /// The list names this signer, and the key signed this envelope. Whether
    /// the key was allowed to sign it is a separate question.
    fn genuine(&self, keys: &ModelKeys) -> bool {
        verify_envelope(&self.envelope, &self.signature, keys.listed()).is_ok()
    }

    pub(super) fn authorized(&self, keys: &ModelKeys) -> bool {
        keys.bounded(&self.signature.kid, self.envelope.release)
            .is_ok()
    }
}

/// The entry of one release. The list is ordered, but numbers can be missing.
pub(super) fn at(releases: &[Identity], number: u64) -> Option<&Identity> {
    let index = releases.binary_search_by_key(&number, |known| known.envelope.release);
    releases.get(index.ok()?)
}

/// The entries up to and including this release, or `None` if it isn't there.
pub(super) fn through(releases: &[Identity], number: u64) -> Option<&[Identity]> {
    let index = releases.binary_search_by_key(&number, |known| known.envelope.release);
    releases.get(..=index.ok()?)
}

/// The number of the last release, or zero.
pub(super) fn last(releases: &[Identity]) -> u64 {
    releases.last().map_or(0, |known| known.envelope.release)
}

/// Binds the order and content of signed documents. Who signed them is checked
/// separately: a document signed again by another key is the same one.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub(crate) struct Documents(Hash);

impl Documents {
    pub(super) fn of(releases: &[Identity]) -> Self {
        releases
            .iter()
            .fold(Self(Hash::from_bytes([0; 32])), Self::then)
    }

    pub(super) fn then(self, next: &Identity) -> Self {
        let mut bytes = self.0.as_bytes().to_vec();
        serde_json::to_writer(&mut bytes, &next.envelope).expect("a release document is JSON");
        Self(fusiform_release::sha256(&bytes))
    }
}

/// Two validly signed versions of one release. Nothing on this computer can tell
/// which one was approved, only a signed history that names the document.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct TwoVersions {
    pub(super) applied: Identity,
    pub(super) published: Identity,
    /// Each version is named by a list of history files with a permitted signer.
    #[serde(default)]
    pub(super) disputed: bool,
}

impl TwoVersions {
    pub(super) fn release(&self) -> u64 {
        self.applied.envelope.release
    }

    pub(super) fn reason(&self) -> String {
        let release = self.release();
        let conflict = two_versions(release);
        if release == 1 {
            format!("{conflict}, and no signed history covers the first release")
        } else if self.disputed {
            format!("{conflict}, and two signed histories disagree; waiting for a key list that settles it")
        } else {
            format!("{conflict}; waiting for a signed history that covers it")
        }
    }

    /// Whether the signed history of `snapshot`, or a cutoff in the key list that
    /// approves the releases through `cutoff`, says which version is right.
    pub(super) fn settled_by(&self, snapshot: u64, cutoff: u64) -> bool {
        history_covers(cutoff, self.release())
            || (!self.disputed && history_covers(snapshot, self.release()))
    }

    /// A version that the list refuses is no second one, and a version that is
    /// not applied any more says nothing about the catalog.
    pub(super) fn counts(&self, keys: &ModelKeys, releases: &[Identity]) -> bool {
        let same = |known: &Identity| known.envelope == self.applied.envelope;
        at(releases, self.release()).is_some_and(same)
            && self.published.envelope.release == self.release()
            && self.published.envelope != self.applied.envelope
            && [&self.applied, &self.published]
                .into_iter()
                .all(|version| version.genuine(keys) && version.authorized(keys))
    }
}

pub(super) fn two_versions(release: u64) -> String {
    format!("release {release} has two signed versions")
}

/// Whether the signed history of `snapshot` names the document of this release.
/// It lists day files by hash, and those start with release 2.
pub(super) fn history_covers(snapshot: u64, release: u64) -> bool {
    (2..=snapshot).contains(&release)
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct LocalRecord {
    pub(super) releases: Arc<Vec<Identity>>,
    /// Cutoffs whose approved history these releases do not contradict.
    pub(super) cutoffs: Vec<Checkpoint>,
    /// It covers the documents above up to its own release.
    pub(super) history: Option<HistoryAttestation>,
    pub(super) conflict: Option<Box<TwoVersions>>,
}

impl LocalRecord {
    /// The leading releases with a trustworthy signature. Anything after the
    /// first gap or damaged entry has an unknown signer.
    pub(super) fn known_through(&self, keys: &ModelKeys, applied: u64) -> Vec<Identity> {
        self.releases
            .iter()
            .take_while(|known| known.envelope.release <= applied && known.genuine(keys))
            .cloned()
            .collect()
    }

    /// The record for `releases`, whose history `noted` names if it was read.
    pub(super) fn with(
        &self,
        releases: Arc<Vec<Identity>>,
        cutoffs: Vec<Checkpoint>,
        noted: Option<HistoryAttestation>,
    ) -> Self {
        // Whichever covers more of these documents is what a later one has to
        // agree with.
        let covers = |history: &HistoryAttestation, documents: &[Identity]| {
            let through = through(documents, history.body.release.get())?;
            Some(Documents::of(through))
        };
        let kept = self.history.as_ref().filter(|kept| {
            Arc::ptr_eq(&self.releases, &releases)
                || covers(kept, &releases)
                    .is_some_and(|same| covers(kept, &self.releases) == Some(same))
        });
        let longer = |noted: &HistoryAttestation| {
            kept.is_none_or(|kept| kept.body.release <= noted.body.release)
        };
        let history = noted.filter(longer).or_else(|| kept.cloned());
        Self {
            releases,
            cutoffs,
            history,
            conflict: None,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Line<'a> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    releases: Cow<'a, [Identity]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cutoffs: Option<Cow<'a, [Checkpoint]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<Cow<'a, HistoryAttestation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conflict: Option<Cow<'a, TwoVersions>>,
}

/// The record as the poller and its worker share it.
#[derive(Clone, Default)]
pub(super) struct SharedRecord(Arc<Mutex<RecordFile>>);

impl SharedRecord {
    pub(super) fn beside(store_path: &Path) -> Self {
        Self(Arc::new(Mutex::new(RecordFile::beside(store_path))))
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, RecordFile> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// The record with the file that holds it.
#[derive(Default)]
pub(super) struct RecordFile {
    path: PathBuf,
    /// The length of the lines that count.
    end: u64,
    known: LocalRecord,
}

impl RecordFile {
    /// A missing or unreadable record means that nobody on this computer knows
    /// who signed the applied releases.
    pub(super) fn beside(store_path: &Path) -> Self {
        let mut file = Self {
            path: store_path.with_file_name(FILE),
            end: 0,
            known: LocalRecord::default(),
        };
        let bytes = match fs::read(&file.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return file,
            Err(error) => {
                eprintln!("fusiform: {FILE}: {error}; treating the applied signers as unknown");
                return file;
            }
        };
        let mut releases = Vec::new();
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            if let Err(error) = file.read_line(line, &mut releases) {
                eprintln!(
                    "fusiform: {FILE}: {error}; using the {} releases before it",
                    releases.len()
                );
                break;
            }
            file.end += line.len() as u64;
        }
        file.known.releases = Arc::new(releases);
        file
    }

    fn read_line(&mut self, line: &[u8], releases: &mut Vec<Identity>) -> Result<(), String> {
        if line.last() != Some(&b'\n') {
            return Err("the last line is not complete".into());
        }
        let line: Line = serde_json::from_slice(line).map_err(|error| error.to_string())?;
        if (self.end == 0) != (line.format.as_deref() == Some(FORMAT)) {
            return Err("unknown format".into());
        }
        // Whether a gap is permitted depends on the key list. Here the entries
        // only have to form one chain.
        let mut previous = releases.last().map(|known| known.envelope.release);
        for release in line.releases.iter() {
            if release.envelope.parent != previous {
                return Err("nonconsecutive releases".into());
            }
            previous = Some(release.envelope.release);
        }
        releases.extend(line.releases.into_owned());
        if let Some(cutoffs) = line.cutoffs {
            self.known.cutoffs = cutoffs.into_owned();
        }
        if let Some(history) = line.history {
            self.known.history = Some(history.into_owned());
        }
        if let Some(conflict) = line.conflict {
            self.known.conflict = Some(Box::new(conflict.into_owned()));
        }
        Ok(())
    }

    pub(super) fn known(&self) -> &LocalRecord {
        &self.known
    }

    /// Save the record if it changed. After an error, the file still holds the
    /// earlier one.
    pub(super) fn save(&mut self, record: LocalRecord) -> Result<(), String> {
        if record == self.known {
            return Ok(());
        }
        let line = |line: &Line| {
            let mut bytes = serde_json::to_vec(line).expect("a record is JSON");
            bytes.push(b'\n');
            bytes
        };
        let added = if Arc::ptr_eq(&record.releases, &self.known.releases) {
            Some(&[][..])
        } else {
            record.releases.strip_prefix(self.known.releases.as_slice())
        };
        // Only a new file can take something back.
        let taken_back = (self.known.history.is_some() && record.history.is_none())
            || (self.known.conflict.is_some() && record.conflict.is_none());
        let saved = match added.filter(|_| !taken_back && self.end > 0) {
            Some(added) => {
                let changed = line(&Line {
                    format: None,
                    releases: added.into(),
                    cutoffs: (record.cutoffs != self.known.cutoffs)
                        .then_some(Cow::Borrowed(&record.cutoffs)),
                    history: record
                        .history
                        .as_ref()
                        .filter(|_| record.history != self.known.history)
                        .map(Cow::Borrowed),
                    conflict: record
                        .conflict
                        .as_deref()
                        .filter(|_| record.conflict != self.known.conflict)
                        .map(Cow::Borrowed),
                });
                files::append(&self.path, self.end, &changed)
                    .map(|()| self.end + changed.len() as u64)
            }
            None => {
                let whole = line(&Line {
                    format: Some(FORMAT.into()),
                    releases: record.releases.as_slice().into(),
                    cutoffs: Some(Cow::Borrowed(&record.cutoffs)),
                    history: record.history.as_ref().map(Cow::Borrowed),
                    conflict: record.conflict.as_deref().map(Cow::Borrowed),
                });
                files::replace(&self.path, |file| file.write_all(&whole))
                    .map(|()| whole.len() as u64)
            }
        };
        self.end = saved.map_err(|error| format!("applied catalog record: {error}"))?;
        self.known = record;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(number: u64) -> Identity {
        let hash = "0".repeat(64);
        serde_json::from_value(serde_json::json!({
            "envelope": {
                "format": "ck-models-release/v1", "release": number,
                "parent": (number > 1).then(|| number - 1), "published_at_ms": 1, "upstream_observed_at_ms": 1,
                "upstream_hash": hash, "curation_version": 1, "curation_hash": hash,
                "state_hash": hash, "change_hash": hash,
            },
            "signature": { "kid": "key", "sig": "x".repeat(88) },
        }))
        .unwrap()
    }

    #[test]
    fn local_record_grows_by_one_line_and_forgets_a_torn_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.db");
        let record = |last: u64| LocalRecord {
            releases: Arc::new((1..=last).map(release).collect()),
            ..LocalRecord::default()
        };
        let mut file = RecordFile::beside(&store);
        file.save(record(3)).unwrap();
        let first = file.end;
        file.save(record(4)).unwrap();
        let added = file.end - first;
        assert!(added < 800, "one release added {added} bytes");
        assert_eq!(*RecordFile::beside(&store).known(), record(4));

        // The next save cuts off what an interrupted one left.
        let mut torn = fs::read(&file.path).unwrap();
        torn.extend_from_slice(b"{\"releases\":[{");
        fs::write(&file.path, torn).unwrap();
        let mut file = RecordFile::beside(&store);
        assert_eq!(*file.known(), record(4));
        file.save(record(5)).unwrap();
        assert_eq!(*RecordFile::beside(&store).known(), record(5));

        // A damaged line in the middle also hides what follows it.
        let text = fs::read_to_string(&file.path).unwrap();
        let line = text.lines().nth(1).unwrap();
        fs::write(&file.path, text.replacen(line, "damaged", 1)).unwrap();
        assert_eq!(*RecordFile::beside(&store).known(), record(3));
    }
}
