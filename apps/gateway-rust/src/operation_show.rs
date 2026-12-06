//! `GET /api/v1/operations/{operation}` (route `operation:show`, OperationsController::show), for a client that holds an
//! alert's `operation_id`. It reproduces, in PHP's order:
//!
//! 1. The route's `whereNumber('operation')`: a non-numeric id matches no route, so it is a 404 before any route
//!    middleware (no peer check, no audit row) with `details: []` (NormalizeErrorDetails did not run).
//! 2. RequireActiveWireGuardPeer (403), then binding: Operation::resolveRouteBinding with `publiclyVisible()` (private
//!    Conn kinds are a 404) and `caller_node_name` from the Node named by `input.caller_node_id`.
//! 3. RequireNodeAccess with ServingNode::OperationOwning: the Operation's Node (whatever its status) or, without one,
//!    the single active Gateway; NodeAccessAuthorizer::allows() against it (crate::activity_http::allows_serving).
//! 4. ShowOperationRequest: `after_sequence` (integer ≥ 0) is validated, then unused.
//! 5. OperationData::summary(): `input` kept to scalars and strings of at most 512 bytes, `steps` from
//!    `state.native_progress.steps`, the last `native_progress.active` entry for the current step's times, the failure
//!    detail, `overdue_since`, `hold_wait_reason`, `ready_at`, and `poll_after_seconds`.
//! 6. The read audit with the bound Operation as its subject (`App\Models\Operation`, its id, its `node_id`).

use std::net::SocketAddr;

use laravel::axum::extract::{ConnectInfo, Path, RawQuery};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::{Map, Value, json};

use crate::activity_http::{
    Answer, NodeRow, active_peer, allows_serving, error, gateway_db, gateway_nodes_access,
    request_id, respond,
};
use crate::sanitizer::{php_filter, php_value};

const SUBJECT: &str = "App\\Models\\Operation";
const PRIVATE_KINDS: &[&str] = &["conn.launch", "conn.launch_inspect", "conn.launch_dispatch"];
const TERMINAL: &[&str] = &["succeeded", "failed", "cancelled", "interrupted"];

#[derive(laravel::db::FromRow)]
pub(crate) struct OperationRow {
    id: i64,
    kind: String,
    target_type: String,
    target_id: i64,
    node_id: Option<i64>,
    pub(crate) input: String,
    state: Option<String>,
    result: Option<String>,
    status: String,
    sequence: i64,
    current_step: Option<String>,
    failed_step: Option<String>,
    error_code: Option<String>,
    attempts: i64,
    triggered_by: Option<String>,
    cancel_requested_at: Option<String>,
    started_at: Option<String>,
    finished_at: Option<String>,
    created_at: Option<String>,
    caller_node_name: Option<String>,
}

fn atom(stored: Option<&str>) -> Value {
    stored.map_or(Value::Null, |s| {
        json!(format!("{}+00:00", s.replacen(' ', "T", 1)))
    })
}

fn decoded(text: Option<&str>) -> Value {
    text.and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null)
}

pub async fn show(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(operation): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let request_id = request_id(&headers);
    let (status, body) = audited(peer, &operation, &request_id, Ok(query.as_deref())).await;
    respond(status, &request_id, body)
}

/// The read as the route runs it, for the HTTP route and the MCP tool (crate::mcp). A query already known to exceed an
/// input bound arrives as Err and is refused through the same checks and audit.
pub async fn audited(
    peer: SocketAddr,
    operation: &str,
    request_id: &str,
    query: Result<Option<&str>, String>,
) -> (StatusCode, Value) {
    if operation.is_empty() || !operation.bytes().all(|b| b.is_ascii_digit()) {
        // No route matched: only global middleware ran, so no audit row and the error details stay a list.
        let (status, body, _) = error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!([]),
        );
        return (status, body);
    }
    let audited_query = query.as_ref().ok().copied().flatten();
    let audit = crate::read_audit::Read::start(
        "operation:show",
        request_id,
        peer,
        format!("api/v1/operations/{operation}"),
        audited_query,
    );
    let (answer, target) = match show_inner(peer, operation, query, request_id).await {
        Ok(done) => done,
        Err(e) => {
            tracing::error!(error = %e, "operation:show failed");
            (
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                ),
                None,
            )
        }
    };
    let (status, body, code) = answer;
    audit
        .finish_with_target(status.as_u16(), code, target)
        .await;
    (status, body)
}

type Target = Option<(&'static str, i64, Option<i64>)>;

async fn show_inner(
    peer: SocketAddr,
    operation: &str,
    query: Result<Option<&str>, String>,
    request_id: &str,
) -> laravel::Result<(Answer, Target)> {
    let consumer = match active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(denied) => return Ok((denied, None)),
    };

    let row = gateway_db()?
        .query(
            "select o.id, o.kind, o.target_type, o.target_id, o.node_id, o.input, o.state, o.result, o.status, o.sequence,
                    o.current_step, o.failed_step, o.error_code, o.attempts, o.triggered_by, o.cancel_requested_at,
                    o.started_at, o.finished_at, o.created_at,
                    (select n.name from nodes n where n.id = json_extract(o.input, '$.caller_node_id')) as caller_node_name
             from operations o where o.id = ? and o.kind not in (?, ?, ?) limit 1",
        )
        .bind(operation.to_owned())
        .bind(PRIVATE_KINDS[0])
        .bind(PRIVATE_KINDS[1])
        .bind(PRIVATE_KINDS[2])
        .select_one_as::<OperationRow>()
        .await?;
    let Some(row) = row else {
        return Ok((
            error(
                StatusCode::NOT_FOUND,
                "http.404",
                "Resource not found.",
                json!({}),
            ),
            None,
        ));
    };
    let target: Target = Some((SUBJECT, row.id, row.node_id));

    // ServingNode::OperationOwning: the Operation's Node, found whatever its status, else the Gateway.
    let owner = match row.node_id {
        Some(node) => {
            gateway_db()?
                .query("select id, name from nodes where id = ? limit 1")
                .bind(node)
                .select_one_as::<NodeRow>()
                .await?
        }
        None => None,
    };
    match owner {
        Some(serving) => {
            if !allows_serving(consumer.id, serving.id).await? {
                return Ok((
                    error(
                        StatusCode::FORBIDDEN,
                        "node_access.required",
                        "Node access is required.",
                        json!({"consumer_node": {"id": consumer.id, "name": consumer.name}, "serving_node": {"id": serving.id, "name": serving.name}}),
                    ),
                    target,
                ));
            }
        }
        None => {
            if let Some(denied) = gateway_nodes_access(&consumer).await? {
                return Ok((denied, target));
            }
        }
    }

    let query = match query {
        Ok(query) => query,
        Err(bound) => {
            return Ok((
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The request data is invalid.",
                    json!({"query": [bound]}),
                ),
                target,
            ));
        }
    };
    if let Some(message) = after_sequence_error(query) {
        return Ok((
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"after_sequence": message}),
            ),
            target,
        ));
    }
    Ok((
        (
            StatusCode::OK,
            json!({"data": summary(&row), "meta": {"request_id": request_id}}),
            None,
        ),
        target,
    ))
}

/// ShowOperationRequest: `['sometimes', 'integer', 'min:0']` with Laravel's messages (numeric form).
fn after_sequence_error(query: Option<&str>) -> Option<Vec<String>> {
    let params = match crate::read_audit::query_values(query) {
        Ok(Value::Object(map)) => map,
        _ => return Some(vec!["The query exceeds PHP's input bounds.".to_owned()]),
    };
    let value = params.get("after_sequence")?;
    let mut messages = Vec::new();
    let text = value.as_str();
    let int = text.and_then(|t| {
        let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
        let canonical = digits == "0"
            || (digits
                .bytes()
                .next()
                .is_some_and(|b| (b'1'..=b'9').contains(&b))
                && digits.bytes().all(|b| b.is_ascii_digit()));
        if canonical {
            t.trim_start_matches('+').parse::<i64>().ok()
        } else {
            None
        }
    });
    if int.is_none() {
        messages.push("The after sequence field must be an integer.".to_owned());
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "a string length or array count, compared with zero"
    )]
    let size = match value {
        Value::String(t) => t
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(t.chars().count() as f64),
        Value::Array(a) => a.len() as f64,
        Value::Object(o) => o.len() as f64,
        _ => 0.0,
    };
    if size < 0.0 {
        messages.push("The after sequence field must be at least 0.".to_owned());
    }
    (!messages.is_empty()).then_some(messages)
}

pub(crate) fn public_input(row: &OperationRow) -> Value {
    let mut input = decoded(Some(&row.input));
    if matches!(row.kind.as_str(), "process.create" | "process.update")
        && let Some(input) = input.as_object_mut()
        && input.remove("keyed_runtime_digest") != Some(Value::Bool(true))
    {
        input.remove("spec");
        input.remove("content_hash");
    }
    if row.kind == "database_server.destroy"
        && let Some(input) = input.as_object_mut()
    {
        input.remove("ownership");
    }
    input
}

/// OperationData::summary($operation, $operation->caller_node_name)->toArray().
pub(crate) fn summary(row: &OperationRow) -> Value {
    let input = public_input(row);
    let state = decoded(row.state.as_deref());
    let result = decoded(row.result.as_deref());
    let caller_node_id = input.get("caller_node_id").filter(|v| v.is_i64()).cloned();
    let terminal = TERMINAL.contains(&row.status.as_str());
    let progress = state.get("native_progress");
    // end($active): the last entry, in insertion order, of a list or an object.
    let current = progress
        .and_then(|p| p.get("active"))
        .and_then(|a| match a {
            Value::Array(items) => items.last().cloned(),
            Value::Object(map) => map.values().next_back().cloned(),
            _ => None,
        });
    let progress_time = |field: &str| match (
        &row.current_step,
        current.as_ref().and_then(|c| c.get(field)),
    ) {
        (Some(_), Some(Value::String(s))) => json!(s),
        _ => Value::Null,
    };
    let steps: Vec<Value> = progress
        .and_then(|p| p.get("steps"))
        // A list, or the engine's object keyed by step name (Engine::progress): PHP's foreach reads both.
        .and_then(|s| match s {
            Value::Array(items) => Some(items.clone()),
            Value::Object(map) => Some(map.values().cloned().collect()),
            _ => None,
        })
        .map(|rows| {
            rows.iter()
                .filter(|r| r.get("name").is_some_and(Value::is_string) && r.get("job").is_some_and(Value::is_string) && r.get("status").is_some_and(Value::is_string))
                .map(|r| json!({"name": r["name"], "job": r["job"], "status": r["status"],
                    "started_at": r.get("started_at").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
                    "finished_at": r.get("finished_at").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null)}))
                .collect()
        })
        .unwrap_or_default();
    let failure = state.get("native_failure");
    let error = match failure
        .and_then(|f| f.get("detail"))
        .and_then(Value::as_str)
    {
        Some(detail) => {
            let mut e = Map::new();
            e.insert(
                "code".into(),
                row.error_code.as_ref().map_or(Value::Null, |c| json!(c)),
            );
            e.insert("detail".into(), json!(detail));
            if row.error_code.as_deref() != Some("operation.timed_out") {
                e.insert(
                    "stderr_recorded".into(),
                    json!(
                        failure.and_then(|f| f.get("stderr_recorded")) == Some(&Value::Bool(true))
                    ),
                );
            }
            Value::Object(e)
        }
        None => Value::Null,
    };
    let poll_after_seconds = if terminal {
        Value::Null
    } else {
        // Not started: 2. A started_at that does not parse is also treated as not started (PHP would fail the cast).
        match row.started_at.as_deref().and_then(|s| {
            laravel::time::Timestamp::strptime("%Y-%m-%d %H:%M:%S %z", format!("{s} +0000")).ok()
        }) {
            None => json!(2),
            Some(started) => {
                let elapsed = laravel::time::Timestamp::now().as_second() - started.as_second();
                json!((2 + (elapsed - 10).max(0) / 10).min(15))
            }
        }
    };
    let hold_wait_reason = match (
        row.status.as_str(),
        state.get("hold_nodes"),
        state.get("hold_wait_reason"),
    ) {
        ("waiting", Some(nodes), Some(Value::String(reason))) if !nodes.is_null() => json!(reason),
        _ => Value::Null,
    };
    json!({
        "id": row.id, "kind": row.kind, "target_type": row.target_type, "target_id": row.target_id,
        "input": php_filter(input.clone(), |v| match v {
            Value::Null | Value::Bool(_) | Value::Number(_) => true,
            Value::String(s) => s.len() <= 512,
            _ => false,
        }),
        "status": row.status, "sequence": row.sequence, "current_step": row.current_step, "failed_step": row.failed_step,
        "error_code": row.error_code,
        "result": if result.is_null() { Value::Null } else { php_value(result.clone()) },
        "cancel_requested": row.cancel_requested_at.is_some(), "attempts": row.attempts, "triggered_by": row.triggered_by,
        "caller_node_id": caller_node_id,
        "caller_node_name": if caller_node_id.is_some() { row.caller_node_name.as_ref().map_or(Value::Null, |n| json!(n)) } else { Value::Null },
        "created_at": atom(row.created_at.as_deref()), "started_at": atom(row.started_at.as_deref()),
        "finished_at": atom(row.finished_at.as_deref()),
        "poll_after_seconds": poll_after_seconds, "assistance": Value::Null, "error": error,
        "current_step_started_at": progress_time("started_at"), "current_step_observed_at": progress_time("observed_at"),
        "steps": steps,
        "overdue_since": state.get("overdue_since").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
        "hold_wait_reason": hold_wait_reason,
        "ready_at": result.get("ready_at").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
    })
}
