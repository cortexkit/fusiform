//! `model.kind` on an upstream row, read off models.dev's own `model.type`.
//! A curated row states its kind itself and never comes through here.

use crate::Facts;

pub const KEY: &str = "model.kind";

/// The stored facts a read filtered to [`KEY`] also has to fetch: the label
/// the rule reads, and the presence that keeps a row without a label.
pub const INPUTS: &[&str] = &["model.type", "existence"];

/// Only these two labels name a kind of [`fusiform_protocol::MODEL_KINDS`].
/// Every other label leaves the kind unstated.
pub(crate) fn derive(facts: &mut Facts) {
    if let Some("decision" | "extraction") = facts.get("model.type").and_then(|v| v.as_str()) {
        facts.insert(KEY.to_string(), facts["model.type"].clone());
    }
}
