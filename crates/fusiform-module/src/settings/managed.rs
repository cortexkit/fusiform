//! Declaration and pure review of the catalog source managed by the daemon.

use std::{collections::BTreeMap, sync::LazyLock};

use serde_json::{json, Value};
use subc_config::{
    ApplyKind, FieldChange, Layer, LayerValue, RecordedValue, Refusal, RefusalCode, ReviewedTuple,
    Schema, ValidationContext,
};
use subc_protocol::config::{
    ConfigDeclareRequest, ConfigReviewRefusal, ConfigReviewReply, ConfigReviewRequest,
};

use super::{
    validate_source, Settings, SourceProblem, PRODUCTION_KEY_ID, PRODUCTION_PUBLIC_KEY,
    PRODUCTION_STORE_URL, REMOVED_MODE,
};
use crate::MODULE_ID;

const MODE: &str = "/source/mode";
const URL: &str = "/source/url";
const KEYS: &str = "/source/keys";

static DECLARATION: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Model Catalog",
        "type": "object", "unevaluatedProperties": false,
        "properties": {"source": {
            "title": "Catalog source",
            "description": "The signed catalog to read and the release keys to trust",
            "type": "object", "unevaluatedProperties": false,
            "x-ck-layers": ["user"], "x-ck-apply": "module_restart", "x-ck-level": "expert",
            "properties": {
                "mode": {"title": "Mode", "description": "Read releases from a signed store", "type": "string", "enum": ["store"], "default": "store"},
                "url": {"title": "Store URL", "description": "HTTP or HTTPS base URL without credentials, query, or fragment", "type": "string", "default": PRODUCTION_STORE_URL},
                "keys": {
                    "title": "Signing keys", "description": "Complete list of trusted release signing keys; key IDs must be unique",
                    "type": "array", "default": [{"kid": PRODUCTION_KEY_ID, "public_key": PRODUCTION_PUBLIC_KEY}],
                    "items": {
                        "title": "Signing key", "description": "One trusted release signing key",
                        "type": "object", "unevaluatedProperties": false, "x-ck-required": true,
                        "required": ["kid", "public_key"],
                        "properties": {
                            "kid": {"title": "Key ID", "description": "Nonempty key ID in the signed release", "type": "string", "x-ck-required": true},
                            "public_key": {"title": "Public key", "description": "Unpadded base64url Ed25519 public key for this key ID", "type": "string", "x-ck-required": true}
                        }
                    }
                }
            }
        }}
    })
});

static SCHEMA: LazyLock<Schema> =
    LazyLock::new(|| Schema::new(DECLARATION.clone()).expect("valid catalog settings schema"));

pub fn declaration(user_file: &str) -> ConfigDeclareRequest {
    ConfigDeclareRequest::new(DECLARATION.clone(), user_file, vec![])
}

pub fn validate_effective(effective: Value) -> Result<Settings, String> {
    if effective.pointer(MODE).and_then(Value::as_str) == Some("models_dev") {
        return Err(REMOVED_MODE.into());
    }
    let settings = decode_effective(effective)
        .map_err(|_| "catalog settings must contain only the declared source fields")?;
    validate_source(&settings.source.url, &settings.source.keys).map_err(|e| e.message())?;
    Ok(settings)
}

fn decode_effective(effective: Value) -> serde_json::Result<Settings> {
    serde_json::from_value(effective)
}

fn parse_document(bytes: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(bytes).ok()?;
    let json = subc_jsonc::jsonc_to_json(text).ok()?;
    serde_json::from_str(&json).ok()
}

fn uses_removed_mode(document: &Value) -> bool {
    document.pointer(MODE).and_then(Value::as_str) == Some("models_dev")
}

fn review_layers(layers: &[LayerValue], project: Option<String>) -> Result<ReviewedTuple, Refusal> {
    SCHEMA.review_tuple(layers, &ValidationContext::new(MODULE_ID, project))
}

/// Explain why a user file would be rejected without copying any of its values
/// or unknown property names into a shareable diagnostic summary.
pub(crate) fn doctor_problem(bytes: &[u8]) -> Result<(), &'static str> {
    const SCHEMA_PROBLEM: &str = "fusiform.jsonc has invalid or unknown settings; keep only the declared /source fields, or remove the file to use the official catalog.";
    let document = parse_document(bytes)
        .ok_or("fusiform.jsonc is not valid UTF-8 JSONC; correct its syntax or remove the file to use the official catalog.")?;
    if uses_removed_mode(&document) {
        return Err("The /source/mode models_dev in fusiform.jsonc was removed; delete the file to use the official signed catalog.");
    }
    let reviewed = review_layers(&[LayerValue::new(Layer::User, document)], None)
        .map_err(|e| match e.path.as_str() {
            MODE => "Set /source/mode in fusiform.jsonc to store; the catalog must come from a signed store.",
            URL => "Set /source/url in fusiform.jsonc to an HTTP(S) base URL without credentials, a query, or a fragment.",
            path if path == KEYS || path.starts_with("/source/keys/") => "Set /source/keys in fusiform.jsonc to a list of signing keys, each with a kid and public_key.",
            _ => SCHEMA_PROBLEM,
        })?;
    let settings = decode_effective(reviewed.effective).map_err(|_| SCHEMA_PROBLEM)?;
    validate_source(&settings.source.url, &settings.source.keys)
        .map(|_| ())
        .map_err(|error| match error {
            SourceProblem::Url(_) => "Set /source/url in fusiform.jsonc to an HTTP(S) base URL without credentials, a query, or a fragment.",
            SourceProblem::KeyIds => "Set a nonempty, unique key ID for each entry in /source/keys in fusiform.jsonc.",
            SourceProblem::PublicKey(_) => "Replace the invalid public key in /source/keys in fusiform.jsonc with an unpadded base64url Ed25519 public key.",
            SourceProblem::NoKeys => "Add at least one pinned signing key to /source/keys in fusiform.jsonc, or omit /source/keys to use the default key.",
        })
}

pub fn review(request: ConfigReviewRequest) -> ConfigReviewReply {
    let project = request
        .layers
        .iter()
        .find_map(|layer| layer.project_id.clone())
        .or_else(|| request.base.as_ref()?.project_id.clone());
    match review_fields(request, project.clone()) {
        Ok(fields) => ConfigReviewReply::new(fields, vec![]),
        Err(mut refusal) => {
            refusal.project_id = project;
            ConfigReviewReply::new(vec![], vec![refusal])
        }
    }
}

fn review_fields(
    request: ConfigReviewRequest,
    project: Option<String>,
) -> Result<Vec<FieldChange>, ConfigReviewRefusal> {
    let mut layers = Vec::new();
    for snapshot in request.layers {
        let Some(bytes) = snapshot.bytes else {
            continue;
        };
        if snapshot.layer.known_layer() != Some(Layer::User) {
            return Err(refusal(
                "layer_forbidden",
                "/source",
                "the catalog source is user-only",
            ));
        }
        let document = parse_document(&bytes).ok_or_else(|| {
            refusal(
                "value_invalid",
                "/source",
                "catalog settings must be UTF-8 JSONC",
            )
        })?;
        // The schema rejects the old enum value. Keep the more useful migration message.
        if uses_removed_mode(&document) {
            return Err(refusal("value_invalid", MODE, REMOVED_MODE));
        }
        layers.push(LayerValue::new(Layer::User, document));
    }

    let candidate = review_layers(&layers, project.clone()).map_err(|error| {
        refusal(
            if error.code == RefusalCode::LayerForbidden {
                "layer_forbidden"
            } else {
                "value_invalid"
            },
            &error.path,
            "settings do not match the catalog schema",
        )
    })?;
    validate_effective(candidate.effective.clone())
        .map_err(|error| refusal("value_invalid", "/source", error))?;

    let mut fields = Vec::new();
    // The daemon reviews the key array as one field, never as separate key edits.
    for path in [KEYS, MODE, URL] {
        let base = request.base.as_ref();
        let old = base.and_then(|view| view.effective.pointer(path));
        let new = candidate.effective.pointer(path);
        let old_source = base.map_or(Layer::Default, |view| source_at(&view.sources, path));
        let new_source = source_at(&candidate.sources, path);
        if old == new && old_source == new_source {
            continue;
        }
        let mut field = FieldChange::new(
            MODULE_ID,
            path,
            RecordedValue::new(old.cloned().unwrap_or(Value::Null)),
            RecordedValue::new(new.cloned().unwrap_or(Value::Null)),
            ApplyKind::ModuleRestart,
        );
        field.project_id = project.clone();
        field.old_source = old_source;
        field.new_source = new_source;
        fields.push(field);
    }
    Ok(fields)
}

fn refusal(code: &str, path: &str, reason: impl Into<String>) -> ConfigReviewRefusal {
    ConfigReviewRefusal::new(code, vec![path.into()], vec![reason.into()])
}

fn source_at(sources: &BTreeMap<String, Layer>, mut path: &str) -> Layer {
    if let Some((_, layer)) = sources
        .iter()
        .find(|(key, _)| key.starts_with(&format!("{path}/")))
    {
        return *layer;
    }
    loop {
        if let Some(layer) = sources.get(path) {
            return *layer;
        }
        let Some((parent, _)) = path.rsplit_once('/') else {
            return Layer::Default;
        };
        path = parent;
    }
}
