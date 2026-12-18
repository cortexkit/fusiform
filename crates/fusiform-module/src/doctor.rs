//! Offline diagnostics. The daemon still supplies the descriptor for live store access.

use std::{
    ffi::OsStr,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::mpsc,
    thread,
    time::Duration,
};

use cortexkit_doctor::{
    module::{self, CheckError, FixOutcome, FixRefusal},
    Evidence, EvidenceValue, Finding, FindingId, Fix, Mode, PathCategory, Severity,
};
use cortexkit_store_types::{resolve_config_home, resolve_data_home};
use fusiform_store::{is_legacy_archive_name, schema};
use rusqlite::{Connection, Error, ErrorCode, OpenFlags, OptionalExtension};

use crate::{enrollment::CATALOG_FILE_NAME, route::now_ms, settings, MODULE_ID};

// Model Catalog logs only to stderr. The daemon captures that separately at
// run/logs/fusiform.stderr.log, outside the module data directory. There are
// no module-local cortexkit-log/v1 templates to include yet.
const MANIFEST: &str = include_str!("../doctor-manifest.json");
const STALE_AFTER_MS: i64 = 24 * 60 * 60 * 1000;

pub fn run(args: &[impl AsRef<OsStr>]) -> ExitCode {
    module::run(
        args,
        check,
        |_| Ok(()),
        |_| FixOutcome::refused(FixRefusal::PlanChanged),
        MANIFEST,
    )
}

fn check(mode: Mode) -> Result<Vec<Finding>, CheckError> {
    if mode == Mode::Full {
        return check_files(mode);
    }
    // Even metadata access can stall on a filesystem. Leave time to exit
    // inside the runner's 10 s budget; the process need not join the reader.
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new()
        .spawn(move || {
            let _ = send.send(check_files(mode));
        })
        .map_err(|_| CheckError)?;
    receive
        .recv_timeout(Duration::from_secs(9))
        .map_err(|_| CheckError)?
}

fn check_files(mode: Mode) -> Result<Vec<Finding>, CheckError> {
    let data_home = PathBuf::from(resolve_data_home());
    let config_home = PathBuf::from(resolve_config_home());
    if !data_home.is_absolute() || !config_home.is_absolute() {
        return Err(CheckError);
    }

    let mut findings = Vec::new();
    check_settings(&mut findings, &config_home);

    // Join with platform separators rather than using `module_store_path`, which
    // joins with `/`: the doctor runner passes canonical homes, and on Windows a
    // canonical `\\?\` path treats `/` as part of a file name.
    let db = data_home.join("cortexkit").join(MODULE_ID).join("store.db");
    match confined_parent(&data_home, &db) {
        Ok(()) => {
            let dir = db.parent().ok_or(CheckError)?;
            check_store(&mut findings, mode, &db)?;
            if db.symlink_metadata().is_ok_and(|entry| entry.is_file()) {
                check_backup(&mut findings, dir);
            }
            check_legacy(&mut findings, dir).map_err(|_| CheckError)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => store_missing(&mut findings),
        Err(_) => return Err(CheckError),
    }
    Ok(findings)
}

fn confined_parent(root: &Path, path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if parent.canonicalize()?.starts_with(root.canonicalize()?) {
        Ok(())
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

fn open_regular(path: &Path) -> io::Result<File> {
    // Do not open a FIFO, device, directory or symlink as a settings or data file.
    if !path.symlink_metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    File::open(path)
}

fn check_settings(findings: &mut Vec<Finding>, home: &Path) {
    let path = settings::Settings::file_in(home);
    let contents = confined_parent(home, &path).and_then(|()| {
        let mut contents = Vec::new();
        open_regular(&path)?.read_to_end(&mut contents)?;
        Ok(contents)
    });
    let problem = match contents {
        Ok(bytes) => settings::managed::doctor_problem(&bytes).err(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some("Model Catalog can't read its settings file fusiform.jsonc. Correct it, or delete it to use the official catalog."),
    };
    if let Some(summary) = problem {
        findings.push(finding(
            "settings.invalid",
            Severity::Error,
            summary,
            path_evidence("settings_path", PathCategory::Config, &path),
        ));
    }
}

fn check_backup(findings: &mut Vec<Finding>, dir: &Path) {
    let path = dir.join(CATALOG_FILE_NAME);
    let readable = open_regular(&path)
        .and_then(|mut file| io::copy(&mut file, &mut io::sink()))
        .is_ok();
    if !readable {
        findings.push(finding(
            "backup.descriptor_missing", Severity::Warning,
            "Model Catalog's backup description file is missing or unreadable, so its data isn't backed up. Run `ck module restart fusiform` to write it again.",
            path_evidence("descriptor_path", PathCategory::Data, &path),
        ));
    }
}

fn check_legacy(findings: &mut Vec<Finding>, dir: &Path) -> io::Result<()> {
    let mut latest = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(is_legacy_archive_name) && entry.file_type()?.is_file() {
            let path = entry.path();
            if latest.as_ref().is_none_or(|current| &path > current) {
                latest = Some(path);
            }
        }
    }
    if let Some(path) = latest {
        findings.push(finding(
            "store.legacy_moved", Severity::Info,
            "An old Model Catalog database from before the online catalog was moved aside. You can delete it at the path shown once you no longer need it.",
            path_evidence("archive_path", PathCategory::Data, &path),
        ));
    }
    Ok(())
}

fn finding(id: &str, severity: Severity, summary: &str, evidence: Vec<Evidence>) -> Finding {
    Finding::new(
        FindingId::new(id).expect("fixed finding ID is valid"),
        severity,
        summary,
        evidence,
        Fix::none(false),
    )
    .expect("fixed summary and validated evidence are valid")
}

fn path_evidence(name: &str, category: PathCategory, path: &Path) -> Vec<Evidence> {
    path.to_str()
        .and_then(|path| {
            Evidence::new(
                name,
                EvidenceValue::Path {
                    category,
                    path: path.into(),
                },
            )
            .ok()
        })
        .into_iter()
        .collect()
}

fn store_missing(findings: &mut Vec<Finding>) {
    findings.push(finding(
        "store.missing",
        Severity::Info,
        "Model Catalog hasn't started on this computer yet, so there's no store to check.",
        vec![],
    ));
}

fn store_in_use(findings: &mut Vec<Finding>) {
    findings.push(finding(
        "store.in_use", Severity::Info,
        "Model Catalog's store is in use, so this check skipped it. Run `ck health fusiform` for its live state.",
        vec![],
    ));
}

fn has_sidecars(db: &Path) -> io::Result<bool> {
    // A rollback journal may also contain changes that immutable mode ignores.
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut path = db.as_os_str().to_os_string();
        path.push(suffix);
        match fs::symlink_metadata(path) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

fn header_version(db: &Path) -> io::Result<Option<u32>> {
    let mut header = [0; 64];
    match open_regular(db)?.read_exact(&mut header) {
        Ok(()) if header.starts_with(b"SQLite format 3\0") => {
            let version = i32::from_be_bytes(header[60..64].try_into().expect("four header bytes"));
            Ok(Some(u32::try_from(version).unwrap_or(0)))
        }
        Ok(()) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

fn check_store(findings: &mut Vec<Finding>, mode: Mode, db: &Path) -> Result<(), CheckError> {
    if has_sidecars(db).map_err(|_| CheckError)? {
        store_in_use(findings);
        return Ok(());
    }
    let header = match header_version(db) {
        Ok(version) => version,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            store_missing(findings);
            return Ok(());
        }
        Err(_) => return Err(CheckError),
    };

    let mut inspected = Vec::new();
    let result = inspect_sqlite(&mut inspected, mode, db, header);
    // A writer could have started while SQLite was opening or reading the
    // main file. Immutable mode still made no writes; discard that snapshot.
    if has_sidecars(db).map_err(|_| CheckError)? {
        store_in_use(findings);
        return Ok(());
    }
    match result {
        Ok(()) => (),
        Err(Error::SqliteFailure(error, _))
            if matches!(
                error.code,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
            ) =>
        {
            if mode == Mode::Full {
                store_corrupt(&mut inspected);
            }
        }
        Err(_) => return Err(CheckError),
    }
    findings.extend(inspected);
    Ok(())
}

fn inspect_sqlite(
    findings: &mut Vec<Finding>,
    mode: Mode,
    db: &Path,
    header: Option<u32>,
) -> rusqlite::Result<()> {
    let known = schema::MIGRATIONS
        .last()
        .expect("catalog migration chain")
        .version;
    let mut recorded = header.unwrap_or(0);
    if recorded > known {
        store_ahead(findings, recorded, known);
        if mode == Mode::Quick {
            return Ok(());
        }
    }

    let conn = open_immutable(db)?;
    if recorded <= known {
        // The SQLite header is checked above, but this store's migrator records
        // the catalog chain in a namespaced table and leaves user_version unset.
        if has_table(&conn, "cortexkit_schema_version")? {
            let catalog_version: u32 = conn.query_row(
                "SELECT COALESCE(MAX(version), 0) FROM cortexkit_schema_version WHERE namespace = ?1",
                [schema::NAMESPACE], |row| row.get(0),
            )?;
            recorded = recorded.max(catalog_version);
        }
        if recorded > known {
            store_ahead(findings, recorded, known);
        } else {
            check_release(findings, &conn)?;
        }
    }
    if mode == Mode::Full {
        let result: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        if result != "ok" || header.is_none() {
            store_corrupt(findings);
        }
    }
    Ok(())
}

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

fn open_immutable(path: &Path) -> rusqlite::Result<Connection> {
    let mut uri = String::from("file:");
    // Escape the filesystem path, not the URI parameters. A data-home directory
    // can contain characters SQLite would otherwise interpret as URI syntax.
    let path = path.to_str().ok_or(Error::InvalidPath(path.to_owned()))?;
    // SQLite URIs use `/` separators on every platform, and a Windows drive
    // path is written `file:/C:/...`; an escaped `\` makes the open fail.
    let path = uri_path(path);
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/:-_.".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.busy_timeout(Duration::ZERO)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(conn)
}

fn uri_path(path: &str) -> String {
    if !cfg!(windows) {
        return path.to_owned();
    }
    let path = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/");
    if path.as_bytes().get(1) == Some(&b':') {
        format!("/{path}")
    } else {
        path
    }
}

fn store_ahead(findings: &mut Vec<Finding>, recorded: u32, known: u32) {
    findings.push(finding(
        "store.ahead", Severity::Error,
        "Model Catalog's store was upgraded by a newer build, so this build won't start on it. Run `ck upgrade` to install the newest release.",
        vec![
            Evidence::new("store_version", EvidenceValue::Count(recorded.into())).expect("valid version"),
            Evidence::new("supported_version", EvidenceValue::Count(known.into())).expect("valid version"),
        ],
    ));
}

fn check_release(findings: &mut Vec<Finding>, conn: &Connection) -> rusqlite::Result<()> {
    let applied_at = if has_table(conn, "store_release")? {
        conn.query_row(
            "SELECT applied_at_ms FROM store_release ORDER BY release DESC LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    } else {
        None
    };
    match applied_at {
        None => findings.push(finding(
            "catalog.first_release_pending", Severity::Info,
            "Model Catalog hasn't applied its first signed release yet, so it answers starting up. Start it and give it about a minute to download the catalog.",
            vec![],
        )),
        Some(applied_at) if now_ms().saturating_sub(applied_at) > STALE_AFTER_MS => {
            let evidence = u64::try_from(applied_at).ok().and_then(|at| {
                Evidence::new("applied_at_ms", EvidenceValue::TimestampMs(at)).ok()
            });
            findings.push(finding(
                "catalog.stale", Severity::Warning,
                "Model Catalog hasn't applied a signed release in over 24 hours. Start it if it's stopped, and check this computer's access to the online catalog.",
                evidence.into_iter().collect(),
            ));
        }
        Some(_) => (),
    }
    Ok(())
}

fn store_corrupt(findings: &mut Vec<Finding>) {
    findings.push(finding(
        "store.corrupt", Severity::Error,
        "Model Catalog's store failed its integrity check. Stop it, move store.db aside and start it again to rebuild from the online catalog; local `ck models` grades are lost.",
        vec![],
    ));
}
