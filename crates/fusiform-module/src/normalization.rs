use fusiform_core::NormalizeV2Outcome;

pub(crate) fn log_findings(origin: &str, outcome: &NormalizeV2Outcome) {
    for finding in &outcome.findings {
        eprintln!(
            "fusiform: {origin} normalization: {:?} ({} rows; first model {:?})",
            finding.key, finding.occurrences, finding.first_model_id
        );
    }
}
