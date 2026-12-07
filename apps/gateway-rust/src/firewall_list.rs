//! `GET /api/v1/firewall-rules` (route `firewall:list`, MCP tool `firewall-list`): the one read of firewall rules,
//! Gateway state only (docs/cli/firewall/list.mmd). No Operation, bus call, queue or request to a Node. In PHP's order:
//!
//! 1. RequireActiveWireGuardPeer (403 `peer.identity_unknown`).
//! 2. RequireNodeAccess with ServingNode::Collection: NodeAccessAuthorizer::hasAnyAccess, else 403
//!    `node_access.required` with `serving_node: null`.
//! 3. ListFirewallRulesRequest: `managed` and `live` are `sometimes|boolean` (422 `validation.failed`), then `nodeId()`:
//!    a present `node` must pass FILTER_VALIDATE_INT with min 1 (422 `firewall.node_id_invalid`).
//! 4. FirewallRulesController::index: `Node::findOrFail` (404 `http.404`), then `allows()` (403 `node_access.required`
//!    with only `serving_node`); without `node`, accessibleNodeIds().
//! 5. ListFirewallRulesAction: per Node by id, the recorded rules in UFW order (FirewallRuleOrder) as FirewallRuleData
//!    without `backend_status`; `managed` adds ListManagedFirewallRulesAction (crate::firewall_desired); `live` adds the
//!    agent's liveness (NodeAgentLiveness) and the comparison with the last `ufw` fact (ListLiveFirewallRulesAction,
//!    LiveFirewallSnapshot).
//! 6. Record the read once. The ordinary PHP Gateway owns Activity for requests it forwards.
//!    Direct Rust requests use crate::read_audit, with no subject because the route binds no model.
//!
//! The agent's liveness reads PHP's own AgentStateView store, the file cache at `$ORBIT_HOME/cache/agent-view`
//! (CacheAgentStateView). Without `ORBIT_HOME` there is no view, as when the store is empty: an eligible Node's agent is
//! `unknown`. Unlike PHP's FileStore, an expired entry is read as missing but not deleted: the read changes nothing.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use laravel::axum::Extension;
use laravel::axum::extract::{ConnectInfo, RawQuery};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::{Map, Value, json};

use crate::activity_http::{
    Answer, NodeRow, active_peer, allows_serving, error, gateway_db, request_id, respond,
};
use crate::firewall_desired::{DesiredError, DesiredRule, desired_rules};
use crate::firewall_ingress::PhpIngress;

pub async fn list(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    RawQuery(query): RawQuery,
    php_ingress: Option<Extension<PhpIngress>>,
    headers: HeaderMap,
) -> Response {
    let request_id = request_id(&headers);
    let query = Ok(query.as_deref());
    let (status, body) = if php_ingress.is_some() {
        let (status, body, _) = answer(peer, query, &request_id).await;
        (status, body)
    } else {
        audited(peer, query, &request_id).await
    };
    respond(status, &request_id, body)
}

/// The read as the route runs it, for the HTTP route and the MCP tool (crate::mcp). A query already known to exceed an
/// input bound arrives as Err and is refused after the peer and access checks, with its audit row.
pub async fn audited(
    peer: SocketAddr,
    query: Result<Option<&str>, String>,
    request_id: &str,
) -> (StatusCode, Value) {
    let audited_query = query.as_ref().ok().copied().flatten();
    let audit = crate::read_audit::Read::start(
        "firewall:list",
        request_id,
        peer,
        "api/v1/firewall-rules".to_owned(),
        audited_query,
    );
    let (status, body, code) = answer(peer, query, request_id).await;
    audit.finish(status.as_u16(), code).await;
    (status, body)
}

async fn answer(peer: SocketAddr, query: Result<Option<&str>, String>, request_id: &str) -> Answer {
    match list_inner(peer, query, request_id).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::error!(error = %e, "firewall:list failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        }
    }
}

async fn list_inner(
    peer: SocketAddr,
    query: Result<Option<&str>, String>,
    request_id: &str,
) -> laravel::Result<Answer> {
    let consumer = match active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(denied) => return Ok(denied),
    };
    let scope = Scope::of(consumer.id).await?;
    if !scope.any() {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({"consumer_node": {"id": consumer.id, "name": consumer.name}, "serving_node": null}),
        ));
    }

    let params = match query.and_then(crate::read_audit::query_values) {
        Ok(Value::Object(params)) => params,
        Ok(_) => Map::new(),
        Err(bound) => {
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"query": [bound]}),
            ));
        }
    };
    let mut invalid = Map::new();
    for flag in ["managed", "live"] {
        if params
            .get(flag)
            .is_some_and(|v| !matches!(v.as_str(), Some("0" | "1")))
        {
            invalid.insert(
                flag.to_owned(),
                json!([format!("The {flag} field must be true or false.")]),
            );
        }
    }
    if !invalid.is_empty() {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(invalid),
        ));
    }
    let managed = params.get("managed").and_then(Value::as_str) == Some("1");
    let live = params.get("live").and_then(Value::as_str) == Some("1");

    let ids = match params.get("node") {
        None if scope.everything => None,
        None => Some(scope.granted),
        Some(value) => {
            let Some(node_id) = value.as_str().and_then(positive_int) else {
                return Ok(error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "firewall.node_id_invalid",
                    "Node ID must be a positive integer.",
                    json!({}),
                ));
            };
            let Some(node) = gateway_db()?
                .query("select id, name from nodes where id = ? limit 1")
                .bind(node_id)
                .select_one_as::<NodeRow>()
                .await?
            else {
                return Ok(error(
                    StatusCode::NOT_FOUND,
                    "http.404",
                    "Resource not found.",
                    json!({}),
                ));
            };
            if !allows_serving(consumer.id, node.id).await? {
                return Ok(error(
                    StatusCode::FORBIDDEN,
                    "node_access.required",
                    "Node access is required.",
                    json!({"serving_node": {"id": node.id, "name": node.name}}),
                ));
            }
            Some(vec![node.id])
        }
    };

    let mut data = Vec::new();
    for node in nodes(ids.as_deref()).await? {
        match for_node(&node, managed, live).await {
            Ok(entry) => data.push(entry),
            // An exception of the desired catalog (crate::firewall_desired) answers as PHP renders it.
            Err(e) => return Ok(e.answer()),
        }
    }
    Ok((
        StatusCode::OK,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

/// FILTER_VALIDATE_INT with `min_range` 1: an optional sign, no leading zero, within i64.
fn positive_int(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let canonical = digits == "0"
        || (digits
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
            && digits.bytes().all(|b| b.is_ascii_digit()));
    if !canonical {
        return None;
    }
    text.trim_start_matches('+')
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 1)
}

/// NodeAccessAuthorizer's view of one consumer: whether it addresses every Node (control-plane or Gateway authority),
/// and its direct grants.
struct Scope {
    everything: bool,
    granted: Vec<i64>,
}

#[derive(laravel::db::FromRow)]
struct Id {
    id: i64,
}

impl Scope {
    async fn of(consumer: i64) -> laravel::Result<Self> {
        let gateway = gateway_db()?
            .query(
                "select n.id from nodes n where n.status = 'active' and exists (select 1 from node_roles r
                   where r.node_id = n.id and r.role = 'gateway' and r.status = 'active') order by n.id limit 1",
            )
            .select_one_as::<Id>()
            .await?;
        // allows(consumer, activeGateway) is hasControlPlaneAuthority || hasGatewayAuthority. Without an active Gateway
        // only the remembered serving host has authority (an active gateway role would make the consumer one).
        let everything = match gateway {
            Some(gateway) => allows_serving(consumer, gateway.id).await?,
            None => serving_host().await? == Some(consumer),
        };
        let granted = gateway_db()?
            .query("select serving_node_id as id from node_access where consumer_node_id = ? order by serving_node_id")
            .bind(consumer)
            .select_as::<Id>()
            .await?
            .into_iter()
            .map(|row| row.id)
            .collect();
        Ok(Self {
            everything,
            granted,
        })
    }

    /// hasAnyAccess().
    fn any(&self) -> bool {
        self.everything || !self.granted.is_empty()
    }
}

#[derive(laravel::db::FromRow)]
struct Setting {
    value: Option<String>,
}

/// GatewayServingHost::nodeId(), read as crate::activity_http::allows_serving reads it.
async fn serving_host() -> laravel::Result<Option<i64>> {
    Ok(gateway_db()?
        .query("select value from settings where scope_type = 'gateway' and scope_id = 0 and key = 'gateway.serving_node_id' and is_secret = 0 limit 1")
        .select_one_as::<Setting>()
        .await?
        .and_then(|row| row.value)
        .filter(|v| v.as_bytes().first().is_some_and(|b| (b'1'..=b'9').contains(b)) && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<i64>().ok()))
}

#[derive(laravel::db::FromRow)]
struct ListedNode {
    id: i64,
    name: String,
    status: String,
    platform: Option<String>,
    wireguard_ip: Option<String>,
    ssh_host_fingerprint: Option<String>,
}

/// `Node::query()->whereIn('id', $ids)->orderBy('id')`.
async fn nodes(ids: Option<&[i64]>) -> laravel::Result<Vec<ListedNode>> {
    let db = gateway_db()?;
    let query = match ids {
        Some(ids) => db
            .query("select id, name, status, platform, wireguard_ip, ssh_host_fingerprint from nodes
                    where id in (select value from json_each(?)) order by id")
            .bind(json!(ids).to_string()),
        None => db.query("select id, name, status, platform, wireguard_ip, ssh_host_fingerprint from nodes order by id"),
    };
    query.select_as::<ListedNode>().await
}

#[derive(laravel::db::FromRow, Debug, Clone)]
pub(crate) struct RuleRow {
    pub id: i64,
    pub node_id: i64,
    pub label: Option<String>,
    pub action: String,
    pub source: String,
    pub protocol: String,
    pub port: String,
    pub status: String,
    pub failed_step: Option<String>,
    pub error_code: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct FactRow {
    data: String,
    observed_at: String,
}

async fn for_node(node: &ListedNode, managed: bool, live: bool) -> Result<Value, DesiredError> {
    let recorded = gateway_db()?
        .query("select id, node_id, label, action, source, protocol, port, status, failed_step, error_code from firewall_rules where node_id = ?")
        .bind(node.id)
        .select_as::<RuleRow>()
        .await?;
    let ordered = order(recorded);
    let desired = if managed || (live && node.platform.as_deref() == Some("linux")) {
        let db = gateway_db()?;
        let mut tx = db.begin().await?;
        let rules = desired_rules(&mut tx, node.id).await?;
        tx.commit().await?;
        rules
    } else {
        Vec::new()
    };
    if !live {
        return Ok(entry(
            node.id,
            &node.name,
            &ordered,
            managed.then_some(&desired),
            None,
        ));
    }
    let agent = liveness(node);
    let linux = node.platform.as_deref() == Some("linux");
    // On Orbit's nftables table the live rules come from the `firewall` fact, in the `ufw` fact's shape
    // (docs/reference/firewall-nftables.md#the-live-view); on ufw, from the `ufw` fact.
    let nft = linux && crate::firewall_policy::backend_of(node.id).await? == "nft";
    let fact = if linux {
        // FirewallInspectionInput::expected() lists the operator rules by port, protocol and source.
        let mut fact = gateway_db()?
            .query(
                "select data, observed_at from node_facts where node_id = ? and kind = ? limit 1",
            )
            .bind(node.id)
            .bind(if nft { "firewall" } else { "ufw" })
            .select_one_as::<FactRow>()
            .await?;
        if nft && let Some(row) = fact.as_mut() {
            row.data = nft_fact(&row.data).to_string();
        }
        fact
    } else {
        None
    };
    let by_tuple = gateway_db()?
        .query(
            "select id, node_id, label, action, source, protocol, port, status, failed_step, error_code from firewall_rules
             where node_id = ? order by port, protocol, source",
        )
        .bind(node.id)
        .select_as::<RuleRow>()
        .await?;
    let fact = fact.map(|f| {
        (
            serde_json::from_str::<Value>(&f.data).unwrap_or(Value::Null),
            zulu(&f.observed_at),
        )
    });
    let read = LiveInput {
        linux: node.platform.as_deref() == Some("linux"),
        nft,
        fact: fact.as_ref().map(|(d, o)| (d, o.clone())),
        desired: &desired,
        by_tuple: &by_tuple,
    };
    Ok(entry(
        node.id,
        &node.name,
        &ordered,
        managed.then_some(&desired),
        Some((agent, read)),
    ))
}

/// The `firewall` fact of an nftables Node as the `ufw` fact the comparison reads: the table is the backend, active while
/// it is loaded, and its rules are the ones the executor read back (excluding the Gateway's internal Docker bridge hand-off).
fn nft_fact(data: &str) -> Value {
    let fact = serde_json::from_str::<Value>(data).unwrap_or(Value::Null);
    let loaded = fact["live_present"] == true && fact["state"] != "absent";
    let rules: Vec<Value> = fact["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|rule| rule["comment"].as_str() != Some("orbit:docker-bridges"))
        .cloned()
        .collect();
    json!({"installed": true, "enabled": loaded, "rules": rules})
}

/// `observed_at->toIso8601ZuluString()` of a stored UTC datetime.
fn zulu(stored: &str) -> String {
    let parsed = laravel::time::Timestamp::strptime(
        "%Y-%m-%d %H:%M:%S %z",
        format!("{} +0000", stored.get(..19).unwrap_or(stored)),
    );
    parsed.map_or_else(
        |_| stored.to_owned(),
        |t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
}

/// FirewallRuleData::fromModel()->toArray() without `backend_status`.
fn rule_data(rule: &RuleRow, node: &str) -> Map<String, Value> {
    let Value::Object(map) = json!({
        "id": rule.id, "node_id": rule.node_id, "node": node, "label": rule.label, "action": rule.action,
        "source": rule.source, "protocol": rule.protocol, "port": rule.port, "status": rule.status,
        "failed_step": rule.failed_step, "error_code": rule.error_code,
    }) else {
        unreachable!()
    };
    map
}

pub(crate) struct LiveInput<'a> {
    pub linux: bool,
    /// The Node runs Orbit's nftables table: an operator rule is named `orbit:rule-<id>` there.
    pub nft: bool,
    pub fact: Option<(&'a Value, String)>,
    pub desired: &'a [DesiredRule],
    pub by_tuple: &'a [RuleRow],
}

/// ListFirewallRulesAction::forNode() over rows already read: `managed` holds the desired rules when asked, `live` the
/// agent's state and the live input when asked.
pub(crate) fn entry(
    node_id: i64,
    name: &str,
    ordered: &[RuleRow],
    managed: Option<&Vec<DesiredRule>>,
    live: Option<(Option<Value>, LiveInput<'_>)>,
) -> Value {
    let rules: Vec<Map<String, Value>> = ordered.iter().map(|r| rule_data(r, name)).collect();
    let managed_rows: Option<Vec<Map<String, Value>>> = managed.map(|d| {
        d.iter()
            .map(|r| r.list_row().as_object().cloned().unwrap_or_default())
            .collect()
    });
    let mut out = Map::new();
    out.insert("node_id".into(), json!(node_id));
    out.insert("node".into(), json!(name));
    let Some((agent, input)) = live else {
        out.insert("rules".into(), json!(rules));
        if let Some(rows) = managed_rows {
            out.insert("managed".into(), json!(rows));
        }
        return Value::Object(out);
    };

    let read = live_read(&input);
    let matches = name_matches(&read);
    let absent = if matches!(read.backend.as_str(), "inactive" | "absent") {
        "missing"
    } else {
        "unverifiable"
    };
    let rule_matches: Vec<(i64, String)> = if read.backend == "active" {
        let data = input.fact.as_ref().map(|(d, _)| *d);
        ordered
            .iter()
            .map(|r| {
                (
                    r.id,
                    data.map_or_else(
                        || "unverifiable".to_owned(),
                        |d| rule_comparison(d, r, input.nft),
                    ),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let unmatched: Vec<Value> = read
        .live
        .iter()
        .filter(|row| {
            // Orbit's own rules show only with --managed; `orbit:rule-<id>` names an operator rule on nftables.
            let comment = row["comment"].as_str().unwrap_or_default();
            matches!(row["match"].as_str(), Some("unmanaged" | "drift"))
                && (managed.is_some()
                    || !comment.starts_with("orbit:")
                    || comment.starts_with("orbit:rule-"))
        })
        .cloned()
        .collect();
    let offline = agent.as_ref().is_some_and(|a| a["state"] == "offline");
    out.insert("agent".into(), agent.unwrap_or(Value::Null));
    out.insert(
        "rules".into(),
        json!(
            rules
                .into_iter()
                .zip(ordered)
                .map(|(mut row, r)| {
                    let found = rule_matches
                        .iter()
                        .find(|(id, _)| *id == r.id)
                        .map_or(absent, |(_, m)| m.as_str());
                    row.insert("match".into(), json!(found));
                    row
                })
                .collect::<Vec<_>>()
        ),
    );
    if let Some(rows) = managed_rows {
        out.insert(
            "managed".into(),
            json!(
                rows.into_iter()
                    .map(|mut row| {
                        let found = row["name"]
                            .as_str()
                            .and_then(|n| matches.iter().find(|(k, _)| k == n))
                            .map_or(absent, |(_, m)| m.as_str());
                        row.insert("match".into(), json!(found));
                        row
                    })
                    .collect::<Vec<_>>()
            ),
        );
    }
    out.insert("live".into(), json!({"backend_status": read.backend, "observed_at": read.observed_at, "possibly_outdated": offline, "unmatched": unmatched}));
    Value::Object(out)
}

/// ListFirewallRulesAction::Severity, worst first.
fn severity(m: &str) -> Option<u8> {
    match m {
        "missing" => Some(0),
        "drift" => Some(1),
        "unverifiable" => Some(2),
        "exact" => Some(3),
        _ => None,
    }
}

/// ListFirewallRulesAction::matches(): each intended rule's match by name, the weakest line deciding.
fn name_matches(read: &LiveRead) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for row in read.live.iter().chain(&read.missing) {
        let (Some(name), Some(m)) = (row["name"].as_str(), row["match"].as_str()) else {
            continue;
        };
        let Some(level) = severity(m) else { continue };
        match out.iter_mut().find(|(n, _)| n == name) {
            Some(slot) => {
                if severity(&slot.1).is_some_and(|current| level < current) {
                    slot.1 = m.to_owned();
                }
            }
            None => {
                // `$matches[$name] ?? 'exact'`: a first value worse than exact is set by the first branch, an exact
                // one by the second; either way the first value is stored.
                out.push((name.to_owned(), m.to_owned()));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------
// FirewallRuleOrder

/// FirewallRuleOrder::sort(): by id, each rule placed above the first earlier rule that is broader and overlaps it.
pub(crate) fn order(mut rules: Vec<RuleRow>) -> Vec<RuleRow> {
    rules.sort_by_key(|r| r.id);
    let mut placed: Vec<RuleRow> = Vec::with_capacity(rules.len());
    for rule in rules {
        let at = placed
            .iter()
            .position(|other| above(&rule, other))
            .unwrap_or(placed.len());
        placed.insert(at, rule);
    }
    placed
}

fn above(rule: &RuleRow, other: &RuleRow) -> bool {
    overlap(rule, other) && contains(&other.source, &rule.source)
}

fn overlap(a: &RuleRow, b: &RuleRow) -> bool {
    if a.protocol != "any" && b.protocol != "any" && a.protocol != b.protocol {
        return false;
    }
    let (a_start, a_end) = bounds(&a.port);
    let (b_start, b_end) = bounds(&b.port);
    a_start <= b_end && b_start <= a_end
}

/// PHP's `intval()` of a string: leading whitespace, an optional sign and the leading digits; 0 without digits.
fn php_intval(text: &str) -> i64 {
    let t = text.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, rest) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let value = digits
        .parse::<i64>()
        .unwrap_or(if digits.is_empty() { 0 } else { i64::MAX });
    if negative { -value } else { value }
}

fn bounds(port: &str) -> (i64, i64) {
    let mut parts = port.split(':').map(php_intval);
    let start = parts.next().unwrap_or(0);
    (start, parts.next().unwrap_or(start))
}

/// inet_pton(): the packed address, or None.
fn packed(address: &str) -> Option<Vec<u8>> {
    match address.parse::<IpAddr>().ok()? {
        IpAddr::V4(v4) => Some(v4.octets().to_vec()),
        IpAddr::V6(v6) => Some(v6.octets().to_vec()),
    }
}

fn network(source: &str) -> (Option<Vec<u8>>, i64) {
    let mut parts = source.splitn(2, '/');
    let address = packed(parts.next().unwrap_or_default());
    let bits = match (&address, parts.next()) {
        (None, _) => 0,
        (Some(_), Some(prefix)) => php_intval(prefix),
        (Some(a), None) => i64::try_from(a.len() * 8).unwrap_or(0),
    };
    (address, bits)
}

/// FirewallRuleOrder::contains(): the wide source strictly contains the narrow one.
fn contains(wide: &str, narrow: &str) -> bool {
    if wide == narrow {
        return false;
    }
    if wide == "any" {
        return true;
    }
    if narrow == "any" {
        return false;
    }
    let (Some(wide_address), wide_bits) = network(wide) else {
        return false;
    };
    let (Some(narrow_address), narrow_bits) = network(narrow) else {
        return false;
    };
    if wide_address.len() != narrow_address.len() || narrow_bits < wide_bits {
        return false;
    }
    let Ok(wide_bits) = usize::try_from(wide_bits) else {
        return false;
    };
    let (whole, rest) = (wide_bits / 8, wide_bits % 8);
    // PHP's substr() past the end gives what there is; ord() of a missing byte is 0.
    let prefix = |a: &[u8]| a[..whole.min(a.len())].to_vec();
    if prefix(&wide_address) != prefix(&narrow_address) {
        return false;
    }
    if rest == 0 {
        return true;
    }
    let mask = (0xFFu16 << (8 - rest)) as u8;
    wide_address.get(whole).copied().unwrap_or(0) & mask
        == narrow_address.get(whole).copied().unwrap_or(0) & mask
}

// ---------------------------------------------------------------------------------------------------------------------
// ListLiveFirewallRulesAction and LiveFirewallSnapshot

/// One UFW rule shape (LiveFirewallSnapshot's Shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shape {
    pub comment: String,
    pub action: String,
    pub direction: String,
    pub source: String,
    pub source_port: String,
    pub destination: String,
    pub port: String,
    pub protocol: String,
    pub in_interface: Option<String>,
    pub out_interface: Option<String>,
    pub family: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Intended {
    pub name: String,
    pub shape: Shape,
}

impl From<&DesiredRule> for Intended {
    fn from(rule: &DesiredRule) -> Self {
        Self {
            name: rule.name.clone(),
            shape: Shape {
                comment: rule.comment.clone(),
                action: rule.action.clone(),
                direction: rule.direction.clone(),
                source: rule.source.clone(),
                source_port: rule.source_port.clone(),
                destination: rule.destination.clone(),
                port: rule.port.clone(),
                protocol: rule.protocol.clone(),
                in_interface: rule.interface.clone(),
                out_interface: rule.out_interface.clone(),
                family: rule.family.clone(),
            },
        }
    }
}

/// FirewallRule::comment(): the label kept to printable ASCII without quotes, whitespace runs collapsed, 64 bytes, trimmed.
pub(crate) fn rule_comment(label: Option<&str>) -> String {
    let kept: String = label
        .unwrap_or_default()
        .chars()
        .filter(|c| (' '..='~').contains(c) && *c != '\'' && *c != '"')
        .collect();
    let mut collapsed = String::new();
    for c in kept.chars() {
        // `\s` in a non-UTF-8 pattern: space, \t, \n, \v, \f, \r. Only the space is left after the filter above.
        if c == ' ' && collapsed.ends_with(' ') {
            continue;
        }
        collapsed.push(c);
    }
    let cut: String = collapsed.chars().take(64).collect();
    let label = cut.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b']);
    if label.is_empty() {
        "orbit".to_owned()
    } else {
        format!("orbit {label}")
    }
}

/// FirewallSource::family().
fn source_family(source: &str) -> &'static str {
    if source == "any" {
        return "both";
    }
    if source
        .split('/')
        .next()
        .unwrap_or_default()
        .parse::<Ipv4Addr>()
        .is_ok()
    {
        "v4"
    } else {
        "v6"
    }
}

/// One rule's lines on Orbit's nftables table, where the table names it `orbit:rule-<id>` rather than by its label.
pub(crate) fn rule_lines_named(rule: &RuleRow) -> Vec<Intended> {
    let mut lines = rule_lines(rule);
    for line in &mut lines {
        line.shape.comment = format!("orbit:rule-{}", rule.id);
    }
    lines
}

/// FirewallInspectionInput::forRule(): one line per protocol, named by the rule's identity.
pub(crate) fn rule_lines(rule: &RuleRow) -> Vec<Intended> {
    let protocols: &[&str] = if rule.protocol == "any" {
        &["tcp", "udp"]
    } else if rule.protocol == "udp" {
        &["udp"]
    } else {
        &["tcp"]
    };
    let family = match source_family(&rule.source) {
        "both" => None,
        f => Some(f.to_owned()),
    };
    protocols
        .iter()
        .map(|protocol| Intended {
            name: format!("{}/{} from {}", rule.port, rule.protocol, rule.source),
            shape: Shape {
                comment: rule_comment(rule.label.as_deref()),
                action: rule.action.clone(),
                direction: "in".into(),
                source: rule.source.clone(),
                source_port: "any".into(),
                destination: "any".into(),
                port: rule.port.clone(),
                protocol: (*protocol).to_owned(),
                in_interface: None,
                out_interface: None,
                family: family.clone(),
            },
        })
        .collect()
}

pub(crate) struct LiveRead {
    pub backend: String,
    pub observed_at: Option<String>,
    pub live: Vec<Value>,
    pub missing: Vec<Value>,
}

/// ListLiveFirewallRulesAction::execute().
pub(crate) fn live_read(input: &LiveInput<'_>) -> LiveRead {
    if !input.linux {
        return LiveRead {
            backend: "unverifiable".into(),
            observed_at: None,
            live: vec![],
            missing: vec![],
        };
    }
    let mut expected: Vec<Intended> = input.desired.iter().map(Intended::from).collect();
    for rule in input.by_tuple {
        expected.extend(if input.nft {
            rule_lines_named(rule)
        } else {
            rule_lines(rule)
        });
    }
    let observed_at = input.fact.as_ref().map(|(_, at)| at.clone());
    if let Some((data, _)) = &input.fact
        && data.get("installed") == Some(&Value::Bool(false))
    {
        return LiveRead {
            backend: "absent".into(),
            observed_at,
            live: vec![],
            missing: vec![],
        };
    }
    let snapshot = input
        .fact
        .as_ref()
        .and_then(|(data, _)| inspect(data, &expected).ok());
    match snapshot {
        Some(s) => LiveRead { backend: s.backend, observed_at, live: s.live, missing: s.missing },
        None => LiveRead {
            backend: "unverifiable".into(),
            observed_at,
            live: expected
                .iter()
                .map(|e| json!({"name": e.name, "comment": e.shape.comment, "action": e.shape.action, "source": e.shape.source,
                    "destination": e.shape.destination, "port": e.shape.port, "protocol": e.shape.protocol,
                    "interface": e.shape.in_interface, "family": e.shape.family, "match": "unverifiable"}))
                .collect(),
            missing: vec![],
        },
    }
}

/// ListLiveFirewallRulesAction::matchRules() for one rule against an active report.
fn rule_comparison(data: &Value, rule: &RuleRow, nft: bool) -> String {
    let lines = if nft {
        rule_lines_named(rule)
    } else {
        rule_lines(rule)
    };
    comparison(data, &lines).unwrap_or_else(|_| "unverifiable".to_owned())
}

pub(crate) struct Snapshot {
    pub backend: String,
    pub live: Vec<Value>,
    pub missing: Vec<Value>,
    complete: bool,
}

/// An UnexpectedValueException: the report cannot be compared.
#[derive(Debug)]
pub(crate) struct Unreadable;

/// LiveFirewallSnapshot::comparison().
pub(crate) fn comparison(data: &Value, intended: &[Intended]) -> Result<String, Unreadable> {
    let s = inspect(data, intended)?;
    Ok(if s.backend != "active" {
        "missing"
    } else if s.complete {
        "exact"
    } else if !s.missing.is_empty() {
        "missing"
    } else if s.live.iter().any(|r| r["match"] == "drift") {
        "drift"
    } else {
        "exact"
    }
    .to_owned())
}

pub(crate) const MAX_RULES: usize = 512;

/// LiveFirewallSnapshot::inspect().
pub(crate) fn inspect(data: &Value, intended: &[Intended]) -> Result<Snapshot, Unreadable> {
    if data.get("installed") != Some(&Value::Bool(true)) {
        return Err(Unreadable);
    }
    let backend = if data.get("enabled") == Some(&Value::Bool(true)) {
        "active"
    } else {
        "inactive"
    };
    let mut live = Vec::new();
    if backend == "active" {
        let rules: Vec<&Value> = match data.get("rules") {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(Value::Object(map)) => map.values().collect(),
            _ => Vec::new(),
        };
        for rule in rules {
            if let Some(shape) = fact_shape(rule)? {
                live.push(shape);
            }
        }
    }
    if live.len() > MAX_RULES {
        return Err(Unreadable);
    }
    let expected: Vec<&Intended> = intended
        .iter()
        .filter(|e| e.shape.family.as_deref() != Some("v6"))
        .collect();

    let classified: Vec<Value> = live
        .iter()
        .map(|rule| {
            let owners: Vec<&&Intended> = expected
                .iter()
                .filter(|e| same_label(rule, &e.shape))
                .collect();
            let tuples: Vec<&&Intended> = expected
                .iter()
                .filter(|e| named(&e.shape) && exact(rule, &e.shape))
                .collect();
            let candidates = if named(rule) {
                if tuples.is_empty() { owners } else { tuples }
            } else if owners.is_empty() {
                tuples
            } else {
                owners
            };
            let m = if candidates.is_empty() {
                "unmanaged"
            } else if candidates.iter().any(|e| exact(rule, &e.shape)) {
                "exact"
            } else {
                "drift"
            };
            row(rule, &expected, m)
        })
        .collect();
    let missing = if backend == "active" {
        expected
            .iter()
            .filter(|e| {
                if !named(&e.shape) {
                    return !live.iter().any(|rule| rule.comment == e.shape.comment);
                }
                !classified
                    .iter()
                    .any(|r| r["match"] == "drift" && r["comment"] == e.shape.comment.as_str())
                    && !covered(&e.shape, &live)
            })
            .map(|e| {
                row(
                    &Shape {
                        family: Some("v4".into()),
                        ..e.shape.clone()
                    },
                    &expected,
                    "missing",
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let complete = expected.iter().all(|e| covered(&e.shape, &live));
    Ok(Snapshot {
        backend: backend.to_owned(),
        live: classified,
        missing,
        complete,
    })
}

fn covered(intended: &Shape, live: &[Shape]) -> bool {
    if live.iter().any(|rule| matches_shape(rule, intended, None)) {
        return true;
    }
    if intended.port == "any" {
        return false;
    }
    let (start, end) = bounds(&intended.port);
    // PHP's range() counts down when start > end.
    let ports: Box<dyn Iterator<Item = i64>> = if start <= end {
        Box::new(start..=end)
    } else {
        Box::new((end..=start).rev())
    };
    ports.into_iter().all(|port| {
        let port = port.to_string();
        live.iter()
            .any(|rule| matches_shape(rule, intended, Some(&port)))
    })
}

const TRIM: [char; 6] = [' ', '\t', '\n', '\r', '\0', '\x0b'];

/// One fact rule as a shape; None for an IPv6 rule.
fn fact_shape(rule: &Value) -> Result<Option<Shape>, Unreadable> {
    let Value::Object(rule) = rule else {
        return Err(Unreadable);
    };
    if rule.get("unreadable") == Some(&Value::Bool(true))
        || rule.get("app") == Some(&Value::Bool(true))
    {
        return Err(Unreadable);
    }
    if rule.get("family").and_then(Value::as_str) == Some("v6") {
        return Ok(None);
    }
    let text = |key: &str| rule.get(key).and_then(Value::as_str);
    let (
        Some(action @ ("allow" | "deny")),
        Some(direction @ ("in" | "out" | "fwd")),
        Some(protocol @ ("any" | "tcp" | "udp")),
        Some(port),
    ) = (
        text("action"),
        text("direction"),
        text("protocol"),
        text("port"),
    )
    else {
        return Err(Unreadable);
    };
    if port != "any" {
        let (start, end) = match port.split_once(':') {
            Some((a, b)) => (a, Some(b)),
            None => (port, None),
        };
        let digits = |s: &str| (1..=5).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(start) || end.is_some_and(|e| !digits(e)) {
            return Err(Unreadable);
        }
        let start: u32 = start.parse().map_err(|_| Unreadable)?;
        let end: u32 = end.map_or(Ok(start), str::parse).map_err(|_| Unreadable)?;
        if start < 1 || end > 65535 || start > end {
            return Err(Unreadable);
        }
    }
    let inward = text("in_interface").map(str::to_owned);
    let outward = text("out_interface").map(str::to_owned);
    Ok(Some(Shape {
        comment: text("comment").map_or_else(String::new, |c| c.trim_matches(TRIM).to_owned()),
        action: action.to_owned(),
        direction: direction.to_owned(),
        source: endpoint(rule.get("source"))?,
        source_port: text("source_port").unwrap_or("any").to_owned(),
        destination: endpoint(rule.get("destination"))?,
        port: port.to_owned(),
        protocol: protocol.to_owned(),
        in_interface: if direction == "out" { None } else { inward },
        out_interface: if direction == "in" { None } else { outward },
        family: Some("v4".into()),
    }))
}

fn endpoint(value: Option<&Value>) -> Result<String, Unreadable> {
    let Some(text) = value.and_then(Value::as_str) else {
        return Err(Unreadable);
    };
    if text == "any" || text == "0.0.0.0/0" {
        return Ok("any".into());
    }
    let parts: Vec<&str> = text.split('/').collect();
    if parts.len() > 2 {
        return Err(Unreadable);
    }
    let address: Ipv4Addr = parts[0].parse().map_err(|_| Unreadable)?;
    let Some(prefix) = parts.get(1).filter(|p| **p != "32") else {
        return Ok(parts[0].to_owned());
    };
    if !(1..=2).contains(&prefix.len()) || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Unreadable);
    }
    let bits: u32 = prefix.parse().map_err(|_| Unreadable)?;
    if bits > 32 {
        return Err(Unreadable);
    }
    if bits == 0 {
        return Ok("any".into());
    }
    let network = u32::from(address) & (u32::MAX << (32 - bits));
    Ok(format!("{}/{bits}", Ipv4Addr::from(network)))
}

/// `/\Aorbit( |\z)/`.
fn named(shape: &Shape) -> bool {
    shape.comment == "orbit" || shape.comment.starts_with("orbit ")
}

fn same_label(actual: &Shape, intended: &Shape) -> bool {
    intended.comment != "orbit" && actual.comment == intended.comment
}

fn matches_shape(actual: &Shape, intended: &Shape, port: Option<&str>) -> bool {
    (named(intended) || actual.comment == intended.comment)
        && actual.action == intended.action
        && actual.direction == intended.direction
        && actual.source == intended.source
        && actual.source_port == intended.source_port
        && actual.destination == intended.destination
        && actual.port == port.unwrap_or(&intended.port)
        && actual.protocol == intended.protocol
        && actual.in_interface == intended.in_interface
        && actual.out_interface == intended.out_interface
        && (intended.family.is_none() || actual.family == intended.family)
}

fn exact(actual: &Shape, intended: &Shape) -> bool {
    if matches_shape(actual, intended, None) {
        return true;
    }
    if !named(intended)
        || intended.port == "any"
        || actual.port == "any"
        || actual.port.contains(':')
    {
        return false;
    }
    let (start, end) = bounds(&intended.port);
    let port = php_intval(&actual.port);
    port >= start && port <= end && matches_shape(actual, intended, Some(&actual.port))
}

fn row(shape: &Shape, expected: &[&Intended], m: &str) -> Value {
    let name = expected
        .iter()
        .find(|e| e.shape.comment == shape.comment)
        .or_else(|| {
            expected
                .iter()
                .find(|e| named(&e.shape) && exact(shape, &e.shape))
        })
        .map(|e| e.name.clone())
        .unwrap_or_else(|| {
            if shape.comment.is_empty() {
                "unmanaged".into()
            } else {
                shape.comment.clone()
            }
        });
    json!({"name": name, "comment": shape.comment, "action": shape.action, "source": shape.source,
        "destination": shape.destination, "port": shape.port, "protocol": shape.protocol,
        "interface": shape.in_interface, "family": "v4", "match": m})
}

// ---------------------------------------------------------------------------------------------------------------------
// NodeAgentLiveness over CacheAgentStateView

const FRESH_SECONDS: f64 = 15.0;
const SUBSCRIBER_SECONDS: f64 = 30.0;

/// NodeAgentLiveness::for(): null for a Node that runs no observing agent (ManagedNodeEligibility::allows()).
fn liveness(node: &ListedNode) -> Option<Value> {
    let eligible = node.status == "active"
        && node.platform.as_deref() == Some("linux")
        && node.wireguard_ip.as_deref().is_some_and(|v| !v.is_empty())
        && node
            .ssh_host_fingerprint
            .as_deref()
            .is_some_and(|v| !v.is_empty());
    if !eligible {
        return None;
    }
    let view = std::env::var("ORBIT_HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| format!("{}/cache/agent-view", h.trim_end_matches('/')));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let get = |key: &str| view.as_deref().and_then(|dir| cache_get(dir, key, now));
    Some(agent_state(
        get("agent-view.subscriber"),
        get(&format!("agent-view.node.{}", node.id)),
        get(&format!("agent-view.last-seen.{}", node.id)),
        now,
    ))
}

/// The state from the three cache entries (subscriber, node, last seen) at `now`.
pub(crate) fn agent_state(
    subscriber: Option<Value>,
    node: Option<Value>,
    last_seen: Option<Value>,
    now: f64,
) -> Value {
    let updated = subscriber
        .as_ref()
        .filter(|s| s.is_object())
        .and_then(|s| numeric(s.get("updated_at")));
    match updated {
        Some(at) if now - at <= SUBSCRIBER_SECONDS => {}
        _ => return json!({"state": "unknown", "since": null}),
    }
    let received = node
        .as_ref()
        .filter(|n| {
            n.is_object()
                && (n
                    .get("units")
                    .is_some_and(|u| u.is_object() || u.is_array()))
        })
        .and_then(|n| numeric(n.get("received_at")));
    if received.is_some_and(|at| now - at <= FRESH_SECONDS) {
        return json!({"state": "online", "since": null});
    }
    match numeric(last_seen.as_ref()) {
        None => json!({"state": "not_seen", "since": null}),
        Some(seen) => {
            #[expect(clippy::cast_possible_truncation, reason = "a UNIX time in seconds")]
            let seconds = seen.floor() as i64;
            let since = laravel::time::Timestamp::from_second(seconds).map_or_else(
                |_| String::new(),
                |t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
            );
            json!({"state": "offline", "since": since})
        }
    }
}

/// PHP's is_numeric() and float cast for an unserialized value.
fn numeric(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim_start().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Laravel's FileStore::get(): `<dir>/<sha1[0..2]>/<sha1[2..4]>/<sha1>`, a 10-digit expiry then a PHP-serialized value.
fn cache_get(dir: &str, key: &str, now: f64) -> Option<Value> {
    let hash = hex::encode(sha1(key.as_bytes()));
    let contents = std::fs::read(format!("{dir}/{}/{}/{hash}", &hash[..2], &hash[2..4])).ok()?;
    let expire: f64 = std::str::from_utf8(contents.get(..10)?)
        .ok()?
        .parse()
        .ok()?;
    if now.floor() >= expire {
        return None;
    }
    let mut parser = Unserialize {
        bytes: &contents[10..],
        at: 0,
    };
    let value = parser.value()?;
    (parser.at == parser.bytes.len()).then_some(value)
}

/// SHA-1 (FIPS 180-4), for the FileStore's path only.
pub(crate) fn sha1(message: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut data = message.to_vec();
    let bits = (message.len() as u64).wrapping_mul(8);
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bits.to_be_bytes());
    for block in data.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (chunk, v) in out.chunks_mut(4).zip(h) {
        chunk.copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// PHP's unserialize() for null, bool, int, float, string and array; anything else (objects) is unreadable.
struct Unserialize<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Unserialize<'_> {
    fn until(&mut self, end: u8) -> Option<&str> {
        let start = self.at;
        let len = self.bytes.get(start..)?.iter().position(|b| *b == end)?;
        self.at = start + len + 1;
        std::str::from_utf8(&self.bytes[start..start + len]).ok()
    }

    fn expect(&mut self, text: &[u8]) -> Option<()> {
        (self.bytes.get(self.at..self.at + text.len())? == text).then(|| self.at += text.len())
    }

    fn value(&mut self) -> Option<Value> {
        let kind = *self.bytes.get(self.at)?;
        self.at += 1;
        if kind == b'N' {
            return self.expect(b";").map(|()| Value::Null);
        }
        self.expect(b":")?;
        match kind {
            b'b' => match self.until(b';')? {
                "0" => Some(Value::Bool(false)),
                "1" => Some(Value::Bool(true)),
                _ => None,
            },
            b'i' => self.until(b';')?.parse::<i64>().ok().map(Value::from),
            b'd' => {
                let f: f64 = self.until(b';')?.parse().ok()?;
                serde_json::Number::from_f64(f).map(Value::Number)
            }
            b's' => {
                let len: usize = self.until(b':')?.parse().ok()?;
                self.expect(b"\"")?;
                let text =
                    String::from_utf8_lossy(self.bytes.get(self.at..self.at + len)?).into_owned();
                self.at += len;
                self.expect(b"\";")?;
                Some(Value::String(text))
            }
            b'a' => {
                let count: usize = self.until(b':')?.parse().ok()?;
                self.expect(b"{")?;
                let mut map = Map::new();
                for _ in 0..count {
                    let key = match self.value()? {
                        Value::String(s) => s,
                        Value::Number(n) if n.is_i64() => n.to_string(),
                        _ => return None,
                    };
                    let value = self.value()?;
                    map.insert(key, value);
                }
                self.expect(b"}")?;
                Some(Value::Object(map))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_nftables_node_matches_operator_rules_by_their_table_name() {
        let live = |comment: &str, source: &str, port: &str| {
            json!({"action": "allow", "protocol": "tcp", "port": port, "destination": "any", "source_port": "any", "source": source,
                "direction": "in", "in_interface": null, "out_interface": null, "family": "v4", "comment": comment})
        };
        let fact = |rules: Vec<Value>| {
            nft_fact(&json!({"backend": "nft", "state": "applied", "live_present": true, "rules": rules}).to_string())
        };
        let recorded = rule(7, "6100", "10.45.0.1", "tcp");
        let exact = fact(vec![
            live("orbit:rule-7", "10.45.0.1", "6100"),
            live("proof:stray", "10.45.0.1", "6200"),
        ]);
        assert_eq!(rule_comparison(&exact, &recorded, true), "exact");
        let snapshot = inspect(&exact, &rule_lines_named(&recorded)).unwrap();
        assert_eq!(
            snapshot
                .live
                .iter()
                .map(|r| r["match"].as_str().unwrap_or(""))
                .collect::<Vec<_>>(),
            ["exact", "unmanaged"]
        );
        let drifted = fact(vec![live("orbit:rule-7", "10.98.0.9", "6100")]);
        assert_eq!(rule_comparison(&drifted, &recorded, true), "drift");
        assert_eq!(rule_comparison(&fact(vec![]), &recorded, true), "missing");
        let absent = nft_fact(
            &json!({"backend": "nft", "state": "absent", "live_present": false, "rules": []})
                .to_string(),
        );
        assert_eq!(inspect(&absent, &[]).unwrap().backend, "inactive");
    }

    fn rule(id: i64, port: &str, source: &str, protocol: &str) -> RuleRow {
        RuleRow {
            id,
            node_id: 1,
            label: None,
            action: "allow".into(),
            source: source.into(),
            protocol: protocol.into(),
            port: port.into(),
            status: "active".into(),
            failed_step: None,
            error_code: None,
        }
    }

    fn order_of(rules: Vec<RuleRow>) -> Vec<String> {
        order(rules)
            .iter()
            .map(|r| format!("{} {} {}", r.port, r.source, r.protocol))
            .collect()
    }

    // FirewallRuleOrderTest
    #[test]
    fn keeps_unrelated_rules_in_creation_order() {
        assert_eq!(
            order_of(vec![
                rule(2, "80", "any", "tcp"),
                rule(1, "443", "any", "tcp"),
                rule(3, "22", "any", "tcp")
            ]),
            ["443 any tcp", "80 any tcp", "22 any tcp"]
        );
    }

    #[test]
    fn puts_one_address_above_a_cidr_above_anywhere() {
        assert_eq!(
            order_of(vec![
                rule(1, "5432", "any", "tcp"),
                rule(2, "5432", "10.99.0.0/16", "tcp"),
                rule(3, "7000", "any", "tcp"),
                rule(4, "5432", "10.99.1.7", "tcp")
            ]),
            [
                "5432 10.99.1.7 tcp",
                "5432 10.99.0.0/16 tcp",
                "5432 any tcp",
                "7000 any tcp"
            ]
        );
    }

    #[test]
    fn sits_above_only_when_ports_and_protocols_overlap() {
        assert_eq!(
            order_of(vec![
                rule(1, "8000:8100", "any", "tcp"),
                rule(2, "9000", "10.0.0.1", "tcp"),
                rule(3, "8050", "10.0.0.1", "tcp"),
                rule(4, "8050", "10.0.0.2", "udp"),
                rule(5, "8050", "10.0.0.3", "any"),
            ]),
            [
                "8050 10.0.0.1 tcp",
                "8050 10.0.0.3 any",
                "8000:8100 any tcp",
                "9000 10.0.0.1 tcp",
                "8050 10.0.0.2 udp"
            ]
        );
    }

    #[test]
    fn does_not_mix_families_or_same_size_sources() {
        assert_eq!(
            order_of(vec![
                rule(1, "25", "10.0.0.0/8", "tcp"),
                rule(2, "25", "2001:db8::1", "tcp"),
                rule(3, "25", "192.168.0.0/16", "tcp")
            ]),
            [
                "25 10.0.0.0/8 tcp",
                "25 2001:db8::1 tcp",
                "25 192.168.0.0/16 tcp"
            ]
        );
    }

    // LiveFirewallSnapshotTest
    fn shape(source: &str, comment: &str) -> Shape {
        Shape {
            comment: comment.into(),
            action: "allow".into(),
            direction: "in".into(),
            source: source.into(),
            source_port: "any".into(),
            destination: "any".into(),
            port: "5432".into(),
            protocol: "tcp".into(),
            in_interface: None,
            out_interface: None,
            family: Some("v4".into()),
        }
    }

    fn fact_rule(s: &Shape) -> Value {
        json!({"comment": s.comment, "action": s.action, "direction": s.direction, "source": s.source, "destination": s.destination,
            "port": s.port, "protocol": s.protocol, "in_interface": s.in_interface, "out_interface": s.out_interface, "family": s.family})
    }

    fn fact(rules: &[Shape]) -> Value {
        json!({"installed": true, "enabled": true, "rules": rules.iter().map(fact_rule).collect::<Vec<_>>()})
    }

    fn intended(name: &str, shape: Shape) -> Intended {
        Intended {
            name: name.into(),
            shape,
        }
    }

    fn col(rows: &[Value], key: &str) -> Vec<String> {
        rows.iter()
            .map(|r| r[key].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    #[test]
    fn same_label_other_source_is_drift_not_missing() {
        let s = inspect(
            &fact(&[shape("10.98.0.9", "orbit office")]),
            &[intended(
                "office database",
                shape("10.99.1.7", "orbit office"),
            )],
        )
        .unwrap();
        assert_eq!(s.live.len(), 1);
        assert_eq!(
            (
                s.live[0]["name"].as_str(),
                s.live[0]["source"].as_str(),
                s.live[0]["match"].as_str()
            ),
            (Some("office database"), Some("10.98.0.9"), Some("drift"))
        );
        assert!(s.missing.is_empty());
    }

    #[test]
    fn exact_tuple_before_label() {
        let i = [
            intended("office database", shape("10.99.1.7", "orbit office")),
            intended("other database", shape("10.98.0.9", "orbit other")),
        ];
        let s = inspect(&fact(&[shape("10.98.0.9", "orbit office")]), &i).unwrap();
        assert_eq!(col(&s.live, "match"), ["exact"]);
        assert_eq!(col(&s.missing, "name"), ["office database"]);
    }

    #[test]
    fn intended_tuple_exact_without_hiding_same_label_line() {
        let expected = Shape {
            port: "47870".into(),
            ..shape("10.232.2.11", "orbit office web")
        };
        let other = Shape {
            port: "47869".into(),
            ..expected.clone()
        };
        let f = fact(&[other, expected.clone()]);
        let i = [intended("office web", expected)];
        let s = inspect(&f, &i).unwrap();
        assert_eq!(col(&s.live, "match"), ["drift", "exact"]);
        assert!(s.missing.is_empty());
        assert_eq!(comparison(&f, &i).unwrap(), "exact");
    }

    #[test]
    fn exact_tcp_does_not_hide_udp_drift() {
        let tcp = shape("10.99.1.7", "orbit office");
        let udp = Shape {
            protocol: "udp".into(),
            ..tcp.clone()
        };
        let f = fact(&[
            tcp.clone(),
            tcp.clone(),
            Shape {
                source: "10.98.0.9".into(),
                ..udp.clone()
            },
        ]);
        let i = [intended("office", tcp), intended("office", udp)];
        let s = inspect(&f, &i).unwrap();
        assert_eq!(col(&s.live, "match"), ["exact", "exact", "drift"]);
        assert!(s.missing.is_empty());
        assert_eq!(comparison(&f, &i).unwrap(), "drift");
    }

    #[test]
    fn every_port_of_a_range_before_exact() {
        let start = shape("10.99.1.7", "orbit office");
        let end = Shape {
            port: "5433".into(),
            ..start.clone()
        };
        let other = Shape {
            source: "10.98.0.9".into(),
            ..start.clone()
        };
        let i = [intended(
            "office range",
            Shape {
                port: "5432:5433".into(),
                ..start.clone()
            },
        )];
        let partial = fact(&[start.clone(), other.clone()]);
        let complete = fact(&[start, end, other]);
        assert_eq!(comparison(&partial, &i).unwrap(), "drift");
        assert_eq!(comparison(&complete, &i).unwrap(), "exact");
        assert_eq!(
            col(&inspect(&complete, &i).unwrap().live, "match"),
            ["exact", "exact", "drift"]
        );
    }

    #[test]
    fn exact_recorded_rule_is_not_missing() {
        let s = inspect(
            &fact(&[shape("10.99.1.7", "orbit office")]),
            &[intended(
                "office database",
                shape("10.99.1.7", "orbit office"),
            )],
        )
        .unwrap();
        assert_eq!(
            (s.live[0]["name"].as_str(), s.live[0]["match"].as_str()),
            (Some("office database"), Some("exact"))
        );
        assert!(s.missing.is_empty());
    }

    #[test]
    fn unmatched_live_rule_is_unmanaged_and_recorded_missing() {
        let s = inspect(
            &fact(&[shape("10.98.0.9", "orbit other")]),
            &[intended(
                "office database",
                shape("10.99.1.7", "orbit office"),
            )],
        )
        .unwrap();
        assert_eq!(
            (s.live[0]["name"].as_str(), s.live[0]["match"].as_str()),
            (Some("orbit other"), Some("unmanaged"))
        );
        assert_eq!(s.missing.len(), 1);
        assert_eq!(
            (
                s.missing[0]["name"].as_str(),
                s.missing[0]["match"].as_str()
            ),
            (Some("office database"), Some("missing"))
        );
    }

    #[test]
    fn labelled_range_missing_with_one_port_live() {
        let s = inspect(
            &fact(&[shape("10.99.1.7", "orbit office")]),
            &[intended(
                "office database range",
                Shape {
                    port: "5432:5433".into(),
                    ..shape("10.99.1.7", "orbit office")
                },
            )],
        )
        .unwrap();
        assert_eq!(s.live[0]["match"], "exact");
        assert_eq!(
            (
                s.missing[0]["name"].as_str(),
                s.missing[0]["port"].as_str(),
                s.missing[0]["match"].as_str()
            ),
            (
                Some("office database range"),
                Some("5432:5433"),
                Some("missing")
            )
        );
    }

    #[test]
    fn bare_orbit_comment_is_no_shared_label() {
        let s = inspect(
            &fact(&[shape("10.98.0.9", "orbit")]),
            &[intended("unlabelled database", shape("10.99.1.7", "orbit"))],
        )
        .unwrap();
        assert_eq!(s.live[0]["match"], "unmanaged");
        assert_eq!(s.missing[0]["match"], "missing");
    }

    #[test]
    fn unreadable_reports() {
        let i = [intended("x", shape("10.99.1.7", "orbit"))];
        assert!(inspect(&json!({"installed": false}), &i).is_err());
        assert!(
            inspect(
                &json!({"installed": true, "enabled": true, "rules": [{"app": true}]}),
                &i
            )
            .is_err()
        );
        let v6 = json!({"installed": true, "enabled": true, "rules": [{"family": "v6"}]});
        assert!(inspect(&v6, &i).unwrap().live.is_empty());
        assert!(inspect(&json!({"installed": true, "enabled": true, "rules": [{"action": "allow", "direction": "in", "protocol": "tcp", "port": "0", "source": "any", "destination": "any"}]}), &i).is_err());
        assert_eq!(
            endpoint(Some(&json!("10.1.2.3/24"))).unwrap(),
            "10.1.2.0/24"
        );
        assert_eq!(endpoint(Some(&json!("10.1.2.3/32"))).unwrap(), "10.1.2.3");
        assert_eq!(endpoint(Some(&json!("10.1.2.3/0"))).unwrap(), "any");
        assert!(endpoint(Some(&json!("10.1.2.3/33"))).is_err());
        assert!(endpoint(Some(&json!("2001:db8::1"))).is_err());
    }

    // ListFirewallRulesActionTest, over rows already read.
    fn listed(port: &str, action: &str, source: &str, label: Option<&str>, id: i64) -> RuleRow {
        RuleRow {
            label: label.map(str::to_owned),
            action: action.into(),
            ..rule(id, port, source, "tcp")
        }
    }

    fn desired() -> Vec<DesiredRule> {
        vec![DesiredRule {
            name: "orbit:wireguard-members".into(),
            role: None,
            comment: "orbit:wireguard-members".into(),
            action: "allow".into(),
            direction: "in".into(),
            source: "any".into(),
            source_port: "any".into(),
            destination: "10.44.0.2".into(),
            port: "any".into(),
            protocol: "any".into(),
            interface: Some("orbit".into()),
            out_interface: None,
            family: Some("v4".into()),
        }]
    }

    fn live_entry(
        rules: &[RuleRow],
        fact: Option<&Value>,
        managed: bool,
        agent: Option<Value>,
    ) -> Value {
        let d = desired();
        let mut by_tuple = rules.to_vec();
        by_tuple.sort_by(|a, b| {
            (a.port.as_str(), a.protocol.as_str(), a.source.as_str()).cmp(&(
                b.port.as_str(),
                b.protocol.as_str(),
                b.source.as_str(),
            ))
        });
        let input = LiveInput {
            linux: true,
            nft: false,
            fact: fact.map(|f| (f, "2026-12-01T00:00:00Z".to_owned())),
            desired: &d,
            by_tuple: &by_tuple,
        };
        entry(
            7,
            "app-dev",
            &order(rules.to_vec()),
            managed.then_some(&d),
            Some((agent, input)),
        )
    }

    fn by_port(e: &Value) -> Vec<(String, String)> {
        e["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["port"].as_str().unwrap().to_owned(),
                    r["match"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn lists_in_ufw_order_without_backend_status() {
        let rules = vec![
            listed("5432", "allow", "any", Some("office"), 1),
            listed("5432", "deny", "10.99.0.0/16", None, 2),
            listed("5432", "allow", "10.99.1.7", None, 3),
        ];
        let e = entry(7, "app-dev", &order(rules), None, None);
        assert_eq!(
            col(e["rules"].as_array().unwrap(), "source"),
            ["10.99.1.7", "10.99.0.0/16", "any"]
        );
        assert_eq!(e["rules"][2]["label"], "office");
        assert!(
            e["rules"][0].get("backend_status").is_none() && e["rules"][0].get("match").is_none()
        );
        assert!(e.get("managed").is_none() && e.get("live").is_none() && e.get("agent").is_none());
    }

    #[test]
    fn managed_rows_carry_role_and_no_match() {
        let d = desired();
        let e = entry(7, "app-dev", &[], Some(&d), None);
        assert_eq!(e["managed"][0]["name"], "orbit:wireguard-members");
        assert!(e["managed"][0].get("role").is_some() && e["managed"][0].get("match").is_none());
    }

    #[test]
    fn unverifiable_until_reported() {
        let e = live_entry(
            &[listed("5432", "allow", "any", None, 1)],
            None,
            false,
            None,
        );
        assert_eq!(e["rules"][0]["match"], "unverifiable");
        assert_eq!(e["live"]["backend_status"], "unverifiable");
        assert_eq!(e["live"]["observed_at"], Value::Null);
        assert_eq!(e["live"]["unmatched"], json!([]));
    }

    fn fact_line(action: &str, port: &str, source: &str, comment: &str) -> Value {
        json!({"action": action, "direction": "in", "protocol": "tcp", "port": port, "source": source, "destination": "any",
            "comment": comment, "family": "v4", "in_interface": null, "out_interface": null})
    }

    #[test]
    fn exact_missing_and_added_by_hand() {
        let f = json!({"installed": true, "enabled": true, "rules": [fact_line("allow", "5432", "10.99.1.7", "orbit"), fact_line("allow", "9999", "any", "")]});
        let e = live_entry(
            &[
                listed("5432", "allow", "10.99.1.7", None, 1),
                listed("25", "deny", "any", None, 2),
            ],
            Some(&f),
            false,
            None,
        );
        assert_eq!(
            by_port(&e),
            [
                ("5432".to_owned(), "exact".to_owned()),
                ("25".to_owned(), "missing".to_owned())
            ]
        );
        assert_eq!(e["live"]["backend_status"], "active");
        assert_eq!(e["live"]["observed_at"], "2026-12-01T00:00:00Z");
        let unmatched = e["live"]["unmatched"].as_array().unwrap();
        assert_eq!(unmatched.len(), 1);
        assert_eq!(
            (
                unmatched[0]["port"].as_str(),
                unmatched[0]["match"].as_str()
            ),
            (Some("9999"), Some("unmanaged"))
        );
    }

    #[test]
    fn label_reused_on_another_port_keeps_both_exact() {
        let line = |port: &str| {
            json!({"action": "allow", "direction": "in", "protocol": "tcp", "port": port, "source": "10.232.2.11",
            "destination": "0.0.0.0/0", "comment": "orbit office web", "family": "v4", "in_interface": null, "out_interface": null})
        };
        let f =
            json!({"installed": true, "enabled": true, "rules": [line("47869"), line("47870")]});
        let e = live_entry(
            &[
                listed("47869", "allow", "10.232.2.11", Some("office web"), 1),
                listed("47870", "allow", "10.232.2.11", Some("office web"), 2),
            ],
            Some(&f),
            false,
            None,
        );
        assert_eq!(
            by_port(&e),
            [
                ("47869".to_owned(), "exact".to_owned()),
                ("47870".to_owned(), "exact".to_owned())
            ]
        );
        assert_eq!(e["live"]["unmatched"], json!([]));
    }

    #[test]
    fn same_label_drift_projects_onto_the_rule() {
        let f = json!({"installed": true, "enabled": true, "rules": [fact_line("allow", "5432", "10.98.0.9", "orbit office")]});
        let e = live_entry(
            &[listed("5432", "allow", "10.99.1.7", Some("office"), 1)],
            Some(&f),
            false,
            None,
        );
        assert_eq!(e["rules"][0]["match"], "drift");
        assert_eq!(
            (
                e["live"]["unmatched"][0]["source"].as_str(),
                e["live"]["unmatched"][0]["match"].as_str()
            ),
            (Some("10.98.0.9"), Some("drift"))
        );
    }

    #[test]
    fn inactive_or_absent_counts_every_rule_missing() {
        let rules = [listed("5432", "allow", "any", None, 1)];
        let e = live_entry(
            &rules,
            Some(&json!({"installed": true, "enabled": false, "rules": []})),
            true,
            None,
        );
        assert_eq!(e["live"]["backend_status"], "inactive");
        assert_eq!(e["rules"][0]["match"], "missing");
        assert_eq!(e["managed"][0]["match"], "missing");
        let e = live_entry(&rules, Some(&json!({"installed": false})), false, None);
        assert_eq!(e["live"]["backend_status"], "absent");
        assert_eq!(e["rules"][0]["match"], "missing");
    }

    #[test]
    fn managed_live_matches_and_orbit_lines_only_with_managed() {
        let members = json!({"action": "allow", "direction": "in", "protocol": "any", "port": "any", "source": "any", "destination": "10.44.0.2",
            "comment": "orbit:wireguard-members", "family": "v4", "in_interface": "orbit", "out_interface": null});
        let f = json!({"installed": true, "enabled": true, "rules": [members, fact_line("allow", "7777", "any", "orbit:stray"), fact_line("allow", "9999", "any", "")]});
        let e = live_entry(&[], Some(&f), true, None);
        assert_eq!(e["managed"][0]["match"], "exact");
        assert_eq!(
            col(e["live"]["unmatched"].as_array().unwrap(), "comment"),
            ["orbit:stray", ""]
        );
        let e = live_entry(&[], Some(&f), false, None);
        assert_eq!(
            col(e["live"]["unmatched"].as_array().unwrap(), "comment"),
            [""]
        );
    }

    #[test]
    fn possibly_outdated_only_when_offline() {
        let offline = agent_state(
            Some(json!({"updated_at": 1000.0})),
            None,
            Some(json!(900.5)),
            1001.0,
        );
        assert_eq!(
            offline,
            json!({"state": "offline", "since": "1970-01-01T00:15:00Z"})
        );
        assert_eq!(
            live_entry(&[], None, false, Some(offline))["live"]["possibly_outdated"],
            true
        );
        let online = agent_state(
            Some(json!({"updated_at": 1000.0})),
            Some(json!({"received_at": 995, "units": {}})),
            None,
            1001.0,
        );
        assert_eq!(online["state"], "online");
        assert_eq!(
            live_entry(&[], None, false, Some(online))["live"]["possibly_outdated"],
            false
        );
        assert_eq!(agent_state(None, None, None, 1.0)["state"], "unknown");
        assert_eq!(
            agent_state(
                Some(json!({"updated_at": 1000})),
                Some(json!({"received_at": 900, "units": {}})),
                None,
                1001.0
            )["state"],
            "not_seen"
        );
        assert_eq!(
            agent_state(Some(json!({"updated_at": 900})), None, None, 1001.0)["state"],
            "unknown"
        );
    }

    #[test]
    fn sha1_matches_php() {
        assert_eq!(
            hex::encode(sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex::encode(sha1(b"agent-view.subscriber")),
            "e8c684111d0beeefd8754bfc72c2d4b5dfd0d627"
        );
        assert_eq!(
            hex::encode(sha1(&[b'a'; 200])),
            "e61cfffe0d9195a525fc6cf06ca2d77119c24a40"
        );
    }

    #[test]
    fn reads_php_serialized_cache_entries() {
        let dir = std::env::temp_dir().join(format!("fw-list-cache-{}", std::process::id()));
        let key = "agent-view.node.2";
        let hash = hex::encode(sha1(key.as_bytes()));
        let path = dir.join(&hash[..2]).join(&hash[2..4]);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(&hash), "9999999999a:3:{s:11:\"received_at\";d:1733000000.25;s:5:\"units\";a:0:{}s:4:\"logs\";b:0;}").unwrap();
        let value = cache_get(dir.to_str().unwrap(), key, 1.0).unwrap();
        assert_eq!(
            value,
            json!({"received_at": 1_733_000_000.25, "units": {}, "logs": false})
        );
        std::fs::write(path.join(&hash), "0000000001i:5;").unwrap();
        assert_eq!(cache_get(dir.to_str().unwrap(), key, 2.0), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn node_ids_and_comments() {
        assert_eq!(positive_int("5"), Some(5));
        assert_eq!(positive_int("+5"), Some(5));
        assert_eq!(positive_int("0"), None);
        assert_eq!(positive_int("05"), None);
        assert_eq!(positive_int("abc"), None);
        assert_eq!(positive_int("-3"), None);
        assert_eq!(positive_int("99999999999999999999"), None);
        assert_eq!(rule_comment(None), "orbit");
        assert_eq!(
            rule_comment(Some("  office \"web\"  db ")),
            "orbit office web db"
        );
        assert_eq!(rule_lines(&rule(1, "53", "any", "any")).len(), 2);
        assert_eq!(
            rule_lines(&rule(1, "53", "any", "any"))[0].name,
            "53/any from any"
        );
        assert_eq!(
            rule_lines(&rule(1, "53", "2001:db8::/32", "tcp"))[0]
                .shape
                .family
                .as_deref(),
            Some("v6")
        );
        assert!(contains("10.0.0.0/8", "10.1.0.0/16"));
        assert!(!contains("10.0.0.0/9", "10.200.0.0/16"));
    }
}
