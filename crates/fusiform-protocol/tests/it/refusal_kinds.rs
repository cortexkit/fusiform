//! Every refusal code a producer emits maps to its own kind.
//!
//! A consumer acts on the KIND, not the string: a deliberate refusal read as
//! Malformed tells the caller their request is broken when it was understood
//! and declined. The unit tests beside `RefusalKind::of` assert only that
//! no_coverage and bad_request differ and that an unknown code is not
//! retryable, so any code could move to another non-retryable kind unnoticed.
//! This pins the whole table.

use fusiform_protocol::refusal::{
    RefusalKind, CODE_BAD_REQUEST, CODE_CATALOG_CHANGED, CODE_CATALOG_WITHDRAWN, CODE_NO_COVERAGE,
    CODE_PROVIDER_REMOVED, CODE_REFUSED, CODE_UNAVAILABLE,
};

#[test]
fn every_code_maps_to_its_own_kind() {
    let table = [
        (CODE_BAD_REQUEST, RefusalKind::Malformed),
        (CODE_NO_COVERAGE, RefusalKind::OutsideCoverage),
        (CODE_UNAVAILABLE, RefusalKind::Retryable),
        (CODE_REFUSED, RefusalKind::Declined),
        (CODE_CATALOG_CHANGED, RefusalKind::RestartFromFirstPage),
        (CODE_CATALOG_WITHDRAWN, RefusalKind::RetryWhenTrusted),
        (CODE_PROVIDER_REMOVED, RefusalKind::ProviderRemoved),
    ];
    // Restarting is not retrying: the same continuation is refused again.
    assert!(!RefusalKind::of(CODE_CATALOG_CHANGED).is_retryable());
    assert!(RefusalKind::of(CODE_CATALOG_WITHDRAWN).is_retryable());
    assert!(!RefusalKind::of(CODE_PROVIDER_REMOVED).is_retryable());
    for (code, kind) in table {
        assert_eq!(RefusalKind::of(code), kind, "{code} maps to the wrong kind");
    }
}
