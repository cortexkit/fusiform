//! Serve a prefix of the published charge-basis timeline.

use fusiform_protocol::ChargeBasisWire;
use fusiform_store::{CatalogError, CatalogStore};

pub(crate) fn at(store: &CatalogStore, at: i64) -> Result<Vec<ChargeBasisWire>, CatalogError> {
    // Publication can lag establishment. The current document holds the
    // whole vendor timeline and its row dates, not the publication date,
    // decide where to cut a dated reply.
    let Some(doc) = store.store_document_at("charge-basis", i64::MAX)? else {
        return Ok(Vec::new());
    };
    let (rows, rejects) = fusiform_curate::charge_basis::load_stored_reporting_rejects(&doc);
    for reject in rejects {
        eprintln!("fusiform: charge-basis: {reject}");
    }
    Ok(timeline_at(rows, at))
}

fn timeline_at(mut rows: Vec<ChargeBasisWire>, at: i64) -> Vec<ChargeBasisWire> {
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
        let (rows, rejects) = fusiform_curate::charge_basis::load_stored_reporting_rejects(doc);
        assert!(rejects.is_empty(), "{}", rejects.join("\n"));
        let now = crate::route::now_ms();
        for row in timeline_at(rows, now)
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
    }
}
