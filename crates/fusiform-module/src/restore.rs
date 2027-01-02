//! Complete a CortexKit restore before exposing the database to readers.

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use cortexkit_causes::Cause;
use cortexkit_restore::{
    answer::{codes, Answer, AnswerResult, HereNow},
    call::Call,
    folder::{FolderError, Restored, REFUSED_NAME},
};
use cortexkit_store_types::{resolve_data_home, StorageBackend, StorageDescriptor};
use fusiform_store::{schema, CatalogError, CatalogStore, Takeover};
use rusqlite::{Connection, OpenFlags};

use crate::{doctor, files};

pub use cortexkit_restore::folder::RESTORED_NAME as RESTORED_FILE_NAME;
const UNDO_COPY_PREFIX: &str = ".restore-undo-";

/// Files left beside `store.db` by an interrupted attempt to move an older
/// `models.dev` database aside: `store.db.archive-pending` records the rename
/// that was about to happen, and `.store.db.archive-pending.tmp` is the temporary
/// name it was written under. A restored `store.db` has already replaced that
/// database, so acting on the old intent would rename the restored file aside
/// before it opens.
const LEGACY_ARCHIVE_INTENTS: [&str; 2] =
    ["store.db.archive-pending", ".store.db.archive-pending.tmp"];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Refusal {
    UpdateRequired,
    OtherModule,
    FolderUnreadable,
    NoRoom,
}

impl Refusal {
    pub fn detail(self) -> &'static str {
        match self {
            Self::UpdateRequired => "The data from the backup comes from a newer Model Catalog, so this one can't use it. CortexKit puts your previous data back. To install the newest version, run `ck upgrade`",
            Self::OtherModule => "The data from the backup doesn't belong to Model Catalog. CortexKit puts your previous data back.",
            Self::FolderUnreadable => "Model Catalog can't read the data from the backup. CortexKit puts your previous data back.",
            Self::NoRoom => "The disk is full, so Model Catalog can't take over the data from the backup.",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::UpdateRequired => codes::UPDATE_REQUIRED,
            Self::OtherModule => codes::OTHER_MODULE,
            Self::FolderUnreadable => codes::FOLDER_UNREADABLE,
            Self::NoRoom => codes::NO_ROOM,
        }
    }

    /// The reason an earlier start wrote down. A code that this version doesn't
    /// know is still a refusal.
    fn from_code(code: &str) -> Self {
        [Self::UpdateRequired, Self::OtherModule, Self::NoRoom]
            .into_iter()
            .find(|refusal| refusal.code() == code)
            .unwrap_or(Self::FolderUnreadable)
    }

    fn record(self, store_path: &Path) -> Self {
        let result =
            files::point(&store_path.with_file_name(REFUSED_NAME), "replace").and_then(|()| {
                Restored::refuse_in(data_folder(store_path), self.code()).map_err(io::Error::other)
            });
        if let Err(error) = result {
            tracing::warn!(error = %error, "could not write restored-refused.json");
        }
        self
    }
}

/// Why the restored data isn't in use yet.
#[derive(Debug, Eq, PartialEq)]
pub enum Failure {
    /// CortexKit puts the previous data back.
    Refused(Refusal),
    /// The device or another holder of the database was in the way. The same start is
    /// tried again; CortexKit ends the restore if that takes too long.
    Later(String),
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

/// A startup outcome and, when available, the database library's exact reason.
#[derive(Debug, PartialEq)]
pub struct Error {
    pub failure: Failure,
    pub cause: Option<Box<Cause>>,
}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        Self {
            failure: refusal.into(),
            cause: None,
        }
    }
}

impl From<CatalogError> for Error {
    fn from(error: CatalogError) -> Self {
        Self {
            failure: Failure::of(error.is_disk_full(), error.to_string()),
            cause: crate::health::store_cause(&error).map(Box::new),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self {
            failure: Failure::of(
                error.kind() == io::ErrorKind::StorageFull,
                error.to_string(),
            ),
            cause: None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self {
            failure: Failure::of(
                cortexkit_store::sqlite_error_is_storage_full(&error),
                error.to_string(),
            ),
            cause: Some(Box::new(cortexkit_store::sqlite_error_cause(
                &error,
                crate::MODULE_ID,
            ))),
        }
    }
}

impl Failure {
    /// Keep the module's retry policy for errors that only provide text.
    fn of(full: bool, error: String) -> Self {
        const PASSING: [&str; 6] = [
            "disk I/O error",
            "Input/output error",
            "(os error 1117)",
            "database is locked",
            "database table is locked",
            "is held by a live writer",
        ];
        if full || fusiform_store::names_full_disk(&error) {
            return Self::Refused(Refusal::NoRoom);
        }
        if PASSING.iter().any(|text| error.contains(text)) {
            return Self::Later(error);
        }
        tracing::warn!(error = %error, "could not use a database of the restore");
        Self::Refused(Refusal::FolderUnreadable)
    }
}

impl Error {
    fn record(self, store_path: &Path) -> Self {
        if let Failure::Refused(refusal) = self.failure {
            refusal.record(store_path);
        }
        self
    }
}

pub struct Restore {
    path: PathBuf,
    notice: Restored,
}

impl Restore {
    /// Validate the restore before the ordinary open can create a database or
    /// archive a predecessor. Without a marker the usual startup is unchanged.
    pub fn prepare(store_path: &Path) -> Result<Option<Self>, Error> {
        let path = store_path.with_file_name(RESTORED_FILE_NAME);
        if fs::symlink_metadata(&path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            return Ok(None);
        }
        // CortexKit puts the old data back once a refusal is written, and may start
        // the module once more before that. Such a start must not try again.
        let refused_before = !fs::symlink_metadata(store_path.with_file_name(REFUSED_NAME))
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
        let read = || -> Result<_, Error> {
            files::point(&path, "read").map_err(|_| Refusal::FolderUnreadable)?;
            Restored::take(data_folder(store_path)).map_err(|error| {
                match error {
                    FolderError::WrongFormat { found: Some(_) } => Refusal::UpdateRequired,
                    _ => Refusal::FolderUnreadable,
                }
                .into()
            })
        };
        let notice = match read() {
            Ok(Some(notice)) => notice,
            Ok(None) => return Ok(None),
            Err(failure) if refused_before => return Err(failure),
            Err(failure) => return Err(failure.record(store_path)),
        };
        match notice.already_refused() {
            Ok(None) => {}
            Ok(Some(code)) => return Err(Refusal::from_code(&code).into()),
            Err(error) => {
                tracing::warn!(error = %error, "could not read restored-refused.json");
                return Err(Refusal::FolderUnreadable.into());
            }
        }
        let prepare = || -> Result<(), Error> {
            if notice.handoff.module != crate::MODULE_ID {
                return Err(Refusal::OtherModule.into());
            }
            validate_database(store_path)?;
            for name in LEGACY_ARCHIVE_INTENTS {
                let intent = store_path.with_file_name(name);
                if let Err(error) = files::remove(&intent) {
                    tracing::warn!(
                        target = %intent.display(),
                        error = %error,
                        "could not remove a leftover archive intent after the store was put back"
                    );
                    return Err(error.into());
                }
            }
            Ok(())
        };
        prepare().map_err(|failure| failure.record(store_path))?;
        Ok(Some(Self { path, notice }))
    }

    /// The restored database is beside the note, and it didn't open.
    pub fn open_failed(&self, error: CatalogError) -> Error {
        Error::from(error).record(&self.path)
    }

    pub fn take_over(
        &self,
        store: &CatalogStore,
        descriptor: &StorageDescriptor,
    ) -> Result<(), Error> {
        self.merge_previous(store, descriptor)
            .map_err(|failure| failure.record(store.path()))
    }

    fn merge_previous(
        &self,
        store: &CatalogStore,
        descriptor: &StorageDescriptor,
    ) -> Result<(), Error> {
        let undo = self.notice.handoff.undo.as_deref().map(Path::new);
        clear_stale_copies(store.path(), undo);
        let Some(undo) = undo else {
            return Ok(());
        };
        let previous = (|| -> Result<_, Error> {
            let copy = private_copy(store.path(), undo)?;
            let path = copy.path().join("store.db");
            validate_database(&path)?;
            let path = path.to_str().ok_or(Refusal::FolderUnreadable)?.to_owned();
            let mut descriptor = descriptor.clone();
            descriptor.backend = StorageBackend::Sqlite { path };
            let previous = CatalogStore::open(&descriptor)?;
            Ok((previous, copy))
        })();
        // The SQLite handles must be dropped before deleting their private copy.
        let outcome = match previous {
            Ok((previous, copy)) => {
                let outcome = store.take_over(&previous);
                drop(previous);
                if let Err(error) = copy.close() {
                    tracing::warn!(error = %error, "could not delete the private copy of the previous store");
                }
                outcome?
            }
            Err(Error {
                failure: Failure::Refused(refusal),
                ..
            }) if refusal != Refusal::NoRoom => Takeover::PreviousUnreadable,
            Err(failure) => return Err(failure),
        };
        match outcome {
            Takeover::PreviousUnreadable => tracing::warn!(
                "could not read the previous store; keeping the restored data without it"
            ),
            Takeover::Complete { skipped } if skipped != 0 => {
                tracing::warn!(
                    count = skipped,
                    "some personal rows from the previous store could not be kept"
                );
            }
            Takeover::Complete { .. } => (),
        }
        Ok(())
    }

    /// Acknowledge only after the open and takeover have finished. The returned
    /// path needs another removal attempt when the catalog poller wakes.
    pub fn finish(self) -> Option<PathBuf> {
        tracing::info!(
            made_at_ms = self.notice.handoff.made_at_ms,
            is_this_computer = self.notice.handoff.this_computer,
            "the store database was put back from a backup"
        );
        (!acknowledge(&self.path)).then_some(self.path)
    }
}

fn validate_database(path: &Path) -> Result<(), Error> {
    let header = doctor::header_version(path)?.ok_or(Refusal::FolderUnreadable)?;
    // No CREATE: a missing database is a refusal, never an empty replacement.
    // WAL recovery is permitted here: the path is either the active restore
    // destination or a private copy, never the undo folder.
    let read = || -> rusqlite::Result<(u32, bool)> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let known = schema::MIGRATIONS.last().expect("catalog schema").version;
        if header > known {
            return Ok((header, false));
        }
        let version: u32 = conn.query_row(
            "SELECT MAX(version) FROM cortexkit_schema_version WHERE namespace = ?1",
            [schema::NAMESPACE],
            |row| row.get(0),
        )?;
        if version > known {
            return Ok((version, false));
        }
        let check: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        Ok((version, version > 0 && check == "ok"))
    };
    match read() {
        Ok((version, _))
            if version > schema::MIGRATIONS.last().expect("catalog schema").version =>
        {
            Err(Refusal::UpdateRequired.into())
        }
        Ok((_, true)) => Ok(()),
        Ok(_) => Err(Refusal::FolderUnreadable.into()),
        Err(error) => Err(error.into()),
    }
}

fn data_folder(store_path: &Path) -> &Path {
    store_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Called with the live store's writer lease held, so another startup cannot
/// be using its private copy. The previous folder itself must never be changed.
pub fn clear_stale_copies(store_path: &Path, undo: Option<&Path>) {
    let Ok(entries) = fs::read_dir(data_folder(store_path)) else {
        return;
    };
    // Resolve the previous folder once, including any aliases to a scratch path.
    let undo = undo.map(|path| path.canonicalize().unwrap_or_else(|_| path.to_owned()));
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(UNDO_COPY_PREFIX.as_bytes())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let path = entry.path();
        if undo.as_ref().is_some_and(|undo| {
            undo.starts_with(&path) || path.canonicalize().is_ok_and(|path| undo.starts_with(path))
        }) {
            continue;
        }
        if let Err(error) = fs::remove_dir_all(&path) {
            tracing::warn!(error = %error, "could not delete a private copy left by an interrupted restore");
        }
    }
}

fn private_copy(store_path: &Path, undo: &Path) -> io::Result<tempfile::TempDir> {
    if !undo.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    files::point(store_path, "copy previous store")?;
    let copy = tempfile::Builder::new()
        .prefix(UNDO_COPY_PREFIX)
        .tempdir_in(data_folder(store_path))?;
    // Copy the database and any durable journal, but not SHM: SQLite rebuilds
    // that index inside the private directory if it needs it.
    for (name, optional) in [
        ("store.db", false),
        ("store.db-wal", true),
        ("store.db-journal", true),
    ] {
        let mut source = match doctor::open_regular(&undo.join(name)) {
            Ok(source) => source,
            Err(error) if optional && error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut destination = cortexkit_lease::create_private_file(&copy.path().join(name))?;
        io::copy(&mut source, &mut destination)?;
    }
    Ok(copy)
}

/// Describe what a restore would replace, without contacting the daemon or
/// opening any files for writing.
pub fn here(args: &[OsString]) -> ExitCode {
    if !Call::parse(args.iter().cloned()).is_ok_and(|call| call.is_here() && call.json) {
        cortexkit_cli_output::errln!(
            "Use 'ck-fusiform restore --here [--run <id>] --json' to check this computer."
        );
        return ExitCode::from(cortexkit_restore::call::EXIT_WRONG_CALL as u8);
    }
    let home = PathBuf::from(resolve_data_home());
    let db = home
        .join("cortexkit")
        .join(crate::MODULE_ID)
        .join("store.db");
    let mut answer = Answer::new(AnswerResult::Nothing, "Nothing here is deleted.");
    answer.needs_bytes = Some(0);
    if !home.is_absolute() || !main_file_readable(&db) {
        answer.here_now.push(HereNow::unreadable_store());
    }
    match answer.write_to(&mut io::stdout().lock()) {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            cortexkit_cli_output::errln!("Could not write the restore answer: {error}");
            ExitCode::FAILURE
        }
    }
}

fn main_file_readable(db: &Path) -> bool {
    match doctor::header_version(db) {
        Ok(Some(_)) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        _ => return false,
    }
    // Don't infer damage from a view that can miss current WAL frames. Even
    // if the writer starts during the probe, immutable mode changes no files.
    let writer_may_be_active = || doctor::has_sidecars(db).unwrap_or(true);
    writer_may_be_active()
        || doctor::open_immutable(db)
            .and_then(|conn| {
                conn.query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .is_ok()
        || writer_may_be_active()
}

pub(crate) fn acknowledge(path: &Path) -> bool {
    if let Err(error) = files::remove(path) {
        tracing::warn!(
            error = %error,
            "could not delete restored.json; will try again"
        );
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{Failure, Refusal, Restore, REFUSED_NAME, RESTORED_FILE_NAME};
    use crate::files;
    use cortexkit_doctor::{EvidenceKind, Manifest};
    use cortexkit_log::ParsedLevel;
    use cortexkit_restore::folder::{FORMAT, MAX_DOCUMENT_BYTES};
    use serde_json::{json, Value};
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use tracing_subscriber::layer::SubscriberExt;

    const NOTICE_TEXT: &str = "the store database was put back from a backup";
    const BACKUP_RUN: &str = "0123456789abcdef0123456789abcdef";

    fn sample_notice(this_computer: bool) -> Value {
        json!({
            "format": "engram-restore/v1",
            "module": "fusiform",
            "run": BACKUP_RUN,
            "restore_run": "restore-run-secret-name",
            "undo": "/undo-secret-name",
            "computer": {"name": "Study-Machine-Name", "machine_id": "machine-secret-id", "future_member": [1, null]},
            "made_at_ms": 1_798_286_400_000_u64,
            "this_computer": this_computer,
            "restored_at_ms": 1_798_300_000_000_u64,
            "entries": [{
                "id": "fusiform/store",
                "path": "fusiform_store",
                "to": "cortexkit/fusiform",
                "format": "whole-db",
                "read_at_ms": 1_798_286_390_000_u64,
                "extra_member": {"nested": [1, 2, 3]},
            }],
            "unknown_top_level": {"anything": true},
        })
    }

    fn captured(run: impl FnOnce()) -> Vec<(ParsedLevel, String)> {
        let dir = crate::test_tempdir();
        let (layer, handle) = crate::logging::layer_in(dir.path().join("logs")).unwrap();
        let subscriber = tracing_subscriber::Registry::default().with(layer);
        tracing::subscriber::with_default(subscriber, run);
        let raw = fs::read_to_string(handle.path()).unwrap_or_default();
        raw.lines()
            .map(|line| {
                let parsed = cortexkit_log::parse_line(line).expect("line follows cortexkit-log");
                assert_eq!(parsed.logger, crate::MODULE_ID);
                (parsed.level, parsed.body.to_owned())
            })
            .collect()
    }

    fn assert_template(text: &str, expected: &[(&str, EvidenceKind)]) {
        let manifest =
            Manifest::decode(include_bytes!("../doctor-manifest.json")).expect("valid manifest");
        let template = manifest
            .templates()
            .iter()
            .find(|template| template.text() == text)
            .unwrap_or_else(|| panic!("template {text:?} is in doctor-manifest.json"));
        let fields: Vec<_> = template
            .fields()
            .iter()
            .map(|field| (field.name(), field.kind()))
            .collect();
        assert_eq!(fields.as_slice(), expected, "fields of {text}");
    }

    fn store_in(dir: &Path) -> PathBuf {
        dir.join("store.db")
    }

    fn descriptor(dir: &Path) -> StorageDescriptor {
        StorageDescriptor {
            module_id: crate::MODULE_ID.into(),
            storage_namespace: "default".into(),
            isolation: cortexkit_store_types::Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: store_in(dir).to_str().unwrap().into(),
            },
        }
    }

    fn create_store(dir: &Path) -> CatalogStore {
        CatalogStore::open_for_store(&descriptor(dir)).unwrap()
    }

    use cortexkit_store_types::{StorageBackend, StorageDescriptor};
    use fusiform_store::CatalogStore;

    #[test]
    fn a_notice_with_unknown_members_logs_once_without_identity_and_deletes_the_file() {
        for this_computer in [false, true] {
            let dir = crate::test_tempdir();
            create_store(dir.path());
            let marker = dir.path().join(RESTORED_FILE_NAME);
            fs::write(&marker, sample_notice(this_computer).to_string()).unwrap();

            let restore = Restore::prepare(&store_in(dir.path())).unwrap().unwrap();
            assert!(
                marker.exists(),
                "checking the notice must not acknowledge it"
            );
            let lines = captured(|| assert!(restore.finish().is_none()));

            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(lines[0].0, ParsedLevel::Info);
            let expected =
                format!("{NOTICE_TEXT} is_this_computer={this_computer} made_at_ms=1798286400000");
            // Field order follows the template's sorted manifest order or call
            // order; accept either spelling of the two fields but no more.
            let alternate =
                format!("{NOTICE_TEXT} made_at_ms=1798286400000 is_this_computer={this_computer}");
            assert!(
                lines[0].1 == expected || lines[0].1 == alternate,
                "{}",
                lines[0].1
            );
            for private in [
                "Study-Machine-Name",
                "machine-secret-id",
                BACKUP_RUN,
                "restore-run-secret-name",
                "undo-secret-name",
            ] {
                assert!(!lines[0].1.contains(private), "{private} in {}", lines[0].1);
            }
            assert!(!marker.exists(), "restored.json was not deleted");
            assert_template(
                NOTICE_TEXT,
                &[
                    ("is_this_computer", EvidenceKind::Bool),
                    ("made_at_ms", EvidenceKind::TimestampMs),
                ],
            );
        }
    }

    #[test]
    fn an_absent_notice_is_silent_and_does_nothing() {
        let dir = crate::test_tempdir();
        fs::write(dir.path().join("store.db"), b"db").unwrap();
        let lines =
            captured(|| assert!(Restore::prepare(&store_in(dir.path())).unwrap().is_none()));
        assert!(lines.is_empty(), "{lines:?}");
        assert!(dir.path().join("store.db").exists());
    }

    #[test]
    fn restore_accepts_an_older_notice_without_optional_members() {
        let dir = crate::test_tempdir();
        let store = create_store(dir.path());
        let marker = dir.path().join(RESTORED_FILE_NAME);
        fs::write(
            &marker,
            json!({
                "format": FORMAT,
                "module": crate::MODULE_ID,
                "restored_at_ms": 1,
                "entries": [{"id": "fusiform/store", "path": "fusiform_store"}],
            })
            .to_string(),
        )
        .unwrap();
        let restore = Restore::prepare(store.path()).unwrap().unwrap();
        restore.take_over(&store, &descriptor(dir.path())).unwrap();
        assert!(restore.finish().is_none());
        assert!(!marker.exists());
    }

    #[test]
    fn restore_refuses_bad_notices_without_removing_them_or_creating_a_store() {
        let mut too_large = vec![b' '; MAX_DOCUMENT_BYTES + 1];
        too_large.extend_from_slice(b"secret-tail");
        for (code, bytes) in [
            (Refusal::FolderUnreadable, b"{".to_vec()),
            (
                Refusal::UpdateRequired,
                sample_notice(true)
                    .to_string()
                    .replace("engram-restore/v1", "engram-restore/v2")
                    .into_bytes(),
            ),
            (Refusal::OtherModule, {
                let mut notice = sample_notice(true);
                notice["module"] = json!("other-module");
                notice.to_string().into_bytes()
            }),
            (
                Refusal::FolderUnreadable,
                json!({
                    "format": FORMAT,
                    "made_at_ms": 10_u64,
                })
                .to_string()
                .into_bytes(),
            ),
            (Refusal::FolderUnreadable, too_large),
        ] {
            let dir = crate::test_tempdir();
            let marker = dir.path().join(RESTORED_FILE_NAME);
            fs::write(&marker, &bytes).unwrap();

            assert_refusal(dir.path(), code);
            assert_eq!(fs::read(marker).unwrap(), bytes);
            assert!(!store_in(dir.path()).exists());
        }
    }

    fn assert_refusal(dir: &Path, code: Refusal) {
        assert!(
            matches!(Restore::prepare(&store_in(dir)).map_err(|error| error.failure),
                Err(Failure::Refused(actual)) if actual == code)
        );
        let body: Value =
            serde_json::from_slice(&fs::read(dir.join(REFUSED_NAME)).unwrap()).unwrap();
        let expected = match code {
            Refusal::FolderUnreadable => "folder_unreadable",
            Refusal::OtherModule => "other_module",
            Refusal::UpdateRequired => "update_required",
            Refusal::NoRoom => "no_room",
        };
        assert_eq!(body, json!({"code": expected}));
        assert!(dir.join(RESTORED_FILE_NAME).symlink_metadata().is_ok());
    }

    #[test]
    fn restore_refuses_an_unreadable_notice() {
        let dir = crate::test_tempdir();
        let marker = dir.path().join(RESTORED_FILE_NAME);
        fs::write(&marker, sample_notice(false).to_string()).unwrap();
        let watch = files::faults::Watch::new(dir.path(), Some((0, files::faults::Fault::Once)));
        assert_refusal(dir.path(), Refusal::FolderUnreadable);
        assert!(watch.seen().contains(&"read restored.json".to_owned()));
    }

    #[test]
    fn restore_waits_for_a_store_that_somebody_still_holds() {
        let dir = crate::test_tempdir();
        let holder = create_store(dir.path());
        let marker = dir.path().join(RESTORED_FILE_NAME);
        fs::write(&marker, sample_notice(true).to_string()).unwrap();
        let restore = Restore::prepare(holder.path()).unwrap().unwrap();
        let error = CatalogStore::open_for_store(&descriptor(dir.path()))
            .err()
            .unwrap();
        let failure = restore.open_failed(error);
        assert!(matches!(&failure.failure, Failure::Later(_)), "{failure:?}");
        assert!(!dir.path().join(REFUSED_NAME).exists());

        drop(holder);
        let store = CatalogStore::open_for_store(&descriptor(dir.path())).unwrap();
        restore.take_over(&store, &descriptor(dir.path())).unwrap();
        assert!(restore.finish().is_none());
        assert!(!marker.exists());
    }

    #[test]
    fn restore_acknowledgement_can_be_retried_after_a_delete_failure() {
        let dir = crate::test_tempdir();
        create_store(dir.path());
        let marker = dir.path().join(RESTORED_FILE_NAME);
        fs::write(&marker, sample_notice(true).to_string()).unwrap();
        let restore = Restore::prepare(&store_in(dir.path())).unwrap().unwrap();
        let watch = files::faults::Watch::new(dir.path(), Some((0, files::faults::Fault::Once)));
        let lines = captured(|| assert_eq!(restore.finish(), Some(marker.clone())));
        assert!(marker.exists());
        assert!(lines.iter().any(|(level, body)| *level == ParsedLevel::Warn
            && body.starts_with("could not delete restored.json")));
        drop(watch);
        assert!(super::acknowledge(&marker));
        assert!(!marker.exists());
        assert_template("could not delete restored.json; will try again", &[]);
    }

    #[test]
    fn a_symlink_is_not_followed_or_read() {
        let dir = crate::test_tempdir();
        let target = dir.path().join("target.json");
        fs::write(&target, sample_notice(true).to_string()).unwrap();
        let marker = dir.path().join(RESTORED_FILE_NAME);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&target, &marker).unwrap();

        assert_refusal(dir.path(), Refusal::FolderUnreadable);
        assert!(fs::symlink_metadata(&marker)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(target.exists(), "symlink target must never be touched");
    }

    #[test]
    fn a_directory_or_a_nested_file_is_not_treated_as_a_notice() {
        let dir = crate::test_tempdir();
        let marker = dir.path().join(RESTORED_FILE_NAME);
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("inside"), b"x").unwrap();
        assert_refusal(dir.path(), Refusal::FolderUnreadable);
        assert!(marker.join("inside").exists());

        let nested_dir = crate::test_tempdir();
        let nested = nested_dir.path().join("sub");
        fs::create_dir(&nested).unwrap();
        fs::write(
            nested.join(RESTORED_FILE_NAME),
            sample_notice(true).to_string(),
        )
        .unwrap();
        let lines = captured(|| {
            assert!(Restore::prepare(&store_in(nested_dir.path()))
                .unwrap()
                .is_none())
        });
        assert!(lines.is_empty(), "{lines:?}");
        assert!(nested.join(RESTORED_FILE_NAME).exists());
    }

    #[test]
    fn restore_refuses_missing_invalid_and_newer_databases() {
        let dir = crate::test_tempdir();
        let store = store_in(dir.path());
        let marker = dir.path().join(RESTORED_FILE_NAME);
        // An unknown member is allowed all the way up to the stated size limit.
        let mut notice = sample_notice(true).to_string();
        notice.extend(std::iter::repeat_n(' ', MAX_DOCUMENT_BYTES - notice.len()));
        fs::write(&marker, notice).unwrap();
        assert_refusal(dir.path(), Refusal::FolderUnreadable);
        assert!(!store.exists());
        // CortexKit clears the refusal before it places data again.
        let next_attempt = || fs::remove_file(dir.path().join(REFUSED_NAME)).unwrap();
        next_attempt();
        fs::write(&store, b"bad database").unwrap();
        assert_refusal(dir.path(), Refusal::FolderUnreadable);
        assert_eq!(fs::read(&store).unwrap(), b"bad database");
        next_attempt();
        fs::remove_file(&store).unwrap();
        create_store(dir.path());
        assert!(Restore::prepare(&store).unwrap().is_some());
        assert!(!dir.path().join(REFUSED_NAME).exists());

        let conn = rusqlite::Connection::open(&store).unwrap();
        conn.execute("UPDATE cortexkit_schema_version SET version = 10000 WHERE namespace = ?1 AND version = ?2",
            rusqlite::params![fusiform_store::schema::NAMESPACE, fusiform_store::schema::MIGRATIONS.last().unwrap().version]).unwrap();
        assert_refusal(dir.path(), Refusal::UpdateRequired);
    }

    #[test]
    fn a_refusal_stays_even_if_the_data_could_be_used_now() {
        for (written, expected) in [
            (r#"{"code":"no_room"}"#, Refusal::NoRoom),
            (r#"{"code":"update_required"}"#, Refusal::UpdateRequired),
            (r#"{"code":"a_later_code"}"#, Refusal::FolderUnreadable),
            ("{", Refusal::FolderUnreadable),
        ] {
            let dir = crate::test_tempdir();
            drop(create_store(dir.path()));
            fs::write(
                dir.path().join(RESTORED_FILE_NAME),
                sample_notice(true).to_string(),
            )
            .unwrap();
            fs::write(dir.path().join(REFUSED_NAME), written).unwrap();
            let before = snapshot(dir.path());
            let failure = Restore::prepare(&store_in(dir.path())).err().unwrap();
            assert_eq!(failure.failure, Failure::Refused(expected), "{written}");
            assert_eq!(snapshot(dir.path()), before, "{written}");
        }
    }

    fn notice_with_undo(dir: &Path, undo: &Path) -> PathBuf {
        let marker = dir.join(RESTORED_FILE_NAME);
        let mut notice = sample_notice(true);
        notice["undo"] = json!(undo);
        fs::write(&marker, notice.to_string()).unwrap();
        marker
    }

    fn snapshot(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name().into(), fs::read(entry.path()).unwrap())
            })
            .collect()
    }

    #[test]
    fn restore_merges_both_histories_from_an_older_store_with_wal_and_can_repeat() {
        let undo = crate::test_tempdir();
        drop(create_store(undo.path()));
        let older = rusqlite::Connection::open(store_in(undo.path())).unwrap();
        older.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
            ALTER TABLE plan_price_era DROP COLUMN name;
             DROP TABLE own_model_era;
             DELETE FROM cortexkit_schema_version WHERE namespace = 'catalog' AND version >= 17;
            INSERT INTO override_grade_era(model,kind,grade,withdrawn,graded_by,reason,recorded_at_ms) VALUES
                ('here-last','search','4',0,'user','here is newer',30),
                ('backup-last','search','4',0,'user','here is older',10),
                ('here-only','search','4',0,'user','here only',10),
                ('withdrawn','search',NULL,1,'user','withdrawn here',30),
                ('here-last','image','4',0,'user','another kind',20);
            INSERT INTO override_mark_era(model,decommissioned,marked_by,reason,recorded_at_ms) VALUES
                ('here-only',1,'user','marked here',10),
                ('withdrawn',NULL,'user','withdrew mark here',30);") .unwrap();
        assert!(
            fs::metadata(undo.path().join("store.db-wal"))
                .unwrap()
                .len()
                > 32
        );
        let before = snapshot(undo.path());

        let dir = crate::test_tempdir();
        let store = create_store(dir.path());
        let judgment = fusiform_store::QualityGrade::NonChat { grade: 5.into() };
        for model in ["here-last", "backup-last", "backup-only", "withdrawn"] {
            store
                .append_quality_grade(model, Some("search"), Some(&judgment), "from backup", 20)
                .unwrap();
        }
        store
            .append_override_mark("withdrawn", Some(true), "marked in backup", 20)
            .unwrap();
        let version = store.catalog_version().unwrap();
        let marker = notice_with_undo(dir.path(), undo.path());
        drop(store);

        let mut ids = Vec::new();
        for interrupted in [true, false] {
            let restore = Restore::prepare(&store_in(dir.path())).unwrap().unwrap();
            let store = CatalogStore::open_for_store(&descriptor(dir.path())).unwrap();
            restore.take_over(&store, &descriptor(dir.path())).unwrap();
            assert!(marker.exists());
            let overrides = store.local_overrides_at(None).unwrap();
            let reasons: std::collections::BTreeMap<_, _> = overrides
                .grades
                .iter()
                .map(|row| {
                    (
                        (row.model.as_str(), row.kind.as_deref().unwrap()),
                        row.reason.as_str(),
                    )
                })
                .collect();
            assert_eq!(
                reasons,
                std::collections::BTreeMap::from([
                    (("here-last", "search"), "here is newer"),
                    (("here-last", "image"), "another kind"),
                    (("backup-last", "search"), "from backup"),
                    (("backup-only", "search"), "from backup"),
                    (("here-only", "search"), "here only"),
                ])
            );
            assert_eq!(overrides.marks.len(), 1);
            assert_eq!(overrides.marks[0].reason, "marked here");
            assert!(store.latest_store_release().unwrap().is_none());
            assert_eq!(store.catalog_version().unwrap(), version);
            let history = store.local_quality_grade_history("withdrawn").unwrap();
            assert_eq!(history.len(), 2);
            assert_eq!(history[1].reason, "withdrawn here");
            let now_ids: Vec<_> = overrides.grades.iter().map(|grade| grade.id).collect();
            if interrupted {
                // Close after takeover but before acknowledging to CortexKit.
                ids = now_ids;
            } else {
                assert_eq!(now_ids, ids);
                assert!(restore.finish().is_none());
            }
        }
        assert!(!marker.exists());
        assert_eq!(snapshot(undo.path()), before);
        assert!(!fs::read_dir(dir.path())
            .unwrap()
            .any(|entry| entry.unwrap().path().is_dir()));
    }

    #[test]
    fn restore_carries_private_model_dates_and_removed_provider_ids() {
        use fusiform_store::{OwnModelClaims, OwnModelPrice, OwnWriteOutcome};
        let undo = crate::test_tempdir();
        let previous = create_store(undo.path());
        let claims = |input| OwnModelClaims {
            provider_name: "Private gateway".into(),
            model_name: None,
            wire_family: "openai.chat_completions".into(),
            costs_nothing: false,
            context: 16_000,
            output: None,
            tool_call: true,
            input: None,
            canonical_id: None,
            price: Some(OwnModelPrice::Typed {
                input,
                output: 100,
                cached_input: None,
                cache_write: None,
                reasoning: None,
            }),
        };
        let first = [("m".into(), claims(20))].into();
        let OwnWriteOutcome::Provider(id) = previous
            .replace_own_models(None, Some("new-gateway"), Some(&first), 1000, false)
            .unwrap()
        else {
            panic!("initial save must mint an id")
        };
        let later = [("m".into(), claims(40))].into();
        previous
            .replace_own_models(Some(&id), None, Some(&later), 2000, false)
            .unwrap();
        previous
            .replace_own_models(Some(&id), None, None, 3000, false)
            .unwrap();
        drop(previous);

        let dir = crate::test_tempdir();
        let target = create_store(dir.path());
        notice_with_undo(dir.path(), undo.path());
        let restore = Restore::prepare(target.path()).unwrap().unwrap();
        restore.take_over(&target, &descriptor(dir.path())).unwrap();
        let history = target.own_model_history(&id, "m").unwrap();
        assert_eq!(
            history
                .iter()
                .map(|row| row.recorded_at_ms)
                .collect::<Vec<_>>(),
            [1000, 2000, 3000]
        );
        let request = serde_json::json!({"provider_id":id,"model_id":"m","at_ms":1500});
        let card = crate::route::serve_catalog_get(&target, &serde_json::to_vec(&request).unwrap())
            .unwrap();
        assert_eq!(card.models[&format!("{id}/m")]["rate.input"]["units"], 20);
        assert!(history[2].removed);
        assert_eq!(
            target.own_provider_for_request("new-gateway").unwrap(),
            Some(id.clone())
        );
        assert!(matches!(
            target
                .replace_own_models(Some(&id), None, Some(&later), 4000, false)
                .unwrap(),
            OwnWriteOutcome::Removed
        ));
        assert!(restore.finish().is_none());
    }

    #[test]
    fn restore_passes_over_damaged_and_newer_undo_stores_without_touching_them() {
        for newer in [false, true] {
            let undo = crate::test_tempdir();
            let dir = crate::test_tempdir();
            let store = create_store(dir.path());
            if newer {
                drop(create_store(undo.path()));
                let conn = rusqlite::Connection::open(store_in(undo.path())).unwrap();
                conn.execute("UPDATE cortexkit_schema_version SET version = 10000 WHERE namespace = 'catalog' AND version = ?1", [fusiform_store::schema::MIGRATIONS.last().unwrap().version]).unwrap();
            } else {
                fs::write(store_in(undo.path()), b"damaged store").unwrap();
            }
            let before = snapshot(undo.path());
            let marker = notice_with_undo(dir.path(), undo.path());
            let restore = Restore::prepare(store.path()).unwrap().unwrap();
            let lines = captured(|| restore.take_over(&store, &descriptor(dir.path())).unwrap());
            assert_eq!(
                lines,
                vec![(
                    ParsedLevel::Warn,
                    "could not read the previous store; keeping the restored data without it"
                        .into()
                )]
            );
            assert!(store.local_quality_grades().unwrap().is_empty());
            assert_eq!(snapshot(undo.path()), before);
            assert!(restore.finish().is_none());
            assert!(!marker.exists());
        }
    }

    #[test]
    fn restore_a_full_disk_during_copy_refuses_instead_of_skipping_the_previous_store() {
        let undo = crate::test_tempdir();
        drop(create_store(undo.path()));
        let dir = crate::test_tempdir();
        let store = create_store(dir.path());
        let marker = notice_with_undo(dir.path(), undo.path());
        let restore = Restore::prepare(store.path()).unwrap().unwrap();
        let fault = files::faults::Watch::new(dir.path(), Some((0, files::faults::Fault::Full)));
        assert_eq!(
            restore.take_over(&store, &descriptor(dir.path())),
            Err(Refusal::NoRoom.into())
        );
        assert_eq!(
            fault.seen(),
            [
                "copy previous store store.db",
                "replace restored-refused.json"
            ]
        );
        // The full disk had no room for the refusal either.
        drop(fault);
        Refusal::NoRoom.record(store.path());
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(dir.path().join(REFUSED_NAME)).unwrap())
                .unwrap(),
            json!({"code": "no_room"})
        );
        assert!(marker.is_file());
    }

    #[test]
    fn restore_clears_an_interrupted_copy_before_trying_again() {
        let dir = crate::test_tempdir();
        let store = create_store(dir.path());
        let stale = dir.path().join(".restore-undo-interrupted");
        fs::create_dir(&stale).unwrap();
        fs::write(stale.join("store.db"), b"partial private database").unwrap();
        let ordinary = dir.path().join(".restore-undo-not-a-directory");
        fs::write(&ordinary, b"leave files alone").unwrap();
        let undo = dir.path().join(".restore-undo-previous");
        fs::create_dir(&undo).unwrap();
        drop(create_store(&undo));
        let before = snapshot(&undo);
        notice_with_undo(dir.path(), &undo);
        let restore = Restore::prepare(store.path()).unwrap().unwrap();

        restore.take_over(&store, &descriptor(dir.path())).unwrap();

        assert!(!stale.exists());
        assert_eq!(snapshot(&undo), before);
        assert_eq!(fs::read(ordinary).unwrap(), b"leave files alone");
        assert!(restore.finish().is_none());
    }

    #[test]
    #[ignore = "measures the takeover of a production-sized history on disk"]
    fn restore_takeover_timing_with_a_full_size_history() {
        // Use the ordinary filesystem and fsyncs, not the unit tests' RAM disk.
        let undo = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = create_store(dir.path());
        let previous = create_store(undo.path());
        previous
            .append_override_mark("history-model", Some(true), "own mark", 100)
            .unwrap();
        drop(previous);
        let previous_path = store_in(undo.path());
        let history = rusqlite::Connection::open(&previous_path).unwrap();
        history
            .execute_batch(
                "PRAGMA journal_mode = DELETE;
            INSERT INTO store_release(release, state_hash, curation_hash, applied_at_ms)
            VALUES(1, lower(hex(zeroblob(32))), lower(hex(zeroblob(32))), 42);",
            )
            .unwrap();
        let mut start = 1_i64;
        let mut bytes = fs::metadata(&previous_path).unwrap().len();
        while bytes < 145_000_000 {
            history.execute("WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM n WHERE i<?1+49999)
                INSERT INTO era(source, provider_id, model_id, fact_key, value_json, boundary_at_ms, boundary_kind)
                SELECT 'models.dev', 'history-provider', printf('history-model-%06d',i%5000), 'model.name',
                  json_quote(printf('Archived model description %0128d',i)), i, 'asserted' FROM n", [start]).unwrap();
            start += 50_000;
            bytes = fs::metadata(&previous_path).unwrap().len();
        }
        drop(history);
        notice_with_undo(dir.path(), undo.path());
        let started = std::time::Instant::now();
        let restore = Restore::prepare(store.path()).unwrap().unwrap();
        restore.take_over(&store, &descriptor(dir.path())).unwrap();
        assert!(restore.finish().is_none());
        let elapsed = started.elapsed();
        assert_eq!(store.local_overrides_at(None).unwrap().marks.len(), 1);
        assert!(
            store.latest_store_release().unwrap().is_none(),
            "do not import release position"
        );
        println!(
            "Restore takeover: {bytes} bytes, {} history rows, {elapsed:?}",
            start - 1
        );
    }
}
