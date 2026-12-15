//! Tool discovery and the wire checks for routes declaring tool-provider/v1.

use std::sync::LazyLock;

use cortexkit_role_tool_provider as role;
use fusiform_module::route::{TOOLS, TOOL_GET};
use role::catalog::{self, CatalogAnswer, CatalogRequest, CatalogTool};
use role::describe::{Major, RoleDescribe};
use role::{call, errors, ops, CallMode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_client_rs::HandlerOutcome;
use subc_protocol::{tool_call::ToolCallRequest, ErrorBody};

const READ_CAPABILITY: &str = "fusiform:catalog.read/v1";
const PRESETS: [&str; 3] = ["head", "worker", "reader"];

static CATALOG_GET: LazyLock<CatalogTool> = LazyLock::new(|| {
    let tool = fusiform_module::catalog_get_tool();
    let schema_digest =
        catalog::schema_digest(&tool.schema).expect("catalog.get has a static schema");
    CatalogTool::new(tool.name, schema_digest, 1, tool.schema)
        .with_description(tool.description.expect("catalog.get has a description"))
        .with_execution_mode(role::reply_custody::ExecutionMode::Pure)
        .with_modes(vec![CallMode::Classic, CallMode::Flow])
        .with_capabilities(vec![READ_CAPABILITY.into()])
});

/// Discovery works without a role declaration or store. Only declared routes
/// use the role's extra call checks; the remaining traffic goes to the existing
/// tool dispatcher with its original body and reply format.
pub(super) fn dispatch(body: &[u8], declares_role: bool) -> Option<HandlerOutcome> {
    if body.is_empty() {
        return None;
    }
    match dispatch_request(body, declares_role) {
        Ok(Some(reply)) => Some(HandlerOutcome::Response(reply)),
        Ok(None) => None,
        Err(ErrorBody {
            code,
            message,
            detail,
            ..
        }) => Some(match detail {
            Some(detail) => HandlerOutcome::ErrorWithDetail {
                code,
                message,
                detail,
            },
            None => HandlerOutcome::Error { code, message },
        }),
    }
}

fn dispatch_request(body: &[u8], declares_role: bool) -> Result<Option<Vec<u8>>, ErrorBody> {
    let request: Value = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) if declares_role => {
            return Err(errors::invalid_request("request", error.to_string()))
        }
        Err(_) => return Ok(None),
    };
    let reply = match request.get("name").and_then(Value::as_str) {
        Some(ops::ROLE_DESCRIBE) => serde_json::to_vec(&describe()),
        Some(ops::TOOL_CATALOG) => serde_json::to_vec(&tool_catalog(request.get("arguments"))?),
        Some(name) if declares_role => {
            check_tool_call(name, &request)?;
            return Ok(None);
        }
        None if declares_role => {
            return Err(errors::invalid_request(
                "name",
                "expected an operation name",
            ))
        }
        _ => return Ok(None),
    };
    reply
        .map(Some)
        .map_err(|error| ErrorBody::new("internal", error.to_string()))
}

fn describe() -> RoleDescribe {
    RoleDescribe::new(
        vec![Major {
            version: role::PROVIDES.into(),
            ops: role::REQUIRED_OPS.iter().map(|op| (*op).into()).collect(),
            stability: "alpha".into(),
        }],
        env!("CARGO_PKG_VERSION"),
    )
    .with_tool_capabilities([READ_CAPABILITY])
}

fn tool_catalog(arguments: Option<&Value>) -> Result<Value, ErrorBody> {
    let empty = json!({});
    let arguments = arguments.filter(|v| !v.is_null()).unwrap_or(&empty);
    if !arguments.is_object() {
        return Err(errors::invalid_request("arguments", "expected an object"));
    }
    let preset = optional_string(arguments, "preset")?;
    check_preset(preset)?;
    for unsupported in ["notice_templates", "system_text", "facts"] {
        if arguments.get(unsupported).is_some() {
            return Err(errors::invalid_request(
                unsupported,
                format!("{unsupported} is not served"),
            ));
        }
    }
    let request: CatalogRequest = serde_json::from_value(arguments.clone())
        .map_err(|error| errors::invalid_request("arguments", error.to_string()))?;
    if let Some(key) = request.params.keys().next() {
        return Err(errors::invalid_request(
            &format!("params.{key}"),
            "Fusiform serves no catalog params",
        ));
    }

    let mut answer = if preset.is_none() {
        CatalogAnswer::default()
            .with_tools(vec![CATALOG_GET.clone()])
            .with_presets(PRESETS)
    } else {
        CatalogAnswer::default()
    };
    if let Some(composition) = request.composition {
        let digest = catalog::composition_digest(&Value::Object(composition))
            .map_err(|error| errors::invalid_request("composition", error.to_string()))?;
        answer = answer.with_composition_digest(digest);
    }

    // Hash the full encoded content before adding its identifiers. Include the
    // preset because different named presets can have identical empty lists.
    let content = serde_json::to_vec(&(preset, &answer)).expect("catalog content serializes");
    let digest = format!("{:x}", Sha256::digest(content));
    if request.digest_only == Some(true) {
        return Ok(json!({"generation": digest, "catalog_digest": digest}));
    }
    answer.generation = digest.clone();
    answer.catalog_digest = digest;
    Ok(serde_json::to_value(answer).expect("catalog answer serializes"))
}

fn optional_string<'a>(object: &'a Value, field: &str) -> Result<Option<&'a str>, ErrorBody> {
    object
        .get(field)
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| errors::invalid_request(field, "expected a string"))
        })
        .transpose()
}

fn check_preset(preset: Option<&str>) -> Result<(), ErrorBody> {
    if let Some(preset) = preset.filter(|preset| !PRESETS.contains(preset)) {
        return Err(errors::invalid_request(
            "preset",
            format!("unknown preset {preset:?}"),
        ));
    }
    Ok(())
}

fn check_tool_call(name: &str, body: &Value) -> Result<(), ErrorBody> {
    let preset = optional_string(body, "preset")?;
    check_preset(preset)?;
    if !TOOLS.contains(&name) {
        return Err(errors::unknown_tool(name));
    }
    if let Some(preset) = preset {
        return Err(ErrorBody::new(
            errors::TOOL_DISABLED,
            format!("{name} is not served by preset {preset:?}"),
        )
        .with_detail(json!({"tool": name})));
    }

    // Only the envelope metadata is checked here. The original arguments and
    // their validation stay with the same dispatcher used by direct callers.
    let mut request = ToolCallRequest::new(name, Value::Null);
    request.call_key = optional_string(body, "call_key")?.map(str::to_owned);
    request.schema_pin = optional_string(body, "schema_pin")?.map(str::to_owned);
    let pin = call::check_call(&request)?;
    call::check_fork_call(body, name, false, false)?;
    if let Some(pin) = pin.filter(|_| name == TOOL_GET) {
        let code = if pin.schema_digest != CATALOG_GET.schema_digest {
            errors::TOOL_SCHEMA_CHANGED
        } else if pin.semantics != CATALOG_GET.semantics {
            errors::TOOL_SEMANTICS_CHANGED
        } else {
            return Ok(());
        };
        return Err(ErrorBody::new(
            code,
            format!("{name} no longer serves the pinned schema or semantics"),
        )
        .with_detail(json!({
            "tool": name,
            "expected": request.schema_pin,
            "current": CATALOG_GET.schema_pin().encode().expect("catalog.get has a valid pin"),
        })));
    }
    Ok(())
}
