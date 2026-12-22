//! Private files that are whole after a crash. Everything the module keeps
//! beside its database goes through here.

use std::{
    fs::{self, File},
    io::{self, Seek, SeekFrom, Write},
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
            while_shared(|| durable_replace(&temp, path))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    })();
    named(path, result)
}

pub(crate) fn replace_json(path: &Path, body: &impl Serialize) -> io::Result<()> {
    replace(path, |file| {
        let mut buffered = io::BufWriter::new(file);
        serde_json::to_writer(&mut buffered, body)?;
        buffered.write_all(b"\n")?;
        buffered.flush()
    })
}

/// Write `bytes` at `end`, the length of the file's intact part. Whatever an
/// interrupted write left after it is cut off first.
pub(crate) fn append(path: &Path, end: u64, bytes: &[u8]) -> io::Result<()> {
    let write = |bytes: &[u8]| {
        let mut file = while_shared(|| File::options().write(true).open(path))?;
        if file.metadata()?.len() < end {
            return Err(io::Error::other("the file became shorter"));
        }
        file.set_len(end)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(bytes)?;
        file.sync_all()
    };
    let result = point(path, "append").and_then(|()| write(bytes));
    #[cfg(test)]
    if result.is_err() {
        // A stopped computer can leave a part of the bytes.
        let _ = write(&bytes[..bytes.len() / 2]);
    }
    named(path, result)
}

pub(crate) fn remove(path: &Path) -> io::Result<()> {
    let result = point(path, "remove").and_then(|()| while_shared(|| fs::remove_file(path)));
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => named(path, result),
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

#[cfg(test)]
pub(crate) use faults::point;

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
        /// This write and all later ones fail, as if the process had stopped.
        Stop,
    }

    struct Watched {
        folder: PathBuf,
        plan: Option<(usize, Fault)>,
        seen: Vec<String>,
    }

    static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());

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
        match found.plan {
            Some((at, fault)) if number == at || (number > at && fault == Fault::Stop) => {
                Err(io::Error::other("injected write failure"))
            }
            _ => Ok(()),
        }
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
