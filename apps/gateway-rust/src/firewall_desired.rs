//! The rules Orbit intends on a Node: a port of NodeFirewallDesiredRules over NodeFirewallRuleCatalog
//! (apps/gateway/app/Infrastructure/Firewall). It is shared by firewall.list (`--managed`, `--live`), deny's protected-port
//! guard (protected_entries, FirewallProtectedPorts::entries) and remove's `retain`.
//!
//! forNode(), in its order:
//! 1. the Instance bridge input (instanceHostInput: InstanceHostIntent::role, ContainerNodes, ProofCopyHosts);
//! 2. the baseline (desiredBaseline): public SSH recovery while no active host role closed it, then WireGuard member trust;
//!    skipped without a WireGuard address;
//! 3. each active role by name (forRole), a role whose catalog throws FirewallOperationException skipped;
//! 4. the CI seed listener (ProofSeeds::sender) of a `ci-runner` Node;
//! 5. Metrics (NativeMetricsFirewallExpectationProvider, NativeMetricsExporterProjection, ServiceMetricsProjection), all of
//!    it skipped when it throws FirewallOperationException or ResourceOperationException;
//! 6. the extension contributions: the ai-router's AiRouterTaskGuardFirewall, PHP's only ContributedNodeFirewallRules.
//!
//! The exceptions PHP does not catch here keep their API answer (DesiredError::Api) or become PHP's 500 (Unhandled).
//!
//! Inputs outside Gateway state, read as PHP reads them:
//! - GatewayBus::enabled(): env `ORBIT_NATS_SEED` non-empty (config orbit.engine.nats.seed) adds `orbit:gateway-nats`;
//! - InstanceFleetGateway::holds(): the file `/etc/orbit/instance-fleet`, or `/opt/orbit-gateway-environment/instance-fleet`
//!   when env `ORBIT_GATEWAY_CONTAINER` is true (config/instances.php, config/orbit.php);
//! - ProofSettings::projectId(): 78, the literal of config/proof.php.
//!
//! Settings are read from `is_secret = 0` rows only. That is parity: every writer of the keys read here stores them plain
//! (VpnSettings::put for vpn.subnet, NativeAnalyticsRoleSettingsRepository::store for analytics.*_process_id,
//! ExporterPreferenceRepository::put for metrics.exporter.preference, AiRouterState for ai_router.node_id, all with
//! SettingValueProtection::Plain; NodeRoleSettings' secret transfers name none of them).

use std::net::Ipv4Addr;

use laravel::axum::http::StatusCode;
use laravel::db::AnyTransaction;
use serde_json::{Map, Value, json};

use crate::activity_http::{Answer, error};

/// One desired rule: DesiredFirewallRule with its UfwRuleShape flattened. `name` is the comment, as in PHP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DesiredRule {
    pub name: String,
    pub role: Option<String>,
    pub comment: String,
    pub action: String,
    pub direction: String,
    pub source: String,
    pub source_port: String,
    pub destination: String,
    pub port: String,
    pub protocol: String,
    pub interface: Option<String>,
    pub out_interface: Option<String>,
    pub family: Option<String>,
}

impl DesiredRule {
    /// DesiredFirewallRule::toListRow().
    pub(crate) fn list_row(&self) -> Value {
        json!({"name": self.name, "role": self.role, "action": self.action, "source": self.source,
            "destination": self.destination, "port": self.port, "protocol": self.protocol, "interface": self.interface})
    }
}

/// What PHP's read throws past forNode().
#[derive(Debug)]
pub(crate) enum DesiredError {
    Db(laravel::Error),
    /// A RendersApiError exception: its status, code, message and details.
    Api {
        status: u16,
        code: &'static str,
        message: String,
        details: Value,
    },
    /// Any other exception: PHP's 500 `gateway.unhandled`.
    Unhandled(String),
}

impl From<laravel::Error> for DesiredError {
    fn from(e: laravel::Error) -> Self {
        Self::Db(e)
    }
}

impl std::fmt::Display for DesiredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(e) => write!(f, "{e}"),
            Self::Api { code, message, .. } => write!(f, "{code}: {message}"),
            Self::Unhandled(m) => f.write_str(m),
        }
    }
}

impl DesiredError {
    /// The API answer PHP's exception handler gives.
    pub(crate) fn answer(&self) -> Answer {
        match self {
            Self::Api {
                status,
                code,
                message,
                details,
            } => error(
                StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                code,
                message,
                details.clone(),
            ),
            other => {
                tracing::error!(error = %other, "the desired firewall rules could not be read");
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                )
            }
        }
    }
}

pub(crate) type Desired<T> = Result<T, DesiredError>;

// ---------------------------------------------------------------------------------------------------------------------
// Inputs

#[derive(laravel::db::FromRow, Debug, Clone, Default)]
pub(crate) struct NodeRec {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub platform: Option<String>,
    pub public_ssh_host: Option<String>,
    pub public_ssh_port: Option<i64>,
    pub wireguard_ip: Option<String>,
    pub wireguard_public_key: Option<String>,
    pub lan_ip: Option<String>,
    pub cluster_id: Option<i64>,
    pub instance_bridge: Option<String>,
    pub settings: Option<String>,
    pub ssh_host_fingerprint: Option<String>,
}

#[derive(laravel::db::FromRow, Debug, Clone, Default)]
pub(crate) struct RoleRec {
    pub role: String,
    pub status: String,
    pub cluster_id: Option<i64>,
    pub failed_step: Option<String>,
}

#[derive(laravel::db::FromRow, Debug, Clone, Default)]
pub(crate) struct RouteRec {
    pub kind: Option<String>,
    pub publication: String,
    pub status: String,
    pub replacement_step: Option<String>,
    pub node_id: Option<i64>,
    pub cluster_id: Option<i64>,
}

/// One role assignment of a Cluster with its Node's status.
#[derive(laravel::db::FromRow, Debug, Clone, Default)]
pub(crate) struct ClusterRole {
    pub role: String,
    pub status: String,
    pub failed_step: Option<String>,
    pub node_status: String,
}

/// The Cluster of a Node's ingress assignment, for PublicRouteEligibility::clusterHasActivePublicRoute.
#[derive(Debug, Clone, Default)]
pub(crate) struct ClusterView {
    /// None when the Cluster does not exist.
    pub state: Option<String>,
    /// Its role assignments by id.
    pub roles: Vec<ClusterRole>,
    /// Its public Routes that are active or activating.
    pub routes: Vec<RouteRec>,
}

#[derive(laravel::db::FromRow, Debug, Clone, Default)]
pub(crate) struct ProcessRec {
    pub id: i64,
    pub owner_type: String,
    pub owner_id: i64,
    pub runtime_config: String,
}

#[derive(laravel::db::FromRow, Debug, Clone, Default)]
pub(crate) struct InstanceRec {
    pub production_user: Option<String>,
    pub production_home: Option<String>,
    pub selected_php_version: Option<String>,
    pub production_php_service: Option<String>,
    pub production_php_pool: Option<String>,
    pub production_php_socket: Option<String>,
    pub root: Option<String>,
    pub project_root: Option<String>,
}

#[derive(laravel::db::FromRow, Debug, Clone, Default)]
pub(crate) struct RunRec {
    pub target_id: i64,
    pub input: String,
}

/// Everything forNode() reads for one Node, read once (load) and decided without the database (catalog).
#[derive(Debug, Clone, Default)]
pub(crate) struct CatalogInput {
    pub node: NodeRec,
    /// All of the Node's role assignments, by id.
    pub roles: Vec<RoleRec>,
    pub bus_enabled: bool,
    pub fleet_marker: bool,
    pub has_instance_runtime: bool,
    /// The Node's `host` fact data.
    pub host_fact: Option<Value>,
    pub vpn_subnet: Option<String>,
    /// The state of the Node's own Cluster (the router's), None when it has none or it does not exist.
    pub own_cluster_state: Option<String>,
    /// The other Nodes of the Node's Cluster, by id.
    pub cluster_members: Vec<NodeRec>,
    /// The Cluster of the Node's ingress assignment.
    pub ingress_cluster: Option<ClusterView>,
    pub analytics_postgres: Option<String>,
    pub analytics_clickhouse: Option<String>,
    pub processes: Vec<ProcessRec>,
    /// The Node of the proof default's nested runtime (ProofSeeds::defaultNode).
    pub proof_default: Option<NodeRec>,
    /// Active Nodes with an active metrics role, at most two.
    pub metrics_nodes: Vec<NodeRec>,
    pub exporter_preference: Option<String>,
    /// Active Nodes with an active gateway role, at most two (MetricsGatewayResolver::find).
    pub gateways: Vec<NodeRec>,
    /// The Node's active Instances with a production PHP service and version, by id.
    pub instances: Vec<InstanceRec>,
    /// Public active Route domains on a Cluster whose ingress assignment is this Node.
    pub ingress_hosts: usize,
    /// The ai-router guard's Node (AiRouterTaskGuard::node()).
    pub ai_router: Option<NodeRec>,
    /// The router's succeeded forwarder runs, newest first.
    pub forwarder_runs: Vec<RunRec>,
    /// The Nodes those runs target.
    pub forwarder_nodes: Vec<NodeRec>,
    /// The input of the Node's last succeeded guard or forwarder run.
    pub guard_last: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Text {
    value: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Count {
    n: i64,
}

async fn setting(
    db: &mut AnyTransaction<'_>,
    scope_type: &str,
    scope_id: i64,
    key: &str,
) -> laravel::Result<Option<String>> {
    Ok(db
        .query("select value from settings where scope_type = ? and scope_id = ? and key = ? and is_secret = 0 limit 1")
        .bind(scope_type.to_owned())
        .bind(scope_id)
        .bind(key.to_owned())
        .select_one_as::<Text>()
        .await?
        .and_then(|row| row.value))
}

async fn node_by_id(db: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<Option<NodeRec>> {
    db
        .query(
            "select id, name, status, platform, public_ssh_host, public_ssh_port, wireguard_ip, wireguard_public_key, lan_ip, cluster_id,
                    instance_bridge, settings, ssh_host_fingerprint from nodes where id = ? limit 1",
        )
        .bind(id)
        .select_one_as::<NodeRec>()
        .await
}

/// Laravel's env() and `(bool)` cast of ORBIT_GATEWAY_CONTAINER.
fn env_bool(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "(true)" => true,
            "false" | "(false)" | "empty" | "(empty)" | "null" | "(null)" | "" | "0" => false,
            _ => true,
        },
    }
}

/// InstanceFleetGateway's marker path.
pub(crate) fn fleet_marker_path(gateway_container: Option<&str>) -> &'static str {
    if env_bool(gateway_container) {
        "/opt/orbit-gateway-environment/instance-fleet"
    } else {
        "/etc/orbit/instance-fleet"
    }
}

pub(crate) fn fleet_marker_present() -> bool {
    let container = std::env::var("ORBIT_GATEWAY_CONTAINER").ok();
    std::path::Path::new(fleet_marker_path(container.as_deref())).is_file()
}

/// ContainerNodes::fleetNode().
pub(crate) fn is_fleet_node(fleet_marker: bool, public_ssh_host: Option<&str>) -> bool {
    fleet_marker && public_ssh_host == Some("10.232.2.12")
}

/// Reads every input of forNode() for one Node; None when the Node does not exist.
async fn load(db: &mut AnyTransaction<'_>, node_id: i64) -> laravel::Result<Option<CatalogInput>> {
    let Some(node) = node_by_id(db, node_id).await? else {
        return Ok(None);
    };
    let roles = db.query("select role, status, cluster_id, failed_step from node_roles where node_id = ? order by id").bind(node_id).select_as::<RoleRec>().await?;
    let has_instance_runtime = db
        .query("select count(*) as n from instance_runtimes where node_id = ?")
        .bind(node_id)
        .select_one_as::<Count>()
        .await?
        .is_some_and(|c| c.n > 0);
    let host_fact = db
        .query("select data as value from node_facts where node_id = ? and kind = 'host' limit 1")
        .bind(node_id)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value)
        .and_then(|t| serde_json::from_str(&t).ok());
    let own_cluster_state = match node.cluster_id {
        Some(cluster) => db
            .query("select state as value from clusters where id = ? limit 1")
            .bind(cluster)
            .select_one_as::<Text>()
            .await?
            .and_then(|t| t.value),
        None => None,
    };
    let cluster_members = match node.cluster_id {
        Some(cluster) => {
            db
                .query(
                    "select id, name, status, platform, public_ssh_host, public_ssh_port, wireguard_ip, wireguard_public_key, lan_ip, cluster_id,
                            instance_bridge, settings, ssh_host_fingerprint from nodes where cluster_id = ? and id != ? order by id",
                )
                .bind(cluster)
                .bind(node_id)
                .select_as::<NodeRec>()
                .await?
        }
        None => Vec::new(),
    };
    let ingress_cluster = match roles
        .iter()
        .find(|r| r.role == "ingress")
        .and_then(|r| r.cluster_id)
    {
        Some(cluster) => {
            let state = db
                .query("select state as value from clusters where id = ? limit 1")
                .bind(cluster)
                .select_one_as::<Text>()
                .await?
                .and_then(|t| t.value);
            let roles = db
                .query(
                    "select r.role, r.status, r.failed_step, n.status as node_status from node_roles r join nodes n on n.id = r.node_id
                     where r.cluster_id = ? order by r.id",
                )
                .bind(cluster)
                .select_as::<ClusterRole>()
                .await?;
            let routes = db
                .query(
                    "select kind, publication, status, replacement_step, node_id, cluster_id from routes
                     where cluster_id = ? and publication = 'public' and status in ('active', 'activating') order by id",
                )
                .bind(cluster)
                .select_as::<RouteRec>()
                .await?;
            Some(ClusterView {
                state,
                roles,
                routes,
            })
        }
        None => None,
    };
    let analytics_postgres = setting(db, "node", node_id, "analytics.postgres_process_id").await?;
    let analytics_clickhouse =
        setting(db, "node", node_id, "analytics.clickhouse_process_id").await?;
    let mut processes = Vec::new();
    for id in [
        analytics_postgres.as_deref(),
        analytics_clickhouse.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|v| process_id(Some(v)))
    {
        processes.extend(
            db.query("select id, owner_type, owner_id, runtime_config from processes where id = ? limit 1").bind(id).select_one_as::<ProcessRec>().await?,
        );
    }
    // ProofSeeds::defaultNode(): the default Instance of the proof project (config/proof.php: 78) on its nested runtime.
    let default_node = db
        .query(
            "select r.node_id as n from instances i join instance_runtimes r on r.instance_id = i.id
             where i.project_id = 78 and i.name = 'default' and r.incus_project = 'orbit-instances-nested'
               and i.id = (select min(id) from instances where project_id = 78 and name = 'default') limit 1",
        )
        .select_one_as::<Count>()
        .await?;
    let proof_default = match default_node {
        Some(c) => node_by_id(db, c.n).await?,
        None => None,
    };
    let metrics_nodes = db
        .query(
            "select n.id, n.name, n.status, n.platform, n.public_ssh_host, n.public_ssh_port, n.wireguard_ip, n.wireguard_public_key, n.lan_ip,
                    n.cluster_id, n.instance_bridge, n.settings, n.ssh_host_fingerprint
             from node_roles r join nodes n on n.id = r.node_id where r.role = 'metrics' and r.status = 'active' and n.status = 'active'
             order by r.id limit 2",
        )
        .select_as::<NodeRec>()
        .await?;
    let exporter_preference = setting(db, "node", node_id, "metrics.exporter.preference").await?;
    let gateways = db
        .query(
            "select id, name, status, platform, public_ssh_host, public_ssh_port, wireguard_ip, wireguard_public_key, lan_ip, cluster_id,
                    instance_bridge, settings, ssh_host_fingerprint from nodes n where n.status = 'active' and exists (select 1 from node_roles r
               where r.node_id = n.id and r.role = 'gateway' and r.status = 'active') order by n.id limit 2",
        )
        .select_as::<NodeRec>()
        .await?;
    let instances = db
        .query(
            "select i.production_user, i.production_home, i.selected_php_version, i.production_php_service, i.production_php_pool,
                    i.production_php_socket, i.root, p.root as project_root
             from instances i left join projects p on p.id = i.project_id
             where i.node_id = ? and i.status = 'active' and i.production_php_service is not null and i.selected_php_version is not null
             order by i.id",
        )
        .bind(node_id)
        .select_as::<InstanceRec>()
        .await?;
    let ingress_hosts = db
        .query(
            "select count(*) as n from routes r where r.publication = 'public' and r.status = 'active' and r.domain is not null
               and exists (select 1 from node_roles a where a.cluster_id = r.cluster_id and a.role = 'ingress' and a.node_id = ?
                 and (a.status in ('active', 'provisioning') or (a.status = 'failed' and a.failed_step like 'converge:%')))",
        )
        .bind(node_id)
        .select_one_as::<Count>()
        .await?
        .map_or(0, |c| usize::try_from(c.n).unwrap_or(0));
    let ai_router = match setting(db, "gateway", 0, "ai_router.node_id").await? {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => match v.parse::<i64>()
        {
            Ok(id) => node_by_id(db, id).await?,
            Err(_) => None,
        },
        _ => None,
    };
    let (forwarder_runs, forwarder_nodes) = match &ai_router {
        Some(router) => {
            let runs = db
                .query("select target_id, input from operations where kind = 'ai_router.model_forwarder' and node_id = ? and status = 'succeeded' order by id desc")
                .bind(router.id)
                .select_as::<RunRec>()
                .await?;
            let mut nodes = Vec::new();
            for run in &runs {
                if !nodes.iter().any(|n: &NodeRec| n.id == run.target_id)
                    && let Some(n) = node_by_id(db, run.target_id).await?
                {
                    nodes.push(n);
                }
            }
            (runs, nodes)
        }
        None => (Vec::new(), Vec::new()),
    };
    let guard_last = db
        .query(
            "select input as value from operations where kind in ('ai_router.task_guard', 'ai_router.model_forwarder') and node_id = ?
               and status = 'succeeded' order by id desc limit 1",
        )
        .bind(node_id)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value);
    Ok(Some(CatalogInput {
        node,
        roles,
        bus_enabled: std::env::var("ORBIT_RUST_BUS_ENABLED").map_or_else(
            |_| std::env::var("ORBIT_NATS_SEED").is_ok_and(|v| !v.is_empty()),
            |value| value == "1",
        ),
        fleet_marker: fleet_marker_present(),
        has_instance_runtime,
        host_fact,
        vpn_subnet: setting(db, "gateway", 0, "vpn.subnet").await?,
        own_cluster_state,
        cluster_members,
        ingress_cluster,
        analytics_postgres,
        analytics_clickhouse,
        processes,
        proof_default,
        metrics_nodes,
        exporter_preference,
        gateways,
        instances,
        ingress_hosts,
        ai_router,
        forwarder_runs,
        forwarder_nodes,
        guard_last,
    }))
}

/// NodeFirewallDesiredRules::forNode() for a Node by id; a Node that does not exist has none.
pub(crate) async fn desired_rules(
    db: &mut AnyTransaction<'_>,
    node_id: i64,
) -> Desired<Vec<DesiredRule>> {
    match load(db, node_id).await? {
        Some(input) => catalog(&input),
        None => Ok(Vec::new()),
    }
}

/// One protected entry of FirewallProtectedPorts::entries(): a port Orbit keeps open, and the source it is open to
/// (empty for a managed deny).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtectedEntry {
    pub port: String,
    pub source: String,
}

/// The managed part of FirewallProtectedPorts::entries() for a Node by id. The caller adds the fixed entries: 22, the
/// public SSH port and the VPN port, open to any source.
pub(crate) async fn protected_entries(
    db: &mut AnyTransaction<'_>,
    node_id: i64,
) -> Desired<Vec<ProtectedEntry>> {
    match load(db, node_id).await? {
        Some(input) => protected(&input),
        None => Ok(Vec::new()),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The catalog, without the database

/// A shape with no source port, as most catalog constructors make it.
#[expect(clippy::too_many_arguments, reason = "UfwRuleShape's own constructor")]
fn shape(
    comment: &str,
    action: &str,
    direction: &str,
    source: &str,
    destination: &str,
    port: &str,
    protocol: &str,
    interface: Option<&str>,
    out_interface: Option<&str>,
    family: Option<&str>,
) -> DesiredRule {
    DesiredRule {
        name: comment.to_owned(),
        role: None,
        comment: comment.to_owned(),
        action: action.to_owned(),
        direction: direction.to_owned(),
        source: source.to_owned(),
        source_port: "any".to_owned(),
        destination: destination.to_owned(),
        port: port.to_owned(),
        protocol: protocol.to_owned(),
        interface: interface.map(str::to_owned),
        out_interface: out_interface.map(str::to_owned),
        family: family.map(str::to_owned),
    }
}

fn with_role(mut rules: Vec<DesiredRule>, role: Option<&str>) -> Vec<DesiredRule> {
    for rule in &mut rules {
        rule.role = role.map(str::to_owned);
    }
    rules
}

/// NodeFirewallRuleCatalog::rule(): an allow in on `interface` (or anywhere) to `destination` on a TCP port.
fn rule(
    comment: &str,
    port: &str,
    destination: Option<&str>,
    interface: Option<&str>,
) -> DesiredRule {
    let destination = destination.unwrap_or("any");
    shape(
        comment,
        "allow",
        "in",
        "any",
        destination,
        port,
        "tcp",
        interface,
        None,
        (destination != "any").then_some("v4"),
    )
}

/// NodeFirewallRuleCatalog::metricsRule().
fn metrics_rule(comment: &str, source: &str, destination: &str, port: &str) -> DesiredRule {
    shape(
        comment,
        "allow",
        "in",
        source,
        destination,
        port,
        "tcp",
        Some("orbit"),
        None,
        Some("v4"),
    )
}

fn ipv4(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty() && v.parse::<Ipv4Addr>().is_ok())
}

fn firewall_convergence(node: &NodeRec) -> DesiredError {
    DesiredError::Api {
        status: 502,
        code: "node.firewall_convergence_failed",
        message: format!(
            "Node [{}] has no WireGuard address for a scoped firewall rule.",
            node.name
        ),
        details: json!({"step": "host-firewall"}),
    }
}

/// NodeFirewallRuleCatalog::wireguardIp(): Err is its FirewallOperationException.
fn wireguard_ip(node: &NodeRec) -> Desired<&str> {
    node.wireguard_ip
        .as_deref()
        .filter(|ip| !ip.is_empty())
        .ok_or_else(|| firewall_convergence(node))
}

/// The roles a Node only records (RoleRegistry::recordOnly()).
const RECORD_ONLY: &[&str] = &["agent"];
/// RoleRegistry: the roles whose definition has `metrics: false`.
const NO_METRICS: &[&str] = &["swamp", "agent"];
const ROLES: &[&str] = &[
    "gateway",
    "vpn",
    "router",
    "ingress",
    "app-dev",
    "app-prod",
    "metrics",
    "database",
    "websocket",
    "analytics",
    "ci-runner",
    "swamp",
    "agent",
];
const STATUSES: &[&str] = &["provisioning", "active", "failed", "removing"];

/// The Eloquent casts PHP applies when it reads the rows: an unknown role or status throws.
fn check_casts(roles: &[RoleRec]) -> Desired<()> {
    for r in roles {
        if !ROLES.contains(&r.role.as_str()) {
            return Err(DesiredError::Unhandled(format!(
                "\"{}\" is not a valid backing value for enum App\\Domain\\Nodes\\RoleName",
                r.role
            )));
        }
        if !STATUSES.contains(&r.status.as_str()) {
            return Err(DesiredError::Unhandled(format!(
                "\"{}\" is not a valid backing value for enum App\\Domain\\Shared\\LifecycleStatus",
                r.status
            )));
        }
    }
    Ok(())
}

/// The Node's stored settings (NodeSettingsNormalizer::fromStored): `instance_host` and `ci.places`.
fn stored_settings(node: &NodeRec) -> Desired<(bool, i64)> {
    let Some(Value::Object(settings)) = node
        .settings
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return Ok((false, 0));
    };
    let instance_host = settings.get("instance_host") == Some(&Value::Bool(true));
    let places = match settings.get("ci") {
        Some(Value::Object(ci)) => match ci.get("places") {
            Some(Value::Number(n)) if n.is_i64() => n.as_i64().unwrap_or(0),
            // NodeCiData::from() refuses a missing or non-integer `places`.
            _ => {
                return Err(DesiredError::Unhandled(
                    "The Node's ci settings have no integer places.".into(),
                ));
            }
        },
        _ => 0,
    };
    Ok((instance_host, places))
}

/// ProofCopyHosts::offersPlaces().
fn offers_places(input: &CatalogInput) -> Desired<bool> {
    Ok(stored_settings(&input.node)?.1 > 0
        && input
            .roles
            .iter()
            .any(|r| r.role == "ci-runner" && r.status != "removing"))
}

/// ProofCopyHosts::ciOnly().
fn ci_only(input: &CatalogInput) -> Desired<bool> {
    Ok(offers_places(input)? && !input.roles.iter().any(|r| r.role == "app-dev"))
}

/// ContainerNodes::includes().
fn container_node(input: &CatalogInput) -> Desired<bool> {
    if !input.roles.iter().any(|r| r.role == "app-dev") {
        return Ok(false);
    }
    let fleet_node = is_fleet_node(input.fleet_marker, input.node.public_ssh_host.as_deref());
    let bridge_health = input
        .host_fact
        .as_ref()
        .and_then(|d| d.get("instance_bridge"))
        .is_some_and(|v| !v.is_null());
    Ok(
        fleet_node
            || stored_settings(&input.node)?.0
            || input.has_instance_runtime
            || bridge_health,
    )
}

/// Ipv4Subnet::from(): (network, prefix, start, end); Err is its InvalidArgumentException.
fn subnet(value: &str) -> Desired<(String, u32, u32, u32)> {
    let invalid = || DesiredError::Unhandled(format!("IPv4 subnet [{value}] is invalid."));
    let (address, prefix) = value.split_once('/').ok_or_else(invalid)?;
    let network: Ipv4Addr = address.parse().map_err(|_| invalid())?;
    let prefix = php_filter_int(prefix)
        .filter(|p| (8..=30).contains(p))
        .ok_or_else(invalid)?;
    let prefix = u32::try_from(prefix).map_err(|_| invalid())?;
    let mask = u32::MAX << (32 - prefix);
    let start = u32::from(network) & mask;
    if start != u32::from(network) {
        return Err(invalid());
    }
    Ok((address.to_owned(), prefix, start, start | !mask))
}

/// FILTER_VALIDATE_INT: surrounding whitespace, an optional sign, no leading zero.
fn php_filter_int(text: &str) -> Option<i64> {
    let t = text.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\0']);
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    let canonical = digits == "0"
        || (digits
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
            && digits.bytes().all(|b| b.is_ascii_digit()));
    if canonical {
        t.trim_start_matches('+').parse().ok()
    } else {
        None
    }
}

const INSTANCE_BRIDGE: &str = "orbitinst0";

/// NodeFirewallRuleCatalog::instanceHostInput().
fn instance_host_input(input: &CatalogInput) -> Desired<Vec<DesiredRule>> {
    let Some(bridge) = input.node.instance_bridge.as_deref() else {
        return Ok(Vec::new());
    };
    // InstanceHostIntent::role(): ci-runner on a CI-only Node, app-dev on a container Node.
    let role = if ci_only(input)? {
        "ci-runner"
    } else if container_node(input)? {
        "app-dev"
    } else {
        return production_host_input(input, bridge);
    };
    let (_, _, start, _) = subnet(bridge)?;
    let gateway = Ipv4Addr::from(start + 1).to_string();
    let mut dhcp = shape(
        "orbit:instances-dhcp",
        "allow",
        "in",
        "any",
        "any",
        "67",
        "udp",
        Some(INSTANCE_BRIDGE),
        None,
        Some("v4"),
    );
    dhcp.source_port = "68".into();
    let mut rules = vec![
        dhcp,
        shape(
            "orbit:instances-egress",
            "allow",
            "in",
            "any",
            &gateway,
            "3128",
            "tcp",
            Some(INSTANCE_BRIDGE),
            None,
            Some("v4"),
        ),
    ];
    if role == "app-dev" {
        // InstanceOwnSite::Ports: 443 and InstanceDevPorts::Listener 444.
        for (port, comment) in [
            ("443", "orbit:instances-own-site"),
            ("444", "orbit:instances-own-dev"),
        ] {
            rules.push(shape(
                comment,
                "allow",
                "in",
                "any",
                &gateway,
                port,
                "tcp",
                Some(INSTANCE_BRIDGE),
                None,
                Some("v4"),
            ));
        }
    }
    Ok(rules)
}

/// NodeFirewallRuleCatalog::productionHostInput(): an active app-prod Node with an Instance bridge is a production release
/// host, with lease requests (UDP 67 from any port) and the egress proxy on its bridge.
fn production_host_input(input: &CatalogInput, bridge: &str) -> Desired<Vec<DesiredRule>> {
    if !input
        .roles
        .iter()
        .any(|r| r.role == "app-prod" && r.status == "active")
    {
        return Ok(Vec::new());
    }
    let (_, _, start, _) = subnet(bridge)?;
    let gateway = Ipv4Addr::from(start + 1).to_string();
    Ok(vec![
        shape(
            "orbit:production-dhcp",
            "allow",
            "in",
            "any",
            "any",
            "67",
            "udp",
            Some(INSTANCE_BRIDGE),
            None,
            Some("v4"),
        ),
        shape(
            "orbit:instances-egress",
            "allow",
            "in",
            "any",
            &gateway,
            "3128",
            "tcp",
            Some(INSTANCE_BRIDGE),
            None,
            Some("v4"),
        ),
    ])
}

/// desiredBaseline(): Err is wireguardIp()'s exception, which forNode() catches.
fn baseline(input: &CatalogInput) -> Desired<Vec<DesiredRule>> {
    let destination = wireguard_ip(&input.node)?;
    let members = shape(
        "orbit:wireguard-members",
        "allow",
        "in",
        "any",
        destination,
        "any",
        "any",
        Some("orbit"),
        None,
        Some("v4"),
    );
    let closed = input
        .roles
        .iter()
        .any(|r| r.status == "active" && !RECORD_ONLY.contains(&r.role.as_str()));
    if closed {
        return Ok(vec![members]);
    }
    let port = input
        .node
        .public_ssh_port
        .map(|p| p.to_string())
        .unwrap_or_default();
    Ok(vec![
        rule("orbit:public-ssh-recovery", &port, None, None),
        members,
    ])
}

/// RouterLanIngressPolicy::Families.
const ROUTER_FAMILIES: [(&str, &str, &str); 3] = [
    ("orbit:router-lan-https", "tcp", "443"),
    ("orbit:router-lan-dns-udp", "udp", "53"),
    ("orbit:router-lan-dns-tcp", "tcp", "53"),
];

/// routerLanIngress() with RouterLanIngressPolicy::eligibleSources(), without overrides.
fn router_lan_ingress(input: &CatalogInput) -> Vec<DesiredRule> {
    let router = &input.node;
    let Some(destination) = ipv4(router.lan_ip.as_deref()) else {
        return Vec::new();
    };
    let admits = ipv4(router.wireguard_ip.as_deref()).is_some()
        && router
            .wireguard_public_key
            .as_deref()
            .is_some_and(|k| !k.is_empty())
        && router.cluster_id.is_some()
        && input.own_cluster_state.as_deref() == Some("active");
    if !admits {
        return Vec::new();
    }
    let mut rules = Vec::new();
    for member in input.cluster_members.iter().filter(|m| {
        m.cluster_id == router.cluster_id
            && m.status == "active"
            && ipv4(m.lan_ip.as_deref()).is_some()
            && ipv4(m.wireguard_ip.as_deref()).is_some()
            && m.wireguard_public_key
                .as_deref()
                .is_some_and(|k| !k.is_empty())
    }) {
        let source = member.lan_ip.as_deref().unwrap_or_default();
        for (prefix, protocol, port) in ROUTER_FAMILIES {
            rules.push(shape(
                &format!("{prefix}:{}", member.id),
                "allow",
                "in",
                source,
                destination,
                port,
                protocol,
                None,
                None,
                Some("v4"),
            ));
        }
    }
    rules
}

/// PublicRouteEligibility::clusterHasActivePublicRoute() over the Cluster of the ingress assignment.
fn cluster_has_active_public_route(cluster: &ClusterView) -> bool {
    let active_router = cluster
        .roles
        .iter()
        .find(|r| r.role == "router" && r.status == "active")
        .is_some_and(|r| r.node_status == "active");
    let serving_ingress = cluster
        .roles
        .iter()
        .find(|r| {
            r.role == "ingress"
                && match r.status.as_str() {
                    "active" | "provisioning" => true,
                    "failed" => r
                        .failed_step
                        .as_deref()
                        .is_some_and(|s| s.starts_with("converge:")),
                    _ => false,
                }
        })
        .is_some_and(|r| r.node_status == "active");
    cluster.routes.iter().any(|route| {
        let custom = route.kind.as_deref() == Some("custom_proxy");
        let can_activate = route.publication == "public"
            && route.node_id.is_none()
            && route.cluster_id.is_some()
            && cluster
                .state
                .as_deref()
                .is_some_and(|state| custom || state == "active")
            && (custom || active_router)
            && serving_ingress;
        // publicActivationReached(): the step ranks at least public-activated.
        let reached = matches!(
            route.replacement_step.as_deref(),
            Some("public-activated" | "ingress-firewall" | "cleanup")
        );
        matches!(route.status.as_str(), "active" | "activating") && can_activate && reached
    })
}

fn ingress_rules() -> Vec<DesiredRule> {
    vec![
        rule("orbit:ingress-http", "80", None, None),
        rule("orbit:ingress-https", "443", None, None),
    ]
}

/// The Process id of an analytics setting (`\A[1-9][0-9]*\z`).
fn process_id(value: Option<&str>) -> Option<i64> {
    value
        .filter(|v| {
            v.bytes().next().is_some_and(|b| (b'1'..=b'9').contains(&b))
                && v.bytes().all(|b| b.is_ascii_digit())
        })
        .and_then(|v| v.parse().ok())
}

/// AnalyticsStorageConnection::publishedPort() over DockerPublishedPort::parse().
fn published_port(runtime_config: &str, container_port: i64) -> Option<i64> {
    let config: Value = serde_json::from_str(runtime_config).ok()?;
    let ports: Vec<&Value> = match config.get("ports") {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(Value::Object(map)) => map.values().collect(),
        _ => Vec::new(),
    };
    ports
        .into_iter()
        .filter_map(Value::as_str)
        .find_map(|spec| {
            let segments: Vec<&str> = spec
                .split('/')
                .next()
                .unwrap_or_default()
                .split(':')
                .collect();
            if segments.len() < 2 {
                return None;
            }
            let container = php_filter_int(segments[segments.len() - 1])?;
            let published = php_filter_int(segments[segments.len() - 2])?;
            ((1..=65535).contains(&container)
                && (1..=65535).contains(&published)
                && container == container_port)
                .then_some(published)
        })
}

/// analyticsLocalStorage().
fn analytics_local_storage(input: &CatalogInput, destination: &str) -> Vec<DesiredRule> {
    let (Some(postgres), Some(clickhouse)) = (
        process_id(input.analytics_postgres.as_deref()),
        process_id(input.analytics_clickhouse.as_deref()),
    ) else {
        return Vec::new();
    };
    let mut rules = Vec::new();
    for (comment, id, container_port) in [
        ("orbit:analytics-postgres-local", postgres, 5432),
        ("orbit:analytics-clickhouse-local", clickhouse, 8123),
    ] {
        let Some(process) = input.processes.iter().find(|p| p.id == id) else {
            continue;
        };
        if process.owner_type != "App\\Models\\Node" || process.owner_id != input.node.id {
            continue;
        }
        if let Some(port) = published_port(&process.runtime_config, container_port) {
            rules.push(rule(
                comment,
                &port.to_string(),
                Some(destination),
                Some("docker0"),
            ));
        }
    }
    rules
}

/// NodeFirewallRuleCatalog::forRole(); Err(FirewallOperationException) where wireguardIp() throws.
fn for_role(
    input: &CatalogInput,
    role: &str,
    cluster_id: Option<i64>,
) -> Desired<Vec<DesiredRule>> {
    let node = &input.node;
    Ok(match role {
        "gateway" => {
            let mut rules = vec![rule(
                "orbit:gateway-https",
                "443",
                Some("any"),
                Some("orbit"),
            )];
            if input.bus_enabled {
                rules.push(rule(
                    "orbit:gateway-nats",
                    "4222",
                    Some("any"),
                    Some("orbit"),
                ));
            }
            rules
        }
        "ci-runner" => vec![shape(
            "orbit-ci-runners",
            "allow",
            "fwd",
            "any",
            "any",
            "any",
            "any",
            Some("orbitci0"),
            None,
            None,
        )],
        "vpn" => {
            let mut rules = Vec::new();
            if let Some(address) = ipv4(node.lan_ip.as_deref()) {
                let lan = Ipv4Addr::from(
                    u32::from(address.parse::<Ipv4Addr>().unwrap_or(Ipv4Addr::UNSPECIFIED))
                        & 0xFFFF_FF00,
                );
                rules.push(shape(
                    "orbit:vpn-lan-ssh",
                    "allow",
                    "in",
                    &format!("{lan}/24"),
                    address,
                    "22",
                    "tcp",
                    None,
                    None,
                    Some("v4"),
                ));
            }
            let (network, prefix, _, _) =
                subnet(input.vpn_subnet.as_deref().unwrap_or("10.44.0.0/24"))?;
            let value = format!("{network}/{prefix}");
            rules.push(shape(
                "orbit:vpn-peer-forwarding",
                "allow",
                "fwd",
                &value,
                &value,
                "any",
                "any",
                Some("orbit"),
                Some("orbit"),
                Some("v4"),
            ));
            rules
        }
        "router" => router_lan_ingress(input),
        "ingress" => match (cluster_id, &input.ingress_cluster) {
            (Some(_), Some(cluster)) if cluster_has_active_public_route(cluster) => ingress_rules(),
            _ => Vec::new(),
        },
        "analytics" => {
            let destination = wireguard_ip(node)?;
            let mut rules = vec![rule(
                "orbit:analytics-https",
                "443",
                Some(destination),
                Some("orbit"),
            )];
            rules.extend(analytics_local_storage(input, destination));
            rules
        }
        _ => Vec::new(),
    })
}

/// NativeMetricsExporterProjection::forNode()->selection->selected, None when the item is null (ineligible or inactive).
fn exporter_selected(input: &CatalogInput, metrics: &NodeRec) -> Option<bool> {
    let node = &input.node;
    if node.status != "active" {
        return None;
    }
    // ManagedNodeEligibility::allows().
    let eligible = node.platform.as_deref() == Some("linux")
        && node.wireguard_ip.as_deref().is_some_and(|v| !v.is_empty())
        && node
            .ssh_host_fingerprint
            .as_deref()
            .is_some_and(|v| !v.is_empty());
    if !eligible {
        return None;
    }
    if node.id == metrics.id {
        return Some(true);
    }
    match input.exporter_preference.as_deref() {
        Some("enabled") => return Some(true),
        Some("disabled") => return Some(false),
        _ => {}
    }
    Some(input.roles.iter().any(|r| {
        matches!(r.status.as_str(), "provisioning" | "active")
            && !NO_METRICS.contains(&r.role.as_str())
    }))
}

/// ProductionPhpRuntimeIdentity::from() over one Instance of the Node; false where it throws.
fn php_identity_valid(input: &CatalogInput, instance: &InstanceRec) -> Desired<bool> {
    // Node::placementEnvironment().
    let app_roles: Vec<&RoleRec> = input
        .roles
        .iter()
        .filter(|r| r.role == "app-dev" || r.role == "app-prod")
        .collect();
    let production = if app_roles.is_empty() {
        false
    } else {
        app_roles.len() == 1 && app_roles[0].role == "app-prod"
    };
    let (Some(user), Some(home), Some(version)) = (
        instance.production_user.as_deref(),
        instance.production_home.as_deref(),
        instance.selected_php_version.as_deref(),
    ) else {
        return Ok(false);
    };
    let user_ok = user
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && user.len() <= 32
        && user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    let version_ok = version.split_once('.').is_some_and(|(a, b)| {
        !a.is_empty()
            && !b.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
    });
    // Instance::effectiveRoot().
    let root = instance
        .root
        .as_deref()
        .or(instance.project_root.as_deref());
    let document_root = match root {
        Some(root) if production => Some(format!("{home}/current/{root}")),
        other => other.map(str::to_owned),
    };
    if !production
        || !user_ok
        || home != format!("/home/{user}")
        || !version_ok
        || !document_root.is_some_and(|d| d.starts_with(&format!("{home}/")))
    {
        return Ok(false);
    }
    Ok(instance.production_php_service.as_deref()
        == Some(format!("orbit-{user}-php{version}-fpm.service").as_str())
        && instance.production_php_pool.as_deref() == Some(format!("orbit-{user}").as_str())
        && instance.production_php_socket.as_deref()
            == Some(format!("/run/php/{user}.sock").as_str()))
}

/// NativeMetricsFirewallExpectationProvider::for(); None where it throws (forNode() then skips Metrics).
fn metrics(input: &CatalogInput) -> Desired<Option<Vec<DesiredRule>>> {
    let [metrics_node] = input.metrics_nodes.as_slice() else {
        return Ok(Some(Vec::new()));
    };
    let node = &input.node;
    let address = |n: &NodeRec| ipv4(n.wireguard_ip.as_deref()).map(str::to_owned);
    let mut rules = Vec::new();
    let selected = exporter_selected(input, metrics_node);
    if selected == Some(true) {
        let (Some(source), Some(destination)) = (address(metrics_node), address(node)) else {
            return Ok(None);
        };
        rules.push(metrics_rule(
            "orbit:metrics-node-exporter",
            &source,
            &destination,
            "9100",
        ));
        rules.push(metrics_rule(
            "orbit:metrics-cadvisor",
            &source,
            &destination,
            "9102",
        ));
    }
    // ServiceMetricsProjection::forNode().
    let selected = selected.unwrap_or(false);
    let serves = |role: &str| {
        input.roles.iter().any(|r| {
            r.role == role
                && match r.status.as_str() {
                    "active" | "provisioning" => true,
                    "failed" => r
                        .failed_step
                        .as_deref()
                        .is_some_and(|s| s.starts_with("converge:")),
                    _ => false,
                }
        })
    };
    let caddy = selected && serves("ingress");
    let fpm = selected && serves("app-prod");
    for instance in &input.instances {
        if !php_identity_valid(input, instance)? {
            return Ok(None);
        }
    }
    let hosts = if caddy { input.ingress_hosts } else { 0 };
    for (kind, port, enabled) in [
        ("caddy", "9103", caddy && hosts > 0),
        ("fpm", "9114", fpm && !input.instances.is_empty()),
    ] {
        if !enabled {
            continue;
        }
        for allow in [true, false] {
            let action = if allow { "allow" } else { "deny" };
            let source = if allow {
                match address(metrics_node) {
                    Some(a) => a,
                    None => return Ok(None),
                }
            } else {
                "any".to_owned()
            };
            let Some(destination) = address(node) else {
                return Ok(None);
            };
            let comment = format!("orbit:metrics-service-{kind}-{action}");
            rules.push(shape(
                &comment,
                action,
                "in",
                &source,
                &destination,
                port,
                "tcp",
                Some("orbit"),
                None,
                Some("v4"),
            ));
        }
    }
    if let [gateway] = input.gateways.as_slice()
        && node.id == metrics_node.id
    {
        let Some(upstream) = ipv4(gateway.wireguard_ip.as_deref()) else {
            return Ok(None);
        };
        let Some(publication) = address(metrics_node) else {
            return Ok(None);
        };
        rules.push(metrics_rule(
            "orbit:metrics-grafana-upstream",
            upstream,
            &publication,
            "3000",
        ));
        rules.push(shape(
            "orbit:metrics-grafana-isolation",
            "deny",
            "in",
            "any",
            &publication,
            "3000",
            "tcp",
            Some("orbit"),
            None,
            Some("v4"),
        ));
    }
    Ok(Some(rules))
}

/// ValidatedData::object() and string() over a decoded value.
fn object(value: Option<&Value>) -> Desired<&Map<String, Value>> {
    value
        .and_then(Value::as_object)
        .ok_or_else(|| DesiredError::Unhandled("Validated input must be an object.".into()))
}

fn string(value: Option<&Value>) -> Desired<String> {
    value
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| DesiredError::Unhandled("Validated input must be a string.".into()))
}

/// AiRouterTaskGuard::address(): Err is its `ai_router.node_invalid`.
fn ai_router_address(node: &NodeRec) -> Desired<&str> {
    ipv4(node.wireguard_ip.as_deref()).ok_or_else(|| DesiredError::Api {
        status: 422,
        code: "ai_router.node_invalid",
        message: format!("Node [{}] has no valid WireGuard IPv4 address.", node.name),
        details: json!({}),
    })
}

/// AiRouterTaskGuardFirewall::forNode().
fn ai_router_guard(input: &CatalogInput) -> Desired<Vec<DesiredRule>> {
    let Some(router) = &input.ai_router else {
        return Ok(Vec::new());
    };
    // AiRouterModelForwarder::present(): the latest succeeded run per target, kept while its Node is active with an address.
    let mut latest: Vec<(i64, String, String, String)> = Vec::new();
    for run in &input.forwarder_runs {
        let decoded: Value = serde_json::from_str(&run.input).unwrap_or(Value::Null);
        let intent = object(decoded.get("intent"))?;
        let forwarder = object(intent.get("forwarder"))?;
        if !latest.iter().any(|(id, ..)| *id == run.target_id) {
            latest.push((
                run.target_id,
                string(forwarder.get("state"))?,
                string(forwarder.get("bridge"))?,
                string(forwarder.get("address"))?,
            ));
        }
    }
    let mut present: Vec<(&NodeRec, String, String)> = latest
        .into_iter()
        .filter_map(|(id, state, bridge, address)| {
            let node = input.forwarder_nodes.iter().find(|n| n.id == id)?;
            (node.status == "active"
                && state == "present"
                && ipv4(node.wireguard_ip.as_deref()).is_some())
            .then_some((node, bridge, address))
        })
        .collect();
    present.sort_by_key(|(n, ..)| n.id);
    let node = &input.node;
    if router.id != node.id {
        return Ok(present
            .iter()
            .find(|(n, ..)| n.id == node.id)
            .map(|(_, bridge, address)| {
                vec![shape(
                    "orbit:ai-router-forwarder",
                    "allow",
                    "in",
                    "any",
                    address,
                    "8319",
                    "tcp",
                    Some(bridge),
                    None,
                    Some("v4"),
                )]
            })
            .unwrap_or_default());
    }
    // AiRouterTaskGuard::applied().
    let applied = match &input.guard_last {
        None => false,
        Some(text) => {
            let decoded: Value = serde_json::from_str(text).unwrap_or(Value::Null);
            object(decoded.get("intent"))?
                .get("state")
                .and_then(Value::as_str)
                == Some("present")
        }
    };
    if !applied {
        return Ok(Vec::new());
    }
    let address = ai_router_address(node)?;
    let allow = shape(
        "orbit:ai-router-task-guard",
        "allow",
        "in",
        "10.44.0.128/25",
        address,
        "8318",
        "tcp",
        Some("orbit"),
        None,
        Some("v4"),
    );
    let deny = shape(
        "orbit:ai-router-task-guard-deny",
        "deny",
        "in",
        "any",
        address,
        "8318",
        "tcp",
        Some("orbit"),
        None,
        Some("v4"),
    );
    let mut rules = Vec::new();
    for (forwarder, ..) in present.iter().rev() {
        let source = ai_router_address(forwarder)?;
        rules.push(shape(
            &format!("orbit:ai-router-task-guard-node-{}", forwarder.id),
            "allow",
            "in",
            source,
            address,
            "8318",
            "tcp",
            Some("orbit"),
            None,
            Some("v4"),
        ));
    }
    rules.push(allow);
    rules.push(deny);
    Ok(rules)
}

/// NodeFirewallDesiredRules::forNode() over its inputs.
pub(crate) fn catalog(input: &CatalogInput) -> Desired<Vec<DesiredRule>> {
    check_casts(&input.roles)?;
    let mut rows = instance_host_input(input)?;
    match baseline(input) {
        Ok(rules) => rows.extend(rules),
        Err(DesiredError::Api {
            code: "node.firewall_convergence_failed",
            ..
        }) => {}
        Err(other) => return Err(other),
    }
    let mut active: Vec<&RoleRec> = input
        .roles
        .iter()
        .filter(|r| r.status == "active")
        .collect();
    active.sort_by(|a, b| a.role.cmp(&b.role));
    for assignment in &active {
        match for_role(input, &assignment.role, assignment.cluster_id) {
            Ok(rules) => rows.extend(with_role(rules, Some(&assignment.role))),
            Err(DesiredError::Api {
                code: "node.firewall_convergence_failed",
                ..
            }) => {}
            Err(other) => return Err(other),
        }
    }
    // The seed listener of a CI Node (ProofSeeds::sender, NodeFirewallRuleCatalog::proofSeedListener).
    if active.iter().any(|r| r.role == "ci-runner")
        && let Some(sender) = input
            .proof_default
            .as_ref()
            .filter(|d| d.id != input.node.id)
        && offers_places(input)?
    {
        let destination = wireguard_ip(&input.node)?;
        let source = wireguard_ip(sender)?;
        let listener = |comment: &str, action: &str, source: &str| {
            shape(
                comment,
                action,
                "in",
                source,
                destination,
                "8444",
                "tcp",
                Some("orbit"),
                None,
                Some("v4"),
            )
        };
        rows.extend(with_role(
            vec![
                listener("orbit:proof-seed", "allow", source),
                listener("orbit:proof-seed-deny", "deny", "any"),
            ],
            Some("ci-runner"),
        ));
    }
    if let Some(rules) = metrics(input)? {
        rows.extend(with_role(rules, Some("metrics")));
    }
    rows.extend(ai_router_guard(input)?);
    Ok(rows)
}

/// The managed part of FirewallProtectedPorts::entries(): forNode(), then every role assignment's rules whatever its status
/// (ownedByRole: an ingress owns 80 and 443 whether or not its condition holds; wireguardIp() is not caught), as
/// `{port, source}` without `any` ports, a deny open to no source.
pub(crate) fn protected(input: &CatalogInput) -> Desired<Vec<ProtectedEntry>> {
    let mut shapes = catalog(input)?;
    for assignment in &input.roles {
        if assignment.role == "ingress" {
            shapes.extend(ingress_rules());
        } else {
            shapes.extend(for_role(input, &assignment.role, assignment.cluster_id)?);
        }
    }
    Ok(shapes
        .into_iter()
        .filter(|s| s.port != "any")
        .map(|s| ProtectedEntry {
            source: if s.action == "allow" {
                s.source
            } else {
                String::new()
            },
            port: s.port,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, wireguard: &str) -> NodeRec {
        NodeRec {
            id,
            name: format!("node-{id}"),
            status: "active".into(),
            platform: Some("linux".into()),
            public_ssh_host: Some(format!("node-{id}.test")),
            public_ssh_port: Some(22),
            wireguard_ip: Some(wireguard.into()),
            ..NodeRec::default()
        }
    }

    fn role(role: &str, status: &str) -> RoleRec {
        RoleRec {
            role: role.into(),
            status: status.into(),
            ..RoleRec::default()
        }
    }

    fn input(n: NodeRec, roles: Vec<RoleRec>) -> CatalogInput {
        CatalogInput {
            node: n,
            roles,
            ..CatalogInput::default()
        }
    }

    /// (comment, action, source, port, protocol, interface) of each rule.
    fn tuples(
        rules: &[DesiredRule],
    ) -> Vec<(String, String, String, String, String, Option<String>)> {
        rules
            .iter()
            .map(|r| {
                (
                    r.comment.clone(),
                    r.action.clone(),
                    r.source.clone(),
                    r.port.clone(),
                    r.protocol.clone(),
                    r.interface.clone(),
                )
            })
            .collect()
    }

    fn t(
        comment: &str,
        action: &str,
        source: &str,
        port: &str,
        protocol: &str,
        interface: Option<&str>,
    ) -> (String, String, String, String, String, Option<String>) {
        (
            comment.into(),
            action.into(),
            source.into(),
            port.into(),
            protocol.into(),
            interface.map(str::to_owned),
        )
    }

    fn names(rules: &[DesiredRule]) -> Vec<&str> {
        rules.iter().map(|r| r.name.as_str()).collect()
    }

    // RecordOnlyRoleHostWorkTest "leaves a managed Node that holds only the agent role out of the fleet rollout and peer DNS, and
    // keeps its public SSH recovery" and "restores public SSH when the last host role leaves, even while the agent role stays";
    // ListFirewallRulesActionTest "adds the orbit: rules with their role when asked" (orbit:wireguard-members).
    #[test]
    fn baseline_keeps_recovery_until_a_role_closes_it() {
        let rules = catalog(&input(node(2, "10.44.0.2"), vec![])).unwrap();
        assert_eq!(
            tuples(&rules),
            [
                t(
                    "orbit:public-ssh-recovery",
                    "allow",
                    "any",
                    "22",
                    "tcp",
                    None
                ),
                t(
                    "orbit:wireguard-members",
                    "allow",
                    "any",
                    "any",
                    "any",
                    Some("orbit")
                )
            ]
        );
        assert_eq!(rules[1].destination, "10.44.0.2");
        let closed = catalog(&input(
            node(2, "10.44.0.2"),
            vec![role("app-prod", "active")],
        ))
        .unwrap();
        assert_eq!(names(&closed), ["orbit:wireguard-members"]);
        let agent_only =
            catalog(&input(node(2, "10.44.0.2"), vec![role("agent", "active")])).unwrap();
        assert_eq!(
            names(&agent_only),
            ["orbit:public-ssh-recovery", "orbit:wireguard-members"]
        );
        // A Node without a WireGuard address has no baseline (NodeFirewallDesiredRules catches the exception).
        assert!(
            catalog(&input(
                NodeRec {
                    wireguard_ip: None,
                    ..node(2, "")
                },
                vec![]
            ))
            .unwrap()
            .is_empty()
        );
    }

    // NodeRoleFirewallInputTest "opens the machine bus port on the Gateway over WireGuard only once the Gateway holds the bus keys"
    // (NodeFirewallRuleCatalog::forRole(Gateway): 443, and 4222 with GatewayBus::enabled()).
    #[test]
    fn gateway_role_rules() {
        let mut i = input(node(1, "10.44.0.1"), vec![role("gateway", "active")]);
        assert_eq!(
            tuples(&catalog(&i).unwrap())[1..],
            [t(
                "orbit:gateway-https",
                "allow",
                "any",
                "443",
                "tcp",
                Some("orbit")
            )]
        );
        i.bus_enabled = true;
        let rules = catalog(&i).unwrap();
        assert_eq!(
            tuples(&rules)[1..],
            [
                t(
                    "orbit:gateway-https",
                    "allow",
                    "any",
                    "443",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:gateway-nats",
                    "allow",
                    "any",
                    "4222",
                    "tcp",
                    Some("orbit")
                )
            ]
        );
        assert_eq!(rules[1].role.as_deref(), Some("gateway"));
        assert_eq!(rules[1].family, None);
    }

    // InstanceHostIntentTest "lists the bridge's DHCP and egress proxy input rules, and no DNS, for an app-dev Node with a bridge" and
    // "makes a new app-dev Node with the instance_host opt-in and no runtime or bridge health a host, with its bridge and input rules";
    // ContainerDevPortsTest "admits 443 and the development listener in from the bridge, and never the raw range"; NestedFleetHostingTest
    // "gives the bridge DHCP and the proxy, and no own-site rules" (CI-only).
    #[test]
    fn instance_bridge_rules() {
        let mut i = input(
            NodeRec {
                instance_bridge: Some("10.253.1.0/24".into()),
                ..node(2, "10.44.0.2")
            },
            vec![role("app-dev", "active")],
        );
        i.has_instance_runtime = true;
        let rules = catalog(&i).unwrap();
        assert_eq!(
            tuples(&rules)[..4],
            [
                t(
                    "orbit:instances-dhcp",
                    "allow",
                    "any",
                    "67",
                    "udp",
                    Some("orbitinst0")
                ),
                t(
                    "orbit:instances-egress",
                    "allow",
                    "any",
                    "3128",
                    "tcp",
                    Some("orbitinst0")
                ),
                t(
                    "orbit:instances-own-site",
                    "allow",
                    "any",
                    "443",
                    "tcp",
                    Some("orbitinst0")
                ),
                t(
                    "orbit:instances-own-dev",
                    "allow",
                    "any",
                    "444",
                    "tcp",
                    Some("orbitinst0")
                ),
            ]
        );
        assert_eq!(
            (rules[0].source_port.as_str(), rules[1].destination.as_str()),
            ("68", "10.253.1.1")
        );
        // Without a container sign (runtime, instance_host, bridge health, fleet Node) the app-dev Node has no branch.
        i.has_instance_runtime = false;
        assert!(!names(&catalog(&i).unwrap()).contains(&"orbit:instances-dhcp"));
        i.node.settings = Some(r#"{"instance_host":true}"#.into());
        assert!(names(&catalog(&i).unwrap()).contains(&"orbit:instances-own-site"));
        let ci = CatalogInput {
            node: NodeRec {
                instance_bridge: Some("10.253.1.0/24".into()),
                settings: Some(r#"{"ci":{"places":2}}"#.into()),
                ..node(2, "10.44.0.2")
            },
            roles: vec![role("ci-runner", "active")],
            ..CatalogInput::default()
        };
        assert_eq!(
            names(&catalog(&ci).unwrap())[..2],
            ["orbit:instances-dhcp", "orbit:instances-egress"]
        );
        assert!(!names(&catalog(&ci).unwrap()).contains(&"orbit:instances-own-site"));
    }

    // InstanceHostIntentTest "sends fleet_node only for the Instance fleet Node, and leaves a real app-dev intent as it was under the
    // fleet marker" (ContainerNodes::fleetNode(), InstanceFleetGateway::holds()).
    #[test]
    fn fleet_marker_paths_and_fleet_node() {
        assert_eq!(fleet_marker_path(None), "/etc/orbit/instance-fleet");
        assert_eq!(
            fleet_marker_path(Some("true")),
            "/opt/orbit-gateway-environment/instance-fleet"
        );
        assert_eq!(
            fleet_marker_path(Some("false")),
            "/etc/orbit/instance-fleet"
        );
        let dir = std::env::temp_dir().join(format!("fw-desired-marker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("instance-fleet");
        std::fs::write(&marker, "").unwrap();
        let mut i = input(
            NodeRec {
                instance_bridge: Some("10.253.1.0/24".into()),
                public_ssh_host: Some("10.232.2.12".into()),
                ..node(2, "10.45.0.2")
            },
            vec![role("app-dev", "active")],
        );
        i.fleet_marker = marker.is_file();
        assert!(names(&catalog(&i).unwrap()).contains(&"orbit:instances-own-site"));
        std::fs::remove_dir_all(&dir).unwrap();
        i.fleet_marker = marker.is_file();
        assert!(!names(&catalog(&i).unwrap()).contains(&"orbit:instances-own-site"));
    }

    // NodeRoleFirewallInputTest "gives the vpn hub the peer forwarding rule as production's hand rule and changes nothing else in its
    // converge" and "forwards within the Gateway's own VPN subnet, as a nested fleet's hub has it"; NodeWireGuardHubInputTest "marks the
    // hub's WireGuard packets, and leaves the source rule to its own unit, outside orbit.conf" (orbit:vpn-lan-ssh).
    #[test]
    fn vpn_role_rules() {
        let mut i = input(
            NodeRec {
                lan_ip: Some("192.168.1.10".into()),
                ..node(1, "10.44.0.1")
            },
            vec![role("vpn", "active")],
        );
        let rules = catalog(&i).unwrap();
        assert_eq!(
            tuples(&rules)[1..],
            [
                t(
                    "orbit:vpn-lan-ssh",
                    "allow",
                    "192.168.1.0/24",
                    "22",
                    "tcp",
                    None
                ),
                t(
                    "orbit:vpn-peer-forwarding",
                    "allow",
                    "10.44.0.0/24",
                    "any",
                    "any",
                    Some("orbit")
                )
            ]
        );
        assert_eq!(
            (
                rules[1].destination.as_str(),
                rules[2].out_interface.as_deref(),
                rules[2].direction.as_str()
            ),
            ("192.168.1.10", Some("orbit"), "fwd")
        );
        i.vpn_subnet = Some("10.50.0.0/16".into());
        i.node.lan_ip = None;
        assert_eq!(
            tuples(&catalog(&i).unwrap())[1..],
            [t(
                "orbit:vpn-peer-forwarding",
                "allow",
                "10.50.0.0/16",
                "any",
                "any",
                Some("orbit")
            )]
        );
    }

    // StaleRouterRoleRemovalTest "withdraws the Router sites, certificates and LAN rules on that Node only"; shapes from
    // NodeFirewallRuleCatalog::routerLanIngressRule() and RouterLanIngressPolicy::eligibleSources().
    #[test]
    fn router_role_rules() {
        let router = NodeRec {
            lan_ip: Some("192.168.1.1".into()),
            wireguard_public_key: Some("key".into()),
            cluster_id: Some(7),
            ..node(1, "10.44.0.1")
        };
        let member = NodeRec {
            lan_ip: Some("192.168.1.20".into()),
            wireguard_public_key: Some("k2".into()),
            cluster_id: Some(7),
            ..node(3, "10.44.0.3")
        };
        let keyless = NodeRec {
            wireguard_public_key: None,
            ..member.clone()
        };
        let mut i = input(router, vec![role("router", "active")]);
        i.own_cluster_state = Some("active".into());
        i.cluster_members = vec![member, NodeRec { id: 4, ..keyless }];
        let rules = catalog(&i).unwrap();
        assert_eq!(
            tuples(&rules)[1..],
            [
                t(
                    "orbit:router-lan-https:3",
                    "allow",
                    "192.168.1.20",
                    "443",
                    "tcp",
                    None
                ),
                t(
                    "orbit:router-lan-dns-udp:3",
                    "allow",
                    "192.168.1.20",
                    "53",
                    "udp",
                    None
                ),
                t(
                    "orbit:router-lan-dns-tcp:3",
                    "allow",
                    "192.168.1.20",
                    "53",
                    "tcp",
                    None
                ),
            ]
        );
        i.own_cluster_state = Some("inactive".into());
        assert_eq!(catalog(&i).unwrap().len(), 1);
    }

    fn ingress_input(step: &str) -> CatalogInput {
        let mut i = input(
            node(5, "10.44.0.5"),
            vec![RoleRec {
                cluster_id: Some(7),
                ..role("ingress", "active")
            }],
        );
        i.ingress_cluster = Some(ClusterView {
            state: Some("active".into()),
            roles: vec![
                ClusterRole {
                    role: "router".into(),
                    status: "active".into(),
                    node_status: "active".into(),
                    ..ClusterRole::default()
                },
                ClusterRole {
                    role: "ingress".into(),
                    status: "active".into(),
                    node_status: "active".into(),
                    ..ClusterRole::default()
                },
            ],
            routes: vec![RouteRec {
                publication: "public".into(),
                status: "active".into(),
                replacement_step: Some(step.into()),
                cluster_id: Some(7),
                ..RouteRec::default()
            }],
        });
        i
    }

    // No PHP test owns this branch: shapes from NodeFirewallRuleCatalog::ingressPublicHttp()/ingressRules() and
    // PublicRouteEligibility::clusterHasActivePublicRoute(); StoreFirewallRuleActionTest "keeps refusing a deny on a protected port"
    // for the protected entries.
    #[test]
    fn ingress_role_rules() {
        assert_eq!(
            tuples(&catalog(&ingress_input("public-activated")).unwrap())[1..],
            [
                t("orbit:ingress-http", "allow", "any", "80", "tcp", None),
                t("orbit:ingress-https", "allow", "any", "443", "tcp", None),
            ]
        );
        assert_eq!(
            catalog(&ingress_input("public-edge-verified"))
                .unwrap()
                .len(),
            1
        );
        // FirewallProtectedPorts: an ingress owns 80 and 443 whatever its condition.
        let ports: Vec<String> = protected(&ingress_input("reserved"))
            .unwrap()
            .into_iter()
            .map(|e| e.port)
            .collect();
        assert_eq!(ports, ["80", "443"]);
    }

    // No PHP test owns this branch: shapes from NodeFirewallRuleCatalog::forRole(Analytics) and analyticsLocalStorage().
    #[test]
    fn analytics_role_rules() {
        let mut i = input(node(6, "10.44.0.6"), vec![role("analytics", "active")]);
        i.analytics_postgres = Some("11".into());
        i.analytics_clickhouse = Some("12".into());
        i.processes = vec![
            ProcessRec {
                id: 11,
                owner_type: "App\\Models\\Node".into(),
                owner_id: 6,
                runtime_config: r#"{"ports":["127.0.0.1:15432:5432"]}"#.into(),
            },
            ProcessRec {
                id: 12,
                owner_type: "App\\Models\\Node".into(),
                owner_id: 9,
                runtime_config: r#"{"ports":["18123:8123"]}"#.into(),
            },
        ];
        let rules = catalog(&i).unwrap();
        assert_eq!(
            tuples(&rules)[1..],
            [
                t(
                    "orbit:analytics-https",
                    "allow",
                    "any",
                    "443",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:analytics-postgres-local",
                    "allow",
                    "any",
                    "15432",
                    "tcp",
                    Some("docker0")
                )
            ]
        );
        assert_eq!(rules[2].destination, "10.44.0.6");
        // Without a WireGuard address the role is skipped, not an error.
        i.node.wireguard_ip = None;
        assert!(catalog(&i).unwrap().is_empty());
    }

    // NestedFleetHostingTest "admits the seed port from the default's Node alone, in front of the WireGuard member trust, and removes
    // both rules on a Node without places" and "renders a CI Node's firewall with the seed allow, then the seed deny, both before the
    // WireGuard member trust"; NodeRoleFirewallInputTest "keeps a normal Node's managed firewall rules as main had them".
    #[test]
    fn ci_runner_rules_and_seed_listener() {
        let mut i = input(
            NodeRec {
                settings: Some(r#"{"ci":{"places":1}}"#.into()),
                ..node(8, "10.44.0.8")
            },
            vec![role("ci-runner", "active")],
        );
        assert_eq!(
            tuples(&catalog(&i).unwrap())[1..],
            [t(
                "orbit-ci-runners",
                "allow",
                "any",
                "any",
                "any",
                Some("orbitci0")
            )]
        );
        i.proof_default = Some(node(2, "10.44.0.2"));
        let rules = catalog(&i).unwrap();
        assert_eq!(
            tuples(&rules)[2..],
            [
                t(
                    "orbit:proof-seed",
                    "allow",
                    "10.44.0.2",
                    "8444",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:proof-seed-deny",
                    "deny",
                    "any",
                    "8444",
                    "tcp",
                    Some("orbit")
                )
            ]
        );
        assert_eq!(rules[2].role.as_deref(), Some("ci-runner"));
        // The default's own Node has no listener.
        i.proof_default = Some(node(8, "10.44.0.8"));
        assert_eq!(catalog(&i).unwrap().len(), 2);
    }

    fn metrics_input(n: NodeRec, metrics_node: NodeRec) -> CatalogInput {
        let mut i = input(
            NodeRec {
                ssh_host_fingerprint: Some("SHA256:x".into()),
                ..n
            },
            vec![role("app-prod", "active")],
        );
        i.metrics_nodes = vec![metrics_node];
        i
    }

    // MetricsFleetCaptureTest "captures canonical exporter and service firewall commands without changing current tuples";
    // NodeRoleFirewallInputTest "captures Grafana isolation before its Gateway allow so insertion gives the allow priority".
    #[test]
    fn metrics_rules() {
        let metrics_node = NodeRec {
            ssh_host_fingerprint: Some("f".into()),
            ..node(9, "10.44.0.9")
        };
        let i = metrics_input(node(2, "10.44.0.2"), metrics_node.clone());
        let rules = catalog(&i).unwrap();
        assert_eq!(
            tuples(&rules)[1..],
            [
                t(
                    "orbit:metrics-node-exporter",
                    "allow",
                    "10.44.0.9",
                    "9100",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:metrics-cadvisor",
                    "allow",
                    "10.44.0.9",
                    "9102",
                    "tcp",
                    Some("orbit")
                )
            ]
        );
        assert_eq!(rules[1].role.as_deref(), Some("metrics"));
        // Two metrics roles: no Metrics rules.
        let mut two = i.clone();
        two.metrics_nodes.push(node(10, "10.44.0.10"));
        assert_eq!(catalog(&two).unwrap().len(), 1);
        // The Metrics Node itself also gets the Grafana upstream from the one Gateway and its isolation deny.
        let mut own = metrics_input(metrics_node.clone(), metrics_node);
        own.gateways = vec![node(1, "10.44.0.1")];
        assert_eq!(
            tuples(&catalog(&own).unwrap())[3..],
            [
                t(
                    "orbit:metrics-grafana-upstream",
                    "allow",
                    "10.44.0.1",
                    "3000",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:metrics-grafana-isolation",
                    "deny",
                    "any",
                    "3000",
                    "tcp",
                    Some("orbit")
                ),
            ]
        );
        // Service metrics: FPM scraper and isolation on an app-prod Node with a valid production Instance.
        let mut fpm = i.clone();
        fpm.instances = vec![InstanceRec {
            production_user: Some("shop".into()),
            production_home: Some("/home/shop".into()),
            selected_php_version: Some("8.4".into()),
            production_php_service: Some("orbit-shop-php8.4-fpm.service".into()),
            production_php_pool: Some("orbit-shop".into()),
            production_php_socket: Some("/run/php/shop.sock".into()),
            root: Some("public".into()),
            project_root: None,
        }];
        assert_eq!(
            tuples(&catalog(&fpm).unwrap())[3..],
            [
                t(
                    "orbit:metrics-service-fpm-allow",
                    "allow",
                    "10.44.0.9",
                    "9114",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:metrics-service-fpm-deny",
                    "deny",
                    "any",
                    "9114",
                    "tcp",
                    Some("orbit")
                ),
            ]
        );
        // An invalid runtime identity throws ResourceOperationException: Metrics is skipped whole.
        fpm.instances[0].production_php_pool = Some("other".into());
        assert_eq!(catalog(&fpm).unwrap().len(), 1);
        // A Metrics Node without a WireGuard address: skipped, not an error.
        let mut bad = i;
        bad.metrics_nodes[0].wireguard_ip = Some("not-an-ip".into());
        assert_eq!(catalog(&bad).unwrap().len(), 1);
    }

    fn run(target: i64, state: &str) -> RunRec {
        RunRec { target_id: target, input: json!({"intent": {"state": "present", "forwarder": {"state": state, "bridge": "docker0", "address": "172.17.0.1"}}}).to_string() }
    }

    // AiRouterTaskGuardTest "lists the UFW pair in the desired firewall of the router Node only, once a run applied the guard and until
    // one removes it"; AiRouterModelForwarderTest "keeps a forwarder Node in every later guard run and firewall until a run removes it"
    // and "admits the Node at the guard and records a forwarder with no key, as one run on the guard lock" (orbit:ai-router-forwarder).
    #[test]
    fn ai_router_contribution() {
        let router = node(1, "10.44.0.1");
        let mut i = input(router.clone(), vec![]);
        i.ai_router = Some(router);
        i.forwarder_runs = vec![run(3, "present"), run(2, "present"), run(3, "absent")];
        i.forwarder_nodes = vec![node(2, "10.44.0.2"), node(3, "10.44.0.3")];
        i.guard_last = Some(json!({"intent": {"state": "present"}}).to_string());
        let rules = catalog(&i).unwrap();
        assert_eq!(
            tuples(&rules)[2..],
            [
                t(
                    "orbit:ai-router-task-guard-node-3",
                    "allow",
                    "10.44.0.3",
                    "8318",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:ai-router-task-guard-node-2",
                    "allow",
                    "10.44.0.2",
                    "8318",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:ai-router-task-guard",
                    "allow",
                    "10.44.0.128/25",
                    "8318",
                    "tcp",
                    Some("orbit")
                ),
                t(
                    "orbit:ai-router-task-guard-deny",
                    "deny",
                    "any",
                    "8318",
                    "tcp",
                    Some("orbit")
                ),
            ]
        );
        assert_eq!(rules[2].role, None);
        let mut forwarder = i.clone();
        forwarder.node = node(2, "10.44.0.2");
        forwarder.guard_last = None;
        assert_eq!(
            tuples(&catalog(&forwarder).unwrap())[2..],
            [t(
                "orbit:ai-router-forwarder",
                "allow",
                "any",
                "8319",
                "tcp",
                Some("docker0")
            )]
        );
        i.guard_last = Some(json!({"intent": {"state": "absent"}}).to_string());
        assert_eq!(catalog(&i).unwrap().len(), 2);
        // A router without a valid WireGuard address: PHP's ai_router.node_invalid, which forNode() does not catch.
        i.guard_last = Some(json!({"intent": {"state": "present"}}).to_string());
        i.node.wireguard_ip = Some("bad".into());
        assert!(matches!(
            catalog(&i),
            Err(DesiredError::Api {
                code: "ai_router.node_invalid",
                status: 422,
                ..
            })
        ));
    }

    // StoreFirewallRuleActionTest "keeps refusing a deny on a protected port" (FirewallProtectedPorts::entries(): the managed shapes,
    // then each assignment's owned rules; a deny protects for no source).
    #[test]
    fn protected_entries_from_the_catalog() {
        let i = input(
            node(1, "10.44.0.1"),
            vec![role("gateway", "active"), role("ingress", "removing")],
        );
        let entries = protected(&i).unwrap();
        let pairs: Vec<(&str, &str)> = entries
            .iter()
            .map(|e| (e.port.as_str(), e.source.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("443", "any"),
                ("443", "any"),
                ("80", "any"),
                ("443", "any")
            ]
        );
        let deny = metrics_input(
            node(9, "10.44.0.9"),
            NodeRec {
                ssh_host_fingerprint: Some("f".into()),
                ..node(9, "10.44.0.9")
            },
        );
        let mut deny = deny;
        deny.gateways = vec![node(1, "10.44.0.1")];
        assert!(protected(&deny).unwrap().contains(&ProtectedEntry {
            port: "3000".into(),
            source: String::new()
        }));
        // ownedByRole() does not catch wireguardIp(): an analytics assignment on a Node without an address fails the guard.
        let analytics = input(
            NodeRec {
                wireguard_ip: None,
                ..node(6, "")
            },
            vec![role("analytics", "removing")],
        );
        assert!(matches!(
            protected(&analytics),
            Err(DesiredError::Api {
                code: "node.firewall_convergence_failed",
                status: 502,
                ..
            })
        ));
    }

    #[test]
    fn unknown_role_is_php_500() {
        assert!(matches!(
            catalog(&input(
                node(1, "10.44.0.1"),
                vec![role("mystery", "active")]
            )),
            Err(DesiredError::Unhandled(_))
        ));
        assert!(matches!(
            catalog(&input(node(1, "10.44.0.1"), vec![role("vpn", "active")]).clone())
                .map(|r| r.len()),
            Ok(2)
        ));
        let mut bad = input(node(1, "10.44.0.1"), vec![role("vpn", "active")]);
        bad.vpn_subnet = Some("10.44.0.1/24".into());
        assert!(matches!(catalog(&bad), Err(DesiredError::Unhandled(_))));
    }
}
