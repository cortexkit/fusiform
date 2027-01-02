use serde::{Deserialize, Serialize};
use serde_json::Number;

use crate::default_true;

/// Maximum length in Unicode characters of an own-provider creation request id.
pub const OWN_REQUEST_ID_MAX_LEN: usize = 128;

/// Facts only a person's own row states. No published or curated row carries them.
pub const OWN_ROW_FACTS: &[&str] = &[
    "billing.costs_nothing",
    "billing.price_from",
    "limit.output_is_default",
];

/// Replace the complete model set at a private provider. A missing provider id
/// asks the catalog to mint one; no address or credentials belong here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnSaveRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// For saves without a provider id, reuse the provider created by the first
    /// committed save with this request id. A replay does not apply its models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub name: String,
    pub wire_family: String,
    #[serde(default)]
    pub costs_nothing: bool,
    pub models: Vec<OwnModelInput>,
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnModelInput {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub context: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    pub tool_call: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<OwnPriceChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnPriceChoice {
    Maker,
    /// Exact USD per million tokens, with at most nine decimal places.
    Typed {
        input: Number,
        output: Number,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cached_input: Option<Number>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write: Option<Number>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<Number>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnRemoveRequest {
    pub provider_id: String,
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnWriteReply {
    pub provider_id: String,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecognizeRequest {
    pub ids: Vec<String>,
    pub own_server: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecognitionKind {
    Exact,
    Similar,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recognition {
    pub id: String,
    pub kind: RecognitionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<RecognitionCandidate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognitionCandidate {
    pub canonical_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<RecognitionPrice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognitionPrice {
    /// The published rate object, with exactly the same fields as on the maker row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognizeReply {
    pub matches: Vec<Recognition>,
}

/// The maker price the operator explicitly selected for an own model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnPriceFrom {
    pub provider: String,
    pub model: String,
    pub confirmed: bool,
}
