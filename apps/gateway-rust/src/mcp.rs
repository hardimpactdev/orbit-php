//! `POST /mcp` for the tools `activity-show`, `activity-list`, `operation-show`, the firewall mutations `firewall-allow`,
//! `firewall-deny`, `firewall-remove` and `firewall-migrate` (each admitted as its HTTP route does, with `Idempotency-Key` sent as the header)
//! and the read `firewall-list`, mirroring the PHP Gateway's MCP endpoint (routes/ai.php, OrbitServer,
//! ExtensionAwareCallTool, ApiOperationTool, ApiDispatcher) as recorded by `http/mcp_probe.py`:
//!
//! - EnsureRequestId on the outer request (its id is echoed; it is not linked to the tool's inner request).
//! - RequireActiveWireGuardPeer before JSON-RPC: HTTP 403 with `details: []` (the API group's NormalizeErrorDetails
//!   does not run on /mcp).
//! - Stateless JSON over HTTP: no session header and no SSE. A notification answers HTTP 202 with no body.
//! - `initialize` echoes a protocol version in `2025-11-25`, `2025-06-18`, `2025-03-26`, else answers the first.
//!   Intentionally narrower than PHP: it advertises only the `tools` capability, with instructions for these tools.
//! - `tools/list` lists `activity-show` and `activity-list`, in manifest order, rendered from the PHP manifest
//!   (`resources/mcp/tools.json`) as ApiOperationTool::toArray() does.
//! - `tools/call activity-show` runs the audited operation (crate::activity_http::audited) as an inner request with a
//!   fresh request id and the caller's address. A status >= 400 is an error result whose text is
//!   `{"status", ...envelope}`; otherwise the text is the API JSON. Both are compact, with unescaped slashes.
//! - `tools/call activity-list` builds the inner query from the manifest's `query_inputs` as ApiDispatcher does
//!   (`http_build_query`: a present null is skipped, booleans are 1/0, arrays nest) and runs the audited list operation
//!   (crate::activity_list::audited). Arguments outside `query_inputs`, which PHP sends as a JSON body, are not sent.
//! - Errors: unknown tool -32602 (HTTP 400), unknown method -32601 (HTTP 404), parse error -32700 (HTTP 400).
//!
//! Deliberately different from PHP: a missing, null, empty or non-scalar `activity` is refused before dispatch with an
//! error result (`validation.failed`, 422). PHP's dispatcher instead empties the path segment and serves the
//! `activity:list` route, returning a list for an invalid call.

use std::net::SocketAddr;
use std::sync::LazyLock;

use laravel::axum::body::Bytes;
use laravel::axum::extract::ConnectInfo;
use laravel::axum::http::{HeaderMap, HeaderValue, StatusCode};
use laravel::axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::activity_http::{request_id, respond};

const SHOW: &str = "activity-show";
const LIST: &str = "activity-list";
const OPERATION: &str = "operation-show";
const FIREWALL_ALLOW: &str = "firewall-allow";
const FIREWALL_DENY: &str = "firewall-deny";
const FIREWALL_REMOVE: &str = "firewall-remove";
const FIREWALL_MIGRATE: &str = "firewall-migrate";
const FIREWALL_LIST: &str = "firewall-list";
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

/// Instructions for the tools this endpoint serves (PHP's OrbitServer describes its whole catalogue).
const INSTRUCTIONS: &str = "Read Orbit Gateway command activity and the Operations it refers to. This endpoint serves three tools: `activity-list` finds Activities (newest first; filter by `request_id` to find every attempt of one request, page with `before_id`), `activity-show` returns one Activity by ID, and `operation-show` returns one Operation by ID, such as the `operation_id` in an overdue alert's properties. All return the Gateway API's JSON: `{\"data\": ..., \"meta\": {...}}`.\n\n- You act as the Node whose WireGuard address your connection comes from. A `403` with `peer.identity_unknown` means that address is not an active Node; `node_access.required` means your Node has no access edge to the Gateway.\n- Pass the numeric Activity ID from `activity-list` as `activity` to `activity-show`. A failed call returns `{\"status\", \"error\": {\"code\", \"message\", \"details\"}}`; `http.404` means no such Activity, and `validation.failed` names the invalid argument in `details`.\n- `meta.request_id` identifies the read in the Gateway's activity log.";

/// The two tools' PHP manifest entries, in manifest order: (name, `query_inputs`, the `tools/list` rendering).
static TOOLS: LazyLock<Vec<(String, Vec<String>, Value)>> = LazyLock::new(|| {
    let path = std::env::var("SPIKE_MCP_MANIFEST")
        .unwrap_or_else(|_| "/srv/workspace/apps/gateway/resources/mcp/tools.json".into());
    let Some(manifest) = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return Vec::new();
    };
    let tools = manifest
        .get("tools")
        .and_then(Value::as_array)
        .or_else(|| manifest.as_array())
        .cloned()
        .unwrap_or_default();
    tools
        .iter()
        .filter(|t| {
            [
                SHOW,
                LIST,
                OPERATION,
                FIREWALL_ALLOW,
                FIREWALL_DENY,
                FIREWALL_REMOVE,
                FIREWALL_MIGRATE,
                FIREWALL_LIST,
            ]
            .contains(&t["name"].as_str().unwrap_or_default())
        })
        .map(|tool| {
            let method = tool["method"].as_str().unwrap_or_default();
            let mut schema = tool["input_schema"].clone();
            if !schema["properties"].is_object() {
                schema["properties"] = json!({});
            }
            let inputs = tool["query_inputs"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
            let entry = json!({
                "name": tool["name"], "title": tool["title"], "description": tool["description"], "inputSchema": schema,
                "annotations": {
                    "readOnlyHint": method == "GET",
                    "destructiveHint": tool["destructive"].as_bool().unwrap_or(false),
                    "idempotentHint": matches!(method, "GET" | "PUT" | "DELETE"),
                    "openWorldHint": false,
                },
            });
            (tool["name"].as_str().unwrap_or_default().to_owned(), inputs, entry)
        })
        .collect()
});

/// PHP's string form of a scalar in a URL: integers as written, floats in their shortest form ("5" for 5.0).
fn php_scalar(n: &serde_json::Number) -> String {
    n.as_i64().map_or_else(
        || {
            n.as_f64()
                .map(|f| {
                    if f.fract() == 0.0 && f.abs() < 1e15 {
                        format!("{f:.0}")
                    } else {
                        f.to_string()
                    }
                })
                .unwrap_or_default()
        },
        |i| i.to_string(),
    )
}

/// urlencode(): RFC 1738, spaces as `+`, everything but alphanumerics and `-_.` percent-encoded.
fn urlencode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(char::from(b)),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// http_build_query() for one key: null is skipped, booleans are 1/0, arrays and objects nest as `key[k]`. Bounded as
/// it builds, with the limits the list operation parses under (crate::read_audit): more than MAX_INPUT_VARS pairs or a
/// key nested deeper than MAX_INPUT_NESTING stops with that bound's message.
fn build_query(
    key: &str,
    value: &Value,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), String> {
    use crate::read_audit::{MAX_INPUT_NESTING, MAX_INPUT_VARS};
    if depth > MAX_INPUT_NESTING {
        return Err(format!(
            "A query parameter is nested deeper than {MAX_INPUT_NESTING} levels (max_input_nesting_level)."
        ));
    }
    if out.len() == MAX_INPUT_VARS
        && !matches!(value, Value::Null | Value::Array(_) | Value::Object(_))
    {
        return Err(format!(
            "The query has more than {MAX_INPUT_VARS} parameters (max_input_vars)."
        ));
    }
    match value {
        Value::Null => {}
        Value::Bool(b) => out.push(format!("{}={}", urlencode(key), if *b { "1" } else { "0" })),
        Value::Number(n) => out.push(format!("{}={}", urlencode(key), urlencode(&php_scalar(n)))),
        Value::String(s) => out.push(format!("{}={}", urlencode(key), urlencode(s))),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                build_query(&format!("{key}[{i}]"), item, depth + 1, out)?;
            }
        }
        Value::Object(map) => {
            for (k, item) in map {
                build_query(&format!("{key}[{k}]"), item, depth + 1, out)?;
            }
        }
    }
    Ok(())
}

fn json_response(status: StatusCode, request_id: &str, body: &Value) -> Response {
    respond(status, request_id, body.clone())
}

fn rpc_error(
    status: StatusCode,
    request_id: &str,
    id: Option<&Value>,
    code: i64,
    message: &str,
) -> Response {
    let mut body = json!({"jsonrpc": "2.0", "error": {"code": code, "message": message}});
    if let Some(id) = id {
        body["id"] = id.clone();
        // PHP orders `id` before `error`; key order does not change the parsed reply.
    }
    json_response(status, request_id, &body)
}

fn tool_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// ApiOperationTool::handle(): a status >= 400 is an error result with `{"status", ...envelope}`, else the API JSON.
fn api_result(status: StatusCode, body: Value) -> Value {
    if status.as_u16() < 400 {
        return tool_result(body.to_string(), false);
    }
    let mut with_status = serde_json::Map::new();
    with_status.insert("status".into(), json!(status.as_u16()));
    if let Value::Object(envelope) = body {
        with_status.extend(envelope);
    }
    tool_result(Value::Object(with_status).to_string(), true)
}

/// PHP's `(string)` of a scalar path argument, or None when PHP would empty the path segment (and fall through to
/// `activity:list`), which this port refuses instead.
fn path_argument(value: Option<&Value>) -> Option<String> {
    let text = match value? {
        Value::String(s) => s.clone(),
        Value::Number(n) => php_scalar(n),
        Value::Bool(true) => "1".to_owned(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

pub async fn handle(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let outer = request_id(&headers);
    let ip = peer.ip().to_canonical().to_string();
    let known = laravel::db::connection("gateway").map(|db| {
        db.query("select id from nodes where wireguard_ip = ? and status = 'active' limit 1")
            .bind(ip)
    });
    let known = match known {
        Ok(query) => query.scalar::<i64>().await.ok().flatten().is_some(),
        Err(_) => false,
    };
    if !known {
        return json_response(
            StatusCode::FORBIDDEN,
            &outer,
            &json!({"error": {"code": "peer.identity_unknown",
            "message": "Active WireGuard peer identity required.", "details": []}}),
        );
    }

    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            &outer,
            None,
            -32700,
            "Parse error: Invalid JSON was received by the server.",
        );
    };
    let Some(id) = request.get("id").filter(|id| !id.is_null()) else {
        let mut accepted = StatusCode::ACCEPTED.into_response();
        accepted
            .headers_mut()
            .insert("content-type", HeaderValue::from_static("application/json"));
        if let Ok(value) = HeaderValue::from_str(&outer) {
            accepted.headers_mut().insert("x-orbit-request-id", value);
        }
        return accepted;
    };
    let method = request["method"].as_str().unwrap_or_default();
    let params = &request["params"];
    let result = match method {
        "initialize" => {
            let requested = params["protocolVersion"].as_str().unwrap_or_default();
            let version = SUPPORTED_VERSIONS
                .iter()
                .find(|v| **v == requested)
                .unwrap_or(&SUPPORTED_VERSIONS[0]);
            json!({"protocolVersion": version,
                // Only what this endpoint implements (PHP also advertises resources and prompts).
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "Orbit Gateway", "version": "1.0.0"}, "instructions": INSTRUCTIONS})
        }
        "tools/list" => {
            json!({"tools": TOOLS.iter().map(|(_, _, entry)| entry.clone()).collect::<Vec<_>>()})
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let Some((_, inputs, _)) = TOOLS.iter().find(|(n, _, _)| n == name) else {
                return rpc_error(
                    StatusCode::BAD_REQUEST,
                    &outer,
                    Some(id),
                    -32602,
                    &format!(
                        "Tool [{name}] not found. The Gateway's tool list may have changed since this client listed it: list the tools again, or reconnect the MCP server."
                    ),
                );
            };
            let arguments = &params["arguments"];
            // Each call is an inner request: a fresh request id and the caller's address.
            let inner = uuid::Uuid::new_v4().to_string();
            if name == FIREWALL_LIST {
                // A read with query inputs, as activity-list: a bound error takes the read's own path.
                let mut pairs = Vec::new();
                let built = inputs
                    .iter()
                    .try_for_each(|input| match arguments.get(input) {
                        Some(value) => build_query(input, value, 0, &mut pairs),
                        None => Ok(()),
                    });
                let query = pairs.join("&");
                let query = built.map(|()| (!query.is_empty()).then_some(query.as_str()));
                let (status, body) = crate::firewall_list::audited(peer, query, &inner).await;
                api_result(status, body)
            } else if [
                FIREWALL_ALLOW,
                FIREWALL_DENY,
                FIREWALL_REMOVE,
                FIREWALL_MIGRATE,
            ]
            .contains(&name)
            {
                // ApiDispatcher: `node` fills the path, `Idempotency-Key` is the header (a non-scalar sends an empty one), and the
                // other arguments are the JSON body.
                match path_argument(arguments.get("node")) {
                    None => tool_result(
                        json!({"status": 422, "error": {"code": "validation.failed",
                        "message": "The node field is required and must be a scalar.",
                        "details": {"node": ["The node field is required and must be a scalar."]}}})
                        .to_string(),
                        true,
                    ),
                    Some(node) => {
                        let mut body = arguments.as_object().cloned().unwrap_or_default();
                        body.remove("node");
                        let key = body.remove("Idempotency-Key").map(|value| {
                            crate::firewall::IdempotencyKey::from_mcp(match value {
                                Value::String(s) => s,
                                Value::Number(n) => php_scalar(&n),
                                Value::Bool(true) => "1".to_owned(),
                                _ => String::new(),
                            })
                        });
                        let content = crate::php_json::encode(&Value::Object(body));
                        let (status, body) = match name {
                            FIREWALL_DENY => {
                                crate::firewall_deny::admitted(
                                    peer,
                                    &node,
                                    content.as_bytes(),
                                    key.into(),
                                    &inner,
                                )
                                .await
                            }
                            FIREWALL_REMOVE => {
                                crate::firewall_remove::admitted(
                                    peer,
                                    &node,
                                    content.as_bytes(),
                                    key.into(),
                                    &inner,
                                )
                                .await
                            }
                            FIREWALL_MIGRATE => {
                                crate::firewall_migrate::admitted(
                                    peer,
                                    &node,
                                    content.as_bytes(),
                                    key.into(),
                                    &inner,
                                )
                                .await
                            }
                            _ => {
                                crate::firewall::admitted(
                                    peer,
                                    &node,
                                    content.as_bytes(),
                                    key.into(),
                                    &inner,
                                )
                                .await
                            }
                        };
                        api_result(status, body)
                    }
                }
            } else if name == OPERATION {
                // Validated before dispatch, as activity-show: PHP's dispatcher would empty the path segment and serve
                // operation:list. A non-numeric id still reaches the route constraint's 404, as in PHP.
                match path_argument(arguments.get("operation")) {
                    None => tool_result(json!({"status": 422, "error": {"code": "validation.failed",
                        "message": "The operation field is required and must be a scalar.",
                        "details": {"operation": ["The operation field is required and must be a scalar."]}}}).to_string(), true),
                    Some(operation) => {
                        let mut pairs = Vec::new();
                        let built = inputs.iter().try_for_each(|input| match arguments.get(input) {
                            Some(value) => build_query(input, value, 0, &mut pairs),
                            None => Ok(()),
                        });
                        let query = pairs.join("&");
                        let query = built.map(|()| (!query.is_empty()).then_some(query.as_str()));
                        let (status, body) = crate::operation_show::audited(peer, &operation, &inner, query).await;
                        api_result(status, body)
                    }
                }
            } else if name == LIST {
                let mut pairs = Vec::new();
                let built = inputs
                    .iter()
                    .try_for_each(|input| match arguments.get(input) {
                        Some(value) => build_query(input, value, 0, &mut pairs),
                        None => Ok(()),
                    });
                let query = pairs.join("&");
                // A bound error takes the list's own path: peer and access first, then a 422 with its audit row.
                let query = built.map(|()| (!query.is_empty()).then_some(query.as_str()));
                let (status, body) = crate::activity_list::audited_query(peer, &inner, query).await;
                api_result(status, body)
            } else {
                match path_argument(arguments.get("activity")) {
                    // Refused before dispatch: never the list operation (PHP serves activity:list here).
                    None => tool_result(json!({"status": 422, "error": {"code": "validation.failed",
                        "message": "The activity field is required and must be a scalar.",
                        "details": {"activity": ["The activity field is required and must be a scalar."]}}}).to_string(), true),
                    Some(activity) => {
                        let (status, body) = crate::activity_http::audited(peer, activity, &inner, None).await;
                        api_result(status, body)
                    }
                }
            }
        }
        _ => {
            return rpc_error(
                StatusCode::NOT_FOUND,
                &outer,
                Some(id),
                -32601,
                &format!("The method [{method}] was not found."),
            );
        }
    };
    json_response(
        StatusCode::OK,
        &outer,
        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
    )
}
