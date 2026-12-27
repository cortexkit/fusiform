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
    store::{Store, READ_PRAGMAS},
    Evidence, EvidenceValue, Finding, FindingId, Fix, Mode, PathCategory, Severity,
};
use cortexkit_store_types::resolve_data_home;
use fusiform_store::{is_legacy_archive_name, schema, serve::NEWEST_SIGNED_CHANGE_SQL};
use rusqlite::{config::DbConfig, Connection, Error, ErrorCode, OpenFlags, OptionalExtension};

use crate::{
    enrollment::CATALOG_FILE_NAME, health::CLOCK_BEHIND_AFTER_MS, rates_checkpoint, route::now_ms,
    MODULE_ID,
};

// Model Catalog's own lines are cortexkit-log/v1 segments under logs/ in its
// data directory. Only the templates listed in this file may be published.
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
    if !data_home.is_absolute() {
        return Err(CheckError);
    }

    let mut findings = Vec::new();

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
                check_rates_checkpoint(&mut findings, dir);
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

pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    // Do not open a FIFO, device, directory or symlink as a data file.
    if !path.symlink_metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    File::open(path)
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

fn check_rates_checkpoint(findings: &mut Vec<Finding>, dir: &Path) {
    let path = dir.join(rates_checkpoint::FILE_NAME);
    match rates_checkpoint::check(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => findings.push(finding(
            "rates.checkpoint_unreadable",
            Severity::Warning,
            "Model Catalog cannot reuse its saved rates version on restart. The catalog is still usable, but readers may fetch rates again.",
            path_evidence("checkpoint_path", PathCategory::Data, &path),
        )),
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

pub(crate) fn has_sidecars(db: &Path) -> io::Result<bool> {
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

pub(crate) fn header_version(db: &Path) -> io::Result<Option<u32>> {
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
    let mut inspected = Vec::new();
    let result = match Store::new(db).read(|uri| inspect_sqlite(&mut inspected, mode, uri)) {
        Ok(Some(result)) => result,
        Ok(None) => {
            store_missing(findings);
            return Ok(());
        }
        Err(not_read) => {
            findings.push(not_read.finding());
            return Ok(());
        }
    };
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

fn inspect_sqlite(findings: &mut Vec<Finding>, mode: Mode, uri: &str) -> rusqlite::Result<()> {
    let known = schema::MIGRATIONS
        .last()
        .expect("catalog migration chain")
        .version;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(uri, flags)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.execute_batch(READ_PRAGMAS)?;
    let mut recorded = conn.pragma_query_value(None, "user_version", |row| {
        Ok(u32::try_from(row.get::<_, i32>(0)?).unwrap_or(0))
    })?;
    // The catalog's migrator records its version in a namespaced table, not user_version.
    if recorded <= known && has_table(&conn, "cortexkit_schema_version")? {
        let catalog_version: u32 = conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM cortexkit_schema_version WHERE namespace = ?1",
            [schema::NAMESPACE],
            |row| row.get(0),
        )?;
        recorded = recorded.max(catalog_version);
    }
    if recorded > known {
        store_ahead(findings, recorded, known);
    } else {
        check_release(findings, &conn)?;
    }
    if mode == Mode::Full {
        let result: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        let empty = conn
            .path()
            .is_some_and(|path| fs::metadata(path).is_ok_and(|m| m.len() == 0));
        if result != "ok" || empty {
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

pub(crate) fn open_immutable(path: &Path) -> rusqlite::Result<Connection> {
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
    if applied_at.is_some() {
        let signed: Option<i64> = conn.query_row(NEWEST_SIGNED_CHANGE_SQL, [], |row| row.get(0))?;
        let ahead = signed.filter(|at| at.saturating_sub(now_ms()) > CLOCK_BEHIND_AFTER_MS);
        if let Some(at) = ahead {
            let evidence = u64::try_from(at).ok().and_then(|at| {
                Evidence::new("newest_signed_change_ms", EvidenceValue::TimestampMs(at)).ok()
            });
            findings.push(finding(
                "catalog.clock_behind", Severity::Warning,
                "This computer's clock is more than an hour behind the newest signed release. Set the clock, or a price that starts later starts too late here.",
                evidence.into_iter().collect(),
            ));
        }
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
