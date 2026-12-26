//! Recording that fusiform's own record was wrong.
//!
//! # What an operator supplies, and what they must not
//!
//! A correction is a human diagnosis. Only a person knows that a parser
//! misread a field, which facts it touched, and when the bad reading started
//! and stopped. So the operator supplies **which facts, what window, and why**.
//!
//! They do **not** supply a value. That is the whole design of this module.
//!
//! The reason is in the design note's definition of the interval:
//! `affected_until` is *when the fix deployed and fusiform stopped recording
//! the bad value*. By the time anyone writes a correction, the parser is fixed
//! and a subsequent poll has already re-normalized the document and written the
//! right value as an ordinary observed era. The present is healed by the fix;
//! what remains wrong is the record of the past.
//!
//! So a correction MARKS A WINDOW. It never edits a value. An operator-supplied
//! value would be indistinguishable, in the store, from an operator quietly
//! changing what the catalog asserts — and there would be no way afterwards to
//! tell a repair from an opinion.
//!
//! # The case where marking the past is not enough
//!
//! If the value currently in force was itself established inside the bad
//! window, the fix has not healed anything: reads at *now* fall outside the
//! corrected interval and return the bad value unmarked. Writing the correction
//! anyway would produce a store that looks repaired and still serves the defect
//! as current.
//!
//! That case is refused, with the instruction that resolves it: poll first. A
//! poll re-normalizes the live document through the fixed parser and writes the
//! right value, after which the correction marks a window that no longer
//! contains the present.

use std::collections::BTreeMap;

use fusiform_core::upstream_facts::price_correction_field;
use fusiform_core::{BoundaryKind, Correction, FieldId, SourceId, Timestamp};
use rusqlite::{params, OptionalExtension};

use crate::{CatalogError, CatalogStore, FactKey, NewEra};

/// What a correction would do, resolved against the store before anything is
/// written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrectionPlan {
    /// One entry per fact, each carrying the value that stays in force.
    pub rows: Vec<PlannedCorrection>,
    /// The extent every row will carry.
    pub fields: Vec<FieldId>,
    pub affected_from: Timestamp,
    pub affected_until: Timestamp,
    pub reason: String,
}

/// One fact a correction would mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedCorrection {
    pub provider_id: String,
    pub model_id: String,
    pub fact_key: FactKey,
    /// The value that remains in force. Read from the store, never supplied.
    pub value_json: String,
    /// When the era carrying that value was established.
    ///
    /// Shown so an operator can see the fix landed before they commit: a
    /// boundary inside the corrected window is the refused case below.
    pub current_since: Timestamp,
    // The newest boundary including corrections, because another correction can
    // change the history without changing the value in force.
    expected_boundary: Timestamp,
}

/// Why a correction cannot be written.
///
/// Each variant carries what an operator needs to resolve it without reading
/// this file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorrectionRefusal {
    /// A named field has no single fact key, or that key has another field.
    NotAddressable { field: FieldId },
    /// The fact has no history at all, so there is nothing to correct.
    ///
    /// Almost always a typo in the model or provider id, and writing the
    /// correction anyway would create a fact whose only era is a correction to
    /// a value that was never recorded.
    NoSuchFact {
        provider_id: String,
        model_id: String,
        fact_key: FactKey,
    },
    /// The entire correction window precedes the first recorded value.
    NoValueByWindowEnd {
        fact_key: FactKey,
        affected_until: Timestamp,
    },
    /// The value in force was already in force during the window.
    ///
    /// Either it was established inside the window — so the fix has not reached
    /// the current value, and marking the past leaves the present serving the
    /// defect unmarked — or it began before the window and spans it, meaning
    /// nothing changed and there is no repaired value for the correction to sit
    /// behind.
    PresentStillAffected {
        fact_key: FactKey,
        current_since: Timestamp,
    },
    /// The value did not change across the window, so withholding it would
    /// remove a correct answer.
    ///
    /// A correction's remedy is to WITHHOLD the recorded value: reads inside
    /// the interval refuse rather than serve it. That is right when the value
    /// was wrong, which is the defect this mechanism was built for — the
    /// commons tier rows recorded a threshold of 0 and a consumer must not use
    /// them.
    ///
    /// It is wrong when the VALUE is fine and only the BOUNDARY is a fiction.
    /// On 2026-08-16 fusiform wrote 17,455 eras whose values are identical on
    /// both sides of the boundary, because a serialization change was compared
    /// as a value change. Correcting one of those would replace a spurious
    /// change event with a refusal to answer — strictly worse, since the value
    /// was serving correctly and afterwards nothing would.
    ///
    /// Detected by comparing every value recorded in the window, and the one in
    /// force when it starts, against what is in force now. All equal means the
    /// correction has no repaired value to sit behind, and the operator is
    /// describing a boundary defect that this mechanism does not repair.
    ValueUnchangedAcrossWindow {
        fact_key: FactKey,
        value_json: String,
    },
    /// An identical correction is already recorded.
    ///
    /// Refused rather than deduplicated, because a second identical correction
    /// is either a double-submit or a misunderstanding of what the first one
    /// did, and both are worth stopping.
    AlreadyRecorded { fact_key: FactKey },
}

impl std::fmt::Display for CorrectionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAddressable {
                field: FieldId::RateKey { key },
            } => match price_correction_field(key) {
                Some(older) => write!(
                    f,
                    "{key} already has the correction field {}; use that one",
                    serde_json::to_string(&older).map_err(|_| std::fmt::Error)?
                ),
                None => write!(f, "{key:?} is not a price key of the upstream catalog"),
            },
            Self::NotAddressable { field } => write!(
                f,
                "{field:?} names no single fact; name a wrong price by its fact key, \
                 for example {{\"field\":\"rate_key\",\"key\":\"rate.input.above_context.200000\"}}"
            ),
            Self::NoSuchFact {
                provider_id,
                model_id,
                fact_key,
            } => write!(
                f,
                "{provider_id}/{model_id} has no history for {}; check the \
                 provider and model ids",
                fact_key.as_str()
            ),
            Self::NoValueByWindowEnd {
                fact_key,
                affected_until,
            } => write!(
                f,
                "{}: no value was recorded at or before the correction window's end ({})",
                fact_key.as_str(),
                affected_until.0
            ),
            Self::ValueUnchangedAcrossWindow {
                fact_key,
                value_json,
            } => write!(
                f,
                "{} held only {value_json} in that window and serves the same \
                 now, so a correction would withhold a value that is right. If \
                 the defect is a boundary that should not exist, this command \
                 cannot repair it: the value stands and the finding records the \
                 instant",
                fact_key.as_str()
            ),
            Self::PresentStillAffected {
                fact_key,
                current_since,
            } => write!(
                f,
                "{}: the value in force was recorded at {}, which is before the \
                 end of the window being corrected — so the same value was in \
                 force during the window and is still being served. Either the \
                 fix has not reached the current value, or nothing changed and \
                 there is nothing to correct. Poll first, then correct.",
                fact_key.as_str(),
                current_since.0
            ),
            Self::AlreadyRecorded { fact_key } => write!(
                f,
                "{}: an identical correction is already recorded",
                fact_key.as_str()
            ),
        }
    }
}

/// Resolve a correction against the store without writing anything.
///
/// Every refusal is collected rather than returned on the first failure: an
/// operator correcting six facts wants all six problems at once, not six
/// round trips.
#[allow(clippy::too_many_arguments)]
pub fn plan_correction(
    store: &CatalogStore,
    source: SourceId,
    provider_id: &str,
    model_id: &str,
    fields: &[FieldId],
    affected_from: Timestamp,
    affected_until: Timestamp,
    reason: &str,
    now: Timestamp,
) -> Result<Result<CorrectionPlan, Vec<CorrectionRefusal>>, CatalogError> {
    let mut refusals = Vec::new();
    let mut rows = Vec::new();

    // Resolve every field to a fact key first, so a typo in one field does not
    // hide problems with the others.
    let mut keys: BTreeMap<FactKey, FieldId> = BTreeMap::new();
    for field in fields {
        match FactKey::for_field(field.clone()) {
            Some(key) => {
                keys.insert(key, field.clone());
            }
            None => refusals.push(CorrectionRefusal::NotAddressable {
                field: field.clone(),
            }),
        }
    }

    for fact_key in keys.keys() {
        // The value in force now, read rather than supplied.
        let current = claim_at(store, source, provider_id, model_id, fact_key, now)?;
        let Some(current) = current else {
            refusals.push(CorrectionRefusal::NoSuchFact {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
                fact_key: fact_key.clone(),
            });
            continue;
        };

        // The era in force must have begun at or after the end of the window.
        //
        // `affected_until` is when the fix landed and fusiform stopped recording
        // the bad value, so the era carrying the good value begins there or
        // later. Anything earlier means the era in force was ALSO in force
        // during the window — the same value, still being served — and marking
        // that window wrong while serving the identical value now is incoherent.
        //
        // This covers two cases that look different and are one:
        //
        // - The era began INSIDE the window. The fix has not reached the current
        //   value; a read at now falls outside the corrected interval and still
        //   returns the defect, unmarked.
        // - The era began BEFORE the window and spans it. Nothing changed at
        //   all, so either the value is still wrong (and the correction is
        //   premature) or it was never wrong.
        //
        // The first version of this check tested only the first case, and the
        // second slipped through: a fact whose value has not moved since the
        // seed would have accepted a correction and then refused reads inside a
        // window whose value it was still serving. Found by driving a real
        // correction against a live daemon, not by reading.
        //
        // At-or-after rather than strictly after, because the good era begins
        // exactly at `affected_until` in the ordinary case. Reads use a closed
        // interval, so a read at exactly that instant refuses even though the
        // good value took effect then — over-inclusive by one instant, in the
        // direction the design asks for: an over-inclusive partition costs
        // review time, an under-inclusive one converts an unknown into a false
        // clean bill.
        if current.boundary_at < affected_until {
            refusals.push(CorrectionRefusal::PresentStillAffected {
                fact_key: fact_key.clone(),
                current_since: current.boundary_at,
            });
            continue;
        }

        // A correction WITHHOLDS. So there must be something wrong to withhold.
        //
        // Refuse if every value in the window restates the current claim.
        // Equal endpoints alone do not establish this: a transient bad value
        // may have been recorded and then replaced with the original value.
        //
        // The case is real: the 17,455 eras of 2026-08-16 all carry identical
        // values on both sides. See `ValueUnchangedAcrossWindow`.
        let entering = claim_at(
            store,
            source,
            provider_id,
            model_id,
            fact_key,
            affected_from,
        )?;
        // The window may start before the first record of the fact, but it
        // must reach an instant at which the fact was recorded; otherwise
        // there is nothing to correct.
        if entering.is_none()
            && claim_at(
                store,
                source,
                provider_id,
                model_id,
                fact_key,
                affected_until,
            )?
            .is_none()
        {
            refusals.push(CorrectionRefusal::NoValueByWindowEnd {
                fact_key: fact_key.clone(),
                affected_until,
            });
            continue;
        }
        let entering_differs = entering.is_some_and(|entering| {
            !crate::ingest::states_the_same_upstream_claim(
                &entering.value_json,
                &current.value_json,
            )
        });
        if !entering_differs
            && !window_contains_different_claim(
                store,
                source,
                provider_id,
                model_id,
                fact_key,
                affected_from,
                affected_until,
                &current.value_json,
            )?
        {
            refusals.push(CorrectionRefusal::ValueUnchangedAcrossWindow {
                fact_key: fact_key.clone(),
                value_json: current.value_json.clone(),
            });
            continue;
        }

        // An identical correction already recorded.
        let existing = store.corrections_covering(
            source,
            provider_id,
            model_id,
            fact_key,
            // Any instant inside the window finds a correction covering it.
            affected_from,
        )?;
        if existing.iter().any(|c| {
            c.affected_from == affected_from
                && c.affected_until == affected_until
                && c.reason == reason
        }) {
            refusals.push(CorrectionRefusal::AlreadyRecorded {
                fact_key: fact_key.clone(),
            });
            continue;
        }

        rows.push(PlannedCorrection {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            fact_key: fact_key.clone(),
            value_json: current.value_json,
            current_since: current.boundary_at,
            expected_boundary: current.latest_boundary,
        });
    }

    if !refusals.is_empty() {
        return Ok(Err(refusals));
    }

    Ok(Ok(CorrectionPlan {
        rows,
        fields: keys.into_values().collect(),
        affected_from,
        affected_until,
        reason: reason.to_string(),
    }))
}

struct ClaimAt {
    value_json: String,
    boundary_at: Timestamp,
    latest_boundary: Timestamp,
}

fn claim_at(
    store: &CatalogStore,
    source: SourceId,
    provider: &str,
    model: &str,
    fact: &FactKey,
    at: Timestamp,
) -> Result<Option<ClaimAt>, CatalogError> {
    store.raw_conn(|conn| claim_in(conn, source, provider, model, fact, at))
}

fn claim_in(
    conn: &rusqlite::Connection,
    source: SourceId,
    provider: &str,
    model: &str,
    fact: &FactKey,
    at: Timestamp,
) -> rusqlite::Result<Option<ClaimAt>> {
    // A correction restates a value, so only a non-correction era establishes
    // when the claim took effect. Read the newest boundary in the same SQL
    // snapshot so the writer's check cannot pair a stale value with a newer era.
    conn.query_row(
        "SELECT value_json, boundary_at_ms, (\
             SELECT MAX(boundary_at_ms) FROM era WHERE source = ?1 AND provider_id = ?2 \
               AND model_id = ?3 AND fact_key = ?4 AND boundary_at_ms <= ?5\
         ) FROM era WHERE source = ?1 AND provider_id = ?2 AND model_id = ?3 \
           AND fact_key = ?4 AND boundary_at_ms <= ?5 AND boundary_kind <> 'corrected' \
         ORDER BY boundary_at_ms DESC LIMIT 1",
        params![source.as_str(), provider, model, fact.as_str(), at.0],
        |row| {
            Ok(ClaimAt {
                value_json: row.get(0)?,
                boundary_at: Timestamp(row.get(1)?),
                latest_boundary: Timestamp(row.get(2)?),
            })
        },
    )
    .optional()
}

#[allow(clippy::too_many_arguments)]
fn window_contains_different_claim(
    store: &CatalogStore,
    source: SourceId,
    provider: &str,
    model: &str,
    fact: &FactKey,
    from: Timestamp,
    until: Timestamp,
    current: &str,
) -> Result<bool, CatalogError> {
    store.raw_conn(|conn| {
        let mut stmt = conn.prepare_cached(
            "SELECT value_json FROM era WHERE source = ?1 AND provider_id = ?2 AND model_id = ?3 \
             AND fact_key = ?4 AND boundary_at_ms > ?5 AND boundary_at_ms <= ?6 \
             AND boundary_kind <> 'corrected'",
        )?;
        let mut rows = stmt.query(rusqlite::params![
            source.as_str(),
            provider,
            model,
            fact.as_str(),
            from.0,
            until.0
        ])?;
        while let Some(row) = rows.next()? {
            let claim: String = row.get(0)?;
            if !crate::ingest::states_the_same_upstream_claim(&claim, current) {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

/// Write a planned correction, refusing if the store moved since it was
/// planned.
///
/// Takes a plan rather than the raw arguments, so the rows written are the rows
/// that were shown. That is the safe half of the decision, and on its own it is
/// dangerous: the poll loop writes to the same store on a 30-minute cadence,
/// and an operator reading a preview before typing `--commit` easily takes
/// longer than nothing.
///
/// Measured with a probe. A poll landing between plan and apply left the plan
/// carrying a value that was no longer current, and applying it wrote that
/// stale value at a LATER boundary — so the correction silently reverted a real
/// upstream reprice, and did it wearing a `Corrected` boundary that reads as a
/// repair. The one thing this module exists not to do, reached through the
/// mechanism chosen to prevent it.
///
/// So the plan is a compare-and-swap: every row remembers the value in force, its
/// boundary and the newest boundary when it was planned, and this refuses if one
/// of them changed. Refusing is
/// correct rather than conservative — the operator's diagnosis was made against
/// a catalog state that no longer exists, and re-planning shows them what
/// actually changed.
pub fn apply_correction(
    store: &CatalogStore,
    source: SourceId,
    plan: &CorrectionPlan,
    now: Timestamp,
) -> Result<usize, CatalogError> {
    let correction = Correction {
        fields: plan.fields.clone(),
        affected_from: plan.affected_from,
        affected_until: plan.affected_until,
        reason: plan.reason.clone(),
    };

    let eras: Vec<NewEra> = plan
        .rows
        .iter()
        .map(|row| NewEra {
            source,
            provider_id: row.provider_id.clone(),
            model_id: row.model_id.clone(),
            fact_key: row.fact_key.clone(),
            // The value already in force. A correction marks a window; it does
            // not change what the catalog currently asserts.
            value_json: row.value_json.clone(),
            boundary_at: now,
            boundary_kind: BoundaryKind::Corrected(correction.clone()),
            observation_id: None,
        })
        .collect();

    // One transaction. A half-applied correction would mark some facts of a
    // single defect and leave the rest reading clean, which is worse than
    // marking none: a consumer partitioning on the extent would believe the
    // unmarked facts were checked and found good.
    store.append_correction_eras(source, &eras, &plan.rows, now)
}

pub(crate) fn check_expected_eras_in(
    tx: &rusqlite::Transaction<'_>,
    source: SourceId,
    expected: &[PlannedCorrection],
    now: Timestamp,
) -> rusqlite::Result<Result<(), CatalogError>> {
    // The check must see the writer's view: a poll can commit after a reader
    // checks the plan but before the correction starts its write transaction.
    for row in expected {
        let current = claim_in(
            tx,
            source,
            &row.provider_id,
            &row.model_id,
            &row.fact_key,
            now,
        )?;
        // The value alone is not enough: another correction may have opened a new
        // era holding the same one. The newest boundary alone is not enough either:
        // a signed change observed before a correction can arrive after it, and
        // then only the claim behind that correction moves.
        if current.as_ref().is_some_and(|current| {
            current.latest_boundary == row.expected_boundary
                && current.boundary_at == row.current_since
                && current.value_json == row.value_json
        }) {
            continue;
        }
        let current = current.map_or_else(
            || "no longer recorded".into(),
            |c| {
                format!(
                    "now since {}, with the newest boundary at {}",
                    c.boundary_at.0, c.latest_boundary.0
                )
            },
        );
        return Ok(Err(CatalogError::Invariant(format!(
            "{}/{} {}: the catalog changed after this correction was planned \
             — the value in force was recorded at {}, with the newest boundary at {}, \
             and is {}. Applying the plan would write the old value back and revert \
             that change. Re-run without --commit to see the current state.",
            row.provider_id,
            row.model_id,
            row.fact_key.as_str(),
            row.current_since.0,
            row.expected_boundary.0,
            current
        ))));
    }
    Ok(Ok(()))
}
