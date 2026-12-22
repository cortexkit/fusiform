//! A canonical digest of the stored rows that come from signed releases.
//!
//! The module keeps it outside the catalog folder. At the next start, the same
//! digest shows that nothing has changed the signed rows since they were last
//! proven, without replaying the signed history.

use rusqlite::{params, types::ValueRef, Connection};
use serde::{Deserialize, Serialize};

use crate::store_consumer::unsafe_local_row;
use crate::{CatalogError, CatalogStore};

/// Names how releases become stored rows. Raise it with every change that makes
/// the same releases produce other rows, columns or tables, so that a build
/// never compares its rows with a digest of the previous build's. A change to
/// what this file digests needs a new version for the same reason.
pub const STORAGE_VERSION: u32 = 1;

/// The last row id of the signed history base in each table that also holds
/// rows this computer adds. Up to that id every row is signed. After it, the
/// kind of a row tells the two apart: only a release records an ordinary era or
/// an observed change, and the base alone holds signed corrections and events.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignedRows {
    pub era: i64,
    pub observation: i64,
    pub observation_artifact_event: i64,
}

/// Which rows of a table count as signed.
#[derive(Clone, Copy)]
enum Signed {
    All,
    /// Rows of the history base.
    Base(fn(&SignedRows) -> i64),
    /// Rows after the base that meet the SQL condition.
    AfterBase(fn(&SignedRows) -> i64, &'static str),
}

struct Part {
    table: &'static str,
    /// Columns written by this computer's clock are named here and left out.
    local_columns: &'static [&'static str],
    signed: Signed,
}

const fn all(table: &'static str) -> Part {
    Part {
        table,
        local_columns: &[],
        signed: Signed::All,
    }
}

const PARTS: &[Part] = &[
    Part {
        table: "observation",
        local_columns: &[],
        signed: Signed::Base(|rows| rows.observation),
    },
    Part {
        table: "observation",
        local_columns: &[],
        signed: Signed::AfterBase(|rows| rows.observation, "outcome = 'changed'"),
    },
    Part {
        table: "era",
        local_columns: &[],
        signed: Signed::Base(|rows| rows.era),
    },
    Part {
        table: "era",
        local_columns: &[],
        signed: Signed::AfterBase(|rows| rows.era, "boundary_kind <> 'corrected'"),
    },
    Part {
        table: "observation_artifact_event",
        local_columns: &[],
        signed: Signed::Base(|rows| rows.observation_artifact_event),
    },
    all("quality_grade_era"),
    all("model_mark_era"),
    all("fact_override_era"),
    all("curated_model_era"),
    all("cache_lifetime_era"),
    all("plan_price_era"),
    all("effort_grade_era"),
    all("workload_effort_era"),
    all("store_document_era"),
    Part {
        table: "store_release",
        local_columns: &["applied_at_ms"],
        signed: Signed::All,
    },
];

/// Tables the digest leaves out, with the reason.
pub const NOT_SIGNED: &[(&str, &str)] = &[
    ("override_grade_era", "grades set on this computer"),
    ("override_mark_era", "retirements marked on this computer"),
    (
        "override_effort_grade_era",
        "effort grades set on this computer",
    ),
    (
        "override_workload_effort_era",
        "effort choices set on this computer",
    ),
    ("catalog_version", "counts this database's own changes"),
];

/// The tables the digest covers.
pub fn signed_tables() -> impl Iterator<Item = &'static str> {
    PARTS.iter().map(|part| part.table)
}

#[derive(Clone, Debug)]
struct Running {
    hasher: blake3::Hasher,
    last_id: i64,
}

/// The digest with its hashing state, so a committed update hashes only the
/// rows it added.
#[derive(Clone, Debug)]
pub struct SignedFingerprint {
    rows: SignedRows,
    schema: blake3::Hash,
    parts: Vec<Running>,
}

impl SignedFingerprint {
    pub fn rows(&self) -> SignedRows {
        self.rows
    }

    pub fn hex(&self) -> String {
        let mut digest = blake3::Hasher::new();
        digest.update(self.schema.as_bytes());
        for part in &self.parts {
            digest.update(part.hasher.finalize().as_bytes());
        }
        digest.finalize().to_hex().to_string()
    }

    fn new(conn: &Connection, rows: SignedRows) -> rusqlite::Result<Self> {
        let mut fingerprint = Self {
            rows,
            schema: schema_digest(conn)?,
            parts: PARTS
                .iter()
                .map(|part| Running {
                    hasher: blake3::Hasher::new(),
                    last_id: match part.signed {
                        Signed::AfterBase(end, _) => end(&rows),
                        Signed::All | Signed::Base(_) => i64::MIN,
                    },
                })
                .collect(),
        };
        fingerprint.add_new_rows(conn)?;
        Ok(fingerprint)
    }

    fn add_new_rows(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        for (part, running) in PARTS.iter().zip(&mut self.parts) {
            add_rows(conn, part, &self.rows, running)?;
        }
        Ok(())
    }
}

fn add_rows(
    conn: &Connection,
    part: &Part,
    signed: &SignedRows,
    running: &mut Running,
) -> rusqlite::Result<()> {
    let (end, filter) = match part.signed {
        Signed::All => (i64::MAX, "TRUE"),
        Signed::Base(end) => (end(signed), "TRUE"),
        Signed::AfterBase(_, filter) => (i64::MAX, filter),
    };
    let mut query = conn.prepare_cached(&format!(
        "SELECT rowid, * FROM {} WHERE rowid > ?1 AND rowid <= ?2 AND {filter} ORDER BY rowid",
        part.table
    ))?;
    let columns: Vec<_> = query
        .column_names()
        .enumerate()
        .skip(1)
        .filter(|(_, name)| !part.local_columns.contains(name))
        .map(|(index, _)| index)
        .collect();
    let mut rows = query.query(params![running.last_id, end])?;
    while let Some(row) = rows.next()? {
        running.last_id = row.get(0)?;
        for &column in &columns {
            add_value(&mut running.hasher, row.get_ref(column)?);
        }
    }
    Ok(())
}

/// Prefix each value with its type, and variable-length ones with their length,
/// so that no two different rows have the same encoding.
fn add_value(hasher: &mut blake3::Hasher, value: ValueRef<'_>) {
    let mut bytes = |tag: u8, bytes: &[u8]| {
        hasher.update(&[tag]);
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    match value {
        ValueRef::Null => bytes(0, &[]),
        ValueRef::Integer(value) => bytes(1, &value.to_le_bytes()),
        ValueRef::Real(value) => bytes(2, &value.to_bits().to_le_bytes()),
        ValueRef::Text(value) => bytes(3, value),
        ValueRef::Blob(value) => bytes(4, value),
    }
}

/// Covers the definitions too. A trigger, a view or a changed table definition
/// can alter what a read returns without touching a row.
fn schema_digest(conn: &Connection) -> rusqlite::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut query = conn.prepare(
        "SELECT type, name, tbl_name, sql FROM sqlite_schema \
         WHERE tbl_name NOT LIKE 'cortexkit\\_%' ESCAPE '\\' AND tbl_name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY type, name",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        for column in 0..4 {
            add_value(&mut hasher, row.get_ref(column)?);
        }
    }
    Ok(hasher.finalize())
}

/// What a commit of releases starts its digest from.
pub enum DigestFrom {
    /// Nothing reads the digest.
    Unused,
    /// The empty store that this commit fills.
    Empty,
    /// The digest of the rows already proven.
    Proven(Box<SignedFingerprint>),
}

impl DigestFrom {
    /// The last era row of the signed base, if the digest knows it.
    pub(crate) fn base_end(&self) -> Option<i64> {
        match self {
            Self::Proven(proven) => Some(proven.rows.era),
            Self::Unused | Self::Empty => None,
        }
    }

    /// Check inside the commit's transaction, before it writes, that the store
    /// still holds what was proven. A row that another program added since then
    /// must not be taken for a row of this commit. `None` when it does not.
    pub(crate) fn before_commit(
        self,
        conn: &Connection,
        rewrites_rows: bool,
    ) -> rusqlite::Result<Self> {
        let Self::Proven(proven) = self else {
            return Ok(self);
        };
        // A commit that only adds rows leaves the earlier ones to the check at
        // the next start. One that rewrites rows digests all of them again.
        let now = if rewrites_rows {
            SignedFingerprint::new(conn, proven.rows)?
        } else {
            let mut now = (*proven).clone();
            now.add_new_rows(conn)?;
            now
        };
        Ok(if now.hex() == proven.hex() {
            Self::Proven(proven)
        } else {
            Self::Unused
        })
    }

    /// Digest what the same transaction wrote.
    pub(crate) fn after_commit(
        self,
        conn: &Connection,
        base: Option<SignedRows>,
        rewrote_rows: bool,
    ) -> rusqlite::Result<Option<SignedFingerprint>> {
        Ok(match self {
            Self::Unused => None,
            Self::Empty => base
                .map(|base| SignedFingerprint::new(conn, base))
                .transpose()?,
            Self::Proven(proven) if rewrote_rows => {
                Some(SignedFingerprint::new(conn, proven.rows)?)
            }
            Self::Proven(mut proven) => {
                proven.add_new_rows(conn)?;
                Some(*proven)
            }
        })
    }
}

/// Digest the signed rows, or name a local row that is not harmless.
pub(crate) fn checked_fingerprint(
    conn: &Connection,
    rows: SignedRows,
    last_signed_observation: i64,
) -> rusqlite::Result<Result<SignedFingerprint, String>> {
    Ok(
        match unsafe_local_row(conn, rows.era, last_signed_observation)? {
            Some(reason) => Err(reason),
            None => Ok(SignedFingerprint::new(conn, rows)?),
        },
    )
}

impl CatalogStore {
    /// Digest the signed rows as `rows` delimits them. The inner error names a
    /// row that is neither signed nor of a harmless local kind.
    pub fn signed_fingerprint(
        &self,
        rows: SignedRows,
    ) -> Result<Result<SignedFingerprint, String>, CatalogError> {
        // An observed change that no release made is part of the digest, so it
        // needs no check of its own here.
        self.with_read_snapshot(|| self.raw_conn(|conn| checked_fingerprint(conn, rows, i64::MAX)))?
    }
}
