//! Private files that are whole after a crash. Everything the module keeps
//! beside its database goes through here.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
};

use cortexkit_lease::{create_private_file, durable_replace};
use serde::Serialize;

/// Replace `path` with what `write` produces. The new content is on the disk
/// before it takes the name, so a reader finds either the old or the new file.
pub(crate) fn replace(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let result = (|| {
        point(path, "replace")?;
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("no file name"))?;
        let temp = path.with_file_name(format!(".{}.tmp", name.to_string_lossy()));
        // A process that stopped here left its own behind.
        let _ = fs::remove_file(&temp);
        let result = (|| {
            let mut file = create_private_file(&temp)?;
            write(&mut file)?;
            drop(file);
            while_shared(|| replace_temp(&temp, path))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result.and_then(|()| answered(path))
    })();
    named(path, result)
}

#[cfg(not(test))]
fn replace_temp(temp: &Path, path: &Path) -> io::Result<()> {
    durable_replace(temp, path)
}

/// Test-only atomic replacement that skips the power-loss barrier in opted-in folders.
/// Fault-injection tests simulate a process stop by closing and reopening handles
/// inside one OS, not by cutting power: the OS page cache survives, and rename is
/// still atomic. Registered test folders therefore skip the file and directory
/// flushes (which cost milliseconds each on Windows) while `point` and `answered`
/// still inject the exact same failures at the exact same write numbers. Folders
/// not registered for this keep full `durable_replace` barriers.
#[cfg(test)]
fn replace_temp(temp: &Path, path: &Path) -> io::Result<()> {
    if faults::skips_fsync(path) {
        fs::rename(temp, path)
    } else {
        durable_replace(temp, path)
    }
}

#[cfg(test)]
pub(crate) fn test_root() -> &'static Path {
    static ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = ROOT.get_or_init(|| {
        let memory = Path::new("/dev/shm");
        let dir = if cfg!(target_os = "linux") && memory.is_dir() {
            tempfile::Builder::new()
                .prefix("fusiform-test-root-")
                .tempdir_in(memory)
                .unwrap()
        } else {
            tempfile::Builder::new()
                .prefix("fusiform-test-root-")
                .tempdir()
                .unwrap()
        };
        faults::set_no_fsync_root(dir.path());
        fusiform_store::test_support::skip_fsync_in(dir.path());
        dir
    });
    dir.path()
}

pub(crate) fn replace_json(path: &Path, body: &impl Serialize) -> io::Result<()> {
    replace(path, |file| {
        let mut buffered = io::BufWriter::new(file);
        serde_json::to_writer(&mut buffered, body)?;
        buffered.write_all(b"\n")?;
        buffered.flush()
    })
}

pub(crate) fn remove(path: &Path) -> io::Result<()> {
    let result = point(path, "remove").and_then(|()| while_shared(|| fs::remove_file(path)));
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => named(path, result.and_then(|()| answered(path))),
    }
}

fn named(path: &Path, result: io::Result<()>) -> io::Result<()> {
    result.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

#[cfg(not(windows))]
fn while_shared<T>(work: impl Fn() -> io::Result<T>) -> io::Result<T> {
    work()
}

/// Windows refuses to replace, remove or write a file while another program has
/// it open without sharing it, as a virus scanner or a backup does for a moment.
#[cfg(windows)]
fn while_shared<T>(work: impl Fn() -> io::Result<T>) -> io::Result<T> {
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(2);
    let start = std::time::Instant::now();
    loop {
        match work() {
            Err(error)
                if matches!(error.raw_os_error(), Some(5 | 32)) && start.elapsed() < PATIENCE =>
            {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            result => return result,
        }
    }
}

/// A place where the module can stop or a write can fail. Tests choose one.
#[cfg(not(test))]
pub(crate) fn point(_: &Path, _: &str) -> io::Result<()> {
    Ok(())
}

/// A write that worked can still report an error.
#[cfg(not(test))]
pub(crate) fn answered(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) use faults::{answered, point};

/// Lets a test fail one write below a folder, or every one from there on.
#[cfg(test)]
pub(crate) mod faults {
    use std::{
        io,
        path::{Path, PathBuf},
        sync::Mutex,
    };

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum Fault {
        /// Only this write fails, as with a lock that another program holds.
        Once,
        /// This write works, but an error is returned.
        Unanswered,
        /// This write and all later ones fail, as if the process had stopped.
        Stop,
        /// This write fails, and the process stops at the later one with this number.
        OnceThenStop(usize),
        /// The disk is full from this write on. Files can still be removed.
        Full,
    }

    impl Fault {
        fn error(self, at: usize, number: usize, what: &str) -> Option<io::Error> {
            let fails = match self {
                Self::Once => number == at,
                Self::Unanswered => false,
                Self::Stop => number >= at,
                Self::OnceThenStop(stop) => number == at || number >= stop,
                Self::Full => number >= at && what != "remove",
            };
            let full = || io::Error::new(io::ErrorKind::StorageFull, "No space left on device");
            let other = || io::Error::other("injected write failure");
            fails.then(|| if self == Self::Full { full() } else { other() })
        }
    }

    struct Watched {
        folder: PathBuf,
        plan: Option<(usize, Fault)>,
        seen: Vec<String>,
        unanswered: bool,
    }

    static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());
    static NO_FSYNC_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

    /// Record the per-process root whose files only simulate process stops.
    pub(super) fn set_no_fsync_root(folder: &Path) {
        let _ = NO_FSYNC_ROOT.set(folder.to_path_buf());
    }

    pub(super) fn skips_fsync(path: &Path) -> bool {
        NO_FSYNC_ROOT
            .get()
            .is_some_and(|root| path.starts_with(root))
    }

    fn watched() -> std::sync::MutexGuard<'static, Vec<Watched>> {
        WATCHED.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn point(path: &Path, what: &str) -> io::Result<()> {
        let mut watched = watched();
        let Some(found) = watched.iter_mut().find(|w| path.starts_with(&w.folder)) else {
            return Ok(());
        };
        let number = found.seen.len();
        let name = path.strip_prefix(&found.folder).unwrap();
        let name = name.to_string_lossy().replace('\\', "/");
        found.seen.push(format!("{what} {name}"));
        found.unanswered = found.plan == Some((number, Fault::Unanswered));
        let error = found
            .plan
            .and_then(|(at, fault)| fault.error(at, number, what));
        error.map_or(Ok(()), Err)
    }

    pub(crate) fn answered(path: &Path) -> io::Result<()> {
        let mut watched = watched();
        let found = watched.iter_mut().find(|w| path.starts_with(&w.folder));
        if found.is_some_and(|found| std::mem::take(&mut found.unanswered)) {
            return Err(io::Error::other("injected error after the write"));
        }
        Ok(())
    }

    /// Counts the writes below a folder until it is dropped.
    pub(crate) struct Watch(PathBuf);

    impl Watch {
        /// `plan` names the write that fails, counted from zero.
        pub(crate) fn new(folder: &Path, plan: Option<(usize, Fault)>) -> Self {
            watched().push(Watched {
                folder: folder.to_owned(),
                plan,
                seen: Vec::new(),
                unanswered: false,
            });
            Self(folder.to_owned())
        }

        pub(crate) fn seen(&self) -> Vec<String> {
            let watched = watched();
            let found = watched.iter().find(|w| w.folder == self.0);
            found.unwrap().seen.clone()
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            watched().retain(|w| w.folder != self.0);
        }
    }
}
