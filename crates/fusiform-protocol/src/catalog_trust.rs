//! On-disk and wire vocabulary for the trust period of the served catalog.

use std::path::{Path, PathBuf};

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
    /// The snapshot named by the key list at a retired signing key's last
    /// authorized release has not been checked yet. A previously verified
    /// catalog can remain usable while this is pending.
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

    #[test]
    fn catalog_trust_does_not_decode_unknown_format_or_state_or_bad_id() {
        let valid = serde_json::json!({
            "format":"cortexkit-catalog-trust/v1", "state":"verified",
            "id":"0123456789abcdef0123456789abcdef", "since_ms":0, "key_list_seq":0, "reason":"",
        });
        assert!(serde_json::from_value::<CatalogTrust>(valid.clone()).is_ok());
        for (field, invalid) in [
            ("format", "cortexkit-catalog-trust/v2"),
            ("state", "unknown"),
            ("id", "0123456789ABCDEF0123456789ABCDEF"),
        ] {
            let mut mutated = valid.clone();
            mutated[field] = invalid.into();
            assert!(
                serde_json::from_value::<CatalogTrust>(mutated).is_err(),
                "accepted invalid {field}"
            );
        }
    }
}
