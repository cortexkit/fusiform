use std::{
    fmt::Write as _,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use cortexkit_store::{acquire_store_lease, StorageBackend, StorageDescriptor};
use rusqlite::{config::DbConfig, Connection, OpenFlags, OptionalExtension};
use time::OffsetDateTime;

use crate::{
    schema,
    store_consumer::{cursor, populated_history_table},
};

/// Preserve a database from direct models.dev polling before opening the store for writing.
/// Never archive a database that the store cannot identify as its own history.
pub fn move_aside_legacy_store(
    descriptor: &StorageDescriptor,
    at_ms: i64,
) -> Result<Option<String>, Box<dyn std::error::Error + Send + Sync>> {
    let StorageBackend::Sqlite { path } = &descriptor.backend else {
        return Ok(None);
    };
    let path = Path::new(path);
    if path.file_name().and_then(|name| name.to_str()) != Some("store.db") || !exists(path)? {
        return Ok(None);
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let _lease = acquire_store_lease(descriptor)?;
    if !fs::symlink_metadata(path).is_ok_and(|entry| entry.is_file())
        || exists(&parent.join("removals"))?
        || !contains_legacy_history(path, descriptor)?
    {
        return Ok(None);
    }

    let utc = OffsetDateTime::from_unix_timestamp(at_ms.div_euclid(1000))?;
    let name = format!(
        "store.models-dev-{:04}{:02}{:02}T{:02}{:02}{:02}Z.db",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
    );
    // Move the main file last so a failed rename can put already-moved sidecars
    // back without having exposed an empty store.db pathname to another startup.
    let mut files = Vec::new();
    for suffix in ["-wal", "-shm", ""] {
        let from = parent.join(format!("store.db{suffix}"));
        let to = parent.join(format!("{name}{suffix}"));
        if exists(&to)? {
            return Err(format!(
                "cannot rename {} to {}: archive already exists",
                from.display(),
                to.display()
            )
            .into());
        }
        if suffix.is_empty() || exists(&from)? {
            files.push((from, to));
        }
    }
    for (index, (from, to)) in files.iter().enumerate() {
        if let Err(error) = fs::rename(from, to) {
            let mut detail = format!(
                "cannot rename {} to {}: {error}",
                from.display(),
                to.display()
            );
            for (original, moved) in files[..index].iter().rev() {
                if let Err(error) = fs::rename(moved, original) {
                    write!(
                        detail,
                        "; cannot restore {} to {}: {error}",
                        moved.display(),
                        original.display()
                    )?;
                }
            }
            return Err(detail.into());
        }
    }
    cortexkit_lease::sync_dir(parent).map_err(|error| {
        format!(
            "renamed database to {name}, but could not sync {}: {error}",
            parent.display()
        )
    })?;
    Ok(Some(name))
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn contains_legacy_history(path: &Path, descriptor: &StorageDescriptor) -> rusqlite::Result<bool> {
    let conn = Connection::open_with_flags(
        read_only_uri(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    // A read-only probe must see committed WAL frames without checkpointing
    // them or removing the sidecars when its last connection closes.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    if !table_exists(&conn, "cortexkit_owner")? || !table_exists(&conn, "cortexkit_schema_version")?
    {
        return Ok(false);
    }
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
        return Ok(false);
    }
    let version: Option<u32> = conn.query_row(
        "SELECT MAX(version) FROM cortexkit_schema_version WHERE namespace = ?1",
        [schema::NAMESPACE],
        |row| row.get(0),
    )?;
    let latest = schema::MIGRATIONS.last().expect("catalog schema").version;
    let Some(version) = version.filter(|version| *version <= latest) else {
        return Ok(false);
    };
    // The release cursor first appeared in schema v14; a missing cursor table
    // in a newer database is damage, not evidence of direct polling.
    if (version >= 14 || table_exists(&conn, "store_release")?) && cursor(&conn)?.is_some() {
        return Ok(false);
    }
    // Media grades recorded without a task kind cannot be migrated. Let the
    // normal open report that refusal instead of starting with a fresh store.
    if super::legacy_media_grade_count(&conn)? != 0 {
        return Ok(false);
    }
    Ok(populated_history_table(&conn, version < latest)?.is_some())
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
