//! Seams for tests, compiled only with the `test-support` feature.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::RwLock,
};

thread_local! {
    static READS: RefCell<BTreeMap<&'static str, usize>> = const { RefCell::new(BTreeMap::new()) };
}

/// Run `work` and say how often this thread read each counted part of a store
/// meanwhile. A part that was not read is left out.
pub fn count_reads<T>(work: impl FnOnce() -> T) -> (T, BTreeMap<&'static str, usize>) {
    READS.take();
    let done = work();
    (done, READS.take())
}

pub(crate) fn count_read(part: &'static str) {
    READS.with_borrow_mut(|reads| *reads.entry(part).or_default() += 1);
}

static NO_FSYNC_FOLDERS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

/// Skip fsync barriers for stores under `folder` for the rest of this process.
///
/// Only for tests that simulate a process stop by dropping and reopening handles
/// inside one running OS: committed pages stay in the OS page cache and atomic
/// renames stay atomic, so skipping the power-loss barrier does not change what
/// a simulated restart reads. Tests that check durability across power loss, or
/// check the durable pragmas themselves, must not register their folders here.
pub fn skip_fsync_in(folder: &Path) {
    let mut folders = NO_FSYNC_FOLDERS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !folders.iter().any(|known| known == folder) {
        folders.push(folder.to_path_buf());
    }
}

pub(crate) fn skips_fsync(path: &Path) -> bool {
    NO_FSYNC_FOLDERS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|folder| path.starts_with(folder))
}
