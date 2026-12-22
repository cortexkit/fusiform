//! Compressed copies of the signed files this computer already verified.
//!
//! A full check of the stored catalog reads them instead of downloading the
//! archive again, so it also works without a network. A copy proves nothing by
//! itself: every reader applies the same signature and hash checks to it as to
//! a download.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use cortexkit_lease::create_private_dir;
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};
use fusiform_release::{Hash, HistoryAttestation, HistoryFile};

use crate::files;

const DIR: &str = "signed-archive";
const SNAPSHOTS: &str = "v1/snapshots";
const RELEASES: &str = "v1/releases";
const HISTORY: &str = "v1/history";
const DAYS: &str = "v1/history/days";
/// Follows the number in the name of a release file that another one replaced.
const OTHER: &str = "-other";

#[derive(Clone)]
pub(super) struct Archive {
    root: PathBuf,
    /// Why a copy is missing that was not saved.
    failure: Arc<Mutex<Option<String>>>,
}

impl Archive {
    /// The name of a history file. A later history can list another version of a
    /// day, while an older cutoff still needs its own.
    pub(super) fn history_name(path: &str, sha256: Hash) -> String {
        let hash = sha256.to_string();
        format!("{}-{}.json", path.trim_end_matches(".json"), &hash[..16])
    }

    pub(super) fn failure(&self) -> Option<String> {
        let failure = self.failure.lock().unwrap_or_else(|p| p.into_inner());
        failure.clone()
    }

    pub(super) fn set_failure(&self, failure: Option<String>) {
        *self.failure.lock().unwrap_or_else(|p| p.into_inner()) = failure;
    }

    pub(super) fn beside(store_path: &Path) -> Self {
        Self {
            root: store_path.with_file_name(DIR),
            failure: Arc::default(),
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        name.split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
            .with_extension("gz")
    }

    pub(super) fn open(&self, name: &str) -> Option<impl Read> {
        let file = File::open(self.file(name)).ok()?;
        Some(GzDecoder::new(BufReader::new(file)))
    }

    /// The whole file, or `None` when it is missing or no longer decompresses.
    pub(super) fn read(&self, name: &str) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        self.open(name)?.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.file(name).exists()
    }

    pub(super) fn save(&self, name: &str, mut body: impl Read) -> io::Result<()> {
        let path = self.file(name);
        self.keep_other_version(name, &path);
        self.create_dirs(path.parent().expect("archive files are in a folder"))?;
        files::replace(&path, |file| {
            let mut encoder = GzEncoder::new(BufWriter::new(file), Compression::default());
            io::copy(&mut body, &mut encoder)?;
            encoder.finish()?.flush()
        })
    }

    /// A release never changes, so a different file for it may be another signed
    /// version. Keep the first one until a signed history covers that release.
    fn keep_other_version(&self, name: &str, path: &Path) {
        if name.starts_with(RELEASES) && path.exists() {
            let kept = self.file(&format!("{name}{OTHER}"));
            if !kept.exists() {
                let _ = fs::rename(path, kept);
            }
        }
    }

    fn create_dirs(&self, dir: &Path) -> io::Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        if dir != self.root {
            self.create_dirs(dir.parent().expect("a folder below the archive root"))?;
        }
        create_private_dir(dir)
    }

    fn numbers(&self, folder: &str) -> Vec<u64> {
        self.names(folder)
            .iter()
            .filter_map(|name| name.parse().ok())
            .collect()
    }

    fn names(&self, folder: &str) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.file(folder).with_extension("")) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| Some(entry.path().file_stem()?.to_str()?.to_owned()))
            .collect()
    }

    /// The newest snapshot up to `release` whose history files are here too.
    pub(super) fn newest_snapshot(&self, release: u64) -> Option<u64> {
        let mut numbers = self.numbers(SNAPSHOTS);
        numbers.retain(|&number| number <= release);
        numbers.sort_unstable();
        numbers.into_iter().rev().find(|&number| {
            self.listed_by(number)
                .is_some_and(|files| files.iter().all(|name| self.has(name)))
        })
    }

    /// The history files that a kept snapshot lists.
    fn listed_by(&self, snapshot: u64) -> Option<BTreeSet<String>> {
        #[derive(serde::Deserialize)]
        struct Listing {
            history_attestation: HistoryAttestation,
        }
        let file = BufReader::new(self.open(&format!("{SNAPSHOTS}/{snapshot}"))?);
        let listing: Listing = serde_json::from_reader(file).ok()?;
        let name = |file: &HistoryFile| {
            Self::history_name(&format!("{HISTORY}/{}", file.file), file.sha256)
        };
        Some(
            listing
                .history_attestation
                .body
                .history
                .iter()
                .map(name)
                .collect(),
        )
    }

    pub(super) fn releases_after(&self, snapshot: u64) -> usize {
        let numbers = self.numbers(RELEASES).into_iter();
        numbers.filter(|&number| number > snapshot).count()
    }

    /// Forget releases that are no longer part of the published history, so that a
    /// copy never stands in for a later release with the same number.
    pub(super) fn forget_releases(&self, dropped: impl Fn(u64) -> bool) {
        for name in self.names(RELEASES) {
            let number = name.strip_suffix(OTHER).unwrap_or(&name).parse::<u64>();
            if number.is_ok_and(&dropped) {
                let _ = fs::remove_file(self.file(&format!("{RELEASES}/{name}")));
            }
        }
    }

    /// Keep what a full check from `snapshot` reads: that snapshot, the ones
    /// that prove a closed key's cutoff, the history files they list, the first
    /// release and the releases after the snapshot.
    pub(super) fn prune(&self, snapshot: u64, cutoffs: &BTreeSet<u64>) {
        let mut listed = Some(BTreeSet::new());
        for number in self.numbers(SNAPSHOTS) {
            if number != snapshot && !cutoffs.contains(&number) {
                let _ = fs::remove_file(self.file(&format!("{SNAPSHOTS}/{number}")));
                continue;
            }
            // Without the list, nobody knows which history files are needed.
            let files = self.listed_by(number);
            listed = listed.zip(files).map(|(mut listed, files)| {
                listed.extend(files);
                listed
            });
        }
        for name in self.names(RELEASES) {
            let (number, other) = match name.strip_suffix(OTHER) {
                Some(number) => (number, true),
                None => (name.as_str(), false),
            };
            let covered = number
                .parse::<u64>()
                .is_ok_and(|number| number <= snapshot && (other || number > 1));
            if covered {
                let _ = fs::remove_file(self.file(&format!("{RELEASES}/{name}")));
            }
        }
        let Some(listed) = listed else { return };
        for folder in [HISTORY, DAYS] {
            for name in self.names(folder) {
                let name = format!("{folder}/{name}.json");
                if !listed.contains(&name) {
                    let _ = fs::remove_file(self.file(&name));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_keeps_both_versions_of_a_release_until_a_snapshot_covers_it() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::beside(&dir.path().join("store.db"));
        for body in ["first", "second", "third"] {
            archive.save("v1/releases/3", body.as_bytes()).unwrap();
        }
        assert_eq!(archive.read("v1/releases/3").unwrap(), b"third");
        assert_eq!(archive.read("v1/releases/3-other").unwrap(), b"first");
        assert_eq!(archive.releases_after(2), 1);
        archive.prune(2, &BTreeSet::new());
        assert!(archive.read("v1/releases/3-other").is_some());
        archive.prune(3, &BTreeSet::new());
        assert!(archive.read("v1/releases/3-other").is_none());
    }

    #[test]
    fn archive_keeps_what_a_full_check_reads_and_treats_damage_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::beside(&dir.path().join("store.db"));
        assert!(archive.read("v1/releases/1").is_none());
        assert_eq!(archive.newest_snapshot(9), None);
        let hash = |byte: u8| Hash::from_bytes([byte; 32]);
        let day = |date: &str, byte: u8| (format!("days/{date}.json"), hash(byte));
        let base = ("base.json".to_owned(), hash(0));
        // Both snapshots list the first day, each with a version of its own.
        let (old, new) = (day("2026-11-19", 1), day("2026-11-19", 2));
        let (only_5, only_7) = (day("2026-11-20", 3), day("2026-11-21", 4));
        let snapshots = [
            (3, vec![&base, &old]),
            (5, vec![&base, &old, &only_5]),
            (7, vec![&base, &new, &only_7]),
        ];
        let name = |(file, hash): &(String, Hash)| {
            Archive::history_name(&format!("{HISTORY}/{file}"), *hash)
        };
        for (number, files) in &snapshots {
            let history: Vec<_> = files
                .iter()
                .map(|(file, hash)| serde_json::json!({"file": file, "sha256": hash}))
                .collect();
            let snapshot = serde_json::json!({"history_attestation": {
                "body": {"release": number, "state_hash": hash(9), "history": history},
                "signatures": {"kid": "key", "sig": "sig"},
            }});
            let path = format!("{SNAPSHOTS}/{number}");
            archive
                .save(&path, snapshot.to_string().as_bytes())
                .unwrap();
        }
        for file in [&base, &old, &new, &only_5] {
            archive.save(&name(file), file.0.as_bytes()).unwrap();
        }
        for number in [1, 2, 6, 8] {
            let path = format!("{RELEASES}/{number}");
            archive.save(&path, path.as_bytes()).unwrap();
            assert_eq!(archive.read(&path).unwrap(), path.as_bytes());
        }
        assert_eq!(archive.newest_snapshot(6), Some(5));
        // Without all of its days, a snapshot is not enough for a check.
        assert_eq!(archive.newest_snapshot(9), Some(5));
        archive.save(&name(&only_7), b"".as_slice()).unwrap();
        assert_eq!(archive.newest_snapshot(9), Some(7));
        assert_eq!(archive.releases_after(5), 2);

        // The cutoff at 3 still needs its own version of the first day.
        archive.prune(7, &BTreeSet::from([3]));
        for file in [&base, &old, &new, &only_7] {
            assert!(archive.has(&name(file)), "{file:?}");
        }
        assert!(!archive.has(&name(&only_5)));
        let left = |folder: &str| {
            let mut numbers = archive.numbers(folder);
            numbers.sort_unstable();
            numbers
        };
        assert_eq!(left(SNAPSHOTS), [3, 7]);
        assert_eq!(left(RELEASES), [1, 8]);

        // A snapshot that cannot be read keeps every history file.
        let damaged = archive.file("v1/snapshots/3");
        let bytes = fs::read(&damaged).unwrap();
        fs::write(&damaged, &bytes[..bytes.len() - 3]).unwrap();
        assert!(archive.read("v1/snapshots/3").is_none());
        archive.prune(7, &BTreeSet::from([3]));
        assert!(archive.has(&name(&old)));
        archive.prune(7, &BTreeSet::new());
        assert!(!archive.has(&name(&old)));
    }
}
