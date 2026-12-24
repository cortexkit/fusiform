//! The management surface: the one operation that phones can call.
//!
//! The wire between devices allows no dot in a tool's name but allows one in the
//! name of a management operation, so phones reach `plan.prices` only here. A
//! call is `{"method": "plan.prices", "params": {...}}` and its reply is
//! `{"result": <the tool's reply>}`.
//!
//! The operation is answered by the tool dispatcher itself, so its data, trust
//! checks and refusals cannot differ from the tool's. The list of operations is
//! closed: a method that happens to name another tool, including one that
//! writes, never reaches that dispatcher.

use std::future::Future;

use fusiform_protocol::{CODE_BAD_REQUEST, TOOL_PLAN_PRICES};
use serde::Deserialize;
use serde_json::{json, Value};
use subc_client_rs::HandlerOutcome;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagementCall {
    method: String,
    #[serde(default)]
    params: Value,
}

/// Serve one management call. `call_tool` answers a tool call body, exactly as
/// it would on the tool surface.
pub async fn serve<F, Reply>(body: &[u8], call_tool: F) -> HandlerOutcome
where
    F: FnOnce(Vec<u8>) -> Reply,
    Reply: Future<Output = HandlerOutcome>,
{
    let call: ManagementCall = match serde_json::from_slice(body) {
        Ok(call) => call,
        Err(error) => {
            return bad_request(format!(
                "a management call must be \
                 {{\"method\": \"<operation>\", \"params\": {{...}}}}: {error}"
            ))
        }
    };
    if call.method != TOOL_PLAN_PRICES {
        return bad_request(format!(
            "unknown management operation {:?}; Model Catalog serves {TOOL_PLAN_PRICES}",
            call.method
        ));
    }
    // The tool refuses a call without arguments, but `params` is optional here.
    let arguments = if call.params.is_null() {
        json!({})
    } else {
        call.params
    };
    let tool_call = json!({"name": TOOL_PLAN_PRICES, "arguments": arguments});
    match call_tool(tool_call.to_string().into_bytes()).await {
        // The reply is already JSON. Wrapping its bytes keeps them identical to
        // what the tool sends.
        HandlerOutcome::Response(reply) => {
            HandlerOutcome::Response([b"{\"result\":".as_slice(), &reply, b"}"].concat())
        }
        refusal => refusal,
    }
}

fn bad_request(message: String) -> HandlerOutcome {
    HandlerOutcome::Error {
        code: CODE_BAD_REQUEST.into(),
        message,
    }
}
