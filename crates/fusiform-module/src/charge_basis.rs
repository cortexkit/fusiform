//! Resolve the published charge-basis timelines at the requested instant.

use std::collections::BTreeMap;

use fusiform_curate::charge_basis::{ChargeBasisRows, PlanChargeBasis};
use fusiform_protocol::ChargeBasisWire;
use fusiform_store::{CatalogError, CatalogStore};

pub(crate) fn load(store: &CatalogStore) -> Result<ChargeBasisRows, CatalogError> {
    // Publication can lag establishment. The current document holds the
    // whole vendor timeline and its row dates, not the publication date,
    // decide where to cut a dated reply.
    let Some(doc) = store.store_document_at("charge-basis", i64::MAX)? else {
        return Ok(ChargeBasisRows::default());
    };
    // Publication validates plan membership. The route joins only to plan rows
    // that actually exist at the requested instant, including on dated reads.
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

pub(crate) fn timeline_at(mut rows: Vec<ChargeBasisWire>, at: i64) -> Vec<ChargeBasisWire> {
    rows.retain(|row| row.established_at_ms <= at);
    rows.sort_by(|a, b| key(a).cmp(&key(b)));
    for i in 1..rows.len() {
        let (provider, method, date) = key(&rows[i]);
        let (previous_provider, previous_method, _) = key(&rows[i - 1]);
        if (provider, method) == (previous_provider, previous_method) {
            rows[i - 1].until_ms = Some(date);
        }
    }
    rows
}

fn key(row: &ChargeBasisWire) -> (&str, &str, i64) {
    (&row.provider_id, &row.auth_method.0, row.established_at_ms)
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
