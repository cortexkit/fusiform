//! On-disk and wire vocabulary for the trust period of the served catalog.

use std::{
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// Path relative to the CortexKit data directory (not its run directory).
pub const CATALOG_TRUST_PATH: &str = "fusiform/catalog-trust.json";

/// Join the relative trust path to an already resolved CortexKit data directory.
/// A verbatim Windows path needs its components appended with native separators.
pub fn catalog_trust_path(data_dir: &Path) -> PathBuf {
    CATALOG_TRUST_PATH
        .split('/')
        .fold(data_dir.to_owned(), |path, part| path.join(part))
}

/// A checked format tag: an unknown version must not decode as v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogTrustFormat {
    #[serde(rename = "cortexkit-catalog-trust/v1")]
    V1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogTrustState {
    Verified,
    Withdrawn,
    FirstReleasePending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogTrust {
    pub format: CatalogTrustFormat,
    pub state: CatalogTrustState,
    /// Opaque, 32 lowercase hexadecimal digits. Compare for equality, not order.
    #[serde(deserialize_with = "decode_id")]
    pub id: String,
    pub since_ms: i64,
    pub key_list_seq: u64,
    pub reason: String,
}

/// Whether existing catalog data may be used for a new request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogUse {
    /// The data belongs to the current trust period (or the initial rollout).
    Current,
    /// Refresh the data before using it.
    Refresh,
    /// Use no catalog data; even an exact id match does not authorize use.
    Withdrawn,
}

impl CatalogTrust {
    /// Whether data read under `held_id` may still be used for a new request.
    /// There is no catalog data to use in `first_release_pending`, even if the
    /// id matches. A program using only its built-in tables checks only whether
    /// the state is `withdrawn`.
    pub fn permits(&self, held_id: Option<&str>) -> CatalogUse {
        if self.state == CatalogTrustState::Withdrawn {
            CatalogUse::Withdrawn
        } else if self.state == CatalogTrustState::Verified
            && (held_id == Some(self.id.as_str()) || (held_id.is_none() && self.since_ms == 0))
        {
            CatalogUse::Current
        } else {
            CatalogUse::Refresh
        }
    }
}

/// Read the trust file, retrying Windows sharing errors for about 100 ms.
/// Missing files return `NotFound`; invalid JSON, format, state, or id, or a file
/// over 64 KiB, returns `InvalidData`. Other I/O errors are returned unchanged.
///
/// This blocks on disk access, and on Windows also sleeps between retries. Call
/// it from async code on a thread that may block.
///
/// If the file is missing, ask `catalog.status`. A response without `trust`
/// comes from an older Model Catalog. If status cannot answer, refuse because
/// the check could not be made, not because trust was withdrawn.
pub fn read_catalog_trust(path: &Path) -> io::Result<CatalogTrust> {
    #[cfg(not(windows))]
    let bytes = read_limited(path)?;
    #[cfg(windows)]
    let bytes = {
        use std::{
            thread,
            time::{Duration, Instant},
        };

        let start = Instant::now();
        loop {
            match read_limited(path) {
                // Replacing a file can briefly return access denied or a
                // sharing violation. Syntax errors are not transient.
                Err(error)
                    if matches!(error.raw_os_error(), Some(5 | 32))
                        && start.elapsed() < Duration::from_millis(100) =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                result => break result?,
            }
        }
    };
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// The file is under 1 KiB. The limit keeps a damaged or foreign file from being
/// read into memory whole.
const MAX_FILE_BYTES: u64 = 64 * 1024;

fn read_limited(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "catalog trust file is larger than 64 KiB",
        ));
    }
    Ok(bytes)
}

fn decode_id<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<String, D::Error> {
    let id = String::deserialize(decoder)?;
    if id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(id)
    } else {
        Err(serde::de::Error::custom(
            "catalog trust id must be 32 lowercase hex digits",
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogTrustStatus {
    #[serde(flatten)]
    pub trust: CatalogTrust,
    /// The snapshot named in the key list at a closed signing key's last
    /// authorized release has not been checked yet. A retired key can keep
    /// the catalog verified while waiting; a compromised key cannot.
    pub proof_pending: bool,
}

/// Structured error detail for `catalog_withdrawn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogWithdrawnDetail {
    pub trust: CatalogTrust,
}

/// Body of `event.fusiform.catalog_trust.v1`. The event is a wake to reread the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogTrustEvent {
    pub state: CatalogTrustState,
    #[serde(deserialize_with = "decode_id")]
    pub id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_ID: &str = "123456789abcdef0123456789abcdef0";

    #[test]
    fn catalog_trust_permits_only_current_catalog_data() {
        use CatalogTrustState::{FirstReleasePending, Verified, Withdrawn};
        use CatalogUse::{Current, Refresh, Withdrawn as Refuse};

        for (state, since_ms, expected) in [
            (Withdrawn, 0, [Refuse, Refuse, Refuse]),
            (Withdrawn, 1, [Refuse, Refuse, Refuse]),
            (Verified, 0, [Current, Current, Refresh]),
            (Verified, 1, [Refresh, Current, Refresh]),
            (FirstReleasePending, 0, [Refresh, Refresh, Refresh]),
            (FirstReleasePending, 1, [Refresh, Refresh, Refresh]),
        ] {
            let trust = CatalogTrust {
                format: CatalogTrustFormat::V1,
                state,
                id: ID.into(),
                since_ms,
                key_list_seq: 0,
                reason: String::new(),
            };
            for (held_id, expected) in [None, Some(ID), Some(OTHER_ID)].into_iter().zip(expected) {
                assert_eq!(
                    trust.permits(held_id),
                    expected,
                    "{state:?}, {since_ms}, {held_id:?}"
                );
            }
        }
    }

    #[test]
    fn catalog_trust_reader_distinguishes_missing_invalid_and_other_io_errors() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fusiform-catalog-trust-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("catalog-trust.json");
        assert_eq!(
            read_catalog_trust(&file).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            read_catalog_trust(&dir).unwrap_err().kind(),
            fs::read(&dir).unwrap_err().kind()
        );
        let valid = serde_json::json!({
            "format":"cortexkit-catalog-trust/v1", "state":"verified",
            "id":ID, "since_ms":0, "key_list_seq":0, "reason":"",
        });
        fs::write(&file, valid.to_string()).unwrap();
        assert_eq!(read_catalog_trust(&file).unwrap().id, ID);
        // Trailing spaces are valid JSON, so only the size can refuse this file.
        let mut padded = valid.to_string().into_bytes();
        padded.resize(MAX_FILE_BYTES as usize, b' ');
        fs::write(&file, &padded).unwrap();
        assert_eq!(read_catalog_trust(&file).unwrap().id, ID);
        padded.push(b' ');
        fs::write(&file, &padded).unwrap();
        assert_eq!(
            read_catalog_trust(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(&file, b"{").unwrap();
        assert_eq!(
            read_catalog_trust(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        for (field, invalid) in [
            ("format", "cortexkit-catalog-trust/v2"),
            ("state", "unknown"),
            ("id", "0123456789ABCDEF0123456789ABCDEF"),
        ] {
            let mut mutated = valid.clone();
            mutated[field] = invalid.into();
            fs::write(&file, mutated.to_string()).unwrap();
            assert_eq!(
                read_catalog_trust(&file).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{field}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
