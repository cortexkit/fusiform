//! Reading the catalog: what it says now, and what it said at an instant.
//!
//! This is the read side of the store, shaped by what the design note settled
//! in §10 rather than by what is convenient to query. Three properties carry
//! over from there and explain most of what follows.
//!
//! **A retired model is a row, not an absence.** Existence is a fact with its
//! own eras, so a model that stopped being published is `Absent` rather than
//! missing. A caller asking for the catalog gets present models by default,
//! because that is what "the catalog" means; a caller auditing history asks for
//! everything and gets tombstones with their boundaries.
//!
//! **A point-in-time read is not a filtered current read.** It resolves each
//! fact independently against the instant, because facts move at different
//! times: a model repriced yesterday and re-limited last week has two different
//! answers at any instant between.
//!
//! **Nothing here decides what a consumer does.** A rate that is
//! `Unpriced(MissingRate)` is returned as that, never as zero or as an absent
//! key. The read layer's job is to say what the catalog holds, including when
//! what it holds is "no answer".

use std::collections::BTreeMap;

use fusiform_core::{SourceId, Timestamp};
use rusqlite::{params, OptionalExtension};

use crate::{prefix, CatalogError, CatalogStore, FactKey};

/// One model's facts, as the catalog currently holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFacts {
    pub provider_id: String,
    pub model_id: String,
    /// Fact key to raw JSON value, exactly as stored.
    ///
    /// The values stay as JSON text rather than being parsed into a typed
    /// struct here. The typed served shape belongs in the published crate
    /// (`cortexkit-model-catalog`'s next major version, per §10), and building
    /// a second typed shape in the store would create two representations that
    /// must agree — the failure this repository has hit repeatedly.
    pub facts: BTreeMap<FactKey, String>,
}

impl ModelFacts {
    /// Remove corrected facts while preserving their refusal disclosures. The
    /// caller supplies corrections covering the resolved instant, oldest first.
    pub fn withhold_corrected(
        &mut self,
        corrections: &crate::CorrectionsByFact,
    ) -> Vec<WithheldFact> {
        let mut withheld = Vec::new();
        self.facts.retain(|fact_key, _| {
            let key = (
                self.provider_id.clone(),
                self.model_id.clone(),
                fact_key.clone(),
            );
            if let Some(records) = corrections.get(&key) {
                withheld.push(WithheldFact {
                    provider_id: self.provider_id.clone(),
                    model_id: self.model_id.clone(),
                    fact_key: fact_key.clone(),
                    corrections: records.clone(),
                });
                false
            } else {
                true
            }
        });
        withheld
    }

    /// Whether the catalog currently describes this model as existing.
    ///
    /// A model with no existence fact at all is treated as absent rather than
    /// present. The alternative — defaulting to present — would make a
    /// partially-written model look real.
    pub fn is_present(&self) -> bool {
        self.facts
            .get(&FactKey::existence())
            .map(|v| v == "\"present\"")
            .unwrap_or(false)
    }
}

/// One present model's row identity and its `model.canonical_id`, when set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentModelKey {
    pub provider_id: String,
    pub model_id: String,
    pub canonical_id: Option<String>,
}

/// Which models a read covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// Only models the catalog currently describes as existing.
    ///
    /// The default for a consumer read: a retired model is not part of "what
    /// models exist", and returning it would have every consumer write the same
    /// filter.
    PresentOnly,
    /// Every model the store has ever recorded, including tombstoned ones.
    ///
    /// For audit and operator reads. A tombstone carries its own boundary, so
    /// "when did this model stop being published" is answerable.
    IncludingRetired,
}

/// A filter over which facts to return.
///
/// Measured on 2026-08-11 against a live 6,253-model document: the full fact
/// set renders as 3.0 MB of JSON. The capability-consuming subset
/// (`limit.context`, `limit.output`, `capability.reasoning`) is 0.64 MB, and
/// rates alone are 1.55 MB. A consumer that wants one plane should not carry
/// the other across the wire on every push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactFilter {
    /// Every fact.
    All,
    /// Only facts whose key starts with one of these prefixes.
    ///
    /// Prefix rather than an enum of planes, because the plane boundaries are a
    /// consumer's concern and fusiform holds no policy about them. A tiered
    /// rate key is `rate.input.above_context.200000`, so the prefix `rate.`
    /// selects a model's whole pricing surface including its tiers.
    Prefixes(Vec<String>),
}

impl FactFilter {
    fn admits(&self, key: &FactKey) -> bool {
        match self {
            FactFilter::All => true,
            FactFilter::Prefixes(prefixes) => prefixes
                .iter()
                .any(|p| key.as_str().starts_with(p.as_str())),
        }
    }

    /// Key ranges that contain every fact this filter admits, plus existence,
    /// which decides presence. `None` when a scan should read every fact.
    fn key_ranges(&self) -> Option<Vec<(String, String)>> {
        // A caller chooses the prefixes. Bound the SQL expression they build.
        const MAX_RANGES: usize = 64;
        let FactFilter::Prefixes(prefixes) = self else {
            return None;
        };
        let mut wanted: Vec<&str> = prefixes.iter().map(String::as_str).collect();
        wanted.push("existence");
        wanted.sort_unstable();
        // Sorted, a prefix comes directly before the longer ones it covers.
        wanted.dedup_by(|next, kept| next.starts_with(*kept));
        (wanted.len() <= MAX_RANGES && !wanted[0].is_empty()).then(|| {
            wanted
                .into_iter()
                .map(|prefix| (prefix.to_owned(), format!("{prefix}{}", char::MAX)))
                .collect()
        })
    }
}

/// What a read asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogQuery {
    pub source: SourceId,
    /// The instant to resolve against. `None` means now, see
    /// [`CatalogStore::read_instant`].
    ///
    /// Explicitly an `Option` rather than defaulting to the current wall clock,
    /// because "the current catalog" and "the catalog at the instant this
    /// happens to be called" are different requests. The first is what a
    /// consumer wants; the second silently makes a read non-reproducible.
    pub at: Option<Timestamp>,
    pub presence: Presence,
    pub facts: FactFilter,
    /// Whether to name the values that may have ended by `at`. A read of the
    /// past does. A read of the current catalog at an instant that the caller
    /// took from the clock does not, because nothing has followed its values.
    pub uncertainty: bool,
}

impl CatalogQuery {
    /// The current catalog, present models only, every fact.
    pub fn current(source: SourceId) -> Self {
        Self {
            source,
            at: None,
            presence: Presence::PresentOnly,
            facts: FactFilter::All,
            uncertainty: false,
        }
    }

    /// The catalog as it stood at an instant.
    pub fn at(source: SourceId, instant: Timestamp) -> Self {
        Self {
            source,
            at: Some(instant),
            presence: Presence::PresentOnly,
            facts: FactFilter::All,
            uncertainty: true,
        }
    }

    pub fn including_retired(mut self) -> Self {
        self.presence = Presence::IncludingRetired;
        self
    }

    pub fn with_prefixes(mut self, prefixes: &[&str]) -> Self {
        self.facts = FactFilter::Prefixes(prefixes.iter().map(|p| p.to_string()).collect());
        self
    }
}

/// The providers that a read covers.
#[derive(Clone, Copy, Default)]
struct ReadScope<'a> {
    provider: Option<&'a str>,
    after: Option<&'a str>,
    through: Option<&'a str>,
    /// Also name the withheld and uncertain facts of providers other than `provider`.
    other_providers: bool,
}

/// A fact this read refused to answer, and why.
///
/// Omitting a corrected fact silently would make it indistinguishable from one
/// the upstream never published — the same "wrong answer that reads as a
/// legitimate one" the handler refuses an empty catalog for. A consumer that
/// cannot see a rate must be able to tell "no such rate" from "the rate we
/// recorded here is known bad".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldFact {
    pub provider_id: String,
    pub model_id: String,
    pub fact_key: FactKey,
    /// Every correction covering the read instant, oldest first.
    pub corrections: Vec<crate::CorrectionRecord>,
}

/// The result of a catalog read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSnapshot {
    pub source: SourceId,
    /// The instant this snapshot resolves to, always concrete.
    ///
    /// A read for "now" records the instant it resolved at, so the answer is
    /// reproducible: a caller can re-ask for exactly this snapshot later, and a
    /// bug report can name the instant rather than a wall-clock guess.
    pub resolved_at: Timestamp,
    /// The catalog version at the time of the read.
    pub catalog_version: i64,
    pub models: Vec<ModelFacts>,
    /// Facts withheld because their record is known bad at this instant.
    ///
    /// Empty in the ordinary case. Non-empty means the answer is incomplete in
    /// a specific, named way rather than in an invisible one.
    pub withheld: Vec<WithheldFact>,
    /// Facts whose value is real but may already have been superseded at this
    /// instant, each with the interval the change happened in.
    ///
    /// The values ARE included in `models` — unlike `withheld`, this is a
    /// qualification rather than a refusal. Fusiform knows something about the
    /// instant, just not everything, and dropping the value would discard
    /// information the store holds.
    ///
    /// **Always empty for a read of the current catalog**, because an era
    /// covering `now` has no successor. It is the historical read — "what was
    /// the rate on the 9th" — that can be uncertain, which is the question a
    /// wrong answer costs money on.
    pub uncertain: Vec<UncertainFact>,
}

/// A fact whose recorded value at the read instant may already have ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncertainFact {
    pub provider_id: String,
    pub model_id: String,
    pub fact_key: FactKey,
    /// The last instant fusiform confirmed this value.
    pub superseded_after: Timestamp,
    /// The instant it observed the change.
    pub superseded_by: Timestamp,
}

impl CatalogSnapshot {
    pub fn model_count(&self) -> usize {
        self.models.len()
    }

    pub fn fact_count(&self) -> usize {
        self.models.iter().map(|m| m.facts.len()).sum()
    }

    /// How many models carry at least one rate.
    ///
    /// The model total cannot express this and the difference is not small:
    /// measured on the live store, 420 of 6,293 present models have no cost
    /// object upstream and therefore no rate rows at all.
    ///
    /// Counted from the facts actually present rather than from a stored flag,
    /// so it cannot disagree with what a read of the same snapshot returns.
    pub fn priced_model_count(&self) -> usize {
        self.models
            .iter()
            .filter(|m| {
                m.facts.iter().any(|(key, value)| {
                    key.as_str().starts_with(prefix::RATE)
                        && serde_json::from_str::<RateState>(value).is_ok_and(|rate| {
                            matches!(rate.state.as_ref(), "priced" | "stated_zero")
                        })
                })
            })
            .count()
    }
}

#[derive(serde::Deserialize)]
struct RateState<'a> {
    #[serde(borrow)]
    state: std::borrow::Cow<'a, str>,
}

/// The point-in-time read, as one statement.
///
/// Public so a test can assert on the query the store actually runs. A test
/// holding its own copy would verify that the copy is index-backed while the
/// shipped query drifted away from it.
///
/// The correlated MAX with a `<= ?2` bound is the same shape as the
/// steady-state read, for the same measured reason: it resolves each per-fact
/// maximum from the covering index rather than scanning. The instant bound sits
/// inside the subquery as well as outside it — omitting it there would find the
/// latest boundary overall and then discard it, returning nothing for any fact
/// that has moved since the instant asked about.
pub const POINT_IN_TIME_SQL: &str = "SELECT e.provider_id, e.model_id, e.fact_key, e.value_json \
     FROM era e \
     WHERE e.source = ?1 \
       AND e.boundary_at_ms <= ?2 \
       AND e.boundary_at_ms = ( \
           SELECT MAX(e2.boundary_at_ms) FROM era e2 \
           WHERE e2.source = e.source \
             AND e2.provider_id = e.provider_id \
             AND e2.model_id = e.model_id \
             AND e2.fact_key = e.fact_key \
             AND e2.boundary_at_ms <= ?2 \
       )";

/// Every value recorded up to an instant, in [`CATALOG_SCAN_ORDER`], which puts
/// the value in force first for each fact.
///
/// The bulk form of [`POINT_IN_TIME_SQL`]. That statement seeks each fact's
/// newest boundary once for every row it visits. A bulk read visits the rows in
/// index order anyway, so the seek only repeats what the order already says:
/// on a real catalog (483,000 eras, 370,000 of them in force) it took half of
/// the time of a whole read.
///
/// Public so a test can check the plan of the statement the store runs.
pub const CATALOG_SCAN_SQL: &str = "SELECT e.provider_id, e.model_id, e.fact_key, e.value_json \
     FROM era e WHERE e.source = ?1 AND e.boundary_at_ms <= ?2";

/// The order of the `era_point_in_time` index, so SQLite does not sort.
pub const CATALOG_SCAN_ORDER: &str =
    " ORDER BY e.provider_id, e.model_id, e.fact_key, e.boundary_at_ms DESC";

/// Facts whose value at an instant sits inside a later era's observation
/// window, for one source.
///
/// One query for the whole read rather than one per fact, the same shape as
/// the corrections lookup: a bulk read resolves ~68,000 facts and asking about
/// each separately would be 68,000 queries to discover that nearly all of them
/// are certain.
///
/// Empty for a read of the current catalog, always: an era covering `now`
/// cannot have a successor.
pub const UNCERTAIN_FACTS_SQL: &str =
    "SELECT provider_id, model_id, fact_key, prior_observation_at_ms, boundary_at_ms \
     FROM era \
     WHERE source = ?1 \
       AND prior_observation_at_ms IS NOT NULL \
       AND prior_observation_at_ms < ?2 AND boundary_at_ms > ?2";

/// Uncertainty brackets keyed by fact identity: provider, model, fact key.
///
/// The value is the interval the change happened in — `(last confirmed, first
/// observed changed)`.
pub type UncertaintyByFact = BTreeMap<(String, String, FactKey), (Timestamp, Timestamp)>;

#[derive(Clone, Copy)]
pub struct CatalogAggregates {
    pub catalog_version: i64,
    pub era_count: i64,
    pub newest_era_boundary: Option<Timestamp>,
    pub model_count: usize,
    pub models_priced: usize,
    pub failure_history: (i64, Option<Timestamp>, Option<fusiform_core::FailureClass>),
}

#[derive(PartialEq, Eq)]
struct AggregateKey {
    source: SourceId,
    catalog_version: i64,
    observation_id: i64,
    era_id: i64,
}

pub(crate) struct CachedCatalogAggregates {
    key: AggregateKey,
    summary: CatalogAggregates,
    stable_after: Option<i64>,
}

impl CatalogStore {
    /// Source-wide counts shared by status and persisted health adoption.
    pub fn catalog_aggregates(&self, source: SourceId) -> Result<CatalogAggregates, CatalogError> {
        self.with_read_snapshot(|| {
            let key = AggregateKey {
                source,
                catalog_version: self.catalog_version()?,
                // A failed poll can change the summary without a catalog change.
                observation_id: self.latest_observation_id()?,
                // Seed and other bare era writes need not advance the version.
                era_id: self.latest_era_id()?,
            };
            let at = self.read_instant(now_ms())?.0;
            // Hold the cache lock only while copying or replacing the entry.
            // A status request should not wait on a background count's scan.
            let cached = self
                .aggregates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|cached| {
                    cached.key == key && cached.stable_after.is_none_or(|bound| at > bound)
                })
                .map(|cached| cached.summary);
            if let Some(summary) = cached {
                return Ok(summary);
            }
            let (era_count, newest, corrected_until): (i64, Option<i64>, Option<i64>) = self
                .raw_conn(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*), MAX(boundary_at_ms), \
                         (SELECT MAX(affected_until_ms) FROM era \
                          WHERE source = ?1 AND boundary_kind = 'corrected') \
                         FROM era WHERE source = ?1",
                        [source.as_str()],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                })?;
            let (model_count, models_priced) = self.catalog_counts(source, Some(Timestamp(at)))?;
            let summary = CatalogAggregates {
                catalog_version: key.catalog_version,
                era_count,
                newest_era_boundary: newest.map(Timestamp),
                model_count,
                models_priced,
                failure_history: self.failure_history(source)?,
            };
            // The clock alone can cross an asserted era or a correction window.
            // Do not cache a count taken before all stored boundaries are past. An
            // era counts from its own instant on, which is the read's own instant
            // when the clock is behind. A correction covers its last instant.
            let stable_after = newest.map(|at| at - 1).max(corrected_until);
            if stable_after.is_none_or(|bound| at > bound) {
                *self.aggregates.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(CachedCatalogAggregates {
                        key,
                        summary,
                        stable_after,
                    });
            }
            Ok(summary)
        })?
    }

    /// Provider identities and their newest boundaries, or just those changed
    /// since an earlier snapshot of the append-only upstream history.
    pub fn page_provider_boundaries(
        &self,
        source: SourceId,
        after_era_id: Option<i64>,
    ) -> Result<BTreeMap<String, i64>, CatalogError> {
        self.raw_conn(|conn| {
            let source = source.as_str();
            let (sql, args): (_, &[&dyn rusqlite::ToSql]) = match &after_era_id {
                Some(id) => (
                    // Seek by rowid instead of walking the entire source index.
                    "SELECT provider_id, MAX(boundary_at_ms) FROM era NOT INDEXED \
                     WHERE source = ?1 AND id > ?2 GROUP BY provider_id",
                    &[&source, id],
                ),
                None => (
                    "SELECT provider_id, MAX(boundary_at_ms) FROM era \
                     WHERE source = ?1 GROUP BY provider_id",
                    &[&source],
                ),
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let rows = stmt.query_map(args, |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect()
        })
    }

    pub fn newest_correction_end(&self, source: SourceId) -> Result<Option<i64>, CatalogError> {
        self.raw_conn(|conn| conn.query_row(
            "SELECT MAX(affected_until_ms) FROM era WHERE source = ?1 AND boundary_kind = 'corrected'",
            [source.as_str()],
            |r| r.get(0),
        ))
    }

    /// Present and priced model totals, with the same withholding as a snapshot.
    /// A stated-zero rate still counts as priced; an absent rate does not.
    pub fn catalog_counts(
        &self,
        source: SourceId,
        at: Option<Timestamp>,
    ) -> Result<(usize, usize), CatalogError> {
        let at = self.instant_or_now(at)?;
        let visible = |alias: &str| {
            format!(
                "{alias}.boundary_at_ms <= ?2 AND {alias}.boundary_at_ms = ( \
                SELECT MAX(n.boundary_at_ms) FROM era n \
                WHERE n.source = {alias}.source AND n.provider_id = {alias}.provider_id \
                  AND n.model_id = {alias}.model_id AND n.fact_key = {alias}.fact_key \
                  AND n.boundary_at_ms <= ?2) \
             AND NOT EXISTS (SELECT 1 FROM era c \
                WHERE c.source = {alias}.source AND c.provider_id = {alias}.provider_id \
                  AND c.model_id = {alias}.model_id AND c.fact_key = {alias}.fact_key \
                  AND c.boundary_kind = 'corrected' \
                  AND c.affected_from_ms <= ?2 AND c.affected_until_ms >= ?2)"
            )
        };
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(EXISTS (SELECT 1 FROM era r \
                WHERE r.source = e.source AND r.provider_id = e.provider_id \
                  AND r.model_id = e.model_id AND r.fact_key >= 'rate.' \
                   AND r.fact_key < 'rate/' AND {} \
                   AND CASE WHEN json_valid(r.value_json) THEN \
                       json_extract(r.value_json, '$.state') IN ('priced', 'stated_zero') END)), 0) \
             FROM era e WHERE e.source = ?1 AND e.fact_key = 'existence' \
               AND e.value_json = '\"present\"' AND {}",
            visible("r"),
            visible("e")
        );
        self.raw_conn(|conn| {
            conn.query_row(&sql, params![source.as_str(), at.0], |r| {
                Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)? as usize))
            })
        })
    }

    /// Facts whose recorded value at an instant may already have been
    /// superseded, keyed by identity.
    ///
    /// The era answering a read for `at` ended somewhere inside the returned
    /// bracket, so the value is real and its continued force at `at` is not
    /// established. See [`PointInTime::KnownStale`].
    pub fn uncertain_facts_at(
        &self,
        source: SourceId,
        at: Timestamp,
    ) -> Result<UncertaintyByFact, CatalogError> {
        self.uncertain_facts_in_range(source, at, None, None)
    }

    /// Uncertainty for one offering. The identity bounds let the era index
    /// seek directly to its facts instead of scanning the source's history.
    pub fn uncertain_model_facts_at(
        &self,
        source: SourceId,
        at: Timestamp,
        provider: &str,
        model: &str,
    ) -> Result<UncertaintyByFact, CatalogError> {
        let sql = format!("{UNCERTAIN_FACTS_SQL} AND provider_id = ?3 AND model_id = ?4");
        self.query_uncertainty(&sql, &[&source.as_str(), &at.0, &provider, &model])
    }

    fn uncertain_facts_in_range(
        &self,
        source: SourceId,
        at: Timestamp,
        after: Option<&str>,
        through: Option<&str>,
    ) -> Result<UncertaintyByFact, CatalogError> {
        let source = source.as_str();
        let mut sql = UNCERTAIN_FACTS_SQL.to_string();
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&source, &at.0];
        for (value, operator) in [(&after, ">"), (&through, "<=")] {
            if let Some(value) = value {
                args.push(value);
                sql.push_str(&format!(" AND provider_id {operator} ?{}", args.len()));
            }
        }
        self.query_uncertainty(&sql, &args)
    }

    fn query_uncertainty(
        &self,
        sql: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<UncertaintyByFact, CatalogError> {
        #[cfg(feature = "test-support")]
        crate::test_support::count_read("uncertainty");
        let rows = self.raw_conn(|conn| {
            let mut stmt = conn.prepare(sql)?;
            let mapped = stmt.query_map(args, |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()
        })?;

        Ok(rows
            .into_iter()
            .map(|(p, m, k, prior, boundary)| {
                (
                    (p, m, FactKey::from_stored(k)),
                    (Timestamp(prior), Timestamp(boundary)),
                )
            })
            .collect())
    }

    /// Read the catalog.
    pub fn read_catalog(&self, query: &CatalogQuery) -> Result<CatalogSnapshot, CatalogError> {
        self.read_catalog_for_provider(query, None)
    }

    /// Restrict model values in SQL while preserving catalog-wide disclosures.
    pub fn read_catalog_for_provider(
        &self,
        query: &CatalogQuery,
        provider: Option<&str>,
    ) -> Result<CatalogSnapshot, CatalogError> {
        self.read_catalog_scoped(
            query,
            ReadScope {
                provider,
                other_providers: true,
                ..ReadScope::default()
            },
        )
    }

    /// One provider's rows at `at`, to derive facts from them. Not for a reply:
    /// it doesn't look for uncertain values, which searches the whole history,
    /// and says nothing about what other providers withhold.
    pub fn read_provider_rows(
        &self,
        source: SourceId,
        provider: &str,
        at: Timestamp,
        prefixes: &[&str],
    ) -> Result<CatalogSnapshot, CatalogError> {
        let mut query = CatalogQuery::at(source, at).with_prefixes(prefixes);
        query.uncertainty = false;
        self.read_catalog_scoped(
            &query,
            ReadScope {
                provider: Some(provider),
                ..ReadScope::default()
            },
        )
    }

    /// Identities and canonical ids of the models present now, reading only the
    /// `existence` and `model.canonical_id` facts rather than whole rows.
    ///
    /// For callers naming near matches after refusing a model id: building a
    /// full catalog response just to list its ids reads and renders every fact.
    pub fn current_model_keys(
        &self,
        source: SourceId,
        provider: Option<&str>,
    ) -> Result<Vec<CurrentModelKey>, CatalogError> {
        self.with_read_snapshot(|| self.current_model_keys_at_now(source, provider))?
    }

    fn current_model_keys_at_now(
        &self,
        source: SourceId,
        provider: Option<&str>,
    ) -> Result<Vec<CurrentModelKey>, CatalogError> {
        let resolved_at = self.instant_or_now(None)?;
        let corrections = self.all_corrections_covering(source, resolved_at)?;
        let canonical_fact = FactKey::from_stored("model.canonical_id".to_owned());
        let mut values: [BTreeMap<(String, String), String>; 2] = Default::default();
        self.raw_conn(|conn| {
            for (index, fact_key) in ["existence", "model.canonical_id"].into_iter().enumerate() {
                // `fact_key` is fixed for the statement, so the index order on
                // (provider_id, model_id, boundary_at_ms DESC) needs no sort and
                // the first row seen for a model is its newest at `resolved_at`.
                let sql = if provider.is_some() {
                    "SELECT e.provider_id, e.model_id, e.value_json FROM era e \
                     WHERE e.source = ?1 AND e.fact_key = ?2 AND e.boundary_at_ms <= ?3 \
                     AND e.provider_id = ?4 \
                     ORDER BY e.provider_id, e.model_id, e.boundary_at_ms DESC"
                } else {
                    "SELECT e.provider_id, e.model_id, e.value_json FROM era e \
                     WHERE e.source = ?1 AND e.fact_key = ?2 AND e.boundary_at_ms <= ?3 \
                     ORDER BY e.provider_id, e.model_id, e.boundary_at_ms DESC"
                };
                let mut stmt = conn.prepare(sql)?;
                let mut rows = match provider {
                    Some(p) => stmt.query(params![source.as_str(), fact_key, resolved_at.0, p])?,
                    None => stmt.query(params![source.as_str(), fact_key, resolved_at.0])?,
                };
                while let Some(row) = rows.next()? {
                    let provider_id = row_text(row, 0)?.to_owned();
                    let model_id = row_text(row, 1)?.to_owned();
                    let value: String = row.get(2)?;
                    values[index]
                        .entry((provider_id, model_id))
                        .or_insert(value);
                }
            }
            Ok(())
        })?;

        let [existence_rows, mut canonical_rows] = values;
        let mut keys = Vec::with_capacity(existence_rows.len());
        for ((provider_id, model_id), existence) in existence_rows {
            if existence != "\"present\""
                || corrections.contains_key(&(
                    provider_id.clone(),
                    model_id.clone(),
                    FactKey::existence(),
                ))
            {
                continue;
            }
            let canonical_id = if corrections.contains_key(&(
                provider_id.clone(),
                model_id.clone(),
                canonical_fact.clone(),
            )) {
                None
            } else {
                canonical_rows
                    .remove(&(provider_id.clone(), model_id.clone()))
                    .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
            };
            keys.push(CurrentModelKey {
                provider_id,
                model_id,
                canonical_id,
            });
        }
        Ok(keys)
    }

    /// Read only a provider interval, including only its disclosures.
    pub fn read_catalog_range(
        &self,
        query: &CatalogQuery,
        after: Option<&str>,
        through: Option<&str>,
    ) -> Result<CatalogSnapshot, CatalogError> {
        self.read_catalog_scoped(
            query,
            ReadScope {
                after,
                through,
                ..ReadScope::default()
            },
        )
    }

    fn read_catalog_scoped(
        &self,
        query: &CatalogQuery,
        scope: ReadScope<'_>,
    ) -> Result<CatalogSnapshot, CatalogError> {
        self.with_read_snapshot(|| self.read_catalog_snapshot(query, scope))?
    }

    fn read_catalog_snapshot(
        &self,
        query: &CatalogQuery,
        ReadScope {
            provider,
            after,
            through,
            other_providers,
        }: ReadScope<'_>,
    ) -> Result<CatalogSnapshot, CatalogError> {
        // Resolve "now" to a concrete instant ONCE, before the read. Two rows
        // resolved against two different instants would be a snapshot that
        // never existed.
        let resolved_at = self.instant_or_now(query.at)?;

        // Corrections covering this instant, fetched once for the whole read.
        //
        // A fact inside a corrected interval must not appear with its recorded
        // value: that value is known bad, and `value_at` refuses it. A bulk
        // read that returned it anyway would make the honest surface the one
        // nobody calls — consumers read catalogs, not single facts.
        //
        // The fact is OMITTED rather than replaced with a marker. A consumer
        // that needs to know why asks `value_at`, which names the correction;
        // putting a sentinel in the value position would mean every consumer
        // parsing a rate has to recognise it, and the ones that do not would
        // read it as data.
        let corrections = self.all_corrections_covering(query.source, resolved_at)?;

        // Only a dated read can fall inside an uncertainty window (the gap
        // between the last poll that confirmed a value and the poll that saw
        // it change); a current read never does.
        let uncertainty = match query.at {
            Some(at) if query.uncertainty => {
                self.uncertain_facts_in_range(query.source, at, after, through)?
            }
            _ => UncertaintyByFact::new(),
        };

        let mut by_model: BTreeMap<(String, String), BTreeMap<FactKey, String>> = BTreeMap::new();
        let mut withheld: Vec<WithheldFact> = Vec::new();
        let mut uncertain: Vec<UncertainFact> = Vec::new();
        self.raw_conn(|conn| {
            let mut sql = CATALOG_SCAN_SQL.to_string();
            let source = query.source.as_str();
            let mut args: Vec<&dyn rusqlite::ToSql> = vec![&source, &resolved_at.0];
            for (value, operator) in [(&provider, "="), (&after, ">"), (&through, "<=")] {
                if let Some(value) = value {
                    args.push(value);
                    sql.push_str(&format!(" AND e.provider_id {operator} ?{}", args.len()));
                }
            }
            // Skip facts the filter drops before SQLite fetches their values. A
            // correction or an uncertain value is disclosed even on a fact the
            // caller did not ask for, so those reads scan every fact.
            let ranges = (corrections.is_empty() && uncertainty.is_empty())
                .then(|| query.facts.key_ranges())
                .flatten()
                .unwrap_or_default();
            for (index, (from, before)) in ranges.iter().enumerate() {
                args.extend([from as &dyn rusqlite::ToSql, before]);
                sql.push_str(&format!(
                    "{} (e.fact_key >= ?{} AND e.fact_key < ?{})",
                    if index == 0 { " AND (" } else { " OR" },
                    args.len() - 1,
                    args.len()
                ));
            }
            if !ranges.is_empty() {
                sql.push(')');
            }
            sql.push_str(CATALOG_SCAN_ORDER);
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(args.as_slice())?;
            let mut newest = [String::new(), String::new(), String::new()];
            while let Some(row) = rows.next()? {
                let provider_id = row_text(row, 0)?;
                let model_id = row_text(row, 1)?;
                let fact_key = row_text(row, 2)?;
                let identity = [provider_id, model_id, fact_key];
                if newest == identity {
                    // An older value of the fact handled last.
                    continue;
                }
                for (kept, part) in newest.iter_mut().zip(identity) {
                    part.clone_into(kept);
                }
                let fact_key = FactKey::from_stored(fact_key.to_owned());
                if !corrections.is_empty() {
                    let key = (
                        provider_id.to_string(),
                        model_id.to_string(),
                        fact_key.clone(),
                    );
                    if let Some(records) = corrections.get(&key) {
                        // Named rather than dropped. A silently missing fact is
                        // indistinguishable from one the upstream never published.
                        withheld.push(WithheldFact {
                            provider_id: provider_id.to_string(),
                            model_id: model_id.to_string(),
                            fact_key,
                            corrections: records.clone(),
                        });
                        continue;
                    }
                }
                // Uncertain rather than withheld: the value is real and is
                // returned. What is not established is that it was still in force
                // at the read instant.
                if let Some((prior, boundary)) = (!uncertainty.is_empty())
                    .then(|| {
                        uncertainty.get(&(
                            provider_id.to_string(),
                            model_id.to_string(),
                            fact_key.clone(),
                        ))
                    })
                    .flatten()
                {
                    uncertain.push(UncertainFact {
                        provider_id: provider_id.to_string(),
                        model_id: model_id.to_string(),
                        fact_key: fact_key.clone(),
                        superseded_after: *prior,
                        superseded_by: *boundary,
                    });
                }

                insert_streamed_fact(&mut by_model, provider_id, model_id, fact_key, row.get(3)?);
            }
            Ok(())
        })?;

        // Provider reads have always disclosed corrections and uncertainty across
        // the catalog. Probe only exceptional keys outside the value scope so a
        // narrower value query does not silently narrow that envelope.
        if let Some(provider) = provider.filter(|_| other_providers) {
            self.raw_conn(|conn| {
                let sql = format!("{POINT_IN_TIME_SQL} AND e.provider_id = ?3 AND e.model_id = ?4 AND e.fact_key = ?5");
                let mut stmt = conn.prepare(&sql)?;
                let mut exists = |p: &str, m: &str, k: &FactKey| -> rusqlite::Result<bool> {
                    Ok(stmt.query(params![query.source.as_str(), resolved_at.0, p, m, k.as_str()])?.next()?.is_some())
                };
                for ((p, m, k), records) in &corrections {
                    if p != provider && exists(p, m, k)? {
                        withheld.push(WithheldFact { provider_id: p.clone(), model_id: m.clone(), fact_key: k.clone(), corrections: records.clone() });
                    }
                }
                for ((p, m, k), (prior, boundary)) in &uncertainty {
                    if p != provider && !corrections.contains_key(&(p.clone(), m.clone(), k.clone())) && exists(p, m, k)? {
                        uncertain.push(UncertainFact { provider_id: p.clone(), model_id: m.clone(), fact_key: k.clone(), superseded_after: *prior, superseded_by: *boundary });
                    }
                }
                Ok(())
            })?;
            withheld.sort_by(|a, b| {
                (&a.provider_id, &a.model_id, &a.fact_key).cmp(&(
                    &b.provider_id,
                    &b.model_id,
                    &b.fact_key,
                ))
            });
            uncertain.sort_by(|a, b| {
                (&a.provider_id, &a.model_id, &a.fact_key).cmp(&(
                    &b.provider_id,
                    &b.model_id,
                    &b.fact_key,
                ))
            });
        }

        let mut models = Vec::with_capacity(by_model.len());
        for ((provider_id, model_id), facts) in by_model {
            let model = ModelFacts {
                provider_id,
                model_id,
                facts,
            };

            // Presence is decided BEFORE the fact filter, on the full fact set.
            // Filtering first would drop the existence fact for a rates-only
            // read and make every model look retired.
            if query.presence == Presence::PresentOnly && !model.is_present() {
                continue;
            }

            let mut facts = model.facts;
            facts.retain(|k, _| query.facts.admits(k));

            // A model whose every fact was filtered out contributes nothing but
            // its name, and a consumer reading a plane it does not participate
            // in would have to special-case an empty entry.
            if facts.is_empty() {
                continue;
            }

            models.push(ModelFacts {
                provider_id: model.provider_id,
                model_id: model.model_id,
                facts,
            });
        }

        // Withheld facts are reported even when the plane filter would have
        // excluded them.
        //
        // This said "a consumer reading only rates still needs to know a rate
        // was withheld", which cannot demonstrate the rule: a `rate.` filter
        // ADMITS `rate.input`, so that case is identical either way. The case
        // that separates them is a withheld fact on a plane the reader did NOT
        // ask for — read `limit.`, and a withheld `rate.input` either survives
        // or vanishes.
        //
        // Unfiltered is right because `withheld` is a statement about THE
        // MODEL'S RECORD rather than about a plane: fusiform is actively
        // suppressing something here because the stored value is known bad. A
        // consumer reading limits who learns a rate on the same model is under
        // correction has learned how far to trust the limits too.
        //
        // Filtering would make that disclosure depend on which question was
        // asked, and a disclosure you receive only when you happen to ask the
        // matching question is one nobody can rely on.
        Ok(CatalogSnapshot {
            source: query.source,
            resolved_at,
            catalog_version: self.catalog_version()?,
            models,
            withheld,
            uncertain,
        })
    }

    /// Every fact for one model, resolved at an instant.
    ///
    /// Answered by the same query as the full read with an extra predicate,
    /// rather than by a second SQL statement: two statements that must agree
    /// about what "current" means is two places for that meaning to drift.
    pub fn read_model(
        &self,
        source: SourceId,
        provider_id: &str,
        model_id: &str,
        at: Option<Timestamp>,
    ) -> Result<(Option<ModelFacts>, Vec<WithheldFact>), CatalogError> {
        self.with_read_snapshot(|| self.read_model_snapshot(source, provider_id, model_id, at))?
    }

    fn read_model_snapshot(
        &self,
        source: SourceId,
        provider_id: &str,
        model_id: &str,
        at: Option<Timestamp>,
    ) -> Result<(Option<ModelFacts>, Vec<WithheldFact>), CatalogError> {
        #[cfg(feature = "test-support")]
        crate::test_support::count_read("model");
        let resolved_at = self.instant_or_now(at)?;
        let rows = self.point_in_time_rows_for_model(source, provider_id, model_id, resolved_at)?;
        if rows.is_empty() {
            return Ok((None, Vec::new()));
        }

        // Corrections apply here for the same reason they apply to a bulk read,
        // and this path had to be fixed separately because it resolves its own
        // rows. Three surfaces answered "what is this fact now" and each
        // decided about corrections independently; two of them decided wrong.
        let corrections = self.all_corrections_covering(source, resolved_at)?;

        let mut model = ModelFacts {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            facts: rows
                .into_iter()
                .map(|(key, value)| (FactKey::from_stored(key), value))
                .collect(),
        };
        let withheld = model.withhold_corrected(&corrections);

        // A model whose every fact was withheld is not absent: it is a model
        // whose record is known bad. Returning None would report it as never
        // published, which is the misreading this whole path exists to prevent.
        Ok((Some(model), withheld))
    }

    fn point_in_time_rows_for_model(
        &self,
        source: SourceId,
        provider_id: &str,
        model_id: &str,
        at: Timestamp,
    ) -> Result<Vec<(String, String)>, CatalogError> {
        let sql = format!("{POINT_IN_TIME_SQL} AND e.provider_id = ?3 AND e.model_id = ?4");
        let rows = self.raw_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let mapped = stmt
                .query_map(params![source.as_str(), at.0, provider_id, model_id], |r| {
                    Ok((r.get(2)?, r.get(3)?))
                })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        Ok(rows)
    }
}

/// One recorded poll, as an operator reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationRow {
    pub id: i64,
    pub observed_at: Timestamp,
    /// The stored outcome word: changed / unchanged / not_modified / failed.
    pub outcome: String,
    /// Present only on a failure, naming the coarse class.
    pub failure_class: Option<String>,
    pub detail: Option<String>,
    pub normalized_hash: Option<String>,
    pub raw_hash: Option<String>,
    pub duration_ms: Option<i64>,
    /// Eras this poll opened. Zero for a 304, an unchanged document, or a
    /// failure.
    pub eras: i64,
    /// Models this poll saw for the first time, or saw return.
    pub models_arrived: i64,
    /// Models this poll found no longer published.
    pub models_withdrawn: i64,
    /// Facts that moved on a model already known — the count an operator
    /// usually means by "what changed".
    ///
    /// Separate from `eras` because an arriving model writes one era per fact
    /// it has, and measured on real polls that dominates: 96 eras for 19
    /// changes, 61 for 15.
    pub facts_changed: i64,
}

/// One era in a fact's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    pub value_json: String,
    pub boundary_at: Timestamp,
    pub boundary_kind: String,
    /// The other edge of the observation window, when the boundary has one.
    pub prior_observation_at: Option<Timestamp>,
    /// The extent and reason, present only on a `corrected` boundary.
    ///
    /// Carried here rather than left in the row because an operator reading a
    /// history needs to know WHICH interval a correction covers. Reporting the
    /// kind alone records a cause without surfacing it.
    pub correction: Option<crate::CorrectionRecord>,
}

impl HistoryRow {
    /// The interval within which this value became true, when one exists.
    pub fn window(&self) -> Option<(Timestamp, Timestamp)> {
        self.prior_observation_at.map(|p| (p, self.boundary_at))
    }
}

pub(crate) fn history_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryRow> {
    let boundary_at = Timestamp(r.get(1)?);
    let correction = match r.get::<_, Option<String>>(4)? {
        Some(fields_json) => Some(crate::CorrectionRecord {
            corrected_at: boundary_at,
            fields_json,
            affected_from: Timestamp(r.get(5)?),
            affected_until: Timestamp(r.get(6)?),
            reason: r.get(7)?,
        }),
        None => None,
    };
    Ok(HistoryRow {
        value_json: r.get(0)?,
        boundary_at,
        boundary_kind: r.get(2)?,
        prior_observation_at: r.get::<_, Option<i64>>(3)?.map(Timestamp),
        correction,
    })
}

/// The recent polls with each one's composition, newest first.
///
/// The composition comes from the eras each poll opened. A model's arrival and
/// withdrawal are its `existence` eras; every other era belonging to a model
/// that did NOT change existence in the same poll is a fact revision on a model
/// already known.
///
/// # Why one aggregate pass, and no correlated subquery
///
/// The counts are computed by grouping the selected polls' eras once, joined
/// against the set of models whose existence moved in each poll. Any form that
/// evaluates a subquery per era is quadratic in a poll's size, because SQLite
/// re-runs a correlated subquery for every outer row. A poll that adds a fact
/// to every model writes about 17,600 eras; a per-era `NOT EXISTS` took 13.5 s
/// on that one poll on the live store, and a correlated `IN (...)` was no
/// better (17 s), so every `catalog.status` read timed out while the poll was
/// in the window. This form takes about 10 ms for the same polls and returns
/// identical counts. `the_poll_composition_query_has_no_correlated_subquery`
/// holds it to that shape.
pub const RECENT_OBSERVATIONS_SQL: &str = "\
    WITH recent AS ( \
        SELECT o.id, o.observed_at_ms, o.outcome, o.failure_class, o.detail, \
               o.normalized_hash, o.raw_hash, o.duration_ms \
        FROM observation o WHERE o.source = ?1 \
        ORDER BY o.observed_at_ms DESC, o.id DESC LIMIT ?2), \
    moved AS MATERIALIZED ( \
        SELECT DISTINCT x.observation_id, x.provider_id, x.model_id FROM era x \
        WHERE x.observation_id IN (SELECT id FROM recent) \
          AND x.fact_key = 'existence'), \
    counts AS ( \
        SELECT e.observation_id AS oid, COUNT(*) AS eras, \
               SUM(e.fact_key = 'existence' AND e.value_json = '\"present\"') AS arrived, \
               SUM(e.fact_key = 'existence' AND e.value_json = '\"absent\"') AS withdrawn, \
               SUM(m.observation_id IS NULL) AS facts_changed \
        FROM era e LEFT JOIN moved m \
          ON m.observation_id = e.observation_id \
         AND m.provider_id = e.provider_id AND m.model_id = e.model_id \
        WHERE e.observation_id IN (SELECT id FROM recent) \
        GROUP BY e.observation_id) \
    SELECT r.id, r.observed_at_ms, r.outcome, r.failure_class, r.detail, \
           r.normalized_hash, r.raw_hash, r.duration_ms, \
           COALESCE(c.eras, 0), COALESCE(c.arrived, 0), \
           COALESCE(c.withdrawn, 0), COALESCE(c.facts_changed, 0) \
    FROM recent r LEFT JOIN counts c ON c.oid = r.id \
    ORDER BY r.observed_at_ms DESC, r.id DESC";

impl CatalogStore {
    /// The most recent polls, newest first, each with what it actually changed.
    ///
    /// Includes failures and 304s. An operator asking "what has fusiform been
    /// doing" needs the polls that changed nothing most of all: a source that
    /// has been returning 304 for a week and a source that has been failing for
    /// a week look identical from the catalog alone.
    ///
    /// # Why the composition rather than an era count
    ///
    /// Measured over 11 hours of live polling: 72% of era churn was models
    /// ARRIVING AND LEAVING rather than facts changing, because an arriving
    /// model writes one era per fact it has. One real poll wrote 96 eras of
    /// which 19 were genuine changes; another wrote 61 for 15.
    ///
    /// So an era count alone misleads in a consistent direction, and it
    /// misleads most on the busiest polls — exactly the ones an operator looks
    /// at. A model arriving is the upstream publishing something new; a fact
    /// changing on a known model is the upstream REVISING something, and only
    /// the second is what a consumer's cache or a ledger acts on.
    ///
    /// Derived rather than stored: eras carry `observation_id`, so the
    /// breakdown is a property of history rather than a number a writer had to
    /// remember to record. That also makes it correct for polls written before
    /// this existed.
    pub fn recent_observations(
        &self,
        source: SourceId,
        limit: u32,
    ) -> Result<Vec<ObservationRow>, CatalogError> {
        let rows = self.raw_conn(|conn| {
            let mut stmt = conn.prepare(RECENT_OBSERVATIONS_SQL)?;
            let mapped = stmt.query_map(params![source.as_str(), limit], |r| {
                Ok(ObservationRow {
                    id: r.get(0)?,
                    observed_at: Timestamp(r.get(1)?),
                    outcome: r.get(2)?,
                    failure_class: r.get(3)?,
                    detail: r.get(4)?,
                    normalized_hash: r.get(5)?,
                    raw_hash: r.get(6)?,
                    duration_ms: r.get(7)?,
                    eras: r.get(8)?,
                    models_arrived: r.get(9)?,
                    models_withdrawn: r.get(10)?,
                    facts_changed: r.get(11)?,
                })
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        Ok(rows)
    }

    /// Has fusiform ever recorded anything for this provider?
    ///
    /// Includes retired models and every historical era, because the question
    /// is "do I know this name" rather than "is it current". A provider whose
    /// every model was withdrawn is still a name fusiform knows, and telling an
    /// operator otherwise would send them hunting a typo they did not make.
    pub fn provider_is_known(
        &self,
        source: SourceId,
        provider_id: &str,
    ) -> Result<bool, CatalogError> {
        let found: Option<i64> = self.raw_conn(|conn| {
            conn.query_row(
                "SELECT 1 FROM era WHERE source = ?1 AND provider_id = ?2 LIMIT 1",
                params![source.as_str(), provider_id],
                |r| r.get(0),
            )
            .optional()
        })?;
        Ok(found.is_some())
    }

    /// Has fusiform ever recorded anything for this exact model?
    ///
    /// Per `provider_is_known`: history counts, so a withdrawn model is known.
    pub fn model_is_known(
        &self,
        source: SourceId,
        provider_id: &str,
        model_id: &str,
    ) -> Result<bool, CatalogError> {
        let found: Option<i64> = self.raw_conn(|conn| {
            conn.query_row(
                "SELECT 1 FROM era WHERE source = ?1 AND provider_id = ?2 AND model_id = ?3 \
                 LIMIT 1",
                params![source.as_str(), provider_id, model_id],
                |r| r.get(0),
            )
            .optional()
        })?;
        Ok(found.is_some())
    }

    /// Every era for one fact, in chronological order so a reader can follow
    /// the changes from the first era to the latest.
    pub fn fact_history(
        &self,
        source: SourceId,
        provider_id: &str,
        model_id: &str,
        fact: &FactKey,
    ) -> Result<Vec<HistoryRow>, CatalogError> {
        let rows = self.raw_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT value_json, boundary_at_ms, boundary_kind, prior_observation_at_ms, \
                        corrected_fields_json, affected_from_ms, affected_until_ms, \
                        correction_reason \
                 FROM era \
                 WHERE source = ?1 AND provider_id = ?2 AND model_id = ?3 AND fact_key = ?4 \
                 ORDER BY boundary_at_ms ASC",
            )?;
            let mapped = stmt.query_map(
                params![source.as_str(), provider_id, model_id, fact.as_str()],
                history_row,
            )?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        Ok(rows)
    }

    /// The upstream provider label as it stood at an instant, read from one
    /// published model.
    ///
    /// Provider labels are repeated on model eras. Curated rows and aliases
    /// need their own provider's label without reading the entire catalog or
    /// borrowing a target model's provider. All models in a poll receive the
    /// same provider claim, so any published model can supply it. Reading through
    /// `value_at` keeps corrections and withdrawals authoritative; an unknown or
    /// corrected label is omitted rather than borrowed from another row.
    pub fn provider_display_name_at(
        &self,
        source: SourceId,
        provider_id: &str,
        at: Timestamp,
    ) -> Result<Option<String>, CatalogError> {
        let model_id = self.raw_conn(|conn| {
            conn.query_row(
                "SELECT e.model_id FROM era e \
                 WHERE e.source = ?1 AND e.provider_id = ?2 AND e.fact_key = 'existence' \
                   AND e.boundary_at_ms = ( \
                     SELECT MAX(e2.boundary_at_ms) FROM era e2 \
                     WHERE e2.source = e.source AND e2.provider_id = e.provider_id \
                       AND e2.model_id = e.model_id AND e2.fact_key = 'existence' \
                       AND e2.boundary_at_ms <= ?3) \
                   AND e.value_json = '\"present\"' \
                 ORDER BY e.model_id LIMIT 1",
                params![source.as_str(), provider_id, at.0],
                |r| r.get::<_, String>(0),
            )
            .optional()
        })?;
        let Some(model_id) = model_id else {
            return Ok(None);
        };
        let existence = self.value_at(source, provider_id, &model_id, &FactKey::existence(), at)?;
        if existence.value_json() != Some("\"present\"") {
            return Ok(None);
        }
        let label = self.value_at(
            source,
            provider_id,
            &model_id,
            &FactKey::provider("name"),
            at,
        )?;
        Ok(label.value_json().and_then(|raw| {
            serde_json::from_str::<String>(raw)
                .ok()
                .filter(|name| !name.is_empty())
        }))
    }

    /// When the catalog last changed, for one source.
    ///
    /// The newest era's boundary. `None` only when the source has no eras at
    /// all, which is a genuinely empty store rather than a quiet one.
    ///
    /// Exists so a restarted process can adopt this instant instead of
    /// reporting that it has never written. The write clock lives in an atomic
    /// that a restart empties, and a store holding 68,000 eras reporting "no
    /// write ever" is the same defect as the staleness clock resetting: the
    /// atomic describes the process, and an operator reads it as describing the
    /// catalog.
    pub fn newest_era_boundary(&self, source: SourceId) -> Result<Option<Timestamp>, CatalogError> {
        let at = self.raw_conn(|conn| {
            conn.query_row(
                "SELECT MAX(boundary_at_ms) FROM era WHERE source = ?1",
                params![source.as_str()],
                |r| r.get::<_, Option<i64>>(0),
            )
        })?;
        Ok(at.map(Timestamp))
    }

    /// How many polls have ever failed, and when the most recent one was.
    ///
    /// # Why this is durable and `process_consecutive_failures` is not
    ///
    /// The streak is a CURRENT-STATE gauge: it resets on the first success, so
    /// reading health at 09:00 after a failure at 02:00 that recovered by 03:00
    /// reports zero — indistinguishable from nothing ever having gone wrong.
    /// That is correct for "is fusiform failing NOW" and useless for "has
    /// fusiform ever failed", and only the second question survives the
    /// operator not being present while the event holds.
    ///
    /// BROCA found the same shape in their own refusal gauge tonight and fixed
    /// it by adding a total. The general form is my own rare-event argument
    /// turned on an instrument rather than an experiment: AN INSTRUMENT THAT
    /// ONLY READS DURING THE EVENT IS ONLY AS GOOD AS THE ODDS SOMEONE IS
    /// LOOKING AT THE RIGHT MOMENT.
    ///
    /// Read from the observation table rather than counted in an atomic,
    /// because the count must survive a restart — a process-scoped total would
    /// have exactly the gap it exists to close, one level up. The live store
    /// holds one failed poll, network class, from 2026-08-13 08:19:38Z: outside
    /// the default ten-poll status window and invisible in every health metric.
    pub fn failure_history(
        &self,
        source: SourceId,
    ) -> Result<(i64, Option<Timestamp>, Option<fusiform_core::FailureClass>), CatalogError> {
        // The CLASS comes with the count and the instant, from the same row.
        //
        // Health already reports `last_failure_class`, and that field clears
        // with the failure streak — correct for "what is failing now", null for
        // a failure that healed. So the durable half said "1 failure, 23 hours
        // ago" and could not say WHAT KIND, which is the reading that decides
        // whether an operator investigates the upstream or the payload.
        //
        // Measured on the live module after the durable count shipped:
        //   failures_ever: 1, last_failure_age_ms: 84628131,
        //   last_failure_class: null
        //
        // The correlated subquery rather than a GROUP BY, because the class
        // belongs to the NEWEST failure specifically and a grouped query would
        // silently pick an arbitrary one when classes differ.
        let row = self.raw_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*), MAX(observed_at_ms), \
                        (SELECT failure_class FROM observation \
                          WHERE source = ?1 AND outcome = 'failed' \
                          ORDER BY observed_at_ms DESC LIMIT 1) \
                 FROM observation \
                 WHERE source = ?1 AND outcome = 'failed'",
                params![source.as_str()],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
        })?;
        // Decoded through the store's own mapping rather than by the caller,
        // so a reader never re-parses a word this crate wrote.
        Ok((
            row.0,
            row.1.map(Timestamp),
            row.2.as_deref().and_then(crate::failure_class_from_stored),
        ))
    }

    /// How many eras the store holds, for one source.
    pub fn era_count(&self, source: SourceId) -> Result<i64, CatalogError> {
        let n = self.raw_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM era WHERE source = ?1",
                params![source.as_str()],
                |r| r.get::<_, i64>(0),
            )
        })?;
        Ok(n)
    }
}

/// The newest instant that a signed release gave to something it put in force, or
/// NULL in a store without releases.
///
/// The store doesn't keep when a release was published, but every release dates what
/// it changes: upstream facts by its observation, curation by its publication. No
/// release is published before an earlier one, so the last row of each table has the
/// newest date, and no table is scanned.
///
/// Only rows that releases wrote count. Grades, marks and corrections made on this
/// computer have its clock's time, so they would hold "now" in the future after a
/// clock that once ran ahead. Grades and marks have tables of their own, and
/// corrections are among the eras, which are left out: the observation has the same
/// date. Of the observations, a release writes `changed` ones. The query repeats the
/// condition of the partial index `observation_confirming` as well, so that SQLite can
/// use it and never visits failed polls.
///
/// `plan_price_era` is left out too. Its rows have the vendor's dates, some of them
/// in the future, and a price must not start early.
pub const NEWEST_SIGNED_CHANGE_SQL: &str = "SELECT MAX(at_ms) FROM ( \
     SELECT (SELECT observed_at_ms FROM observation WHERE source = 'models.dev' \
             AND outcome IN ('changed', 'unchanged', 'not_modified', 'seeded') \
             AND outcome = 'changed' ORDER BY observed_at_ms DESC LIMIT 1) AS at_ms \
     UNION ALL SELECT recorded_at_ms FROM store_document_era \
         WHERE id = (SELECT MAX(id) FROM store_document_era) \
     UNION ALL SELECT boundary_at_ms FROM curated_model_era \
         WHERE id = (SELECT MAX(id) FROM curated_model_era) \
     UNION ALL SELECT boundary_at_ms FROM fact_override_era \
         WHERE id = (SELECT MAX(id) FROM fact_override_era) \
     UNION ALL SELECT recorded_at_ms FROM cache_lifetime_era \
         WHERE id = (SELECT MAX(id) FROM cache_lifetime_era) \
     UNION ALL SELECT recorded_at_ms FROM quality_grade_era \
         WHERE id = (SELECT MAX(id) FROM quality_grade_era) \
     UNION ALL SELECT recorded_at_ms FROM model_mark_era \
         WHERE id = (SELECT MAX(id) FROM model_mark_era) \
     UNION ALL SELECT recorded_at_ms FROM effort_grade_era \
         WHERE id = (SELECT MAX(id) FROM effort_grade_era) \
     UNION ALL SELECT recorded_at_ms FROM workload_effort_era \
         WHERE id = (SELECT MAX(id) FROM workload_effort_era)) \
     WHERE EXISTS (SELECT 1 FROM store_release)";

impl CatalogStore {
    /// See [`NEWEST_SIGNED_CHANGE_SQL`].
    pub fn newest_signed_change(&self) -> Result<Option<Timestamp>, CatalogError> {
        self.raw_conn(|conn| {
            conn.prepare_cached(NEWEST_SIGNED_CHANGE_SQL)?
                .query_row([], |row| row.get::<_, Option<i64>>(0))
        })
        .map(|at| at.map(Timestamp))
    }

    /// What a read without a date takes as now: the clock, or the newest signed
    /// change if the clock is behind it.
    ///
    /// A new computer has nothing from before the signed snapshot, so a read by a
    /// clock that is a day behind would find no models at all. An older computer
    /// would serve the prices of a day ago while it holds the newest ones.
    pub fn read_instant(&self, clock_ms: i64) -> Result<Timestamp, CatalogError> {
        let clock = Timestamp(clock_ms);
        Ok(self
            .newest_signed_change()?
            .map_or(clock, |at| at.max(clock)))
    }

    fn instant_or_now(&self, at: Option<Timestamp>) -> Result<Timestamp, CatalogError> {
        at.map_or_else(|| self.read_instant(now_ms()), Ok)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Borrow identities until a model changes instead of allocating them per fact.
pub(crate) fn row_text<'a>(row: &'a rusqlite::Row<'_>, column: usize) -> rusqlite::Result<&'a str> {
    row.get_ref(column)?.as_str().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

pub(crate) fn insert_streamed_fact(
    models: &mut BTreeMap<(String, String), BTreeMap<FactKey, String>>,
    provider: &str,
    model: &str,
    key: FactKey,
    value: String,
) {
    // Both callers order by provider and model, so every model's facts are
    // contiguous and its identity needs allocating only once.
    if let Some(mut entry) = models.last_entry() {
        if entry.key().0 == provider && entry.key().1 == model {
            entry.get_mut().insert(key, value);
            return;
        }
    }
    models
        .entry((provider.to_string(), model.to_string()))
        .or_default()
        .insert(key, value);
}
