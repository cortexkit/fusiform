use fusiform_protocol::CreditBillingWire;
use fusiform_store::{CatalogError, CatalogStore};

/// A cached reply already needs to know when each scheduled change begins.
pub(crate) fn timeline(store: &CatalogStore) -> Result<Vec<CreditBillingWire>, CatalogError> {
    let Some(doc) = store.store_document_at("credit-billing", i64::MAX)? else {
        return Ok(Vec::new());
    };
    // Signed replay counts unreadable rows as skips before writing the document.
    let (rows, _) = fusiform_curate::credit_billing::load_stored_reporting_rejects(&doc);
    Ok(with_ends(rows))
}

fn with_ends(rows: Vec<CreditBillingWire>) -> Vec<CreditBillingWire> {
    crate::charge_basis::finish_timeline(
        rows,
        |row| (&row.provider_id, &row.auth_method.0, row.established_at_ms),
        |row, date| row.until_ms = Some(date),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn credit_billing_sources_are_within_review_dates() {
        let (rows, rejects) = fusiform_curate::credit_billing::load_where(
            include_str!("../data/credit-billing.json"),
            |_| true,
        );
        assert!(rejects.is_empty(), "{rejects:?}");
        assert!(!rows.is_empty());
        let now = crate::route::now_ms();
        for row in super::with_ends(rows)
            .into_iter()
            .filter(|row| row.until_ms.is_none_or(|end| end > now))
        {
            assert!(
                row.review_by_ms.is_some_and(|date| date >= now),
                "{}/{}: re-verify {} and update the review date, or withdraw the claim",
                row.provider_id,
                row.auth_method.0,
                row.source.source_ref
            );
        }
    }
}
