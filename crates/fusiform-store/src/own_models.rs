use std::collections::BTreeMap;

use fusiform_core::Timestamp;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::{advance_catalog_version_in, CatalogError, CatalogStore};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnModelClaims {
    pub provider_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    pub wire_family: String,
    pub costs_nothing: bool,
    pub context: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    pub tool_call: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<OwnModelPrice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum OwnModelPrice {
    Maker,
    // Typed USD prices stored in nanodollars per million tokens.
    Typed {
        input: i64,
        output: i64,
        cached_input: Option<i64>,
        cache_write: Option<i64>,
        reasoning: Option<i64>,
    },
}

#[derive(Debug)]
pub struct OwnModelEra {
    pub provider: String,
    pub model: String,
    pub claims: OwnModelClaims,
    pub removed: bool,
    pub recorded_at_ms: i64,
}

pub enum OwnWriteOutcome {
    Provider(String),
    Unknown,
    Removed,
}

const CURRENT: &str = "SELECT provider_id,model_id,row_json,removed,recorded_at_ms FROM (
    SELECT *, ROW_NUMBER() OVER (PARTITION BY provider_id,model_id
        ORDER BY recorded_at_ms DESC,id DESC) AS position
    FROM own_model_era WHERE model_id IS NOT NULL AND (?1 IS NULL OR provider_id=?1)
        AND (?2 IS NULL OR model_id=?2) AND recorded_at_ms<=?3
) WHERE position=1 ORDER BY provider_id,model_id";

fn decode(row: &Row<'_>) -> rusqlite::Result<OwnModelEra> {
    Ok(OwnModelEra {
        provider: row.get(0)?,
        model: row.get(1)?,
        claims: serde_json::from_str(&row.get::<_, String>(2)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        removed: row.get(3)?,
        recorded_at_ms: row.get(4)?,
    })
}

#[cfg(feature = "test-support")]
thread_local! {
    static NEXT_OWN_ID: std::cell::Cell<Option<[u8; 8]>> = const { std::cell::Cell::new(None) };
}

/// Substitute one draw for a reproducible served reply on this thread.
#[cfg(feature = "test-support")]
pub fn plant_own_provider_id(bytes: [u8; 8]) {
    NEXT_OWN_ID.set(Some(bytes));
}

fn draw(conn: &Connection) -> rusqlite::Result<Vec<u8>> {
    #[cfg(feature = "test-support")]
    if let Some(bytes) = NEXT_OWN_ID.take() {
        return Ok(bytes.to_vec());
    }
    conn.query_row("SELECT randomblob(8)", [], |row| row.get(0))
}

fn mint(conn: &Connection) -> rusqlite::Result<String> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    loop {
        let bytes = draw(conn)?;
        let mut provider = String::from("own-");
        provider.extend(bytes.into_iter().map(|b| ALPHABET[b as usize % 36] as char));
        // Check the entire history, not just live providers: retired ids are spent.
        if !conn
            .prepare_cached("SELECT 1 FROM own_model_era WHERE provider_id=?1")?
            .exists([&provider])?
        {
            return Ok(provider);
        }
    }
}

fn rates(claims: Option<&OwnModelClaims>) -> (bool, Option<&OwnModelPrice>, Option<&str>) {
    let Some(claims) = claims else {
        return (false, None, None);
    };
    let maker = matches!(claims.price, Some(OwnModelPrice::Maker));
    (
        claims.costs_nothing,
        claims.price.as_ref(),
        if maker {
            claims.canonical_id.as_deref()
        } else {
            None
        },
    )
}

// A provider marker distinguishes an empty model set from a removed provider.
fn provider_at(
    conn: &Connection,
    provider: &str,
    at: i64,
) -> rusqlite::Result<Option<(bool, i64)>> {
    conn.prepare_cached(
        "SELECT removed,recorded_at_ms FROM own_model_era
        WHERE provider_id=?1 AND model_id IS NULL AND recorded_at_ms<=?2
        ORDER BY recorded_at_ms DESC,id DESC LIMIT 1",
    )?
    .query_row(params![provider, at], |row| Ok((row.get(0)?, row.get(1)?)))
    .optional()
}

fn target(conn: &Connection, provider: Option<&str>) -> rusqlite::Result<OwnWriteOutcome> {
    Ok(match provider {
        None => OwnWriteOutcome::Provider(mint(conn)?),
        Some(id) => match provider_at(conn, id, i64::MAX)? {
            None => OwnWriteOutcome::Unknown,
            Some((true, _)) => OwnWriteOutcome::Removed,
            Some(_) => OwnWriteOutcome::Provider(id.to_string()),
        },
    })
}

fn provider_for_request(conn: &Connection, request_id: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached(
        "SELECT provider_id FROM own_model_era WHERE request_id=?1
         ORDER BY recorded_at_ms,id LIMIT 1",
    )?
    .query_row([request_id], |row| row.get(0))
    .optional()
}

impl CatalogStore {
    pub fn own_provider_for_request(
        &self,
        request_id: &str,
    ) -> Result<Option<String>, CatalogError> {
        self.raw_conn(|conn| provider_for_request(conn, request_id))
    }

    pub fn own_provider_known_at(&self, provider: &str, at: i64) -> Result<bool, CatalogError> {
        self.raw_conn(|conn| provider_at(conn, provider, at).map(|p| p.is_some()))
    }

    pub fn own_models_at(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
        at_ms: i64,
    ) -> Result<Vec<OwnModelEra>, CatalogError> {
        self.raw_conn(|conn| {
            conn.prepare_cached(CURRENT)?
                .query_map(params![provider, model, at_ms], decode)?
                .collect()
        })
    }

    pub fn own_model_history(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<Vec<OwnModelEra>, CatalogError> {
        self.raw_conn(|conn| {
            conn.prepare_cached(
                "SELECT provider_id,model_id,row_json,removed,recorded_at_ms
                FROM own_model_era WHERE provider_id=?1 AND model_id=?2 ORDER BY recorded_at_ms,id",
            )?
            .query_map(params![provider, model], decode)?
            .collect()
        })
    }

    /// Preview or replace a provider's full model set. An empty set retires
    /// its live rows; None retires both the rows and the provider id. When
    /// creating a provider, its creation marker can remember a request id.
    pub fn replace_own_models(
        &self,
        provider: Option<&str>,
        request_id: Option<&str>,
        replacement: Option<&BTreeMap<String, OwnModelClaims>>,
        at: i64,
        dry_run: bool,
    ) -> Result<OwnWriteOutcome, CatalogError> {
        let remove = replacement.is_none();
        let request_id = request_id.filter(|_| provider.is_none() && !remove);
        if dry_run {
            return self.raw_conn(|conn| {
                if let Some(key) = request_id {
                    if let Some(id) = provider_for_request(conn, key)? {
                        return Ok(OwnWriteOutcome::Provider(id));
                    }
                }
                target(conn, provider)
            });
        }
        let empty = BTreeMap::new();
        let models = replacement.unwrap_or(&empty);
        let _publication = self.publishing_rates();
        let (outcome, advance) = self.inner.with_conn_fenced(|tx| {
            // Look up and remember the key in the same transaction so two
            // overlapping saves cannot both create a provider for it.
            if let Some(key) = request_id {
                if let Some(id) = provider_for_request(tx, key)? {
                    return Ok((OwnWriteOutcome::Provider(id), None));
                }
            }
            let outcome = target(tx, provider)?;
            let OwnWriteOutcome::Provider(id) = &outcome else { return Ok((outcome, None)) };
            let marker = provider_at(tx, id, i64::MAX)?;
            let latest: Vec<_> = tx.prepare_cached(CURRENT)?
                .query_map(params![id, Option::<String>::None, i64::MAX], decode)?
                .collect::<rusqlite::Result<_>>()?;
            // Do not put an edit behind an older save if the system clock moved.
            let at = latest.iter().map(|row| row.recorded_at_ms).chain(marker.map(|(_, at)| at)).max().unwrap_or(at).max(at);
            let active: BTreeMap<_, _> = latest.iter().filter(|row| !row.removed)
                .map(|row| (row.model.as_str(), &row.claims)).collect();
            let mut rows = Vec::new();
            let mut rates_changed = false;
            if marker.is_none_or(|(removed, _)| removed != remove) {
                rows.push((None, None, remove));
            }
            for (model, claims) in models {
                let old = active.get(model.as_str()).copied();
                if old != Some(claims) {
                    rates_changed |= rates(old) != rates(Some(claims));
                    rows.push((Some(model.as_str()), Some(claims), false));
                }
            }
            for (model, claims) in active {
                if !models.contains_key(model) {
                    rates_changed |= rates(Some(claims)) != rates(None);
                    rows.push((Some(model), Some(claims), true));
                }
            }
            if rows.is_empty() {
                return Ok((outcome, None));
            }
            for (model, claims, removed) in rows {
                let json = serde_json::to_string(&claims).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                let key = request_id.filter(|_| model.is_none());
                tx.execute("INSERT INTO own_model_era (provider_id,model_id,row_json,removed,recorded_at_ms,request_id)
                    VALUES (?1,?2,?3,?4,?5,?6)", params![id, model, json, removed, at, key])?;
            }
            let issued = advance_catalog_version_in(tx, None, Timestamp(at))?;
            Ok((outcome, Some((issued, rates_changed))))
        })?;
        if let Some((issued, rates_changed)) = advance {
            if rates_changed {
                self.record_rates_version(issued);
            }
            self.signal_catalog_changed(issued);
        }
        Ok(outcome)
    }
}
