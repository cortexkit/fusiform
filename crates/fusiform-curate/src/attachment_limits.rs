//! First-party attachment bounds joined only onto the current served view.
//! Missing evidence means unknown; neither zero nor "unlimited" is a bound.

use std::collections::{BTreeMap, BTreeSet};

const REVIEW_INTERVAL_MS: i64 = 60 * 24 * 60 * 60 * 1000;

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub enum Fact {
    #[serde(rename = "limit.images_per_request")]
    ImagesPerRequest,
    #[serde(rename = "limit.images_per_request.counted_kinds")]
    CountedKinds,
    #[serde(rename = "limit.image_bytes")]
    ImageBytes,
    #[serde(rename = "limit.image_long_edge_px")]
    ImageLongEdgePx,
    #[serde(rename = "limit.document_pages")]
    DocumentPages,
    #[serde(rename = "limit.document_bytes")]
    DocumentBytes,
    #[serde(rename = "limit.document_bytes_per_request")]
    DocumentBytesPerRequest,
    #[serde(rename = "limit.request_bytes")]
    RequestBytes,
    #[serde(rename = "capability.image_formats")]
    ImageFormats,
    #[serde(rename = "capability.document_formats")]
    DocumentFormats,
}

impl Fact {
    pub fn key(self) -> &'static str {
        match self {
            Self::ImagesPerRequest => "limit.images_per_request",
            Self::CountedKinds => "limit.images_per_request.counted_kinds",
            Self::ImageBytes => "limit.image_bytes",
            Self::ImageLongEdgePx => "limit.image_long_edge_px",
            Self::DocumentPages => "limit.document_pages",
            Self::DocumentBytes => "limit.document_bytes",
            Self::DocumentBytesPerRequest => "limit.document_bytes_per_request",
            Self::RequestBytes => "limit.request_bytes",
            Self::ImageFormats => "capability.image_formats",
            Self::DocumentFormats => "capability.document_formats",
        }
    }

    fn modality(self) -> Option<&'static str> {
        match self {
            Self::ImagesPerRequest
            | Self::CountedKinds
            | Self::ImageBytes
            | Self::ImageLongEdgePx
            | Self::ImageFormats => Some("image"),
            Self::DocumentPages
            | Self::DocumentBytes
            | Self::DocumentBytesPerRequest
            | Self::DocumentFormats => Some("pdf"),
            Self::RequestBytes => None,
        }
    }

    fn accepts_list_item(self, item: &str) -> bool {
        match self {
            Self::CountedKinds => matches!(item, "document" | "image"),
            Self::ImageFormats => item.starts_with("image/") && valid_mime(item),
            Self::DocumentFormats => valid_mime(item),
            _ => false,
        }
    }

    fn accepts_number(self) -> bool {
        !matches!(
            self,
            Self::CountedKinds | Self::ImageFormats | Self::DocumentFormats
        )
    }
}

fn valid_mime(item: &str) -> bool {
    item.split_once('/').is_some_and(|(kind, subtype)| {
        [kind, subtype].iter().all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || b"!#$&^_.+-".contains(&byte)
                })
        })
    })
}

pub const KEYS: &[&str] = &[
    "limit.images_per_request",
    "limit.images_per_request.counted_kinds",
    "limit.image_bytes",
    "limit.image_long_edge_px",
    "limit.document_pages",
    "limit.document_bytes",
    "limit.document_bytes_per_request",
    "limit.request_bytes",
    "capability.image_formats",
    "capability.document_formats",
];

pub const IMAGE_COUNT_FAMILY: &str = "limit.image_long_edge_px.above_images.<n>";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageCountCondition {
    pub above_images: u64,
    pub value: u64,
    pub quote: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Rule {
    Fixed {
        value: u64,
    },
    List {
        value: Vec<String>,
    },
    ImageCount {
        value: u64,
        conditions: Vec<ImageCountCondition>,
    },
    ContextEquals {
        context: u64,
        equal: u64,
        other: u64,
    },
    ContextAtLeast {
        context: u64,
        below: u64,
        at_least: u64,
    },
}

impl Rule {
    fn numeric_value(&self, context: Option<u64>) -> Option<u64> {
        match *self {
            Self::Fixed { value } | Self::ImageCount { value, .. } => Some(value),
            Self::List { .. } => None,
            Self::ContextEquals {
                context: threshold,
                equal,
                other,
            } => context.map(|context| if context == threshold { equal } else { other }),
            Self::ContextAtLeast {
                context: threshold,
                below,
                at_least,
            } => context.map(|context| {
                if context >= threshold {
                    at_least
                } else {
                    below
                }
            }),
        }
    }

    fn serves(&self, context: Option<u64>) -> bool {
        matches!(self, Self::List { .. }) || self.numeric_value(context).is_some()
    }

    fn value(&self, context: Option<u64>) -> Option<Value> {
        match self {
            Self::List { value } => Some(serde_json::json!(value)),
            _ => self.numeric_value(context).map(Value::from),
        }
    }

    fn valid(&self, fact: Fact) -> bool {
        match self {
            Self::Fixed { value } => fact.accepts_number() && *value > 0,
            Self::List { value } => {
                !value.is_empty()
                    && value.windows(2).all(|pair| pair[0] < pair[1])
                    && value.iter().all(|item| fact.accepts_list_item(item))
            }
            Self::ImageCount { value, conditions } => {
                let mut thresholds = BTreeSet::new();
                fact == Fact::ImageLongEdgePx
                    && *value > 0
                    && !conditions.is_empty()
                    && conditions.iter().all(|condition| {
                        condition.above_images > 0
                            && thresholds.insert(condition.above_images)
                            && condition.value > 0
                            && condition.value < *value
                            && !condition.quote.trim().is_empty()
                    })
            }
            Self::ContextEquals {
                context,
                equal,
                other,
            } => fact.accepts_number() && *context > 0 && *equal > 0 && *other > 0,
            Self::ContextAtLeast {
                context,
                below,
                at_least,
            } => fact.accepts_number() && *context > 0 && *below > 0 && *at_least > 0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limit {
    pub fact: Fact,
    #[serde(default, deserialize_with = "present_models")]
    pub models: Option<Vec<String>>,
    pub rule: Rule,
    pub source_ref: String,
    pub quote: String,
    pub notes: String,
}

fn present_models<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Vec<String>>, D::Error> {
    Vec::deserialize(input).map(Some)
}

impl Limit {
    fn covers_model(&self, model: &str) -> bool {
        self.models
            .as_ref()
            .is_none_or(|models| models.iter().any(|id| id == model))
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.models
            .as_ref()
            .is_none_or(|models| models.iter().any(|model| other.covers_model(model)))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub provider_id: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
    pub notes: String,
    pub limits: Vec<Limit>,
}

impl Provider {
    fn has_image_count(&self, model: &str, context: Option<u64>) -> bool {
        self.limits.iter().any(|limit| {
            limit.fact == Fact::ImagesPerRequest
                && limit.covers_model(model)
                && limit.rule.serves(context)
        })
    }
}

pub type Sources = BTreeMap<String, Provider>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: String,
    providers: Vec<Value>,
}

fn endpoint_source(provider: &str, limit: &Limit) -> bool {
    // AWS defers to the model provider for third-party content limits. The
    // Claude guide is specifically for bedrock-runtime, not the Claude API.
    if provider == "amazon-bedrock"
        && limit.fact == Fact::RequestBytes
        && limit.source_ref == "https://platform.claude.com/docs/en/build-with-claude/claude-on-amazon-bedrock-legacy"
    {
        return limit.models.as_ref().is_some_and(|models| {
            models.iter().all(|model| {
                model.starts_with("anthropic.claude-")
                    || model.split_once('.').is_some_and(|(_, id)| id.starts_with("anthropic.claude-"))
            })
        });
    }
    let prefixes: &[&str] = match provider {
        "anthropic" => &["https://platform.claude.com/"],
        "openai" => &[
            "https://platform.openai.com/",
            "https://developers.openai.com/",
        ],
        "google" => &["https://ai.google.dev/", "https://aistudio.google.com/"],
        "xai" => &["https://docs.x.ai/", "https://docs.grok.com/"],
        "meta" => &["https://dev.meta.ai/"],
        "deepseek" => &["https://api-docs.deepseek.com/"],
        "moonshotai" => &["https://platform.kimi.ai/"],
        "amazon-bedrock" => &["https://docs.aws.amazon.com/"],
        "google-vertex" => &[
            "https://docs.cloud.google.com/",
            "https://cloud.google.com/",
        ],
        _ => return false,
    };
    prefixes
        .iter()
        .any(|prefix| limit.source_ref.starts_with(prefix))
}

/// A received document was checked against its catalog when published. A model
/// withdrawal must not invalidate that document for the other models it covers.
pub fn load_stored(text: &str) -> (Sources, Vec<String>) {
    load_where(text, |_, _| true)
}

pub fn load_where(text: &str, known_model: impl Fn(&str, &str) -> bool) -> (Sources, Vec<String>) {
    let mut rows = Sources::new();
    let mut rejects = Vec::new();
    let doc: Document = match serde_json::from_str(text) {
        Ok(doc) => doc,
        Err(error) => {
            return (
                rows,
                vec![format!("attachment limits did not parse: {error}")],
            )
        }
    };
    if doc.schema != "attachment-limits/v1" {
        return (rows, vec!["unknown attachment limits schema".into()]);
    }
    for raw in doc.providers {
        let row: Provider = match serde_json::from_value(raw) {
            Ok(row) => row,
            Err(error) => {
                rejects.push(format!("attachment limits row did not parse: {error}"));
                continue;
            }
        };
        let invalid_models: BTreeSet<_> = row
            .limits
            .iter()
            .flat_map(|limit| limit.models.iter().flatten())
            .filter(|model| model.trim().is_empty() || !known_model(&row.provider_id, model))
            .collect();
        if !invalid_models.is_empty() {
            rejects.extend(invalid_models.into_iter().map(|model| {
                format!(
                    "unknown attachment limits model: {}/{model}",
                    row.provider_id
                )
            }));
            continue;
        }
        if row.notes.trim().is_empty()
            || row.limits.is_empty()
            || row.established_at_ms <= 0
            || row.review_by_ms.checked_sub(row.established_at_ms) != Some(REVIEW_INTERVAL_MS)
            || row.limits.iter().enumerate().any(|(i, limit)| {
                row.limits[..i]
                    .iter()
                    .any(|other| other.fact == limit.fact && limit.overlaps(other))
                    || limit.models.as_ref().is_some_and(|models| {
                        models.is_empty()
                            || models.iter().collect::<BTreeSet<_>>().len() != models.len()
                    })
                    || !limit.rule.valid(limit.fact)
                    || !endpoint_source(&row.provider_id, limit)
                    || limit.quote.trim().is_empty()
                    || limit.notes.trim().is_empty()
            })
            || rows.contains_key(&row.provider_id)
        {
            rejects.push(format!(
                "invalid or duplicate attachment limits: {}",
                row.provider_id
            ));
        } else {
            rows.insert(row.provider_id.clone(), row);
        }
    }
    (rows, rejects)
}

pub fn apply(rows: &Sources, provider: &str, model: &str, facts: &mut BTreeMap<String, Value>) {
    let Some(row) = rows.get(provider) else {
        return;
    };
    let context = facts
        .get("limit.context")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0);
    for limit in row.limits.iter().filter(|limit| limit.covers_model(model)) {
        let accepts = limit.fact.modality().is_none_or(|required| {
            facts
                .get("capability.input_modalities")
                .and_then(Value::as_array)
                .is_some_and(|modalities| modalities.iter().any(|m| m.as_str() == Some(required)))
        });
        if accepts && (limit.fact != Fact::CountedKinds || row.has_image_count(model, context)) {
            if let Some(value) = limit.rule.value(context) {
                facts.insert(limit.fact.key().into(), value);
            }
            if let Rule::ImageCount { conditions, .. } = &limit.rule {
                for condition in conditions {
                    facts.insert(
                        format!(
                            "{}.above_images.{}",
                            limit.fact.key(),
                            condition.above_images
                        ),
                        condition.value.into(),
                    );
                }
            }
        }
    }
}

pub fn overdue_at(rows: &Sources, now_ms: i64) -> Vec<String> {
    rows.values().filter(|row| row.review_by_ms < now_ms).map(|row| {
        format!("NOT A BUILD FAILURE: attachment limits review date passed for {}: re-read {}, confirm the quotes and bounds, then re-date established_at_ms and review_by_ms (60 days later), or remove the row", row.provider_id, row.limits.iter().map(|limit| limit.source_ref.as_str()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", "))
    }).collect()
}

pub fn unused_rows(rows: &Sources, seed: &Value) -> Vec<String> {
    let mut unused = Vec::new();
    for row in rows.values() {
        for limit in &row.limits {
            let used = seed[&row.provider_id]["models"]
                .as_object()
                .is_some_and(|models| {
                    models.iter().any(|(id, model)| {
                        let context = model["limit"]["context"].as_u64().filter(|n| *n > 0);
                        limit.covers_model(id)
                            && limit.fact.modality().is_none_or(|required| {
                                model["modalities"]["input"]
                                    .as_array()
                                    .is_some_and(|modalities| {
                                        modalities.iter().any(|m| {
                                            m.as_str()
                                                .map(fusiform_core::normalize::v2::modality_label)
                                                == Some(required)
                                        })
                                    })
                            })
                            && limit.rule.serves(context)
                            && (limit.fact != Fact::CountedKinds
                                || row.has_image_count(id, context))
                    })
                });
            if !used {
                unused.push(format!("{}: no eligible embedded seed row for {}; correct or remove the attachment limit", row.provider_id, limit.fact.key()));
            }
        }
    }
    unused
}
