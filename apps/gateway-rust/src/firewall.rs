//! `POST /api/v1/nodes/{node}/firewall-rules/allow` (route `firewall:allow`, MCP tool `firewall-allow`), served behind PHP's
//! pass-through, and the admission path firewall:deny shares with it. It reproduces PHP's order:
//!
//! 1. EnsureRequestId and RequireActiveWireGuardPeer (403 `peer.identity_unknown`).
//! 2. The `{node}` binding (404 `http.404`), then RequireNodeAccess with ServingNode::Target (403 `node_access.required`).
//! 3. StoreFirewallRuleRequest after TrimStrings and ConvertEmptyStringsToNull: the rules, then the source and port
//!    normalizers' messages (422 `validation.failed`).
//! 4. StoreFirewallRuleAction in one transaction: the Linux check (422 `firewall.platform_unsupported`), the Node's
//!    executor (409 `firewall.executor_unavailable`, `details.reason` `no_report` or `unsupported`, nothing recorded), the
//!    protected-access skip (a succeeded Operation with `skipped: firewall.rule_exists`, no rule and no order), the rule
//!    identity (409 `firewall.rule_conflict`, 409 `firewall.rule_overlap`, a repeat reuses the row), the rule saved as
//!    `provisioning`, and the queued Operation under the Node's firewall lock (409 `operation.target_busy`).
//! 5. In the same transaction the bound run and its step `ensure-0` (Engine::start); after the commit the start event, then
//!    the 202 with `OperationData::fromModel()->toArray()` (chart: proposed durable start, now built).
//!
//! Idempotency-Key (HandleOperationIdempotency, OperationIdempotency, OperationRequestFingerprint) runs after node access and
//! before the Form Request: a malformed key is a 422; a key this kind already has replays that Operation with a 202 when the
//! fingerprint matches, else 409 `operation.idempotency_conflict`; a new key is stored on the Operation it admits.
//!
//! The protected entries are 22, the Node's public SSH port, the VPN port and the role and managed rules
//! (crate::firewall_desired::protected_entries). There is no Swamp path: a Node whose executor has no current report listing
//! `ufw.ensure_rule` is refused before any rule is read (executor_refusal). Every request writes one Activity row
//! (crate::public_http::CommandAudit). Not reproduced: key aliases (no firewall path makes one) and the top-level JSON
//! inspector.

use std::net::SocketAddr;

use laravel::axum::body::Bytes;
use laravel::axum::extract::{ConnectInfo, FromRequest, Path, Request};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::activity_http::{
    Answer, active_peer, allows_serving, error, gateway_db, request_id, respond,
};
use crate::engine::{self, WRITER};

pub const KIND: &str = "firewall.allow";

/// The firewall mutations, each an Operation kind of its own (shared by the allow, deny and remove handlers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Allow,
    Deny,
    Remove,
    Migrate,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Allow => KIND,
            Self::Deny => "firewall.deny",
            Self::Remove => "firewall.remove",
            Self::Migrate => crate::firewall_migrate::KIND,
        }
    }

    /// The route default `firewall_action` that `$route->parameters()` adds after `node` (allow and deny only).
    fn route_action(self) -> Option<&'static str> {
        match self {
            Self::Allow => Some("allow"),
            Self::Deny => Some("deny"),
            Self::Remove | Self::Migrate => None,
        }
    }

    /// The rule action of a store (allow or deny).
    pub fn action(self) -> &'static str {
        self.route_action().unwrap_or("remove")
    }

    fn report_failure(
        self,
        request_id: &str,
        status: StatusCode,
        code: Option<&str>,
        error: Option<&laravel::Error>,
    ) {
        let route = match self {
            Self::Migrate => "/api/v1/nodes/{node}/firewall/migrate".to_owned(),
            _ => format!("/api/v1/nodes/{{node}}/firewall-rules/{}", self.action()),
        };
        crate::public_http::report_failure(request_id, &route, status, code, error);
    }
}

/// The `{node}` binding of a firewall route.
#[derive(laravel::db::FromRow, Debug, Clone)]
pub struct TargetNode {
    pub id: i64,
    pub name: String,
    pub platform: String,
    pub public_ssh_port: i64,
}

/// What every firewall mutation has once access and the Idempotency-Key passed: the caller, the bound Node, the key with its
/// fingerprint, and the request body (an object, `{}` otherwise).
pub struct Prelude {
    pub consumer: i64,
    pub target: TargetNode,
    pub keyed: Option<(String, String)>,
    pub input: Value,
}

#[derive(laravel::db::FromRow)]
struct RuleRow {
    id: i64,
    action: String,
    protocol: String,
    label: Option<String>,
}

/// The validated request: StoreFirewallRuleData.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allow {
    pub source: String,
    pub protocol: String,
    pub port: String,
    pub label: Option<String>,
}

/// The request's Idempotency-Key: none, or the header's values (PHP takes `headers->all()`).
pub struct Admission {
    key: Option<IdempotencyKey>,
    fields: Option<Value>,
}

impl From<Option<IdempotencyKey>> for Admission {
    fn from(key: Option<IdempotencyKey>) -> Self {
        Self { key, fields: None }
    }
}

pub struct IdempotencyKey {
    values: Vec<String>,
}

impl IdempotencyKey {
    pub fn from_mcp(value: String) -> Self {
        Self {
            values: vec![value],
        }
    }

    fn from_http(headers: &HeaderMap, fields: Value) -> Admission {
        let values: Vec<_> = headers
            .get_all("idempotency-key")
            .iter()
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
            .collect();
        Admission {
            key: (!values.is_empty()).then_some(Self { values }),
            fields: Some(fields),
        }
    }
}

pub async fn allow(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    request: Request,
) -> Response {
    http(Kind::Allow, peer, node, request).await
}

pub async fn http(kind: Kind, peer: SocketAddr, node: String, mut request: Request) -> Response {
    // The Unix ingress has already consumed its relay header. A TCP copy stays outside the public handler.
    request.headers_mut().remove("x-orbit-ingress-peer");
    let request_id = request_id(request.headers());
    // A disconnected PHP relay must not cancel an admission or leave its Activity running.
    let response =
        laravel::task::spawn(http_command(kind, peer, node, request, request_id.clone())).await;
    response.unwrap_or_else(|error| {
        let status = StatusCode::INTERNAL_SERVER_ERROR;
        kind.report_failure(&request_id, status, None, Some(&error.into()));
        status.into_response()
    })
}

async fn http_command(
    kind: Kind,
    peer: SocketAddr,
    node: String,
    request: Request,
    request_id: String,
) -> Response {
    use crate::public_http::{CommandAudit, PublicInput};

    let command = match kind {
        Kind::Allow => "firewall:allow",
        Kind::Deny => "firewall:deny",
        Kind::Remove => "firewall:remove",
        Kind::Migrate => "firewall:migrate",
    };
    // Commit the running Activity before waiting for the body or starting admission.
    let mut audit =
        match CommandAudit::start(command, &request_id, peer, request.uri(), &json!({})).await {
            Ok(audit) => audit,
            Err(error) => {
                let (status, body) = started(Err(error), kind, &request_id).await;
                return respond(status, &request_id, body);
            }
        };
    let headers = request.headers().clone();
    let uri = request.uri().clone();
    let bytes = match Bytes::from_request(request, &()).await {
        Ok(bytes) => bytes,
        Err(error) => return audit.refuse_extraction(&request_id, error).await,
    };
    let input = match PublicInput::from_http(&headers, &uri, bytes) {
        Ok(input) => input,
        Err(answer) => return audit.refuse_input(&request_id, answer).await,
    };
    audit.record_input(&input.fields);
    let key = IdempotencyKey::from_http(&headers, input.fields);
    let (status, body) = match kind {
        Kind::Allow | Kind::Deny => {
            admitted_as(kind, peer, &node, &input.bytes, key, &request_id).await
        }
        Kind::Remove => {
            crate::firewall_remove::admitted(peer, &node, &input.bytes, key, &request_id).await
        }
        Kind::Migrate => {
            crate::firewall_migrate::admitted(peer, &node, &input.bytes, key, &request_id).await
        }
    };
    let target = if body["error"]["code"] == "peer.identity_unknown" {
        None
    } else {
        match target_node(&node).await {
            Ok(node) => node.map(|node| node.id),
            Err(error) => {
                tracing::error!(%error, "Activity target lookup failed");
                None
            }
        }
    };
    if let Err(error) = audit.finish(target, status.as_u16(), &body).await {
        tracing::error!(%error, "Activity completion failed");
    }
    respond(status, &request_id, body)
}

/// HTTP and MCP share this admission path. A new run publishes its start after the database commit.
pub async fn admitted(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> (StatusCode, Value) {
    admitted_as(Kind::Allow, peer, node, content, key, request_id).await
}

/// The admission of a rule store (allow or deny): the prelude, the Form Request and store_rule, then the start event.
pub(crate) async fn admitted_as(
    kind: Kind,
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> (StatusCode, Value) {
    started(
        admit(kind, peer, node, content, key, request_id).await,
        kind,
        request_id,
    )
    .await
}

/// The end of every firewall mutation: for a newly admitted run, its start event before the 202 (the durable start); an
/// unhandled error is the API's 500.
pub async fn started(
    admission: laravel::Result<(Answer, Option<i64>)>,
    kind: Kind,
    request_id: &str,
) -> (StatusCode, Value) {
    match admission {
        Ok(((status, body, code), started)) => {
            if status.is_server_error() {
                kind.report_failure(request_id, status, code, None);
            }
            if let Some(operation) = started {
                // The run and its step committed with the Operation; the start event goes out before the 202. A lost or
                // unacknowledged publish still answers 202: the persisted run is the intent, and the reconciler republishes
                // its start event under the same message id.
                engine::crash("crash-after-admission-commit");
                if let Err(e) = engine::publish_start(operation).await {
                    tracing::error!(operation, error = %e, "start event not confirmed; the reconciler restarts the run");
                }
                engine::crash("crash-after-start-publish");
            }
            (status, body)
        }
        Err(e) => {
            let status = StatusCode::INTERNAL_SERVER_ERROR;
            let code = "gateway.unhandled";
            kind.report_failure(request_id, status, Some(code), Some(&e));
            let (status, body, _) = error(
                status,
                code,
                "The gateway could not complete the request.",
                json!({}),
            );
            (status, body)
        }
    }
}

async fn admit(
    kind: Kind,
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> laravel::Result<(Answer, Option<i64>)> {
    let prelude = match prelude(peer, node, content, key, kind, request_id).await? {
        Ok(prelude) => prelude,
        Err(answer) => return Ok((answer, None)),
    };
    let data = match validated(&prelude.input) {
        Ok(data) => data,
        Err(details) => {
            return Ok((
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The request data is invalid.",
                    details,
                ),
                None,
            ));
        }
    };
    store_rule(&prelude, &data, kind, request_id).await
}

async fn target_node(node: &str) -> laravel::Result<Option<TargetNode>> {
    if node.bytes().all(|b| b.is_ascii_digit()) && !node.is_empty() {
        gateway_db()?
            .query("select id, name, platform, public_ssh_port from nodes where id = ? limit 1")
            .bind(node.to_owned())
            .select_one_as::<TargetNode>()
            .await
    } else {
        Ok(None)
    }
}

/// The shared front of every firewall mutation, in PHP's order: RequireActiveWireGuardPeer (403 `peer.identity_unknown`), the
/// `{node}` binding (404 `http.404`), RequireNodeAccess with ServingNode::Target (403 `node_access.required`), then
/// HandleOperationIdempotency for `kind`: a malformed key is a 422, a key the kind already has replays its Operation (202) or
/// conflicts (409). The Form Request comes after, in the kind's own handler.
pub async fn prelude(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    kind: Kind,
    request_id: &str,
) -> laravel::Result<Result<Prelude, Answer>> {
    let consumer = match active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(denied) => return Ok(Err(denied)),
    };
    // Route model binding: a missing or non-numeric Node is a 404 before node access.
    let target = target_node(node).await?;
    let Some(target) = target else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    if !allows_serving(consumer.id, target.id).await? {
        return Ok(Err(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({"consumer_node": {"id": consumer.id, "name": consumer.name}, "serving_node": {"id": target.id, "name": target.name}}),
        )));
    }
    // HandleOperationIdempotency: after access, before the Form Request.
    let keyed = match key.key {
        None => None,
        Some(IdempotencyKey { values }) => {
            let key =
                match crate::public_http::select_idempotency_key(values.iter().map(String::as_str))
                {
                    Ok(Some(key)) => key,
                    Ok(None) => unreachable!("a stored key has at least one value"),
                    Err(answer) => return Ok(Err(answer)),
                };
            let fingerprint = fingerprint_for(kind, target.id, content);
            if let Some(replayed) = replay(kind, key, &fingerprint, request_id).await? {
                return Ok(Err(replayed));
            }
            Some((key.to_owned(), fingerprint))
        }
    };
    let input = key.fields.unwrap_or_else(|| {
        serde_json::from_slice::<Value>(content)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))
    });
    Ok(Ok(Prelude {
        consumer: consumer.id,
        target,
        keyed,
        input,
    }))
}

/// OperationRequestFingerprint::make for firewall:allow (kept for its PHP-value test).
#[cfg(test)]
pub fn fingerprint(node: i64, content: &[u8]) -> String {
    fingerprint_for(Kind::Allow, node, content)
}

/// OperationRequestFingerprint::make for a firewall route: the route's parameters (the bound Node's key, then the route default
/// `firewall_action` of allow and deny; remove has none) and the body as canonical JSON (keys sorted at every depth), or
/// `invalid-json:<sha256>`.
pub fn fingerprint_for(kind: Kind, node: i64, content: &[u8]) -> String {
    let target = match kind.route_action() {
        Some(action) => format!(r#"{{"node":{node},"firewall_action":"{action}"}}"#),
        None => format!(r#"{{"node":{node}}}"#),
    };
    crate::public_http::operation_fingerprint(None, &target, content)
}

/// OperationIdempotency::replay for this kind: the Operation this key admitted, as a 202, or the conflict.
async fn replay(
    kind: Kind,
    key: &str,
    fingerprint: &str,
    request_id: &str,
) -> laravel::Result<Option<Answer>> {
    let mut tx = gateway_db()?.begin().await?;
    let id =
        match crate::public_http::operation_replay(&mut tx, kind.name(), key, fingerprint).await? {
            Ok(Some(id)) => id,
            Ok(None) => return Ok(None),
            Err(answer) => return Ok(Some(answer)),
        };
    let data = operation_data(&mut tx, id, true).await?;
    tx.commit().await?;
    Ok(Some((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    )))
}

/// TrimStrings and ConvertEmptyStringsToNull on one input value.
fn prepared(input: &Value, key: &str) -> Option<Value> {
    input.get(key).map(|value| match value {
        Value::String(s) if s.trim().is_empty() => Value::Null,
        Value::String(s) => Value::String(s.trim().to_owned()),
        other => other.clone(),
    })
}

/// StoreFirewallRuleRequest: rules in their order, then the after-hooks; every message under its field.
pub fn validated(input: &Value) -> Result<Allow, Value> {
    let mut errors: Map<String, Value> = Map::new();
    let mut add = |field: &str, message: String| {
        if let Some(list) = errors
            .entry(field.to_owned())
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            list.push(json!(message));
        }
    };
    let chars = |s: &str| s.chars().count();
    let source = prepared(input, "source");
    match &source {
        None => {}
        Some(Value::String(s)) if chars(s) > 255 => add(
            "source",
            "The source field must not be greater than 255 characters.".into(),
        ),
        Some(Value::String(_)) => {}
        Some(_) => add("source", "The source field must be a string.".into()),
    }
    let label = prepared(input, "label");
    match &label {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if chars(s) > 255 => add(
            "label",
            "The label field must not be greater than 255 characters.".into(),
        ),
        Some(Value::String(_)) => {}
        Some(_) => add("label", "The label field must be a string.".into()),
    }
    let protocol = prepared(input, "protocol");
    match &protocol {
        None => {}
        Some(Value::String(p)) if p == "tcp" || p == "udp" => {}
        Some(_) => add("protocol", "The selected protocol is invalid.".into()),
    }
    let port = prepared(input, "port");
    match &port {
        None | Some(Value::Null) => add("port", "The port field is required.".into()),
        Some(Value::String(p)) if chars(p) > 11 => add(
            "port",
            "The port field must not be greater than 11 characters.".into(),
        ),
        Some(Value::String(_)) => {}
        Some(_) => add("port", "The port field must be a string.".into()),
    }
    // The after-hooks read the input as it was trimmed, with `source` defaulting to `any`.
    let source_text = match &source {
        None => Some("any".to_owned()),
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let normal_source = source_text.as_deref().map(normalize_source);
    if let Some(Err(())) = normal_source {
        add(
            "source",
            "The source must be any or a valid IPv4 or IPv6 CIDR.".into(),
        );
    }
    let normal_port = match &port {
        Some(Value::String(p)) => Some(normalize_port(p)),
        _ => None,
    };
    if let Some(Err(())) = normal_port {
        add(
            "port",
            "The port must be from 1 to 65535 or an ordered bounded range.".into(),
        );
    }
    if !errors.is_empty() {
        return Err(Value::Object(errors));
    }
    Ok(Allow {
        source: normal_source
            .and_then(Result::ok)
            .unwrap_or_else(|| "any".into()),
        protocol: protocol
            .and_then(|p| p.as_str().map(str::to_owned))
            .unwrap_or_else(|| "any".into()),
        port: normal_port.and_then(Result::ok).unwrap_or_default(),
        label: label.and_then(|l| l.as_str().map(str::to_owned)),
    })
}

/// FirewallPort::normalize.
pub fn normalize_port(port: &str) -> Result<String, ()> {
    let number = |d: &str| {
        (!d.is_empty() && d.len() <= 5 && d.bytes().all(|b| b.is_ascii_digit()))
            .then(|| d.parse::<u32>().ok())
            .flatten()
    };
    let (start, end) = match port.split_once(':') {
        None => (number(port).ok_or(())?, None),
        Some((a, b)) => (number(a).ok_or(())?, Some(number(b).ok_or(())?)),
    };
    if !(1..=65_535).contains(&start) || end.is_some_and(|e| e < start || e > 65_535) {
        return Err(());
    }
    Ok(end.map_or_else(|| start.to_string(), |e| format!("{start}:{e}")))
}

/// FirewallSource::normalize: `any`, or a canonical address, or a canonical network with host bits masked.
pub fn normalize_source(source: &str) -> Result<String, ()> {
    if source != source.trim() || source.is_empty() {
        return Err(());
    }
    if source == "any" {
        return Ok(source.to_owned());
    }
    let (address, prefix) = source
        .split_once('/')
        .map_or((source, None), |(a, p)| (a, Some(p)));
    let address: std::net::IpAddr = address.parse().map_err(|_| ())?;
    let width: u32 = if address.is_ipv4() { 32 } else { 128 };
    let Some(prefix) = prefix else {
        return Ok(address.to_string());
    };
    if prefix.is_empty()
        || prefix.len() > 3
        || (prefix.len() > 1 && prefix.starts_with('0'))
        || !prefix.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(());
    }
    let bits: u32 = prefix.parse().map_err(|_| ())?;
    if bits > width {
        return Err(());
    }
    let network = masked(address, bits);
    Ok(if bits == width {
        network.to_string()
    } else {
        format!("{network}/{bits}")
    })
}

fn masked(address: std::net::IpAddr, bits: u32) -> std::net::IpAddr {
    match address {
        std::net::IpAddr::V4(a) => {
            let mask = if bits == 0 {
                0
            } else {
                u32::MAX << (32 - bits)
            };
            std::net::IpAddr::V4((u32::from(a) & mask).into())
        }
        std::net::IpAddr::V6(a) => {
            let mask = if bits == 0 {
                0
            } else {
                u128::MAX << (128 - bits)
            };
            std::net::IpAddr::V6((u128::from(a) & mask).into())
        }
    }
}

/// FirewallSource::contains.
pub fn source_contains(outer: &str, inner: &str) -> bool {
    if outer == "any" {
        return true;
    }
    if inner == "any" || outer.is_empty() {
        return false;
    }
    let parse = |s: &str| -> Option<(std::net::IpAddr, u32)> {
        let (a, p) = s.split_once('/').map_or((s, None), |(a, p)| (a, Some(p)));
        let a: std::net::IpAddr = a.parse().ok()?;
        let width = if a.is_ipv4() { 32 } else { 128 };
        Some((a, p.map_or(Some(width), |p| p.parse().ok())?))
    };
    let (Some((wide, wide_bits)), Some((narrow, narrow_bits))) = (parse(outer), parse(inner))
    else {
        return false;
    };
    wide.is_ipv4() == narrow.is_ipv4()
        && narrow_bits >= wide_bits
        && masked(narrow, wide_bits) == masked(wide, wide_bits)
}

/// FirewallProtectedPorts::within.
pub fn within(inner: &str, outer: &str) -> bool {
    let range = |p: &str| -> (u32, u32) {
        let mut parts = p.split(':').map(|x| x.parse::<u32>().unwrap_or(0));
        let a = parts.next().unwrap_or(0);
        (a, parts.next().unwrap_or(a))
    };
    let (a, b) = (range(inner), range(outer));
    b.0 <= a.0 && a.1 <= b.1
}

/// FirewallRule::comment().
pub fn comment(label: Option<&str>) -> String {
    let cleaned: String = label
        .unwrap_or_default()
        .chars()
        .filter(|c| (' '..='~').contains(c) && *c != '\'' && *c != '"')
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let collapsed = if cleaned.starts_with(' ') {
        format!(" {collapsed}")
    } else {
        collapsed
    };
    let cut: String = collapsed.chars().take(64).collect();
    let label = cut.trim();
    if label.is_empty() {
        "orbit".to_owned()
    } else {
        format!("orbit {label}")
    }
}

pub fn now() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// The refusal for a Node whose executor cannot take a firewall order: 409 `firewall.executor_unavailable` with
/// `details.reason` `no_report` (no current capability report: the executor is down, stale or was never started; the
/// capability bucket forgets a report after five minutes) or `unsupported` (a current report without `ufw.ensure_rule`).
/// A failed read authorizes nothing: it counts as no report. Read outside the admission transaction, after the Linux check.
pub(crate) async fn executor_refusal(node: i64) -> Option<Answer> {
    let report = engine::node_report(node).await.unwrap_or(Value::Null);
    // A Node on Orbit's nftables table takes whole policies; a ufw Node, one ufw rule.
    let action = match crate::firewall_policy::backend_of(node).await {
        Ok(backend) if backend == "nft" => engine::POLICY_ACTION,
        Ok(_) => engine::ACTION,
        Err(_) => {
            return Some(error(
                StatusCode::CONFLICT,
                "firewall.executor_unavailable",
                "The Node's executor cannot apply firewall rules.",
                json!({"reason": "no_report"}),
            ));
        }
    };
    let reason = refusal_reason(&report, action)?;
    Some(error(
        StatusCode::CONFLICT,
        "firewall.executor_unavailable",
        "The Node's executor cannot apply firewall rules.",
        json!({"reason": reason}),
    ))
}

/// The refusal reason for a capability report, or none when it lists the action the Node's backend needs.
fn refusal_reason(report: &Value, needed: &str) -> Option<&'static str> {
    match report["actions"].as_array() {
        Some(actions) if actions.iter().any(|action| action.as_str() == Some(needed)) => None,
        Some(_) => Some("unsupported"),
        None => Some("no_report"),
    }
}

/// The Node's firewall lock: one firewall Operation at a time.
pub(crate) fn lock_key(node: i64) -> String {
    format!("node_firewall:{node}")
}

/// 409 `operation.target_busy`.
pub(crate) fn busy() -> Answer {
    error(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns this target.",
        json!({}),
    )
}

/// Ends an admitted Operation as succeeded at once, with this result and no run.
pub(crate) async fn skip(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    result: Value,
) -> laravel::Result<()> {
    let at = now();
    tx.query("update operations set status = 'succeeded', result = ?, started_at = ?, finished_at = ?, lock_key = null,
              sequence = sequence + 1, updated_at = ? where id = ?")
        .bind(result.to_string()).bind(at.clone()).bind(at.clone()).bind(at).bind(id)
        .statement()
        .await?;
    crate::firewall_notices::operation(tx, id, false, true).await
}

/// The Gateway's `WireGuard` hub port (`vpn.port`, default 51820).
pub(crate) async fn vpn_port(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<String> {
    Ok(tx
        .query("select value from settings where scope_type = 'gateway' and scope_id = 0 and key = 'vpn.port' and is_secret = 0 limit 1")
        .scalar::<String>().await?.unwrap_or_else(|| "51820".to_owned()))
}

/// Reserve SQLite's writer before reading role and rule state. A deferred read
/// snapshot cannot be promoted if a separate Gateway process commits meanwhile.
pub(super) async fn admission_transaction() -> laravel::Result<laravel::db::AnyTransaction<'static>>
{
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    Ok(tx)
}

/// StoreFirewallRuleAction::execute for allow and deny, in one transaction under the process's writer: the Linux check, the executor
/// refusal, deny's protected-port refusal, allow's protected-access skip, the rule identity, the rule saved as `provisioning`, the
/// Operation with its bound run and step.
pub async fn store_rule(
    prelude: &Prelude,
    data: &Allow,
    kind: Kind,
    request_id: &str,
) -> laravel::Result<(Answer, Option<i64>)> {
    let node = &prelude.target;
    let caller = prelude.consumer;
    let keyed = prelude.keyed.as_ref();
    let action = kind.action();
    // The executor's report is a bus read, kept outside the transaction; it answers only after the Linux check.
    let refusal = if node.platform == "linux" {
        executor_refusal(node.id).await
    } else {
        None
    };
    let _writer = WRITER.lock().await;
    let mut tx = admission_transaction().await?;
    if node.platform != "linux" {
        tx.rollback().await?;
        return Ok((
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "firewall.platform_unsupported",
                "Firewall rules require a Linux node.",
                json!({"step": "platform"}),
            ),
            None,
        ));
    }
    if let Some(answer) = refusal {
        tx.rollback().await?;
        return Ok((answer, None));
    }
    let lock_key = lock_key(node.id);
    let vpn_port = tx
        .query("select value from settings where scope_type = 'gateway' and scope_id = 0 and key = 'vpn.port' and is_secret = 0 limit 1")
        .scalar::<String>().await?.unwrap_or_else(|| "51820".to_owned());
    let mut entries = vec![];
    for port in ["22".to_owned(), node.public_ssh_port.to_string(), vpn_port] {
        entries.push(crate::firewall_desired::ProtectedEntry {
            port,
            source: "any".to_owned(),
        });
    }
    match crate::firewall_desired::protected_entries(&mut tx, node.id).await {
        Ok(managed) => entries.extend(managed),
        Err(error) => {
            tx.rollback().await?;
            return Ok((error.answer(), None));
        }
    }
    if kind == Kind::Deny {
        let ports = entries.iter().map(|entry| entry.port.as_str());
        if let Some(port) = crate::firewall_deny::guard(ports, &data.port) {
            tx.rollback().await?;
            return Ok((
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "firewall.protected_port",
                    &format!(
                        "A deny on port {} would block Orbit's port {port} on this Node.",
                        data.port
                    ),
                    json!({}),
                ),
                None,
            ));
        }
    }
    if kind == Kind::Allow
        && entries.iter().any(|entry| {
            source_contains(&entry.source, &data.source) && within(&data.port, &entry.port)
        })
    {
        // R1: Orbit's own access already admits it: a succeeded Operation, no rule, no order.
        let input = json!({"action": "allow", "source": data.source, "protocol": data.protocol, "port": data.port, "node_id": node.id,
            "caller_node_id": caller});
        let id =
            match create_operation(&mut tx, kind, node.id, &lock_key, &input, keyed, request_id)
                .await?
            {
                Created::New(id) => id,
                Created::Busy => {
                    tx.rollback().await?;
                    return Ok((busy(), None));
                }
                Created::Replayed(answer) => {
                    tx.rollback().await?;
                    return Ok((answer, None));
                }
            };
        let at = now();
        tx.query("update operations set status = 'succeeded', result = ?, started_at = ?, finished_at = ?, lock_key = null,
                  sequence = sequence + 1, updated_at = ? where id = ?")
            .bind(json!({"backend": "active", "skipped": "firewall.rule_exists"}).to_string())
            .bind(at.clone())
            .bind(at.clone())
            .bind(at)
            .bind(id)
            .statement()
            .await?;
        crate::firewall_notices::operation(&mut tx, id, false, true).await?;
        let body = operation_data(&mut tx, id, false).await?;
        tx.commit().await?;
        return Ok((
            (
                StatusCode::ACCEPTED,
                json!({"data": body, "meta": {"request_id": request_id}}),
                None,
            ),
            None,
        ));
    }
    // identity(): one rule per (port, protocol, source); the opposite action conflicts, `any` overlaps a protocol.
    let same = tx
        .query("select id, action, protocol, label from firewall_rules where node_id = ? and port = ? and source = ? order by id")
        .bind(node.id)
        .bind(data.port.clone())
        .bind(data.source.clone())
        .select_as::<RuleRow>()
        .await?;
    let mut existing = None;
    for rule in &same {
        if rule.protocol == data.protocol {
            if rule.action != action {
                tx.rollback().await?;
                return Ok((
                    error(
                        StatusCode::CONFLICT,
                        "firewall.rule_conflict",
                        &format!(
                            "Node [{}] already has a {} rule for {}/{} from {}.",
                            node.name, rule.action, data.port, rule.protocol, data.source
                        ),
                        json!({}),
                    ),
                    None,
                ));
            }
            existing = Some(rule);
            break;
        }
        if rule.protocol == "any" || data.protocol == "any" {
            tx.rollback().await?;
            return Ok((
                error(
                    StatusCode::CONFLICT,
                    "firewall.rule_overlap",
                    &format!(
                        "Firewall rule {}/{} from {} overlaps {}/{} from {}.",
                        data.port,
                        rule.protocol,
                        data.source,
                        data.port,
                        data.protocol,
                        data.source
                    ),
                    json!({}),
                ),
                None,
            ));
        }
    }
    let label = data
        .label
        .clone()
        .or_else(|| existing.and_then(|r| r.label.clone()));
    let at = now();
    let rule_id = match existing {
        Some(rule) => {
            tx.query("update firewall_rules set action = ?, source = ?, protocol = ?, port = ?, label = ?, status = 'provisioning',
                      failed_step = null, error_code = null, updated_at = ? where id = ?")
                .bind(action).bind(data.source.clone()).bind(data.protocol.clone()).bind(data.port.clone()).bind(label.clone()).bind(at).bind(rule.id)
                .statement()
                .await?;
            rule.id
        }
        None => tx
            .query("insert into firewall_rules (node_id, action, source, protocol, port, status, label, created_at, updated_at)
                    values (?, ?, ?, ?, ?, 'provisioning', ?, ?, ?) returning id")
            .bind(node.id).bind(action).bind(data.source.clone()).bind(data.protocol.clone()).bind(data.port.clone()).bind(label.clone())
            .bind(at.clone()).bind(at)
            .insert_returning_id()
            .await?
            .ok_or_else(|| laravel::abort_with(500, "firewall rule insert returned no id"))?,
    };
    let input = json!({"rule_id": rule_id, "label": label, "action": action, "source": data.source, "protocol": data.protocol,
        "port": data.port, "node_id": node.id, "caller_node_id": caller,
        "firewall": {"rule": {"node_id": node.id, "action": action, "port": data.port, "protocol": data.protocol, "source": data.source,
            "comment": comment(label.as_deref()), "retain": false}, "ensure": "present"}});
    let id = match create_operation(&mut tx, kind, node.id, &lock_key, &input, keyed, request_id)
        .await?
    {
        Created::New(id) => id,
        Created::Busy => {
            tx.rollback().await?;
            return Ok((busy(), None));
        }
        Created::Replayed(answer) => {
            tx.rollback().await?;
            return Ok((answer, None));
        }
    };
    if let Some(refused) = crate::firewall_policy::start(&mut tx, id, node.id).await? {
        tx.rollback().await?;
        return Ok((refused, None));
    }
    let body = operation_data(&mut tx, id, false).await?;
    tx.commit().await?;
    Ok((
        (
            StatusCode::ACCEPTED,
            json!({"data": body, "meta": {"request_id": request_id}}),
            None,
        ),
        Some(id),
    ))
}

pub enum Created {
    New(i64),
    Busy,
    Replayed(Answer),
}

/// OperationStore::create: the key's Operation when another request admitted it meanwhile (its replay), else a queued
/// Operation under the lock key, carrying the key and fingerprint; busy when the lock's unique index refuses it.
pub async fn create_operation(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: Kind,
    node: i64,
    lock_key: &str,
    input: &Value,
    keyed: Option<&(String, String)>,
    request_id: &str,
) -> laravel::Result<Created> {
    if let Some((key, fingerprint)) = keyed {
        let found = tx
            .query("select id from operations where kind = ? and idempotency_key = ? limit 1")
            .bind(kind.name())
            .bind(key.clone())
            .scalar::<i64>()
            .await?;
        if found.is_some() {
            return Ok(Created::Replayed(replay(kind, key, fingerprint, request_id).await?.unwrap_or_else(|| error(StatusCode::CONFLICT,
                "operation.idempotency_conflict", "This operation kind already has the Idempotency-Key with another target or input.", json!({})))));
        }
    }
    let held = tx
        .query("select id from operations where lock_key = ? limit 1")
        .bind(lock_key.to_owned())
        .scalar::<i64>()
        .await?;
    if held.is_some() {
        return Ok(Created::Busy);
    }
    let at = now();
    let id = tx
        .query("insert into operations (operation_version, kind, target_type, target_id, node_id, lock_key, input, state, status, sequence,
                attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
                values (1, ?, 'node_firewall', ?, ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?, ?, ?, ?) returning id")
        .bind(kind.name())
        .bind(node)
        .bind(node)
        .bind(lock_key.to_owned())
        .bind(input.to_string())
        .bind(request_id.to_owned())
        .bind(keyed.map(|(k, _)| k.clone()))
        .bind(keyed.map(|(_, f)| f.clone()))
        .bind(at.clone())
        .bind(at)
        .insert_returning_id()
        .await?;
    if let Some(id) = id {
        crate::firewall_notices::operation(tx, id, true, true).await?;
    }
    Ok(id.map_or(Created::Busy, Created::New))
}

/// OperationData::fromModel()->toArray() for the 202: the full input, no `steps`; a replay names the caller Node.
pub async fn operation_data(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    named: bool,
) -> laravel::Result<Value> {
    let row = tx
        .query(
            "select o.id, o.kind, o.target_type, o.target_id, o.node_id, o.input, o.state, o.result, o.status, o.sequence,
                    o.current_step, o.failed_step, o.error_code, o.attempts, o.triggered_by, o.cancel_requested_at,
                    o.started_at, o.finished_at, o.created_at,
                    case when ? then (select n.name from nodes n where n.id = json_extract(o.input, '$.caller_node_id')) end as caller_node_name
             from operations o where o.id = ?",
        )
        .bind(named)
        .bind(id)
        .select_one_as::<crate::operation_show::OperationRow>()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "operation vanished"))?;
    let mut data = crate::operation_show::summary(&row);
    if let Value::Object(map) = &mut data {
        map.insert("input".into(), crate::operation_show::public_input(&row));
        map.remove("steps");
    }
    Ok(data)
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("firewall:allow");
crate::firewall_notices::activity_command!("firewall:deny");
crate::firewall_notices::activity_command!("firewall:remove");

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn admission_reserves_the_writer_before_reading_firewall_state() -> laravel::Result<()> {
        use laravel::db::sqlx::{self, Connection, sqlite::SqliteConnection};

        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let mut other = SqliteConnection::connect(&url).await?;
        sqlx::query("pragma journal_mode=wal")
            .execute(&mut other)
            .await?;
        sqlx::query("pragma busy_timeout=0")
            .execute(&mut other)
            .await?;
        sqlx::query("create table operations (sequence integer)")
            .execute(&mut other)
            .await?;
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        app.scope(async || {
            let tx = admission_transaction().await?;
            let concurrent = sqlx::query("insert into operations values (1)")
                .execute(&mut other)
                .await
                .unwrap_err();
            assert_eq!(
                concurrent
                    .as_database_error()
                    .and_then(|e| e.code())
                    .as_deref(),
                Some("5")
            );
            tx.rollback().await?;
            sqlx::query("insert into operations values (1)")
                .execute(&mut other)
                .await?;
            Ok(())
        })
        .await
    }

    #[test]
    fn ports_and_sources_normalize_as_php() {
        assert_eq!(normalize_port("08000:08100"), Ok("8000:8100".into()));
        assert_eq!(normalize_port("22:22"), Ok("22:22".into()));
        assert!(
            normalize_port("0").is_err()
                && normalize_port("65536").is_err()
                && normalize_port("10:9").is_err()
                && normalize_port("1:").is_err()
        );
        assert!(
            source_contains("any", "10.0.0.1")
                && !source_contains("10.0.0.0/8", "any")
                && source_contains("10.0.0.0/8", "10.1.2.3")
        );
        assert!(within("22", "22") && within("100:200", "1:65535") && !within("21:22", "22"));
        assert_eq!(comment(Some("  web \"x\"  ")), "orbit web x");
        assert_eq!(comment(None), "orbit");
    }

    #[test]
    fn source_prefixes_match_php() {
        for (source, expected) in [
            ("10.0.0.1/", None),
            ("10.0.0.1/+8", None),
            ("10.0.0.1/-8", None),
            ("10.0.0.1/08", None),
            ("10.0.0.1/33", None),
            ("::1/129", None),
            ("::1/0128", None),
            (" any", None),
            ("any", Some("any")),
            ("10.0.0.1", Some("10.0.0.1")),
            ("10.0.0.1/0", Some("0.0.0.0/0")),
            ("10.0.0.1/32", Some("10.0.0.1")),
            ("192.0.2.99/24", Some("192.0.2.0/24")),
            ("::1/0", Some("::/0")),
            ("2001:0db8::1/64", Some("2001:db8::/64")),
            ("2001:0db8::1/128", Some("2001:db8::1")),
        ] {
            assert_eq!(
                normalize_source(source),
                expected.map(str::to_owned).ok_or(()),
                "{source}"
            );
        }
    }

    #[test]
    fn validation_reports_rules_then_normalizers() {
        assert_eq!(
            validated(&json!({})),
            Err(json!({"port": ["The port field is required."]}))
        );
        assert_eq!(
            validated(&json!({"port": "70000", "protocol": "any", "source": ""})),
            Err(json!({
            "source": ["The source field must be a string."], "protocol": ["The selected protocol is invalid."],
            "port": ["The port must be from 1 to 65535 or an ordered bounded range."]}))
        );
        assert_eq!(
            validated(&json!({"port": "443", "source": "10.0.0.1/"})),
            Err(json!({"source": ["The source must be any or a valid IPv4 or IPv6 CIDR."]}))
        );
        assert_eq!(
            validated(&json!({"port": " 443 ", "protocol": "tcp", "source": "192.0.2.1"})),
            Ok(Allow {
                source: "192.0.2.1".into(),
                protocol: "tcp".into(),
                port: "443".into(),
                label: None
            })
        );
    }
}

#[cfg(test)]
mod fingerprint_tests {
    /// Values from PHP's OperationRequestFingerprint::make for `firewall:allow` on Node 2 (artisan tinker, this checkout).
    #[test]
    fn the_fingerprint_matches_php() {
        let body = r#"{"protocol":"tcp","port":"8443","source":"10.231.0.1","label":"web/€"}"#;
        assert_eq!(
            super::fingerprint(2, body.as_bytes()),
            "2f1fd6c87b758b1410f4f23ba71145ec329776994c7a60bd6535d497259cefde"
        );
        assert_eq!(
            super::fingerprint(2, b"not json"),
            "84cc7e1f084ceecfb6592109566282edc14fc45ecd762b2099364aa9aba0a348"
        );
    }

    #[test]
    fn the_executor_refusal_names_its_reason() {
        for (report, reason) in [
            (serde_json::json!(null), Some("no_report")),
            (serde_json::json!({}), Some("no_report")),
            (
                serde_json::json!({"actions": "ufw.ensure_rule"}),
                Some("no_report"),
            ),
            (serde_json::json!({"actions": []}), Some("unsupported")),
            (
                serde_json::json!({"actions": ["proof.noop", "ufw.rule.list"]}),
                Some("unsupported"),
            ),
            (serde_json::json!({"actions": [7, "ufw.ensure_rule"]}), None),
        ] {
            assert_eq!(
                super::refusal_reason(&report, crate::engine::ACTION),
                reason,
                "{report}"
            );
        }
    }
}
