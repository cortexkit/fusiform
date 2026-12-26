use std::{
    fmt::Write as _,
    fs,
    io::{self, ErrorKind, Write as _},
    path::{Path, PathBuf},
};

use cortexkit_store::{acquire_store_lease, StorageBackend, StorageDescriptor};
use rusqlite::{config::DbConfig, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    schema,
    store_consumer::{cursor, populated_history_table},
};

const PENDING: &str = "store.db.archive-pending";
const ARCHIVE_PREFIX: &str = "store.models-dev-";
const SIDECARS: [&str; 2] = ["-wal", "-shm"];
type ArchiveError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Deserialize, Serialize)]
pub struct LegacyStoreArchive {
    pub archive_name: String,
    pub catalog_version: i64,
}

impl LegacyStoreArchive {
    /// Called with the new store's writer lease held, after its version commits.
    pub fn complete(self, store: &crate::CatalogStore) -> Result<(), ArchiveError> {
        if store.catalog_version()? <= self.catalog_version {
            return Err(
                "the fresh store has not advanced past the archived catalog version".into(),
            );
        }
        let parent = store_parent(store.path());
        // Checkpoint only the fresh store. Closing raw database or WAL file
        // handles would drop SQLite's process-wide locks on those files.
        let busy: i64 = store.inner.with_conn(|conn| {
            conn.query_row("PRAGMA wal_checkpoint(FULL)", [], |row| row.get(0))
        })?;
        if busy != 0 {
            return Err("cannot complete archive while the fresh store checkpoint is busy".into());
        }
        cortexkit_lease::sync_dir(parent)?;
        fs::remove_file(parent.join(PENDING))?;
        cortexkit_lease::sync_dir(parent)?;
        Ok(())
    }
}

/// Preserve a database from direct models.dev polling before opening the store for writing.
/// Never archive a database that the store cannot identify as its own history.
pub fn move_aside_legacy_store(
    descriptor: &StorageDescriptor,
    at_ms: i64,
) -> Result<Option<LegacyStoreArchive>, ArchiveError> {
    let StorageBackend::Sqlite { path } = &descriptor.backend else {
        return Ok(None);
    };
    let path = Path::new(path);
    if path.file_name().and_then(|name| name.to_str()) != Some("store.db") {
        return Ok(None);
    }
    let parent = store_parent(path);
    let pending = parent.join(PENDING);
    if !exists(path)? && !exists(&pending)? {
        return Ok(None);
    }
    let _lease = acquire_store_lease(descriptor)?;
    let has_intent = exists(&pending)?;
    if has_intent {
        if !fs::symlink_metadata(&pending)?.is_file() {
            return Err(format!("{PENDING} is not a regular file").into());
        }
        let intent = serde_json::from_slice::<LegacyStoreArchive>(&fs::read(&pending)?)
            .ok()
            .filter(|intent| is_legacy_archive_name(&intent.archive_name));
        if let Some(intent) = intent {
            finish_renames(parent, &intent.archive_name)?;
            return Ok(Some(intent));
        }
        // Older builds wrote the intent under its final name, so a stop or a full
        // disk could leave a part of it. They renamed nothing before it was whole:
        // without an archive the old database is still in place, and the intent can
        // be written again. With one, nobody can say what was already renamed.
        if archive_begun(parent)? {
            return Err(unreadable_intent(&pending));
        }
    }
    // An intent that is still here is unreadable.
    let not_legacy = || {
        if has_intent {
            Err(unreadable_intent(&pending))
        } else {
            Ok(None)
        }
    };
    if !fs::symlink_metadata(path).is_ok_and(|entry| entry.is_file())
        || exists(&parent.join("removals"))?
    {
        return not_legacy();
    }
    let Some(catalog_version) = legacy_catalog_version(path, descriptor)? else {
        return not_legacy();
    };

    let utc = OffsetDateTime::from_unix_timestamp(at_ms.div_euclid(1000))?;
    let name = format!(
        "{ARCHIVE_PREFIX}{:04}{:02}{:02}T{:02}{:02}{:02}Z.db",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
    );
    if !is_legacy_archive_name(&name) {
        return Err("cannot format an archive name for the current UTC time".into());
    }
    for suffix in SIDECARS.into_iter().chain([""]) {
        let to = parent.join(format!("{name}{suffix}"));
        if exists(&to)? {
            return Err(rename_collision(
                &parent.join(format!("store.db{suffix}")),
                &to,
            ));
        }
    }
    let intent = LegacyStoreArchive {
        archive_name: name,
        catalog_version,
    };
    write_intent(&pending, &serde_json::to_vec(&intent)?)?;
    finish_renames(parent, &intent.archive_name)?;
    Ok(Some(intent))
}

/// Write the intent beside its final name first, so that a stop or a full disk
/// never leaves a part of it under the name that the next start reads.
fn write_intent(pending: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = pending.with_file_name(format!(".{PENDING}.tmp"));
    // A process that stopped here left its own behind.
    let _ = fs::remove_file(&temp);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        drop(file);
        cortexkit_lease::durable_replace(&temp, pending)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Whether the folder has an archive, or a sidecar that was renamed for one.
fn archive_begun(parent: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(parent)? {
        if entry?
            .file_name()
            .to_string_lossy()
            .starts_with(ARCHIVE_PREFIX)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn unreadable_intent(pending: &Path) -> ArchiveError {
    format!(
        "{} is unreadable, and the old database may already have been renamed. If a \
         {ARCHIVE_PREFIX}*.db-wal or {ARCHIVE_PREFIX}*.db-shm file has no .db file of the same \
         name, first rename it back to store.db-wal or store.db-shm. Then delete this file and \
         start again",
        pending.display()
    )
    .into()
}

fn store_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Recognize a moved-aside models.dev database, excluding its sidecar files.
pub fn is_legacy_archive_name(name: &str) -> bool {
    let Some(stamp) = name
        .strip_prefix(ARCHIVE_PREFIX)
        .and_then(|name| name.strip_suffix("Z.db"))
    else {
        return false;
    };
    stamp.len() == 15
        && stamp.bytes().enumerate().all(|(i, byte)| {
            if i == 8 {
                byte == b'T'
            } else {
                byte.is_ascii_digit()
            }
        })
}

fn finish_renames(parent: &Path, name: &str) -> Result<(), ArchiveError> {
    let archived = parent.join(name);
    // The main file is the commit point. A new store may already have opened
    // at the original path while the version floor was still pending.
    if !exists(&archived)? {
        let original = parent.join("store.db");
        if !fs::symlink_metadata(&original)?.is_file() {
            return Err("the database named by the archive intent is not a regular file".into());
        }
        for suffix in SIDECARS {
            let from = parent.join(format!("store.db{suffix}"));
            let to = parent.join(format!("{name}{suffix}"));
            if exists(&from)? {
                rename_to_archive(&from, &to)?;
            }
        }
        // Persist the sidecar renames before the main file can become the commit point.
        cortexkit_lease::sync_dir(parent)?;
        rename_to_archive(&original, &archived)?;
    }
    if !fs::symlink_metadata(&archived)?.is_file() {
        return Err(format!("archive {name} is not a regular file").into());
    }
    cortexkit_lease::sync_dir(parent)?;
    Ok(())
}

fn rename_collision(from: &Path, to: &Path) -> ArchiveError {
    format!(
        "cannot rename {} to {}: archive already exists",
        from.display(),
        to.display()
    )
    .into()
}

fn rename_to_archive(from: &Path, to: &Path) -> Result<(), ArchiveError> {
    if exists(to)? {
        return Err(rename_collision(from, to));
    }
    fs::rename(from, to).map_err(|error| {
        format!(
            "cannot rename {} to {}: {error}",
            from.display(),
            to.display()
        )
    })?;
    Ok(())
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn legacy_catalog_version(
    path: &Path,
    descriptor: &StorageDescriptor,
) -> rusqlite::Result<Option<i64>> {
    let conn = Connection::open_with_flags(
        read_only_uri(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    // A read-only probe must see committed WAL frames without checkpointing
    // them or removing the sidecars when its last connection closes.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    if !table_exists(&conn, "cortexkit_schema_version")? {
        return Ok(None);
    }
    let ownerless = !table_exists(&conn, "cortexkit_owner")?;
    if !ownerless {
        let owner = conn
            .query_row(
                "SELECT module_id, storage_namespace FROM cortexkit_owner WHERE id = 1",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if !owner.is_some_and(|(module, namespace)| {
            module == descriptor.module_id && namespace == descriptor.storage_namespace
        }) {
            return Ok(None);
        }
    }
    let (first, version): (Option<i64>, Option<i64>) = conn.query_row(
        "SELECT MIN(version), MAX(version) FROM cortexkit_schema_version WHERE namespace = ?1",
        [schema::NAMESPACE],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let latest = i64::from(schema::MIGRATIONS.last().expect("catalog schema").version);
    let Some(version) = version.filter(|version| (1..=latest).contains(version)) else {
        return Ok(None);
    };
    if ownerless
        && (first.is_none_or(|first| first < 1) || !has_predecessor_schema(&conn, version)?)
    {
        return Ok(None);
    }
    // The release cursor first appeared in schema v14; a missing cursor table
    // in a newer database is damage, not evidence of direct polling.
    if (version >= 14 || table_exists(&conn, "store_release")?) && cursor(&conn)?.is_some() {
        return Ok(None);
    }
    // Media grades recorded without a task kind cannot be migrated. Let the
    // normal open report that refusal instead of starting with a fresh store.
    if super::legacy_media_grade_count(&conn)? != 0 {
        return Ok(None);
    }
    if populated_history_table(&conn, version < latest)?.is_none() {
        return Ok(None);
    }
    conn.query_row(
        "SELECT version FROM catalog_version WHERE id = 1",
        [],
        |row| row.get(0),
    )
    .map(Some)
}

fn has_predecessor_schema(conn: &Connection, version: i64) -> rusqlite::Result<bool> {
    // Without an owner row, require the tables introduced through the claimed
    // migration. A migration number or a lone observation table is not enough.
    const TABLES_BY_MIGRATION: &[(i64, &[&str])] = &[
        (1, &["observation", "era", "catalog_version"]),
        (5, &["observation_artifact_event"]),
        (6, &["plan_price_era"]),
        (7, &["curated_model_era"]),
        (8, &["quality_grade_era"]),
        (9, &["fact_override_era"]),
        (11, &["model_mark_era"]),
        (12, &["cache_lifetime_era"]),
        (
            14,
            &[
                "effort_grade_era",
                "workload_effort_era",
                "override_grade_era",
                "override_effort_grade_era",
                "override_workload_effort_era",
                "override_mark_era",
                "store_release",
                "store_document_era",
            ],
        ),
    ];
    if version == 4 && !table_exists(conn, "observation_artifact")? {
        return Ok(false);
    }
    for &(_, tables) in TABLES_BY_MIGRATION
        .iter()
        .take_while(|(since, _)| *since <= version)
    {
        for table in tables {
            if !table_exists(conn, table)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub(super) fn table_exists(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
}

fn read_only_uri(path: &Path) -> PathBuf {
    let mut uri = String::from("file:");
    let path = path.to_string_lossy();
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/:-_.".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a String");
        }
    }
    uri.push_str("?mode=ro");
    uri.into()
}
