use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek, Write},
};

use fusiform_core::Timestamp;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::history_base::{self, Tables};
use crate::ingest::{plan_release_ingest, TouchedModels};
use crate::{
    advance_catalog_version_in, is_rate_relevant_fact, CatalogError, CatalogStore, ProvenRows,
    SignedFingerprint, SignedRows,
};

/// Dependency order matters: eras and artifact events refer to observations.
pub const STORE_HISTORY_TABLES: &[&str] = &[
    "observation",
    "era",
    "observation_artifact_event",
    "quality_grade_era",
    "model_mark_era",
    "fact_override_era",
    "curated_model_era",
    "cache_lifetime_era",
    "plan_price_era",
    "effort_grade_era",
    "workload_effort_era",
];

const DOCUMENT_TABLE: &str = "store_document_era";
const CURATION_TABLES: &[&str] = &[
    "quality_grade_era",
    "model_mark_era",
    "fact_override_era",
    "curated_model_era",
    "cache_lifetime_era",
    "plan_price_era",
    "effort_grade_era",
    "workload_effort_era",
    DOCUMENT_TABLE,
];
pub(crate) const LOCAL_TABLES: &[&str] = &[
    "override_grade_era",
    "override_mark_era",
    "override_effort_grade_era",
    "override_workload_effort_era",
    "own_model_era",
];

/// Corrections made on this computer may not change what the catalog says.
/// `era_base` is the last id of the signed base. An observed change that no
/// release made is part of the digest, so it needs no check of its own.
pub(crate) fn unsafe_local_row(
    conn: &Connection,
    era_base: i64,
) -> rusqlite::Result<Option<String>> {
    // A correction marks a window and repeats the claim in force. Readers take
    // the newest row's value, so one with any other value would replace a fact.
    let correction: Option<i64> = conn
        .query_row(
            "SELECT id FROM era c WHERE boundary_kind = 'corrected' AND id > ?1 \
             AND value_json IS NOT (SELECT value_json FROM era p WHERE p.source = c.source \
                 AND p.provider_id = c.provider_id AND p.model_id = c.model_id \
                 AND p.fact_key = c.fact_key AND p.boundary_kind <> 'corrected' \
                 AND p.boundary_at_ms < c.boundary_at_ms \
                 ORDER BY p.boundary_at_ms DESC LIMIT 1) \
             ORDER BY id LIMIT 1",
            [era_base],
            |row| row.get(0),
        )
        .optional()?;
    Ok(correction.map(|id| {
        format!("local correction (era row {id}) does not repeat the signed value in force")
    }))
}

/// The first instant from `at` on at which nothing is recorded for the fact, which is
/// named by source, provider, model and key. A fact has one row for each instant, so a
/// correction made on this computer moves on when a signed change needs its place.
pub(crate) fn free_instant(
    conn: &Connection,
    fact: [&rusqlite::types::Value; 4],
    mut at: i64,
) -> rusqlite::Result<i64> {
    let mut recorded = conn.prepare_cached(
        "SELECT 1 FROM era WHERE source = ?1 AND provider_id = ?2 AND model_id = ?3 \
         AND fact_key = ?4 AND boundary_at_ms = ?5",
    )?;
    while recorded.exists(params![fact[0], fact[1], fact[2], fact[3], at])? {
        at += 1;
    }
    Ok(at)
}

/// Tells corrections made on this computer from those in the signed base, which
/// must never change.
#[derive(Clone, Copy)]
struct LocalCorrections {
    /// The last row of the base, when it is known.
    after_id: i64,
    /// Otherwise, when the first release was stored here. This computer can only
    /// have written a correction later, and the base was signed before.
    since: i64,
    newest: i64,
}

impl LocalCorrections {
    fn find(conn: &Connection, base_end: Option<i64>) -> rusqlite::Result<Option<Self>> {
        let (after_id, since) = match base_end {
            Some(id) => (id, i64::MIN),
            None => (
                i64::MIN,
                first_release_applied_at(conn)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?,
            ),
        };
        let newest: Option<i64> = conn.query_row(
            "SELECT MAX(boundary_at_ms) FROM era \
             WHERE boundary_kind = 'corrected' AND id > ?1 AND boundary_at_ms >= ?2",
            [after_id, since],
            |row| row.get(0),
        )?;
        Ok(newest.map(|newest| Self {
            after_id,
            since,
            newest,
        }))
    }
}

pub(crate) fn first_release_applied_at(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT applied_at_ms FROM store_release ORDER BY release LIMIT 1",
        [],
        |row| row.get(0),
    )
    .optional()
}

pub type ImportedTables = BTreeMap<String, Vec<Map<String, Value>>>;

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct StoreRelease {
    pub release: u64,
    pub state_hash: String,
    pub curation_hash: String,
    pub applied_at_ms: i64,
}

#[derive(Deserialize, Serialize)]
pub struct ReleaseArrival {
    pub published_at_ms: i64,
    pub release: StoreRelease,
    pub rows: ImportedTables,
    pub upstream: Option<ReleaseObservation>,
}

#[derive(Deserialize, Serialize)]
pub struct CurationSkip {
    pub reader_revision: u32,
    pub report: Value,
}

#[derive(Clone)]
pub struct CurationSkipState {
    pub first_release: u64,
    pub reader_revision: u32,
    pub latest_report: Option<Value>,
}

#[derive(Clone)]
pub struct CurationRebuild {
    pub first_release: u64,
    pub cursor: StoreRelease,
}

#[derive(Deserialize, Serialize)]
struct SkipMarker {
    skip: CurationSkip,
    high_water: BTreeMap<String, i64>,
}

#[derive(Deserialize, Serialize)]
struct SpooledArrival<A> {
    arrival: A,
    skip: Option<CurationSkip>,
    /// The release this one follows, if the numbers between them are missing.
    /// Only a caller that verified the gap may set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_across_gap: Option<u64>,
}

fn spooled_arrivals(
    spool: impl Read,
) -> impl Iterator<Item = rusqlite::Result<SpooledArrival<ReleaseArrival>>> {
    serde_json::Deserializer::from_reader(spool)
        .into_iter::<SpooledArrival<ReleaseArrival>>()
        .map(|entry| entry.map_err(|err| invalid(format!("read replay spool: {err}"))))
}

#[derive(Deserialize, Serialize)]
pub struct ReleaseObservation {
    pub id: i64,
    pub at: Timestamp,
    pub prior_at: Timestamp,
    #[serde(with = "spooled_models")]
    pub models: TouchedModels,
}

impl ReleaseArrival {
    /// Append to an ephemeral replay spool, not to the published store format.
    pub fn spool(&self, writer: impl Write, skip: Option<CurationSkip>) -> std::io::Result<()> {
        self.spool_after(writer, skip, None)
    }

    /// The same for a release whose number does not follow the one before it.
    /// The caller has verified that this gap is permitted, and that
    /// `parent_across_gap` is the release before it. The store has no signing
    /// keys, so it refuses every other gap.
    pub fn spool_after(
        &self,
        mut writer: impl Write,
        skip: Option<CurationSkip>,
        parent_across_gap: Option<u64>,
    ) -> std::io::Result<()> {
        serde_json::to_writer(
            &mut writer,
            &SpooledArrival {
                arrival: self,
                skip,
                parent_across_gap,
            },
        )?;
        writer.write_all(b"\n")
    }
}

mod spooled_models {
    use super::TouchedModels;
    use crate::FactKey;
    use serde::{Deserialize, Deserializer, Serializer};

    // Model identity is a pair, which JSON cannot represent as an object key.
    type Entry = ((String, String), Option<Vec<(String, String)>>);

    pub(super) fn serialize<S: Serializer>(
        models: &TouchedModels,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(models.iter().map(|(model, facts)| {
            (
                model,
                facts.as_ref().map(|facts| {
                    facts
                        .iter()
                        .map(|(f, v)| (f.as_str(), v))
                        .collect::<Vec<_>>()
                }),
            )
        }))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<TouchedModels, D::Error> {
        Ok(Vec::<Entry>::deserialize(d)?
            .into_iter()
            .map(|(model, facts)| {
                (
                    model,
                    facts.map(|facts| {
                        facts
                            .into_iter()
                            .map(|(f, v)| (FactKey::from_stored(f), v))
                            .collect()
                    }),
                )
            })
            .collect())
    }
}

pub type PlanMetadata = (Option<String>, Option<String>, Option<String>);

pub(crate) fn invalid(reason: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
        Some(reason.into()),
    )
}

pub(super) fn require_empty_history(conn: &Connection) -> rusqlite::Result<()> {
    // A restore can bring in personal judgments before the first release.
    // They never supply any of the published history that must start empty.
    if let Some(table) = populated_history_table(conn, false)? {
        return Err(invalid(format!(
            "store mode needs a fresh data folder: {table} already contains rows"
        )));
    }
    Ok(())
}

pub(super) fn populated_history_table(
    conn: &Connection,
    older_schema: bool,
) -> rusqlite::Result<Option<&'static str>> {
    let mut first_populated = None;
    for table in STORE_HISTORY_TABLES.iter().chain([&DOCUMENT_TABLE]) {
        if older_schema && !super::legacy::table_exists(conn, table)? {
            continue;
        }
        let populated =
            conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table})"), [], |r| {
                r.get(0)
            })?;
        if populated {
            first_populated.get_or_insert(*table);
        }
    }
    Ok(first_populated)
}

pub(super) fn cursor(conn: &Connection) -> rusqlite::Result<Option<StoreRelease>> {
    conn.query_row(
        "SELECT release, state_hash, curation_hash, applied_at_ms FROM store_release ORDER BY release DESC LIMIT 1",
        [],
        release_row,
    ).optional()
}

fn release_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoreRelease> {
    let stored: i64 = row.get(0)?;
    let release =
        u64::try_from(stored).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, stored))?;
    Ok(StoreRelease {
        release,
        state_hash: row.get(1)?,
        curation_hash: row.get(2)?,
        applied_at_ms: row.get(3)?,
    })
}

fn read_skip_marker(
    conn: &Connection,
    newest: bool,
) -> rusqlite::Result<Option<(u64, String, SkipMarker)>> {
    let selection = if newest {
        "ORDER BY release DESC"
    } else {
        // A clear marker changes the diagnostic, not what needs to be replayed.
        "AND json_extract(curation_skips_json, '$.skip.report.count') > 0 ORDER BY release ASC"
    };
    conn.query_row(
        &format!(
            "SELECT release, curation_hash, curation_skips_json FROM store_release \
                  WHERE curation_skips_json IS NOT NULL {selection} LIMIT 1"
        ),
        [],
        |row| {
            let stored: i64 = row.get(0)?;
            let release = u64::try_from(stored)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, stored))?;
            let json: String = row.get(2)?;
            let marker = serde_json::from_str(&json).map_err(|error| {
                invalid(format!("release {release}: invalid skip marker: {error}"))
            })?;
            Ok((release, row.get(1)?, marker))
        },
    )
    .optional()
}

fn encode_skip_marker(conn: &Connection, skip: &CurationSkip) -> rusqlite::Result<String> {
    let high_water = CURATION_TABLES
        .iter()
        .map(|&table| {
            let id: i64 = conn.query_row(
                &format!("SELECT COALESCE(MAX(id), 0) FROM {table}"),
                [],
                |row| row.get(0),
            )?;
            Ok((table, id))
        })
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    serde_json::to_string(&json!({"skip": skip, "high_water": high_water}))
        .map_err(|error| invalid(format!("encode curation skip marker: {error}")))
}

fn history_read_error(error: serde_json::Error) -> CatalogError {
    CatalogError::Invariant(format!("history base: {error}"))
}

fn write_tables(
    writer: &mut RowWriter<'_>,
    tables: &ImportedTables,
    arrival: Option<&ReleaseArrival>,
) -> rusqlite::Result<()> {
    if let Some(name) = tables.keys().find(|name| {
        !STORE_HISTORY_TABLES.contains(&name.as_str())
            && !(arrival.is_some() && name.as_str() == DOCUMENT_TABLE)
    }) {
        return Err(invalid(format!(
            "unexpected catalog history table {name:?}"
        )));
    }
    for &table in STORE_HISTORY_TABLES.iter().chain([&DOCUMENT_TABLE]) {
        let Some(rows) = tables.get(table) else {
            continue;
        };
        let mut prior = 0;
        for row in rows {
            if arrival.is_none() {
                prior = row
                    .get("id")
                    .and_then(Value::as_i64)
                    .filter(|&id| id > prior)
                    .ok_or_else(|| {
                        invalid(format!(
                            "{table}: history ids must be positive and in insertion order"
                        ))
                    })?;
            }
            writer.write(table, row, arrival)?;
        }
    }
    Ok(())
}

fn write_upstream_eras(
    writer: &mut RowWriter<'_>,
    arrival: &ReleaseArrival,
) -> rusqlite::Result<bool> {
    let Some(observation) = &arrival.upstream else {
        return Ok(false);
    };
    // Compare with the history in this transaction, including the imported
    // base and any earlier releases in the batch. A model's last published
    // facts stay in force for the comparison if it returns after a withdrawal.
    let (present, absent): (Vec<_>, Vec<_>) = observation
        .models
        .iter()
        .partition(|(_, facts)| facts.is_some());
    let mut rates_changed = false;
    // Withdrawn models come last. The digest of the stored rows covers their order.
    for (identity, facts) in present.into_iter().chain(absent) {
        if writer.reserved_provider(&identity.0) {
            continue;
        }
        let plan = plan_release_ingest(
            writer.tx,
            identity,
            facts.as_ref(),
            observation.at,
            observation.id,
        )?;
        for era in plan.eras {
            let fact = era.fact_key.as_str();
            rates_changed |= is_rate_relevant_fact(fact);
            let row = json!({
                "source": era.source.as_str(), "provider_id": era.provider_id, "model_id": era.model_id,
                "fact_key": fact, "value_json": era.value_json, "boundary_at_ms": era.boundary_at.0,
                "boundary_kind": "observed", "observation_id": era.observation_id,
                "prior_observation_at_ms": observation.prior_at.0,
            });
            writer.write(
                "era",
                row.as_object().expect("era row is an object"),
                Some(arrival),
            )?;
        }
    }
    Ok(rates_changed)
}

type InsertRow<'a> = &'a dyn Fn(&str, &[&str], &[rusqlite::types::Value]) -> rusqlite::Result<()>;

struct RowWriter<'a> {
    tx: &'a Connection,
    insert: InsertRow<'a>,
    valid_columns: BTreeMap<&'static str, BTreeSet<String>>,
    reserved_providers: BTreeSet<String>,
}

impl<'a> RowWriter<'a> {
    fn new(tx: &'a Connection, insert: InsertRow<'a>) -> Self {
        Self {
            tx,
            insert,
            valid_columns: BTreeMap::new(),
            reserved_providers: BTreeSet::new(),
        }
    }

    fn reserved_provider(&mut self, provider: &str) -> bool {
        if !provider.starts_with("own-") {
            return false;
        }
        if self.reserved_providers.insert(provider.to_owned()) {
            tracing::warn!(
                provider,
                "dropped a published provider whose id is reserved for private models"
            );
        }
        true
    }

    fn write(
        &mut self,
        table: &'static str,
        row: &Map<String, Value>,
        arrival: Option<&ReleaseArrival>,
    ) -> rusqlite::Result<()> {
        use rusqlite::types::Value as Sql;
        // Published history stays verified as sent. Only its local catalog
        // projection drops providers reserved for private rows.
        if row
            .get("provider_id")
            .and_then(Value::as_str)
            .is_some_and(|id| self.reserved_provider(id))
        {
            return Ok(());
        }
        let valid = match self.valid_columns.entry(table) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let mut info = self.tx.prepare("SELECT name FROM pragma_table_info(?1)")?;
                let columns = info
                    .query_map([table], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()?;
                entry.insert(columns)
            }
        };
        if row.is_empty() || row.keys().any(|column| !valid.contains(column)) {
            return Err(invalid(format!("{table}: invalid history row columns")));
        }
        if arrival.is_some() && row.contains_key("id") && table != "observation" {
            return Err(invalid(format!(
                "{table}: release rows must not assign their own ids"
            )));
        }
        let columns: Vec<_> = row.keys().map(String::as_str).collect();
        let mut values =
            row.iter()
                .map(|(column, value)| match value {
                    Value::Null => Ok(Sql::Null),
                    Value::Bool(value) => Ok(Sql::Integer(i64::from(*value))),
                    Value::Number(value) => value.as_i64().map(Sql::Integer).ok_or_else(|| {
                        invalid(format!("{table}.{column}: expected a signed integer"))
                    }),
                    Value::String(value) => Ok(Sql::Text(value.clone())),
                    _ => Err(invalid(format!(
                        "{table}.{column}: expected a SQLite scalar"
                    ))),
                })
                .collect::<rusqlite::Result<Vec<_>>>()?;
        if let Some(arrival) =
            arrival.filter(|a| table == "plan_price_era" && a.release.release == 1)
        {
            if !resolve_plan_boundary(self.tx, &columns, &mut values, arrival)? {
                return Ok(());
            }
        }
        (self.insert)(table, &columns, &values)
    }
}

fn resolve_plan_boundary(
    conn: &Connection,
    columns: &[&str],
    values: &mut [rusqlite::types::Value],
    arrival: &ReleaseArrival,
) -> rusqlite::Result<bool> {
    use rusqlite::types::Value as Sql;
    let position = |name: &str| columns.iter().position(|&column| column == name);
    let field = |name| position(name).map_or(&Sql::Null, |i| &values[i]);
    // The first signed release can repeat a claim imported in the history base.
    // Never move a distinct vendor boundary to publication just because the
    // amount matches the price in force at publication.
    let previous = conn
        .query_row(
            "SELECT minor_units, exponent, currency, period, refusal_reason, quota_value_json, \
                    service_tiers_json, concurrency_json, name FROM plan_price_era \
             WHERE provider_id = ?1 AND tier = ?2 AND boundary_at_ms = ?3 \
             ORDER BY id DESC LIMIT 1",
            params![field("provider_id"), field("tier"), field("boundary_at_ms")],
            |row| {
                (0..9)
                    .map(|i| row.get::<_, Sql>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            },
        )
        .optional()?;
    let Some(previous) = previous else {
        return Ok(true);
    };
    let claim = [
        "minor_units",
        "exponent",
        "currency",
        "period",
        "refusal_reason",
    ];
    if claim.into_iter().map(field).eq(previous[..5].iter()) {
        let metadata = [
            "quota_value_json",
            "service_tiers_json",
            "concurrency_json",
            "name",
        ];
        if metadata.into_iter().map(field).eq(previous[5..].iter()) {
            return Ok(false);
        }
        let boundary = field("boundary_at_ms");
        let provider = field("provider_id");
        let tier = field("tier");
        let has_later_boundary = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM plan_price_era \
             WHERE provider_id = ?1 AND tier = ?2 AND boundary_at_ms > ?3)",
            params![provider, tier, boundary],
            |r| r.get::<_, bool>(0),
        )? || arrival.rows["plan_price_era"].iter().any(|row| {
            matches!((provider, tier, boundary), (Sql::Text(p), Sql::Text(t), Sql::Integer(at))
                if row["provider_id"].as_str() == Some(p)
                    && row["tier"].as_str() == Some(t)
                    && row["boundary_at_ms"].as_i64().is_some_and(|later| later > *at))
        });
        // The price is unchanged. Only the new metadata becomes eligible at publication.
        if !has_later_boundary {
            let index = position("boundary_at_ms")
                .ok_or_else(|| invalid("plan-price row needs a boundary"))?;
            values[index] = Sql::Integer(arrival.published_at_ms);
        }
    }
    Ok(true)
}

impl CatalogStore {
    pub fn latest_store_release(&self) -> Result<Option<StoreRelease>, CatalogError> {
        self.raw_conn(cursor)
    }

    /// Whether the history is there from its beginning, which is release 1. A new
    /// computer first gets the newest snapshot and what follows it, so its store
    /// starts at a later release until the history replaces that content. A store
    /// without releases misses nothing.
    pub fn has_complete_history(&self) -> Result<bool, CatalogError> {
        self.raw_conn(|conn| {
            conn.prepare_cached("SELECT COALESCE(MIN(release), 1) = 1 FROM store_release")?
                .query_row([], |row| row.get(0))
        })
    }

    pub fn curation_skip_state(&self) -> Result<Option<CurationSkipState>, CatalogError> {
        self.raw_conn(|conn| {
            let Some((first_release, first_hash, first)) = read_skip_marker(conn, false)? else {
                return Ok(None);
            };
            let reader_revision = first.skip.reader_revision;
            let (_, latest_hash, latest) =
                read_skip_marker(conn, true)?.unwrap_or((first_release, first_hash, first));
            // Older consumers left positive markers behind on clean curation
            // replacements. Keep their checkpoints, not their diagnostics.
            let latest_report = if cursor(conn)?.is_some_and(|row| row.curation_hash == latest_hash)
                && latest.skip.report["count"].as_u64() != Some(0)
            {
                Some(latest.skip.report)
            } else {
                None
            };
            Ok(Some(CurationSkipState {
                first_release,
                reader_revision,
                latest_report,
            }))
        })
    }

    pub fn latest_observation_id(&self) -> Result<i64, CatalogError> {
        self.raw_conn(|conn| {
            conn.query_row("SELECT COALESCE(MAX(id),0) FROM observation", [], |r| {
                r.get(0)
            })
        })
    }

    /// Watermarks for the shared inputs to catalog page packing. These tables
    /// append, except during reader upgrades that replay published curation.
    pub fn page_curation_watermarks(&self) -> Result<(i64, Vec<i64>), CatalogError> {
        let watermarks = self.raw_conn(|conn| {
            CURATION_TABLES
                .iter()
                .chain(LOCAL_TABLES)
                .map(|table| {
                    conn.prepare_cached(&format!("SELECT COALESCE(MAX(id), 0) FROM {table}"))?
                        .query_row([], |row| row.get(0))
                })
                .collect::<rusqlite::Result<_>>()
        })?;
        Ok((
            self.curation_replay_version
                .load(std::sync::atomic::Ordering::Acquire),
            watermarks,
        ))
    }

    /// Restore the base and release chain together, or append releases to the
    /// already verified cursor. Nothing from a rejected batch becomes visible.
    pub fn apply_store_releases(
        &self,
        base: Option<&ImportedTables>,
        arrivals: &[ReleaseArrival],
    ) -> Result<(), CatalogError> {
        self.apply_releases(
            base.map(|base| move |writer: &mut RowWriter<'_>| write_tables(writer, base, None)),
            arrivals.iter().map(|arrival| {
                Ok(SpooledArrival {
                    arrival,
                    skip: None,
                    parent_across_gap: None,
                })
            }),
            None,
            None,
            None,
            None,
        )
        .map(drop)
    }

    /// Read only the observation watermark needed to translate later releases.
    /// The caller rewinds the same verified base before applying it.
    pub fn history_observation_watermark(input: impl Read) -> Result<i64, CatalogError> {
        let mut watermark = 0;
        history_base::read(input, Tables::Observations, |_, row| {
            watermark = row["id"].as_i64().expect("validated observation id");
            Ok(())
        })
        .map_err(history_read_error)?;
        Ok(watermark)
    }

    /// Stream an already verified v1 history base into the release transaction.
    pub fn apply_streamed_store_releases(
        &self,
        input: impl Read + Seek,
        arrivals: &[ReleaseArrival],
    ) -> Result<(), CatalogError> {
        self.apply_releases(
            Some(|writer: &mut RowWriter<'_>| write_streamed_base(input, writer)),
            arrivals.iter().map(|arrival| {
                Ok(SpooledArrival {
                    arrival,
                    skip: None,
                    parent_across_gap: None,
                })
            }),
            None,
            None,
            None,
            None,
        )
        .map(drop)
    }

    /// Apply a verified spool one arrival at a time. Any read/decode error or
    /// a spool that ends before the verified head rolls back the entire batch.
    /// If this fills an empty store, returns where the signed base ends.
    pub fn apply_spooled_store_releases(
        &self,
        base: Option<impl Read + Seek>,
        spool: impl Read,
        head_release: u64,
        rebuild: Option<CurationRebuild>,
    ) -> Result<Option<SignedRows>, CatalogError> {
        let (base, _) = self.apply_releases(
            base.map(|input| move |writer: &mut RowWriter<'_>| write_streamed_base(input, writer)),
            spooled_arrivals(spool),
            Some(head_release),
            None,
            rebuild,
            None,
        )?;
        Ok(base)
    }

    /// Build a scratch store through `at`, inspect what it would answer there,
    /// then finish applying the already verified spool through `head`.
    pub fn inspect_spooled_store_releases<T>(
        &self,
        base: impl Read + Seek,
        spool: impl Read,
        (arrivals_through_at, at, head): (usize, u64, u64),
        inspect: impl FnOnce() -> Result<T, CatalogError>,
    ) -> Result<(SignedRows, T), CatalogError> {
        let mut arrivals = spooled_arrivals(spool);
        let (base, _) = self.apply_releases(
            Some(move |writer: &mut RowWriter<'_>| write_streamed_base(base, writer)),
            arrivals.by_ref().take(arrivals_through_at),
            Some(at),
            None,
            None,
            None,
        )?;
        let answer = inspect()?;
        if at != head {
            self.apply_releases(
                None::<fn(&mut RowWriter<'_>) -> rusqlite::Result<()>>,
                arrivals,
                Some(head),
                None,
                None,
                None,
            )?;
        }
        Ok((
            base.ok_or_else(|| CatalogError::Invariant("the history base is missing".into()))?,
            answer,
        ))
    }

    /// Fill an empty store with the state of a verified snapshot, which is the first
    /// arrival in the spool, and the releases after it. The store has no history
    /// then. It needs one more installation, which [`Self::replace_with`] puts in
    /// the place of these rows.
    pub fn apply_current_catalog(
        &self,
        spool: impl Read,
        snapshot: u64,
        head_release: u64,
    ) -> Result<SignedRows, CatalogError> {
        // A store that contains release 1 counts as complete.
        if snapshot <= 1 {
            return Err(CatalogError::Invariant(
                "a snapshot at release 1 can't stand for a history".into(),
            ));
        }
        let (rows, _) = self.apply_releases(
            Some(|_: &mut RowWriter<'_>| Ok(())),
            spooled_arrivals(spool),
            Some(head_release),
            Some(snapshot),
            None,
            None,
        )?;
        Ok(rows.expect("an empty store was filled"))
    }

    /// Append verified releases to rows whose digest is known, and return the
    /// digest of all of them. Nothing is stored if the rows are not the proven ones
    /// any more, or if the caller does not confirm the new digest.
    pub fn append_to_proven_releases(
        &self,
        spool: impl Read,
        head_release: u64,
        proven: ProvenRows<'_>,
    ) -> Result<SignedFingerprint, CatalogError> {
        let (_, digest) = self.apply_releases(
            None::<fn(&mut RowWriter<'_>) -> rusqlite::Result<()>>,
            spooled_arrivals(spool),
            Some(head_release),
            None,
            None,
            Some(proven),
        )?;
        Ok(digest.expect("proven rows have a digest"))
    }

    /// Load curation fixtures into a store without a release cursor.
    #[cfg(feature = "test-support")]
    pub fn append_snapshot_documents(&self, tables: &ImportedTables) -> Result<(), CatalogError> {
        Ok(self.inner.with_conn_fenced(|tx| {
            let insert = |table: &str, columns: &[&str], values: &[rusqlite::types::Value]| {
                // The row writer validates table and column names; row values
                // are passed as SQL parameters, never interpolated.
                let sql = format!(
                    "INSERT INTO {table} ({}) VALUES ({})",
                    columns.join(","),
                    vec!["?"; columns.len()].join(",")
                );
                tx.prepare_cached(&sql)?
                    .execute(params_from_iter(values.iter()))?;
                Ok(())
            };
            let mut writer = RowWriter::new(tx, &insert);
            if cursor(tx)?.is_some() {
                return Err(invalid(
                    "cannot load built-in documents over a signed release",
                ));
            }
            for (table, rows) in tables {
                let table = match table.as_str() {
                    DOCUMENT_TABLE => DOCUMENT_TABLE,
                    "plan_price_era" => "plan_price_era",
                    _ => return Err(invalid(format!("unexpected snapshot table {table:?}"))),
                };
                for row in rows {
                    writer.write(table, row, None)?;
                }
            }
            Ok(())
        })?)
    }

    fn apply_releases(
        &self,
        write_base: Option<impl FnOnce(&mut RowWriter<'_>) -> rusqlite::Result<()>>,
        arrivals: impl IntoIterator<
            Item = rusqlite::Result<SpooledArrival<impl Borrow<ReleaseArrival>>>,
        >,
        head_release: Option<u64>,
        snapshot: Option<u64>,
        rebuild: Option<CurationRebuild>,
        mut proven: Option<ProvenRows<'_>>,
    ) -> Result<(Option<SignedRows>, Option<SignedFingerprint>), CatalogError> {
        let _publishing = self.publishing_rates();
        let (catalog_version, rates_version, imported, digest) = self.inner.with_conn_fenced(|tx| {
            // Local corrections, once the base is in place. None before that:
            // corrections inside the base are signed history.
            let local_corrections = std::cell::Cell::new(None::<LocalCorrections>);
            let insert = |table: &str, columns: &[&str], values: &[rusqlite::types::Value]| {
                let value = |name: &str| {
                    let index = columns.iter().position(|&column| column == name);
                    index.map_or(&rusqlite::types::Value::Null, |index| &values[index])
                };
                let boundary = value("boundary_at_ms");
                // This change was observed before a correction was written here, or in
                // the same millisecond, but arrived after it.
                let late = match boundary {
                    rusqlite::types::Value::Integer(at) if table == "era" => local_corrections
                        .get()
                        .filter(|local| *at <= local.newest)
                        .map(|local| (local, *at)),
                    _ => None,
                };
                if let Some((mut local, at)) = late {
                    let fact = ["source", "provider_id", "model_id", "fact_key"].map(value);
                    let free = free_instant(tx, fact, at)?;
                    if free > at {
                        tx.prepare_cached(
                            "UPDATE era SET boundary_at_ms = ?1 WHERE boundary_kind = 'corrected' \
                             AND source = ?2 AND provider_id = ?3 AND model_id = ?4 AND fact_key = ?5 \
                             AND boundary_at_ms = ?6 AND id > ?7 AND boundary_at_ms >= ?8",
                        )?
                        .execute(params![
                            free, fact[0], fact[1], fact[2], fact[3], at, local.after_id, local.since
                        ])?;
                        // The next change of this batch can need that place too.
                        local.newest = local.newest.max(free);
                        local_corrections.set(Some(local));
                    }
                }
                // The row writer validates table and column names; row values
                // are passed as SQL parameters, never interpolated.
                let sql = format!(
                    "INSERT INTO {table} ({}) VALUES ({})",
                    columns.join(","),
                    vec!["?"; columns.len()].join(",")
                );
                tx.prepare_cached(&sql)?.execute(params_from_iter(values.iter()))?;
                if let Some((local, _)) = late {
                    // The correction must repeat the new claim, or its old one would
                    // hide the signed change.
                    tx.prepare_cached(
                        "UPDATE era SET value_json = ?1 WHERE boundary_kind = 'corrected' \
                         AND source = ?2 AND provider_id = ?3 AND model_id = ?4 AND fact_key = ?5 \
                         AND boundary_at_ms > ?6 AND id > ?7 AND boundary_at_ms >= ?8 AND NOT EXISTS (SELECT 1 FROM era later \
                             WHERE later.source = era.source AND later.provider_id = era.provider_id \
                             AND later.model_id = era.model_id AND later.fact_key = era.fact_key \
                             AND later.boundary_kind <> 'corrected' AND later.boundary_at_ms > ?6 \
                             AND later.boundary_at_ms < era.boundary_at_ms)",
                    )?
                    .execute(params![
                        value("value_json"), value("source"), value("provider_id"),
                        value("model_id"), value("fact_key"), boundary, local.after_id, local.since
                    ])?;
                }
                Ok(())
            };
            let mut writer = RowWriter::new(tx, &insert);
            let current = cursor(tx)?;
            if let Some(proven) = &proven {
                proven.check_unchanged(tx)?;
            }
            let proven_base_end = proven.as_ref().map(|proven| proven.rows().era);
            let mut imported = None;
            let mut arrivals = arrivals.into_iter().peekable();
            if current.is_none() != write_base.is_some() || arrivals.peek().is_none() {
                return Err(invalid("store bootstrap needs a base and releases; incremental apply needs an existing cursor"));
            }
            if let Some(write_base) = write_base {
                require_empty_history(tx)?;
                write_base(&mut writer)?;
                let last = |table: &str| {
                    tx.query_row(&format!("SELECT COALESCE(MAX(id), 0) FROM {table}"), [], |row| row.get(0))
                };
                imported = Some(SignedRows {
                    era: last("era")?,
                    observation: last("observation")?,
                    observation_artifact_event: last("observation_artifact_event")?,
                });
            }
            let base_end = imported.map(|base| base.era).or(proven_base_end);
            local_corrections.set(LocalCorrections::find(tx, base_end)?);
            let applied = current.as_ref().map_or(0, |r| r.release);
            // A snapshot holds everything before it, so it follows no stored release.
            let mut previous = snapshot.map_or(applied, |first| first - 1);
            let mut previous_curation = current.as_ref().map(|r| r.curation_hash.clone());
            let replaying = rebuild.is_some();
            if let Some(rebuild) = rebuild {
                if current.as_ref() != Some(&rebuild.cursor) {
                    return Err(invalid("store cursor changed during curation replay"));
                }
                let Some((first, _, marker)) = read_skip_marker(tx, false)? else {
                    return Err(invalid("curation replay no longer has a skip marker"));
                };
                if first != rebuild.first_release {
                    return Err(invalid("curation replay watermark changed"));
                }
                // Only an upgrade replay deletes curation-derived eras, and
                // only the rows with IDs above each table's recorded high-water
                // mark. Vendor dates can precede the release that added a row.
                for &table in CURATION_TABLES {
                    let id = marker.high_water.get(table).filter(|&&id| id >= 0)
                        .ok_or_else(|| invalid(format!("curation replay has no valid high-water ID for {table}")))?;
                    tx.execute(&format!("DELETE FROM {table} WHERE id > ?1"), [id])?;
                }
                // The release before it, which need not be the number before it.
                let stored = i64::try_from(first)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                let before: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(release), 0) FROM store_release WHERE release < ?1",
                    [stored],
                    |row| row.get(0),
                )?;
                previous = before.unsigned_abs();
            }
            let mut catalog_version = None;
            let mut rates_version = None;
            for entry in arrivals {
                let SpooledArrival { arrival, skip, parent_across_gap } = entry?;
                let arrival = arrival.borrow();
                let release = &arrival.release;
                let follows = match parent_across_gap {
                    Some(parent) => parent == previous && parent > 0 && parent < release.release,
                    None => previous.checked_add(1) == Some(release.release),
                };
                if !follows {
                    return Err(invalid(format!("release {} does not follow {previous}", release.release)));
                }
                let stored_release = i64::try_from(release.release)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                let marker = skip.as_ref().map(|skip| encode_skip_marker(tx, skip)).transpose()?;
                let replacing = release.release <= applied;
                let upstream_rates_changed = if replacing {
                    if arrival.upstream.is_some() || !arrival.rows.keys().all(|table| CURATION_TABLES.contains(&table.as_str())) {
                        return Err(invalid("curation replay cannot rewrite upstream history"));
                    }
                    let matched = tx.execute("UPDATE store_release SET curation_skips_json = ?1 \
                        WHERE release = ?2 AND state_hash = ?3 AND curation_hash = ?4",
                        params![marker, stored_release, release.state_hash, release.curation_hash])?;
                    if matched != 1 {
                        return Err(invalid(format!("curation replay does not match applied release {stored_release}")));
                    }
                    write_tables(&mut writer, &arrival.rows, Some(arrival))?;
                    false
                } else {
                    write_tables(&mut writer, &arrival.rows, Some(arrival))?;
                    let upstream_rates_changed = write_upstream_eras(&mut writer, arrival)?;
                    tx.execute("INSERT INTO store_release (release, state_hash, curation_hash, applied_at_ms, curation_skips_json) \
                        VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![stored_release, release.state_hash, release.curation_hash, release.applied_at_ms, marker])?;
                    upstream_rates_changed
                };
                if release.release >= applied {
                    let issued = advance_catalog_version_in(tx, None, Timestamp(release.applied_at_ms))?;
                    catalog_version = Some(issued);
                    // Release one installs the base and has no prior curation hash.
                    if replacing || previous_curation.as_deref() != Some(release.curation_hash.as_str())
                        || upstream_rates_changed
                        || arrival.rows.get("era").into_iter().flatten().any(|row| {
                            row.get("fact_key").and_then(Value::as_str).is_some_and(is_rate_relevant_fact)
                        })
                    {
                        rates_version = Some(issued);
                    }
                }
                previous = release.release;
                previous_curation = Some(release.curation_hash.clone());
            }
            if head_release.is_some_and(|head| head != previous) {
                return Err(invalid("replay spool did not end at the verified head"));
            }
            if replaying {
                let version = tx.query_row("SELECT version FROM catalog_version WHERE id = 1", [], |row| row.get(0))?;
                // A replay can replace a row without changing its table's
                // largest ID. Publish the barrier before commit so a reader
                // of the new version cannot miss it. Older read snapshots
                // may still finish, but their measurements cannot cross it.
                self.curation_replay_version.fetch_max(version, std::sync::atomic::Ordering::Release);
            }
            let digest = proven.take().map(|proven| proven.confirm(tx)).transpose()?;
            Ok((catalog_version, rates_version, imported, digest))
        })?;
        if let Some(issued) = rates_version {
            self.record_rates_version(issued);
        }
        if let Some(issued) = catalog_version {
            self.signal_catalog_changed(issued);
        }
        Ok((imported, digest))
    }

    pub fn store_document_at(
        &self,
        document: &str,
        at: i64,
    ) -> Result<Option<String>, CatalogError> {
        Ok(self
            .store_document_record_at(document, at)?
            .map(|(doc, _)| doc))
    }

    pub fn store_document_record_at(
        &self,
        document: &str,
        at: i64,
    ) -> Result<Option<(String, i64)>, CatalogError> {
        #[cfg(feature = "test-support")]
        crate::test_support::count_read("store_document_era");
        self.raw_conn(|conn| {
            Ok(conn.query_row(
                "SELECT document_json, recorded_at_ms FROM store_document_era WHERE document = ?1 AND recorded_at_ms <= ?2 \
                 ORDER BY recorded_at_ms DESC, id DESC LIMIT 1",
                params![document, at],
                |row| {
                    let doc: Option<String> = row.get(0)?;
                    let at = row.get(1)?;
                    Ok(doc.map(|doc| (doc, at)))
                },
            ).optional()?.flatten())
        })
    }

    pub fn store_documents_at(
        &self,
        at: Option<i64>,
    ) -> Result<BTreeMap<String, String>, CatalogError> {
        #[cfg(feature = "test-support")]
        crate::test_support::count_read("store_document_era");
        self.raw_conn(|conn| {
            let mut sql = conn.prepare("SELECT document, document_json FROM store_document_era d WHERE document_json IS NOT NULL AND id = (
                SELECT last.id FROM store_document_era last WHERE last.document = d.document AND last.recorded_at_ms <= ?1
                ORDER BY last.recorded_at_ms DESC, last.id DESC LIMIT 1) ORDER BY document")?;
            let documents = sql.query_map([at.unwrap_or(i64::MAX)], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
            documents
        })
    }

    /// Ordered publication instants, including withdrawals, for a document
    /// that contributes to a served fact history.
    pub fn store_document_boundaries(&self, document: &str) -> Result<Vec<i64>, CatalogError> {
        self.raw_conn(|conn| {
            let mut query = conn.prepare(
                "SELECT DISTINCT recorded_at_ms FROM store_document_era WHERE document = ?1 ORDER BY recorded_at_ms",
            )?;
            let dates = query.query_map([document], |row| row.get(0))?.collect();
            dates
        })
    }
}

fn write_streamed_base(
    mut input: impl Read + Seek,
    writer: &mut RowWriter<'_>,
) -> rusqlite::Result<()> {
    // The wire orders tables by name. Install observations first so SQLite
    // checks era and artifact foreign keys on each insert.
    for tables in [Tables::Observations, Tables::Rest] {
        input.rewind().map_err(|error| invalid(error.to_string()))?;
        history_base::read(&mut input, tables, |table, row| {
            writer.write(table, &row, None)
        })
        .map_err(|error| invalid(error.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
    use serde_json::json;

    fn descriptor(path: &std::path::Path) -> StorageDescriptor {
        StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: path.to_string_lossy().into_owned(),
            },
        }
    }

    /// The digest of the signed rows covers their order, so every build must write the
    /// eras of a release in the same one.
    #[test]
    fn eras_of_withdrawn_models_follow_those_of_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            CatalogStore::open_for_store(&descriptor(&dir.path().join("order.db"))).unwrap();
        let arrival = |release: u64, models: [(&str, Option<&str>); 3]| {
            let at = release as i64 * 1000;
            let models = models.into_iter().map(|(model, name)| {
                let facts = name.map(|name| {
                    vec![(
                        crate::FactKey::from_stored("model.name".into()),
                        json!(name).to_string(),
                    )]
                });
                (("p".to_owned(), model.to_owned()), facts)
            });
            let observation = json!([{"id": release, "source": "models.dev", "outcome": "changed",
                "observed_at_ms": at, "normalized_hash": "c"}]);
            ReleaseArrival {
                published_at_ms: at,
                release: StoreRelease {
                    release,
                    state_hash: format!("{release:064}"),
                    curation_hash: "a".repeat(64),
                    applied_at_ms: at,
                },
                rows: serde_json::from_value(json!({ "observation": observation })).unwrap(),
                upstream: Some(ReleaseObservation {
                    id: release as i64,
                    at: Timestamp(at),
                    prior_at: Timestamp(at - 1),
                    models: models.collect(),
                }),
            }
        };
        let releases = [
            arrival(1, [("a", Some("A")), ("b", Some("B")), ("c", Some("C"))]),
            arrival(2, [("a", None), ("b", Some("B2")), ("c", Some("C2"))]),
        ];
        store
            .apply_store_releases(Some(&ImportedTables::new()), &releases)
            .unwrap();
        let written: Vec<String> = store
            .raw_conn(|conn| {
                let mut query = conn.prepare(
                    "SELECT model_id || ' ' || fact_key FROM era WHERE observation_id = 2 ORDER BY id",
                )?;
                let rows = query.query_map([], |row| row.get(0))?;
                rows.collect()
            })
            .unwrap();
        assert_eq!(written, ["b model.name", "c model.name", "a existence"]);
    }

    #[test]
    fn store_accepts_a_gap_only_with_its_verified_parent() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&descriptor(&dir.path().join("gap.db"))).unwrap();
        let arrival = |release: u64| ReleaseArrival {
            published_at_ms: 2000,
            release: StoreRelease {
                release,
                state_hash: format!("{release:064}"),
                curation_hash: "a".repeat(64),
                applied_at_ms: 2000,
            },
            rows: ImportedTables::new(),
            upstream: None,
        };
        let skip = |count: u32| CurationSkip {
            reader_revision: 1,
            report: json!({"count": count}),
        };
        store
            .apply_store_releases(Some(&ImportedTables::new()), &[arrival(1), arrival(2)])
            .unwrap();
        let apply = |parent: Option<u64>, rebuild: Option<CurationRebuild>, count: u32| {
            let mut spool = Vec::new();
            arrival(6)
                .spool_after(&mut spool, Some(skip(count)), parent)
                .unwrap();
            arrival(7).spool(&mut spool, None).unwrap();
            store.apply_spooled_store_releases(
                None::<std::io::Cursor<Vec<u8>>>,
                spool.as_slice(),
                7,
                rebuild,
            )
        };
        for parent in [None, Some(1), Some(5), Some(6), Some(0)] {
            let error = apply(parent, None, 1).unwrap_err().to_string();
            assert!(error.contains("release 6 does not follow 2"), "{error}");
            assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
        }
        apply(Some(2), None, 1).unwrap();

        // Repairing skipped curation starts again at the release after the gap.
        let skipped = store.curation_skip_state().unwrap().unwrap();
        assert_eq!(skipped.first_release, 6);
        let rebuild = || {
            Some(CurationRebuild {
                first_release: 6,
                cursor: store.latest_store_release().unwrap().unwrap(),
            })
        };
        assert!(apply(None, rebuild(), 0).is_err());
        apply(Some(2), rebuild(), 0).unwrap();
        assert!(store.curation_skip_state().unwrap().is_none());
        assert_eq!(store.latest_store_release().unwrap().unwrap().release, 7);
    }

    #[test]
    fn store_rates_version_tracks_last_relevant_release_after_commit() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            CatalogStore::open_for_store(&descriptor(&dir.path().join("rates.db"))).unwrap();
        let arrival = |release, curation: char, fact: Option<&str>| {
            let mut rows = ImportedTables::new();
            if let Some(fact) = fact {
                let row = json!({"source":"models.dev","provider_id":"example","model_id":"m",
                    "fact_key":fact,"value_json":"null","boundary_at_ms":1000,"boundary_kind":"asserted"});
                rows.insert("era".into(), vec![row.as_object().unwrap().clone()]);
            }
            ReleaseArrival {
                published_at_ms: 2000,
                release: StoreRelease {
                    release,
                    state_hash: "a".repeat(64),
                    curation_hash: curation.to_string().repeat(64),
                    applied_at_ms: 2000,
                },
                rows,
                upstream: None,
            }
        };
        store
            .apply_store_releases(Some(&ImportedTables::new()), &[arrival(1, 'a', None)])
            .unwrap();
        assert_eq!(
            store.rates_version(),
            2000,
            "the initial curation is rate-relevant"
        );

        store
            .apply_store_releases(
                None,
                &[
                    arrival(2, 'a', Some("rate.input")),
                    arrival(3, 'a', Some("model.name")),
                ],
            )
            .unwrap();
        assert_eq!(store.catalog_version().unwrap(), 2002);
        assert_eq!(store.rates_version(), 2001);

        store
            .apply_store_releases(None, &[arrival(4, 'b', None), arrival(5, 'b', None)])
            .unwrap();
        assert_eq!(store.catalog_version().unwrap(), 2004);
        assert_eq!(
            store.rates_version(),
            2003,
            "the curation change advances only its own version"
        );

        assert!(store
            .apply_store_releases(
                None,
                &[arrival(6, 'b', Some("model.family")), arrival(8, 'b', None),]
            )
            .is_err());
        assert_eq!(store.catalog_version().unwrap(), 2004);
        assert_eq!(
            store.rates_version(),
            2003,
            "a rejected batch publishes no version"
        );
    }

    /// The billing rule for reasoning tokens is served only while the model
    /// reasons, so a change of that capability is a change of the served rates.
    #[test]
    fn a_change_of_the_reasoning_capability_moves_the_rates_version() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            CatalogStore::open_for_store(&descriptor(&dir.path().join("reasoning.db"))).unwrap();
        let arrival = |release: u64, reasoning: bool, name: &str| {
            let at = release as i64 * 1000;
            let facts = [
                ("capability.reasoning", json!(reasoning)),
                ("model.name", json!(name)),
            ]
            .map(|(key, value)| (crate::FactKey::from_stored(key.into()), value.to_string()));
            let observation = json!([{"id": release, "source": "models.dev", "outcome": "changed",
                "observed_at_ms": at, "normalized_hash": "c"}]);
            ReleaseArrival {
                published_at_ms: at,
                release: StoreRelease {
                    release,
                    state_hash: format!("{release:064}"),
                    curation_hash: "a".repeat(64),
                    applied_at_ms: at,
                },
                rows: serde_json::from_value(json!({ "observation": observation })).unwrap(),
                upstream: Some(ReleaseObservation {
                    id: release as i64,
                    at: Timestamp(at),
                    prior_at: Timestamp(at - 1),
                    models: [(("p".to_owned(), "m".to_owned()), Some(facts.to_vec()))].into(),
                }),
            }
        };
        store
            .apply_store_releases(Some(&ImportedTables::new()), &[arrival(1, true, "A")])
            .unwrap();
        for (release, reasoning, name, rates_version) in [
            (2, false, "A", 2000),
            // Only the name changes, which no rate depends on.
            (3, false, "B", 2000),
            (4, true, "B", 4000),
        ] {
            store
                .apply_store_releases(None, &[arrival(release, reasoning, name)])
                .unwrap();
            assert_eq!(store.catalog_version().unwrap(), release as i64 * 1000);
            assert_eq!(store.rates_version(), rates_version, "release {release}");
        }
    }

    #[test]
    fn streamed_history_checks_table_rows_and_rolls_back_the_whole_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            CatalogStore::open_for_store(&descriptor(&dir.path().join("stream.db"))).unwrap();
        let tables: Map<String, Value> = STORE_HISTORY_TABLES[..9]
            .iter()
            .map(|&table| (table.into(), json!([])))
            .collect();
        let mut base = json!({"format":"ck-models-history-base/v1","release":1,"tables":tables});
        let observation =
            json!({"id":24,"source":"models.dev","observed_at_ms":1000,"outcome":"changed"});
        base["tables"]["observation"] = json!([observation]);
        base["tables"]["era"] = json!([{"id":31,"source":"models.dev","provider_id":"p","model_id":"m",
            "fact_key":"existence","value_json":"\"present\"","boundary_at_ms":1000,"boundary_kind":"observed","prior_observation_at_ms":999,"observation_id":24}]);
        let arrival = |release| ReleaseArrival {
            published_at_ms: 2000,
            release: StoreRelease {
                release,
                state_hash: "a".repeat(64),
                curation_hash: "b".repeat(64),
                applied_at_ms: 2000,
            },
            rows: ImportedTables::new(),
            upstream: None,
        };
        let input = |value: &Value| std::io::Cursor::new(serde_json::to_vec(value).unwrap());
        let assert_empty = || {
            assert!(store.latest_store_release().unwrap().is_none());
            assert_eq!(store.catalog_version().unwrap(), 0);
            assert_eq!(store.latest_observation_id().unwrap(), 0);
        };

        let mut unknown = base.clone();
        unknown["tables"]["unrecognized"] = json!([]);
        let mut bad_column = base.clone();
        bad_column["tables"]["era"][0]["invented_column"] = json!(1);
        let mut bad_id = base.clone();
        bad_id["tables"]["era"] = json!([base["tables"]["era"][0], base["tables"]["era"][0]]);
        let mut orphan = base.clone();
        orphan["tables"]["era"][0]["observation_id"] = json!(25);
        for (document, expected) in [
            (unknown, "unexpected catalog history table"),
            (bad_column, "invalid history row columns"),
            (
                bad_id,
                "history ids must be positive and in insertion order",
            ),
            (orphan, "FOREIGN KEY constraint failed"),
        ] {
            let error = store
                .apply_streamed_store_releases(input(&document), &[arrival(1)])
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
            assert_empty();
        }
        let mut trailing = serde_json::to_vec(&base).unwrap();
        trailing.extend_from_slice(b" true");
        let error = store
            .apply_streamed_store_releases(std::io::Cursor::new(trailing), &[arrival(1)])
            .unwrap_err();
        assert!(error.to_string().contains("trailing characters"));
        assert_empty();
        let error = store
            .apply_streamed_store_releases(input(&base), &[arrival(1), arrival(3)])
            .unwrap_err();
        assert!(error.to_string().contains("release 3 does not follow 1"));
        assert_empty();

        let mut spool = Vec::new();
        arrival(1).spool(&mut spool, None).unwrap();
        let error = store
            .apply_spooled_store_releases(Some(input(&base)), spool.as_slice(), 2, None)
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("did not end at the verified head"));
        assert_empty();
        spool.extend_from_slice(b"{");
        let error = store
            .apply_spooled_store_releases(Some(input(&base)), spool.as_slice(), 2, None)
            .unwrap_err();
        assert!(error.to_string().contains("read replay spool"));
        assert_empty();

        assert_eq!(
            CatalogStore::history_observation_watermark(input(&base)).unwrap(),
            24
        );
        store
            .apply_streamed_store_releases(input(&base), &[arrival(1)])
            .unwrap();
        assert_eq!(store.latest_observation_id().unwrap(), 24);
        assert_eq!(store.latest_store_release().unwrap().unwrap().release, 1);
        let id = store
            .raw_conn(|db| db.query_row("SELECT id FROM era", [], |row| row.get::<_, i64>(0)))
            .unwrap();
        assert_eq!(id, 31);
    }

    #[test]
    fn store_consumer_refuses_existing_history_and_preserves_imported_ids_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = descriptor(&dir.path().join("local.db"));
        let legacy = CatalogStore::open(&legacy_path).unwrap();
        assert!(!legacy.quality_grades().unwrap().is_empty());
        assert!(legacy.latest_store_release().unwrap().is_none());
        assert!(legacy.store_documents_at(None).unwrap().is_empty());
        drop(legacy);
        let refusal = CatalogStore::open_for_store(&legacy_path).err().unwrap();
        assert!(refusal.to_string().contains("needs a fresh data folder"));

        let input_path = descriptor(&dir.path().join("remote.db"));
        let store = CatalogStore::open_for_store(&input_path).unwrap();
        assert_eq!(store.catalog_version().unwrap(), 0);
        assert!(store.quality_grades().unwrap().is_empty());
        assert!(store.model_marks().unwrap().is_empty());
        assert!(store.cache_lifetimes_at(i64::MAX, None).unwrap().is_empty());

        let mut base = ImportedTables::new();
        base.insert(
            "observation".into(),
            vec![
                json!({"id":4321,"source":"models.dev","observed_at_ms":1000,"outcome":"changed"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ],
        );
        base.insert("observation_artifact_event".into(), vec![json!({"id":44,"observation_id":4321,"action":"marked","reason":"format correction","recorded_at_ms":1001}).as_object().unwrap().clone()]);
        let arrival = |release| ReleaseArrival {
            published_at_ms: 2000,
            release: StoreRelease {
                release,
                state_hash: "a".repeat(64),
                curation_hash: "b".repeat(64),
                applied_at_ms: 2000,
            },
            rows: ImportedTables::new(),
            upstream: None,
        };
        assert!(store
            .apply_store_releases(Some(&base), &[arrival(1), arrival(3)])
            .is_err());
        assert_eq!(store.catalog_version().unwrap(), 0);
        assert!(store.latest_store_release().unwrap().is_none());
        assert_eq!(
            store
                .raw_conn(
                    |db| db.query_row("SELECT COUNT(*) FROM observation", [], |r| r
                        .get::<_, i64>(0))
                )
                .unwrap(),
            0
        );
        store
            .apply_store_releases(Some(&base), &[arrival(1), arrival(2)])
            .unwrap();
        assert_eq!(store.catalog_version().unwrap(), 2001);
        drop(store);
        let reopened = CatalogStore::open_for_store(&input_path).unwrap();
        assert_eq!(reopened.latest_store_release().unwrap().unwrap().release, 2);
        let ids = reopened
            .raw_conn(|db| {
                db.query_row(
                    "SELECT id, observation_id FROM observation_artifact_event",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )
            })
            .unwrap();
        assert_eq!(ids, (44, 4321));
    }
}
