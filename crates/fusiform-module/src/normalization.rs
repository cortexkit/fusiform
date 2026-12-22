use fusiform_core::NormalizeV2Outcome;

pub(crate) fn log_findings(origin: &str, outcome: &NormalizeV2Outcome) {
    for finding in &outcome.findings {
        tracing::warn!(
            origin = %origin,
            kind = finding.key.kind(),
            count = finding.occurrences,
            key = ?finding.key,
            first_model = ?finding.first_model_id,
            "normalization"
        );
    }
}
