//! Resolve the published charge-basis timelines at the requested instant.

use std::collections::BTreeMap;

use fusiform_curate::charge_basis::{ChargeBasisRows, PlanChargeBasis};
use fusiform_protocol::{ChargeBasisWire, PlanChargeBasisWire};
use fusiform_store::{CatalogError, CatalogStore};

pub(crate) fn load(store: &CatalogStore) -> Result<ChargeBasisRows, CatalogError> {
    // Publication can lag establishment. The current document holds the
    // whole vendor timeline and its row dates, not the publication date,
    // decide where to cut a dated reply.
    let Some(doc) = store.store_document_at("charge-basis", i64::MAX)? else {
        return Ok(ChargeBasisRows::default());
    };
    // Publication validates plan membership. The full timeline can include
    // claims for plans without a price row in force at the read instant.
    let (rows, rejects) =
        fusiform_curate::charge_basis::load_stored_reporting_rejects(&doc, |_, _| true);
    for reject in rejects {
        eprintln!("fusiform: charge-basis: {reject}");
    }
    Ok(rows)
}

pub(crate) fn plans_at(
    rows: &[PlanChargeBasis],
    at: i64,
) -> BTreeMap<(&str, &str), &PlanChargeBasis> {
    let mut plans: BTreeMap<_, &PlanChargeBasis> = BTreeMap::new();
    for row in rows.iter().filter(|row| row.established_at_ms <= at) {
        let key = (row.provider_id.as_str(), row.tier.as_str());
        match plans.entry(key) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(row);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                if slot.get().established_at_ms < row.established_at_ms {
                    slot.insert(row);
                }
            }
        }
    }
    plans
}

pub(crate) fn timeline_at(rows: Vec<ChargeBasisWire>, at: i64) -> Vec<ChargeBasisWire> {
    clip_timeline(
        rows,
        at,
        |row| (&row.provider_id, &row.auth_method.0, row.established_at_ms),
        |row, date| row.until_ms = Some(date),
    )
}

pub(crate) fn plan_timeline_at(rows: Vec<PlanChargeBasis>, at: i64) -> Vec<PlanChargeBasisWire> {
    let rows = rows
        .into_iter()
        .map(|row| PlanChargeBasisWire {
            provider_id: row.provider_id,
            tier: row.tier,
            basis: row.basis,
            established_at_ms: row.established_at_ms,
            until_ms: None,
            review_by_ms: row.review_by_ms,
            source: row.source,
        })
        .collect();
    clip_timeline(
        rows,
        at,
        |row| (&row.provider_id, &row.tier, row.established_at_ms),
        |row, date| row.until_ms = Some(date),
    )
}

fn clip_timeline<T>(
    mut rows: Vec<T>,
    at: i64,
    key: impl Fn(&T) -> (&str, &str, i64),
    set_end: impl Fn(&mut T, i64),
) -> Vec<T> {
    rows.retain(|row| key(row).2 <= at);
    rows.sort_by(|a, b| key(a).cmp(&key(b)));
    for i in 1..rows.len() {
        let (provider, method, date) = key(&rows[i]);
        let (previous_provider, previous_method, _) = key(&rows[i - 1]);
        if (provider, method) == (previous_provider, previous_method) {
            set_end(&mut rows[i - 1], date);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hand_kept_charge_basis_is_within_its_review_dates() {
        let doc = include_str!("../data/charge-basis.json");
        let prices = serde_json::from_str(include_str!("../data/plan-prices.json")).unwrap();
        let (rows, rejects) = fusiform_curate::charge_basis::load_stored_reporting_rejects(
            doc,
            fusiform_curate::plan_prices::known_keys(Some(&prices)),
        );
        assert!(rejects.is_empty(), "{}", rejects.join("\n"));
        let now = crate::route::now_ms();
        for row in timeline_at(rows.entries, now)
            .into_iter()
            .filter(|row| row.until_ms.is_none())
        {
            assert!(
                row.review_by_ms.is_some_and(|review_by| review_by >= now),
                "{}/{}: re-verify {} and update the review date, or withdraw the claim",
                row.provider_id,
                row.auth_method.0,
                row.source.source_ref,
            );
        }
        for ((provider, tier), row) in plans_at(&rows.plans, now) {
            assert!(
                row.review_by_ms.is_some_and(|review_by| review_by >= now),
                "{provider}/{tier}: re-verify {} and update the review date, or withdraw the claim",
                row.source.source_ref,
            );
        }
    }
}
