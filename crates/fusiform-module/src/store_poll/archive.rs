//! Compressed copies of the signed files this computer already verified.
//!
//! A full check of the stored catalog reads them instead of downloading the
//! archive again, so it also works without a network. A copy proves nothing by
//! itself: every reader applies the same signature and hash checks to it as to
//! a download.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read},
    path::{Path, PathBuf},
};

use cortexkit_lease::{create_private_dir, create_private_file};
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};

const DIR: &str = "signed-archive";
const SNAPSHOTS: &str = "v1/snapshots";
const RELEASES: &str = "v1/releases";
const DAYS: &str = "v1/history/days";
/// Follows the number in the name of a release file that another one replaced.
const OTHER: &str = "-other";

#[derive(Clone)]
pub(super) struct Archive {
    root: PathBuf,
}

impl Archive {
    pub(super) fn beside(store_path: &Path) -> Self {
        Self {
            root: store_path.with_file_name(DIR),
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

    pub(super) fn save(&self, name: &str, mut body: impl Read) -> io::Result<()> {
        let path = self.file(name);
        self.keep_other_version(name, &path);
        let dir = path.parent().expect("archive files are in a folder");
        self.create_dirs(dir)?;
        let temp = path.with_extension("tmp");
        let _ = fs::remove_file(&temp);
        let result = (|| {
            let file = BufWriter::new(create_private_file(&temp)?);
            let mut encoder = GzEncoder::new(file, Compression::default());
            io::copy(&mut body, &mut encoder)?;
            // The copies can be downloaded again, so they are not flushed to
            // disk. A torn file fails its checksum and counts as missing.
            encoder
                .finish()?
                .into_inner()
                .map_err(io::IntoInnerError::into_error)?;
            fs::rename(&temp, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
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

    pub(super) fn newest_snapshot(&self, applied: u64) -> Option<u64> {
        self.numbers(SNAPSHOTS)
            .into_iter()
            .filter(|&number| number <= applied)
            .max()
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
    pub(super) fn prune(&self, snapshot: u64, cutoffs: &BTreeSet<u64>, days: &BTreeSet<String>) {
        for number in self.numbers(SNAPSHOTS) {
            if number != snapshot && !cutoffs.contains(&number) {
                let _ = fs::remove_file(self.file(&format!("{SNAPSHOTS}/{number}")));
            }
        }
        for number in self.numbers(RELEASES) {
            if (2..=snapshot).contains(&number) {
                let _ = fs::remove_file(self.file(&format!("{RELEASES}/{number}")));
            }
        }
        for name in self.names(RELEASES) {
            let number = name.strip_suffix(OTHER).and_then(|n| n.parse::<u64>().ok());
            if number.is_some_and(|number| number <= snapshot) {
                let _ = fs::remove_file(self.file(&format!("{RELEASES}/{name}")));
            }
        }
        for day in self.names(DAYS) {
            let name = format!("days/{day}.json");
            if !days.contains(&name) {
                let _ = fs::remove_file(self.file(&format!("v1/history/{name}")));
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
        archive.prune(2, &BTreeSet::new(), &BTreeSet::new());
        assert!(archive.read("v1/releases/3-other").is_some());
        archive.prune(3, &BTreeSet::new(), &BTreeSet::new());
        assert!(archive.read("v1/releases/3-other").is_none());
    }

    #[test]
    fn archive_keeps_what_a_full_check_reads_and_treats_damage_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::beside(&dir.path().join("store.db"));
        assert!(archive.read("v1/releases/1").is_none());
        assert_eq!(archive.newest_snapshot(9), None);
        let names = [
            "v1/history/base.json",
            "v1/history/days/2026-11-19.json",
            "v1/history/days/2026-11-20.json",
            "v1/releases/1",
            "v1/releases/2",
            "v1/releases/6",
            "v1/releases/8",
            "v1/snapshots/3",
            "v1/snapshots/5",
            "v1/snapshots/7",
        ];
        for name in names {
            archive.save(name, name.as_bytes()).unwrap();
            assert_eq!(archive.read(name).unwrap(), name.as_bytes());
        }
        assert_eq!(archive.newest_snapshot(6), Some(5));
        assert_eq!(archive.releases_after(5), 2);
        archive.prune(
            7,
            &BTreeSet::from([3]),
            &BTreeSet::from(["days/2026-11-19.json".into()]),
        );
        let kept: Vec<_> = names
            .into_iter()
            .filter(|name| archive.read(name).is_some())
            .collect();
        assert_eq!(
            kept,
            [
                "v1/history/base.json",
                "v1/history/days/2026-11-19.json",
                "v1/releases/1",
                "v1/releases/8",
                "v1/snapshots/3",
                "v1/snapshots/7",
            ]
        );
        let damaged = archive.file("v1/releases/8");
        let bytes = fs::read(&damaged).unwrap();
        fs::write(&damaged, &bytes[..bytes.len() - 3]).unwrap();
        assert!(archive.read("v1/releases/8").is_none());
    }
}
