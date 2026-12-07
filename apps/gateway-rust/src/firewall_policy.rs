//! A Node's whole firewall policy for Orbit's nftables table (phase 1; docs/reference/firewall-nftables.md), as the
//! executor's `firewall.policy.apply` takes it (docs/reference/executor.md#the-nftables-policy).
//!
//! The Gateway is the table's only writer. It renders the policy from committed state, inside the writer's transaction
//! that admits the change: the role catalog (crate::firewall_desired::catalog) and the Node's firewall rules that are
//! `provisioning` or `active`. One total order, first match wins:
//!
//! 1. **Operator rules** (firewall_rules rows), in FirewallRuleOrder's order: a rule sits above every earlier broader
//!    rule it overlaps (one address above a CIDR above anywhere). Each renders on the input hook and, for a container's
//!    published port, on the forward hook by its pre-DNAT tuple, except traffic from Docker's own bridges (hairpin).
//! 2. **Managed pairs**: each managed deny, preceded by the managed allows it guards (same chain, interface and
//!    destination, an overlapping port and a narrower source), such as `orbit:proof-seed` before `orbit:proof-seed-deny`.
//! 3. **Broad managed allows**: every other catalog rule, in catalog order, `orbit:wireguard-members` among them.
//! 4. On the forward hook, the hand-off to Docker's bridges, then the table's policy drop.
//!
//! The executor puts its lockout floor before all of it. The generation grows only when the policy's content changes,
//! so a change that leaves the policy as it is sends the same generation and the executor answers 0 changes.

use std::net::IpAddr;

use laravel::db::AnyTransaction;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::firewall_desired::{self, DesiredError, DesiredRule};

/// The one table Orbit owns on a Node.
pub(crate) const TABLE: &str = "orbit_firewall";
/// The `WireGuard` interface: the executor's floor allows SSH on it and opens its listen port.
pub(crate) const WIREGUARD_INTERFACE: &str = "orbit";
/// Docker's bridges. Their traffic passes the forward hook to Docker's own chains, which decide it.
pub(crate) const DOCKER_BRIDGES: [&str; 2] = ["docker0", "br-*"];
/// How long an enforcing flip waits for its confirm before the executor restores the previous policy.
pub(crate) const CONFIRM_SECONDS: u32 = 60;

/// One operator rule: a firewall_rules row.
#[derive(Debug, Clone, PartialEq, Eq, laravel::db::FromRow)]
pub(crate) struct OperatorRow {
    pub id: i64,
    pub action: String,
    pub port: String,
    pub protocol: String,
    pub source: Option<String>,
}

impl OperatorRow {
    fn source(&self) -> &str {
        self.source.as_deref().unwrap_or("any")
    }
}

/// Enforce or shadow, as the executor names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Enforce,
    Shadow,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Shadow => "shadow",
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// FirewallRuleOrder

fn bounds(port: &str) -> (u32, u32) {
    let mut parts = port.split(':').map(|p| p.parse::<u32>().unwrap_or(0));
    let start = parts.next().unwrap_or(0);
    (start, parts.next().unwrap_or(start))
}

/// Whether two rules can match the same packet by protocol and port.
fn overlap(a_protocol: &str, a_port: &str, b_protocol: &str, b_port: &str) -> bool {
    if a_protocol != "any" && b_protocol != "any" && a_protocol != b_protocol {
        return false;
    }
    if a_port == "any" || b_port == "any" {
        return true;
    }
    let (a0, a1) = bounds(a_port);
    let (b0, b1) = bounds(b_port);
    a0 <= b1 && b0 <= a1
}

fn network(source: &str) -> Option<(Vec<u8>, u32)> {
    let (address, bits) = source
        .split_once('/')
        .map_or((source, None), |(a, b)| (a, Some(b)));
    let ip: IpAddr = address.parse().ok()?;
    let bytes = match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    };
    let max = u32::try_from(bytes.len() * 8).ok()?;
    let bits = bits.map_or(Some(max), |b| b.parse().ok())?;
    Some((bytes, bits))
}

/// FirewallRuleOrder::contains: whether `wide` strictly contains `narrow`.
pub(crate) fn contains(wide: &str, narrow: &str) -> bool {
    if wide == narrow {
        return false;
    }
    if wide == "any" {
        return true;
    }
    if narrow == "any" {
        return false;
    }
    let (Some((wide, wide_bits)), Some((narrow, narrow_bits))) = (network(wide), network(narrow))
    else {
        return false;
    };
    if wide.len() != narrow.len() || narrow_bits < wide_bits {
        return false;
    }
    let whole = usize::try_from(wide_bits / 8).unwrap_or(usize::MAX);
    let rest = wide_bits % 8;
    if wide.get(..whole) != narrow.get(..whole) {
        return false;
    }
    if rest == 0 {
        return true;
    }
    let mask = 0xFFu8 << (8 - rest);
    wide.get(whole)
        .zip(narrow.get(whole))
        .is_some_and(|(w, n)| w & mask == n & mask)
}

/// FirewallRuleOrder::sort: by id, each placed above the first earlier rule that overlaps it and is broader.
pub(crate) fn order(rows: &[OperatorRow]) -> Vec<OperatorRow> {
    let mut created = rows.to_vec();
    created.sort_by_key(|r| r.id);
    let mut placed: Vec<OperatorRow> = Vec::new();
    for rule in created {
        let at = placed
            .iter()
            .position(|other| {
                overlap(&rule.protocol, &rule.port, &other.protocol, &other.port)
                    && contains(other.source(), rule.source())
            })
            .unwrap_or(placed.len());
        placed.insert(at, rule);
    }
    placed
}

// ---------------------------------------------------------------------------------------------------------------------
// Rendering

fn verdict(action: &str) -> &'static str {
    if action == "deny" { "drop" } else { "accept" }
}

/// The protocols a rule with ports renders as: `any` is both.
fn protocols(protocol: &str) -> Vec<&str> {
    match protocol {
        "any" => vec!["tcp", "udp"],
        other => vec![other],
    }
}

fn address(value: &str) -> Option<String> {
    (value != "any" && !value.is_empty()).then(|| value.to_owned())
}

/// An operator rule on the input hook.
fn operator_input(row: &OperatorRow) -> Vec<Value> {
    let comment = format!("orbit:rule-{}", row.id);
    protocols(&row.protocol)
        .into_iter()
        .map(|protocol| {
            let mut rule = json!({"comment": comment, "action": verdict(&row.action), "protocol": protocol, "dport": row.port});
            if let Some(saddr) = address(row.source()) {
                rule["saddr"] = json!(saddr);
            }
            rule
        })
        .collect()
}

/// An operator rule on the forward hook: a container's published port, matched by the connection's pre-DNAT tuple,
/// except connections that come from Docker's own bridges.
fn operator_forward(row: &OperatorRow) -> Vec<Value> {
    let comment = format!("orbit:rule-{}", row.id);
    protocols(&row.protocol)
        .into_iter()
        .map(|protocol| {
            let mut original = json!({"protocol": protocol, "dport": row.port});
            if let Some(saddr) = address(row.source()) {
                original["saddr"] = json!(saddr);
            }
            json!({"comment": comment, "action": verdict(&row.action), "not_iifname": DOCKER_BRIDGES, "original": original})
        })
        .collect()
}

/// Why a catalog rule cannot be rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unrenderable(pub String);

/// One catalog rule, on the hook its direction names.
fn managed(rule: &DesiredRule) -> Result<Vec<Value>, Unrenderable> {
    let action = match rule.action.as_str() {
        "allow" | "deny" => verdict(&rule.action),
        other => return Err(Unrenderable(format!("{}: action {other}", rule.comment))),
    };
    let ports = rule.port != "any" || rule.source_port != "any";
    let protocols: Vec<Option<&str>> = match (rule.protocol.as_str(), ports) {
        ("any", true) => vec![Some("tcp"), Some("udp")],
        ("any", false) => vec![None],
        ("tcp" | "udp", _) => vec![Some(rule.protocol.as_str())],
        (other, _) => return Err(Unrenderable(format!("{}: protocol {other}", rule.comment))),
    };
    let saddr = address(&rule.source);
    let daddr = address(&rule.destination);
    let family = match rule.family.as_deref() {
        _ if saddr.is_some() || daddr.is_some() => None,
        Some("v4") => Some("ip"),
        Some("v6") => Some("ip6"),
        _ => None,
    };
    Ok(protocols
        .into_iter()
        .map(|protocol| {
            let mut out = json!({"comment": rule.comment, "action": action});
            let mut put = |key: &str, value: Option<String>| {
                if let Some(value) = value {
                    out[key] = json!(value);
                }
            };
            put("family", family.map(str::to_owned));
            put("iifname", rule.interface.clone());
            put("oifname", rule.out_interface.clone());
            put("saddr", saddr.clone());
            put("daddr", daddr.clone());
            put("protocol", protocol.map(str::to_owned));
            put(
                "sport",
                (rule.source_port != "any").then(|| rule.source_port.clone()),
            );
            put("dport", (rule.port != "any").then(|| rule.port.clone()));
            out
        })
        .collect())
}

/// Whether a managed allow guards a managed deny: same hook, interface and destination, an overlapping port, and a
/// narrower source.
fn guards(allow: &DesiredRule, deny: &DesiredRule) -> bool {
    allow.action == "allow"
        && allow.direction == deny.direction
        && allow.interface == deny.interface
        && allow.out_interface == deny.out_interface
        && allow.destination == deny.destination
        && overlap(&allow.protocol, &allow.port, &deny.protocol, &deny.port)
        && contains(&deny.source, &allow.source)
}

/// The catalog of one hook in the total order: managed pairs, then broad managed allows.
pub(crate) fn managed_order<'a>(
    catalog: &'a [DesiredRule],
    direction: &str,
) -> Vec<&'a DesiredRule> {
    let hook: Vec<&DesiredRule> = catalog
        .iter()
        .filter(|r| r.direction == direction)
        .collect();
    let mut placed: Vec<&DesiredRule> = Vec::new();
    for deny in hook.iter().filter(|r| r.action == "deny") {
        for allow in hook.iter().filter(|a| guards(a, deny)) {
            if !placed.iter().any(|p| std::ptr::eq(*p, *allow)) {
                placed.push(allow);
            }
        }
        placed.push(deny);
    }
    for rule in &hook {
        if !placed.iter().any(|p| std::ptr::eq(*p, *rule)) {
            placed.push(rule);
        }
    }
    placed
}

/// The input and forward rules of a Node, in the total order.
///
/// # Errors
///
/// A catalog rule the policy cannot express.
pub(crate) fn rules(
    catalog: &[DesiredRule],
    rows: &[OperatorRow],
) -> Result<(Vec<Value>, Vec<Value>), Unrenderable> {
    if let Some(odd) = catalog
        .iter()
        .find(|r| r.direction != "in" && r.direction != "fwd")
    {
        return Err(Unrenderable(format!(
            "{}: direction {}",
            odd.comment, odd.direction
        )));
    }
    let ordered = order(rows);
    let mut input: Vec<Value> = ordered.iter().flat_map(operator_input).collect();
    for rule in managed_order(catalog, "in") {
        input.extend(managed(rule)?);
    }
    let mut forward: Vec<Value> = ordered.iter().flat_map(operator_forward).collect();
    for rule in managed_order(catalog, "fwd") {
        forward.extend(managed(rule)?);
    }
    for bridge in DOCKER_BRIDGES {
        forward.push(
            json!({"comment": "orbit:docker-bridges", "action": "accept", "oifname": bridge}),
        );
        forward.push(
            json!({"comment": "orbit:docker-bridges", "action": "accept", "iifname": bridge}),
        );
    }
    Ok((input, forward))
}

/// The policy without its generation, and the hash of that content.
pub(crate) fn content(
    mode: Mode,
    confirm: Option<u32>,
    ports: &[u16],
    input: Vec<Value>,
    forward: Vec<Value>,
) -> (Value, String) {
    let mut body = json!({
        "table": TABLE, "mode": mode.name(), "wireguard_interface": WIREGUARD_INTERFACE, "wireguard_ports": ports,
        "input": input, "forward": forward,
    });
    if let Some(seconds) = confirm {
        body["confirm_seconds"] = json!(seconds);
    }
    let digest = Sha256::digest(body.to_string().as_bytes());
    let hash = digest.iter().fold(String::new(), |mut out, b| {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
        out
    });
    (body, hash)
}

/// What a computation answers: the policy, or why there is none.
#[derive(Debug)]
pub(crate) enum Computed {
    Policy(Value),
    Desired(DesiredError),
    Unrenderable(Unrenderable),
}

/// The Node's operator rules that the policy holds: `provisioning` and `active`.
pub(crate) async fn operator_rows(
    tx: &mut AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Vec<OperatorRow>> {
    tx.query(
        "select id, action, port, protocol, source from firewall_rules where node_id = ? \
         and status in ('provisioning', 'active') order by id",
    )
    .bind(node)
    .select_as::<OperatorRow>()
    .await
}

/// Computes the Node's policy in the admitting transaction and records its generation: the same generation as before
/// when the content is the same, else the next one.
pub(crate) async fn compute(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    mode: Mode,
    confirm: Option<u32>,
) -> laravel::Result<Computed> {
    let catalog = match firewall_desired::desired_rules(tx, node).await {
        Ok(catalog) => catalog,
        Err(DesiredError::Db(error)) => return Err(error),
        Err(other) => return Ok(Computed::Desired(other)),
    };
    let rows = operator_rows(tx, node).await?;
    let (input, forward) = match rules(&catalog, &rows) {
        Ok(rules) => rules,
        Err(odd) => return Ok(Computed::Unrenderable(odd)),
    };
    let hub: u16 = crate::firewall::vpn_port(tx)
        .await?
        .parse()
        .unwrap_or(51820);
    let (mut body, hash) = content(mode, confirm, &[hub], input, forward);
    #[derive(laravel::db::FromRow)]
    struct Generation {
        firewall_generation: i64,
        firewall_policy_sha: Option<String>,
    }
    let current = tx
        .query("select firewall_generation, firewall_policy_sha from nodes where id = ?")
        .bind(node)
        .select_one_as::<Generation>()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "firewall.node_missing"))?;
    let generation = if current.firewall_policy_sha.as_deref() == Some(hash.as_str())
        && current.firewall_generation > 0
    {
        current.firewall_generation
    } else {
        let next = current.firewall_generation + 1;
        tx.query("update nodes set firewall_generation = ?, firewall_policy_sha = ? where id = ?")
            .bind(next)
            .bind(hash)
            .bind(node)
            .statement()
            .await?;
        next
    };
    body["generation"] = json!(generation);
    Ok(Computed::Policy(body))
}

/// The Node's firewall backend: `nft` once the migration finished, else `ufw`.
pub(crate) async fn backend(tx: &mut AnyTransaction<'_>, node: i64) -> laravel::Result<String> {
    #[derive(laravel::db::FromRow)]
    struct Backend {
        firewall_backend: String,
    }
    Ok(tx
        .query("select firewall_backend from nodes where id = ?")
        .bind(node)
        .select_one_as::<Backend>()
        .await?
        .map_or_else(|| "ufw".to_owned(), |b| b.firewall_backend))
}

/// The Node's backend, read on its own connection (outside an admission).
pub(crate) async fn backend_of(node: i64) -> laravel::Result<String> {
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    let backend = backend(&mut tx, node).await?;
    tx.commit().await?;
    Ok(backend)
}

/// The answer for a policy that cannot be computed.
pub(crate) fn refusal(computed: Computed) -> Option<crate::activity_http::Answer> {
    match computed {
        Computed::Policy(_) => None,
        Computed::Desired(error) => Some(error.answer()),
        Computed::Unrenderable(Unrenderable(rule)) => Some(crate::activity_http::error(
            laravel::axum::http::StatusCode::CONFLICT,
            "firewall.policy_unrenderable",
            "A rule of the Node's firewall cannot be expressed on its nftables table.",
            json!({"rule": rule}),
        )),
    }
}

/// Binds an admitted firewall change's run: on a ufw Node the one `ufw.ensure_rule` step, on an `nft` Node one
/// `firewall.policy.apply` step with the Node's whole policy, computed here from the committed rows. A policy that cannot
/// be computed refuses the change; the caller rolls the transaction back.
pub(crate) async fn start(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
) -> laravel::Result<Option<crate::activity_http::Answer>> {
    if backend(tx, node).await? != "nft" {
        crate::engine::record_start(tx, id, node).await?;
        return Ok(None);
    }
    match compute(tx, node, Mode::Enforce, None).await? {
        Computed::Policy(policy) => {
            crate::engine::record_start_with(
                tx,
                id,
                node,
                &[("ensure-0", crate::engine::POLICY_ACTION)],
                Some(json!({"ensure-0": policy})),
            )
            .await?;
            Ok(None)
        }
        other => Ok(refusal(other)),
    }
}

#[cfg(test)]
#[path = "firewall_policy_tests.rs"]
mod tests;
