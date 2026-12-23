//! Seams for dependents' tests, compiled only with the `test-support` feature
//! (which this crate's own tests never enable for themselves).

use std::{
    path::{Path, PathBuf},
    sync::RwLock,
};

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
