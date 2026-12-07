use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    path::PathBuf,
};

use laravel::db::AnyTransaction;
use orbit_executor_core::action::Action;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    engine::{self, OpRow, StepRow},
    route_engine::{self, CADDY_LOCK, CADDYFILE, Outputs, Step, invalid},
    route_publication::{
        self,
        caddy::ActivationOrigin,
        catalog::{Config, StoredCatalog},
        contributions::Contributions,
        dns,
    },
};

use super::{
    binding,
    dns_readback::{self, DnsRecord, RESOLVER_UNAVAILABLE, ResolverUnavailable},
};

pub(crate) const RECORDS: &str = "/etc/dnsmasq.d/orbit-records.conf";
const CATALOG: &str = "/var/lib/orbit/private-dns/catalog.json";
const CERTIFICATES: &str = "/etc/caddy/orbit-certificates";
const CHANGED: &str = "analytics.tracking_changed";
const CONFLICT: &str = "owned_revision_conflict";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, laravel::db::FromRow)]
pub(super) struct Tracking {
    id: i64,
    domain: String,
    node_id: Option<i64>,
    cluster_id: Option<i64>,
    publication: String,
    sites_published: bool,
    status: String,
    replacement_step: Option<String>,
    transition_node_id: Option<i64>,
    transition_cluster_id: Option<i64>,
    transition_dns_moved_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, laravel::db::FromRow)]
struct Assignment {
    id: i64,
    node_id: i64,
    cluster_id: i64,
    role: String,
    status: String,
    failed_step: Option<String>,
    error_code: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, laravel::db::FromRow)]
struct Node {
    id: i64,
    user: String,
    status: String,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Inventory {
    pub(super) routes: Vec<Tracking>,
    assignments: Vec<Assignment>,
    nodes: Vec<Node>,
    pub(super) caddy: BTreeSet<i64>,
    pub(super) leaves: BTreeMap<i64, BTreeSet<i64>>,
    pub(super) vpn: BTreeSet<i64>,
}

impl Inventory {
    pub(super) fn participants(&self) -> impl Iterator<Item = i64> + '_ {
        self.caddy.union(&self.vpn).copied()
    }
}

pub(super) async fn inventory(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
) -> laravel::Result<Option<Inventory>> {
    let routes = tx
        .query(
            "select r.id,r.domain,r.node_id,r.cluster_id,r.publication,r.sites_published,r.status,
           r.replacement_step,r.transition_node_id,r.transition_cluster_id,r.transition_dns_moved_at
        from routes r join route_analytics_trackings t on t.route_id=r.id
        where t.instance_id=? and r.kind='analytics_tracking' order by r.id",
        )
        .bind(instance)
        .select_as::<Tracking>()
        .await?;
    let mut result = Inventory {
        routes,
        assignments: Vec::new(),
        nodes: Vec::new(),
        caddy: BTreeSet::new(),
        leaves: BTreeMap::new(),
        vpn: BTreeSet::new(),
    };
    if result.routes.is_empty() {
        return Ok(Some(result));
    }
    let roles = tx
        .query(
            "select id,node_id,cluster_id,role,status,failed_step,error_code from node_roles
        where cluster_id is not null and role in ('router','ingress') order by id",
        )
        .select_as::<Assignment>()
        .await?;
    let mut clusters = BTreeSet::new();
    for route in &result.routes {
        if !route_engine::valid_domain(&route.domain) {
            return Ok(None);
        }
        for (placement, (explicit, cluster)) in [
            (route.node_id, route.cluster_id),
            (route.transition_node_id, route.transition_cluster_id),
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(cluster) = cluster {
                clusters.insert(cluster);
                let mut has_router = false;
                let mut has_ingress = false;
                for role in roles.iter().filter(|role| role.cluster_id == cluster) {
                    if role.role == "router"
                        && matches!(
                            role.status.as_str(),
                            "active" | "provisioning" | "failed" | "removing"
                        )
                    {
                        has_router |= role.status == "active";
                        result.caddy.insert(role.node_id);
                        result
                            .leaves
                            .entry(role.node_id)
                            .or_default()
                            .insert(route.id);
                    }
                    if role.role == "ingress"
                        && (route.publication == "public" || placement == 1)
                        && matches!(
                            role.status.as_str(),
                            "active" | "provisioning" | "failed" | "removing"
                        )
                    {
                        has_ingress |= role.status == "active";
                        result.caddy.insert(role.node_id);
                    }
                }
                if !has_router || (route.publication == "public" && !has_ingress) {
                    return Ok(None);
                }
            } else if let Some(node) = explicit {
                result.caddy.insert(node);
                result.leaves.entry(node).or_default().insert(route.id);
            }
        }
        if route.node_id.is_none() && route.cluster_id.is_none() {
            return Ok(None);
        }
    }
    result.assignments = roles
        .into_iter()
        .filter(|role| clusters.contains(&role.cluster_id))
        .collect();
    #[derive(laravel::db::FromRow)]
    struct Vpn {
        node_id: i64,
    }
    result.vpn = tx
        .query(
            "select r.node_id from node_roles r join nodes n on n.id=r.node_id
        where r.role='vpn' and r.status='active' and n.status='active' order by r.id",
        )
        .select_as::<Vpn>()
        .await?
        .into_iter()
        .map(|role| role.node_id)
        .collect();
    let nodes = tx
        .query("select id,user,status,wireguard_ip,lan_ip from nodes order by id")
        .select_as::<Node>()
        .await?;
    let participants: BTreeSet<_> = result.participants().collect();
    result.nodes = nodes
        .into_iter()
        .filter(|node| participants.contains(&node.id))
        .collect();
    if result.nodes.len() != participants.len()
        || result.nodes.iter().any(|node| node.status != "active")
    {
        return Ok(None);
    }
    Ok(Some(result))
}

pub(super) struct PublicationContributions {
    caddy: BTreeMap<i64, Contributions>,
    dns: Vec<dns::Hostname>,
    root: String,
}

pub(super) async fn contributions(
    inventory: &Inventory,
) -> laravel::Result<PublicationContributions> {
    let (caddy, dns, root) = tokio::try_join!(
        async {
            futures_util::future::try_join_all(
                inventory.caddy.iter().copied().map(|node| async move {
                    Ok::<_, laravel::Error>((node, Contributions::read(node).await?))
                }),
            )
            .await
            .map(|pairs| pairs.into_iter().collect())
        },
        async {
            if inventory.vpn.is_empty() {
                Ok(Vec::new())
            } else {
                dns::read_contributions().await
            }
        },
        async {
            if inventory.leaves.is_empty() {
                Ok(String::new())
            } else {
                route_publication::read_root_certificate(&home().join("ca/root.pem")).await
            }
        },
    )?;
    Ok(PublicationContributions { caddy, dns, root })
}

fn home() -> PathBuf {
    PathBuf::from(crate::var("ORBIT_HOME", "/var/lib/orbit"))
}

#[derive(Deserialize, Serialize)]
pub(super) struct Plan {
    #[serde(default)]
    operation: i64,
    instance: i64,
    owner: i64,
    pub(super) inventory: Inventory,
    binding: Option<String>,
    pub(super) site: Option<Value>,
    caddy: BTreeMap<i64, Vec<Artifact>>,
    dns: BTreeMap<i64, Vec<Artifact>>,
    dns_checks: Vec<DnsRecord>,
    root: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Artifact {
    path: String,
    desired: String,
    accepted: BTreeSet<String>,
}

impl Artifact {
    fn new(path: &str, before: &str, desired: String) -> Self {
        Self {
            path: path.into(),
            accepted: BTreeSet::from([digest(before), digest(&desired)]),
            desired,
        }
    }

    fn dns_catalog(before: &str, desired: String) -> laravel::Result<Self> {
        let mut artifact = Self::new(CATALOG, before, desired);
        let catalog: Value = serde_json::from_str(before)?;
        // Swamp publication also writes empty maps as objects.
        let mut canonical = catalog.clone();
        crate::route_destroy::canonical_catalog(&mut canonical);
        for mut variant in [catalog, canonical] {
            variant.sort_all_objects();
            artifact.accepted.insert(digest(&format!("{variant}\n")));
        }
        Ok(artifact)
    }
}

fn digest(content: &str) -> String {
    hex::encode(Sha256::digest(content))
}

pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    owner: i64,
    inventory: Inventory,
    binding: Option<String>,
    site: Option<Value>,
    contributions: PublicationContributions,
) -> laravel::Result<Plan> {
    let mut plan = Plan {
        operation: 0,
        instance,
        owner,
        inventory,
        binding,
        site,
        caddy: BTreeMap::new(),
        dns: BTreeMap::new(),
        dns_checks: Vec::new(),
        root: contributions.root,
    };
    let domains: BTreeSet<_> = plan
        .inventory
        .routes
        .iter()
        .map(|route| route.domain.as_str())
        .collect();
    let ids: BTreeSet<_> = plan.inventory.routes.iter().map(|route| route.id).collect();
    let checkout = crate::var("ORBIT_GATEWAY_CHECKOUT", "/home/orbit/orbit/apps/gateway");
    let web = crate::var("ORBIT_GATEWAY_WEB", "/home/orbit/web");
    let home = home();
    let config = Config {
        gateway_checkout: &checkout,
        gateway_web: &web,
        gateway_home: &home,
        gateway_release_node: None,
        websocket_port: crate::var("ORBIT_WEBSOCKET_PORT", "8081")
            .parse()
            .unwrap_or(8081),
        activation: Some(ActivationOrigin {
            origin: "https://gateway.orbit",
            host: "gateway.orbit",
        }),
    };
    for (node, contributions) in contributions.caddy {
        let catalog =
            StoredCatalog::capture_with_contributions(tx, node, config, contributions).await?;
        let before = catalog.render_stored()?;
        let retained: Vec<_> = catalog
            .routes()
            .iter()
            .filter(|site| !domains.contains(site.domain.as_str()))
            .cloned()
            .collect();
        let after = catalog.render(&retained, &catalog.certificates)?;
        let content = route_engine::text(&after, "content")?;
        if plan
            .inventory
            .routes
            .iter()
            .any(|route| references(content, route))
        {
            return Err(invalid(CONFLICT));
        }
        plan.caddy.insert(
            node,
            vec![Artifact::new(
                CADDYFILE,
                route_engine::text(&before, "content")?,
                content.into(),
            )],
        );
    }
    if !plan.inventory.vpn.is_empty() {
        let sites =
            crate::families::instance::alias_intents::route::capture_fleet_sites(tx).await?;
        let sites: Vec<_> = sites
            .iter()
            .map(|site| {
                let projected = dns::Site::from(site);
                dns::Site {
                    proxy: projected.proxy || site.analytics_upstream.is_some(),
                    ..projected
                }
            })
            .collect();
        let kept: Vec<_> = sites
            .iter()
            .filter(|site| !domains.contains(site.domain))
            .cloned()
            .collect();
        let before = dns::capture(tx, &sites, &contributions.dns).await?;
        let after = dns::capture_excluding(tx, &kept, &contributions.dns, &domains).await?;
        let after_catalog: Value = serde_json::from_str(&after.catalog)?;
        let suffixes = after_catalog["suffixes"].as_object();
        plan.dns_checks = before
            .records
            .lines()
            .filter_map(|line| {
                let (host, address) = line.strip_prefix("host-record=")?.split_once(',')?;
                let in_tld = suffixes.is_some_and(|suffixes| {
                    suffixes.keys().any(|suffix| {
                        host == suffix
                            || host
                                .strip_suffix(suffix)
                                .is_some_and(|prefix| prefix.ends_with('.'))
                    })
                });
                if !domains.contains(host) || in_tld || !after_catalog["records"][host].is_null() {
                    return None;
                }
                Some(DnsRecord {
                    host: host.into(),
                    address: address.parse().ok()?,
                })
            })
            .collect();
        let catalog = Artifact::dns_catalog(&before.catalog, after.catalog)?;
        for &node in &plan.inventory.vpn {
            plan.dns.insert(
                node,
                vec![
                    Artifact::new(RECORDS, &before.records, after.records.clone()),
                    catalog.clone(),
                ],
            );
        }
    }
    add_historical_digests(tx, &mut plan, &ids).await?;
    Ok(plan)
}

fn references(content: &str, route: &Tracking) -> bool {
    crate::route_destroy::serves(content, &route.domain)
        || content.contains(&format!("/route-{}-router/", route.id))
}

#[derive(laravel::db::FromRow)]
struct Past {
    id: i64,
    input: String,
    state: String,
}

async fn add_historical_digests(
    tx: &mut AnyTransaction<'_>,
    plan: &mut Plan,
    ids: &BTreeSet<i64>,
) -> laravel::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let past = tx.query("select id,input,state from operations where target_type='instance' and target_id=?
        and kind in ('analytics.enable','analytics.disable') and status in ('failed','cancelled','interrupted') order by id")
        .bind(plan.instance).select_as::<Past>().await?;
    for op in past {
        let input: Value = serde_json::from_str(&op.input)?;
        let state: Value = serde_json::from_str(&op.state)?;
        let Some(routes) = input["tracking"]["snapshot"]
            .as_array()
            .or_else(|| input["tracking_snapshot"].as_array())
        else {
            continue;
        };
        if routes.is_empty()
            || !routes
                .iter()
                .all(|route| route["id"].as_i64().is_some_and(|id| ids.contains(&id)))
        {
            continue;
        }
        let artifacts = plan.caddy.iter_mut().chain(plan.dns.iter_mut());
        for (node, files) in artifacts {
            let node_key = node.to_string();
            for file in files {
                if let Some(hash) =
                    state["engine"]["publication_digests"][&node_key][&file.path].as_str()
                {
                    file.accepted.insert(hash.to_owned());
                }
            }
        }
        // Native historical inputs captured actual whole Node files. Their bytes become a preimage only on an exact match.
        for native in ["native_enable", "native_disable"] {
            for entries in [
                &input[native]["retire"]["caddy"],
                &input[native]["dns"],
                &input["analytics_publication"]["caddy"],
            ] {
                for entry in entries.as_array().into_iter().flatten() {
                    let Some(node) = entry["node_id"].as_i64() else {
                        continue;
                    };
                    for (map, path, key) in [
                        (&mut plan.caddy, CADDYFILE, "content"),
                        (&mut plan.dns, RECORDS, "records"),
                    ] {
                        if let Some(content) = entry[key].as_str()
                            && let Some(file) = map
                                .get_mut(&node)
                                .and_then(|files| files.iter_mut().find(|file| file.path == path))
                        {
                            file.accepted.insert(digest(content));
                        }
                    }
                    if let Some(content) = entry["catalog"].as_str()
                        && let Some(file) = plan
                            .dns
                            .get_mut(&node)
                            .and_then(|files| files.iter_mut().find(|file| file.path == CATALOG))
                    {
                        file.accepted.insert(digest(content));
                    }
                }
            }
        }
        tracing::debug!(
            operation = op.id,
            "Considered past Analytics publication evidence"
        );
    }
    Ok(())
}

pub(super) fn graph(plan: &Plan) -> Vec<Step> {
    let entries = [("dns", &plan.dns), ("caddy", &plan.caddy)];
    let mut steps = Vec::new();
    let mut reads = Vec::new();
    for (family, nodes) in entries {
        for (&node, files) in nodes {
            for index in 0..files.len() {
                let name = format!("{family}-{node}-read-{index}");
                steps.push(Step::host(
                    &name,
                    node,
                    Action::FileRead,
                    vec![],
                    40_000,
                    10_000,
                ));
                reads.push(name);
            }
        }
    }
    steps.push(Step::local(
        "guard",
        "analytics.verify_preimages",
        reads,
        40_000,
    ));
    let mut previous = vec!["guard".to_owned()];
    for (family, nodes) in entries {
        for (&node, files) in nodes {
            let name = format!("{family}-{node}-apply");
            steps.push(Step::host(
                &name,
                node,
                Action::ConfigApply,
                previous,
                300_000,
                15_000,
            ));
            previous = vec![name];
            for index in 0..files.len() {
                let name = format!("{family}-{node}-check-{index}");
                steps.push(Step::host(
                    &name,
                    node,
                    Action::FileRead,
                    previous,
                    40_000,
                    10_000,
                ));
                previous = vec![name];
            }
            if family == "dns" && !plan.dns_checks.is_empty() {
                let name = format!("dns-{node}-live");
                steps.push(Step::local(&name, "analytics.verify_dns", previous, 40_000));
                previous = vec![name];
            }
            if family == "caddy" {
                let name = format!("caddy-{node}-live");
                steps.push(Step::host(
                    &name,
                    node,
                    Action::HttpProbe,
                    previous,
                    40_000,
                    10_000,
                ));
                previous = vec![name];
            }
        }
    }
    for (&node, routes) in &plan.inventory.leaves {
        for route in routes {
            let name = format!("leaf-{node}-{route}");
            steps.push(Step::host(
                &name,
                node,
                Action::TlsLeafRetire,
                previous,
                120_000,
                10_000,
            ));
            previous = vec![name];
        }
    }
    steps
}

pub(crate) async fn current(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    plan: &Value,
) -> laravel::Result<bool> {
    let plan: Plan = serde_json::from_value(plan.clone())?;
    if plan.operation != row.id
        || row.lock_key.as_deref() != Some(&format!("instance_analytics:{}", plan.instance))
    {
        return Ok(false);
    }
    for node in plan.inventory.participants() {
        let hold = tx.query("select operation_id from route_publication_holds where node_id=? and operation_id=? and lease_until is null")
            .bind(node).bind(row.id).scalar::<i64>().await?;
        if hold.is_none() {
            return Ok(false);
        }
    }
    unchanged(tx, &plan).await
}

async fn unchanged(tx: &mut AnyTransaction<'_>, plan: &Plan) -> laravel::Result<bool> {
    Ok(
        super::owning_node(tx, plan.instance).await? == Some(plan.owner)
            && inventory(tx, plan.instance).await?.as_ref() == Some(&plan.inventory)
            && binding(tx, plan.instance).await? == plan.binding,
    )
}

pub(super) async fn project(
    tx: &mut AnyTransaction<'_>,
    plan: &Plan,
) -> laravel::Result<Option<Value>> {
    if !unchanged(tx, plan).await? {
        return Ok(None);
    }
    for route in &plan.inventory.routes {
        tx.query("delete from routes where id=? and kind='analytics_tracking'
            and exists(select 1 from route_analytics_trackings t where t.route_id=routes.id and t.instance_id=?)")
            .bind(route.id).bind(plan.instance).statement().await?;
    }
    tx.query(
        "delete from settings where scope_type='gateway' and scope_id=0 and key=? and value=?",
    )
    .bind(format!("analytics.site.{}", plan.instance))
    .bind(plan.binding.as_deref())
    .statement()
    .await?;
    let site = plan.site.as_ref().unwrap_or(&Value::Null);
    Ok(Some(
        json!({"ready":true,"enabled":false,"detached":true,"domain":site["domain"],"timezone":site["timezone"]}),
    ))
}

pub(crate) async fn project_success(
    tx: &mut AnyTransaction<'_>,
    plan: &Value,
) -> laravel::Result<Option<Value>> {
    project(tx, &serde_json::from_value(plan.clone())?).await
}

fn observed(outputs: &Outputs, name: &str) -> laravel::Result<String> {
    let file = route_engine::observation(outputs, name)?;
    if file["state"] != "present" || file["type"] != "file" {
        return Err(invalid(CONFLICT));
    }
    Ok(route_engine::text(&file, "sha256")?.to_owned())
}

fn preimage(file: &Artifact, outputs: &Outputs, step: &str) -> laravel::Result<String> {
    let live = observed(outputs, step)?;
    if !file.accepted.contains(&live) {
        return Err(invalid(CONFLICT));
    }
    Ok(live)
}

fn resolver_control(plan: &Plan, node: i64) -> Option<DnsRecord> {
    let artifact = plan
        .dns
        .get(&node)?
        .iter()
        .find(|file| file.path == CATALOG)?;
    let catalog: Value = serde_json::from_str(&artifact.desired).ok()?;
    // Choose a retained name whose address is the same for every requester of this resolver.
    ["records", "suffixes"]
        .into_iter()
        .filter_map(|kind| catalog[kind].as_object())
        .flat_map(serde_json::Map::iter)
        .find_map(|(name, address)| {
            if (!catalog["records"][name].is_null() && catalog["records"][name] != *address)
                || plan.dns_checks.iter().any(|record| record.host == *name)
                || catalog["overrides"].as_object().is_some_and(|requesters| {
                    requesters
                        .values()
                        .any(|answers| !answers[name].is_null() && answers[name] != *address)
                })
            {
                return None;
            }
            Some(DnsRecord {
                host: name.clone(),
                address: address.as_str()?.parse().ok()?,
            })
        })
}

pub(crate) async fn local_step(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<String>> {
    let plan: Plan = serde_json::from_value(plan.clone())?;
    if step.action == "analytics.verify_dns" {
        let node: i64 = step
            .name
            .split('-')
            .nth(1)
            .ok_or_else(|| invalid(CHANGED))?
            .parse()
            .map_err(engine::fail)?;
        let address: Ipv4Addr = plan
            .inventory
            .nodes
            .iter()
            .find(|entry| entry.id == node)
            .and_then(|entry| entry.wireguard_ip.as_deref())
            .ok_or_else(|| invalid("private_dns.withdrawal_unconfirmed"))?
            .parse()
            .map_err(engine::fail)?;
        let control = resolver_control(&plan, node).ok_or(ResolverUnavailable)?;
        dns_readback::withdrawn(address, &control, &plan.dns_checks).await?;
        return Ok(None);
    }
    for (family, nodes) in [("dns", plan.dns), ("caddy", plan.caddy)] {
        for (node, files) in nodes {
            for (index, file) in files.iter().enumerate() {
                preimage(file, outputs, &format!("{family}-{node}-read-{index}"))?;
            }
        }
    }
    Ok(None)
}

pub(crate) fn host_input(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    let plan: Plan = serde_json::from_value(plan.clone())?;
    let parts: Vec<_> = step.name.split('-').collect();
    let node = step.node_id;
    if let ["caddy", _, "live"] = parts.as_slice() {
        let hosts: Vec<_> = plan
            .inventory
            .routes
            .iter()
            .map(|route| format!("\"{}\"", route.domain))
            .collect();
        return Ok(Some(
            json!({"url":"http://127.0.0.1:2019/config/", "budget_ms":5000, "lacks":hosts}),
        ));
    }
    if let ["leaf", _, route] = parts.as_slice() {
        let route = route.parse::<i64>().map_err(engine::fail)?;
        let tracking = plan
            .inventory
            .routes
            .iter()
            .find(|entry| entry.id == route)
            .ok_or_else(|| invalid(CHANGED))?;
        let account = plan
            .inventory
            .nodes
            .iter()
            .find(|entry| entry.id == node)
            .ok_or_else(|| invalid(CHANGED))?;
        let scope = format!("route-{route}-router");
        let file = plan
            .caddy
            .get(&node)
            .and_then(|files| files.first())
            .ok_or_else(|| invalid(CHANGED))?;
        return Ok(Some(json!({
            "directory":format!("{CERTIFICATES}/{scope}"), "account":account.user,
            "account_directory":format!(".orbit/certificates/{scope}"),
            "caddy":CADDYFILE, "caddy_sha256":digest(&file.desired), "lock":CADDY_LOCK,
            "host":tracking.domain, "root":plan.root,
        })));
    }
    let (family, files, lock, owner, validators, units) = {
        if parts.first() == Some(&"caddy") {
            (
                "caddy",
                plan.caddy.get(&node),
                CADDY_LOCK,
                route_engine::owner("root", "caddy", "0640"),
                vec![json!({"kind":"caddy","config":CADDYFILE,"user":"caddy"})],
                vec![json!({"unit":"caddy.service","load":"reload"})],
            )
        } else {
            (
                "dns",
                plan.dns.get(&node),
                "/run/lock/orbit-dnsmasq.lock",
                route_engine::owner("root", "root", "0644"),
                vec![
                    json!({"kind":"dnsmasq","conf_file":"/etc/dnsmasq.conf","conf_dir":"/etc/dnsmasq.d",
                         "skip_suffixes":[".dpkg-dist",".dpkg-old",".dpkg-new"]}),
                ],
                vec![
                    json!({"unit":"dnsmasq.service","load":"restart"}),
                    json!({"unit":"orbit-private-dns.service","load":"restart"}),
                ],
            )
        }
    };
    let files = files.ok_or_else(|| invalid(CHANGED))?;
    if let [_, _, "read" | "check", index] = parts.as_slice() {
        let index = index.parse::<usize>().map_err(engine::fail)?;
        let file = files.get(index).ok_or_else(|| invalid(CHANGED))?;
        return Ok(Some(json!({"path":file.path})));
    }
    let input = files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let before = preimage(file, outputs, &format!("{family}-{node}-read-{index}"))?;
            Ok(route_engine::config_file(
                &file.path,
                &file.desired,
                owner.clone(),
                Some(&before),
            ))
        })
        .collect::<laravel::Result<Vec<_>>>()?;
    let recovery = format!("analytics-withdraw-{family}");
    Ok(Some(route_engine::config_apply(
        lock, &recovery, input, validators, units,
    )))
}

pub(crate) async fn confirm_write(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    step: &StepRow,
    reply: &Value,
) -> laravel::Result<bool> {
    let parts: Vec<_> = step.name.split('-').collect();
    let (family, readback) = match parts.as_slice() {
        [family @ ("dns" | "caddy"), _, "apply"] if reply["status"] == "applied" => (*family, None),
        [family, _, "check", index] if reply["status"] == "output" => {
            (*family, Some(index.parse::<usize>().map_err(engine::fail)?))
        }
        _ => return Ok(true),
    };
    let input: Value = serde_json::from_str(&row.input)?;
    let plan: Plan = serde_json::from_value(input["analytics_disable"].clone())?;
    let files = if family == "caddy" {
        &plan.caddy
    } else {
        &plan.dns
    };
    let files = files.get(&step.node_id).ok_or_else(|| invalid(CHANGED))?;
    if let Some(index) = readback {
        let file = files.get(index).ok_or_else(|| invalid(CHANGED))?;
        let output: Value = reply["stdout"]
            .as_str()
            .and_then(|value| serde_json::from_str(value).ok())
            .unwrap_or_default();
        return Ok(output["state"] == "present"
            && output["type"] == "file"
            && output["sha256"] == digest(&file.desired));
    }

    // config.apply checks the live digest and waits for every unit job before it confirms the write.
    let mut state = engine::state_of(row);
    let node = step.node_id.to_string();
    for file in files {
        state["engine"]["publication_digests"][&node][&file.path] = json!(digest(&file.desired));
    }
    engine::change(tx, row.id, false, "state=?", vec![state]).await?;
    Ok(true)
}

pub(crate) fn failure(step: &StepRow) -> (&'static str, &'static str) {
    if step.error_code.as_deref() == Some(CHANGED) {
        return ("Check the hosts are gone", CHANGED);
    }
    if step.error_code.as_deref() == Some(RESOLVER_UNAVAILABLE) {
        return ("Remove private DNS", RESOLVER_UNAVAILABLE);
    }
    if step.name.starts_with("dns-") {
        return ("Remove private DNS", "private_dns.publication_failed");
    }
    if step.name.contains("-check-") || step.name.ends_with("-live") {
        return ("Check the hosts are gone", "route.removal_check_failed");
    }
    ("Withdraw sites, certs", "route.withdraw_failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::families::instance::alias_intents::route::capture_fleet_sites;

    async fn with_tracking_move(
        test: impl AsyncFnOnce(&mut AnyTransaction<'_>) -> laravel::Result<()>,
    ) -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        app.scope(async || {
            let mut tx = crate::activity_http::gateway_db()?.begin().await?;
            for sql in include_str!("../../../../tests/fixtures/tracking-dns-publication.sql")
                .split(';')
                .map(str::trim)
                .filter(|sql| !sql.is_empty())
            {
                tx.query(sql).statement().await?;
            }
            test(&mut tx).await
        })
        .await
    }

    #[tokio::test]
    async fn alias_dns_answers_the_current_node_during_a_tracking_move() -> laravel::Result<()> {
        with_tracking_move(async |tx| {
            let fleet = capture_fleet_sites(tx).await?;
            let sites: Vec<_> = fleet.iter().map(dns::Site::from).collect();
            let tracking: Vec<_> = sites
                .iter()
                .filter(|site| site.domain == "stats.test")
                .map(|site| site.node)
                .collect();
            assert_eq!(tracking, [2, 9]);
            let publication = dns::capture(tx, &sites, &[]).await?;
            let catalog: Value = serde_json::from_str(&publication.catalog)?;
            assert_eq!(catalog["records"]["stats.test"], "10.44.0.9");
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn analytics_disable_keeps_the_public_process_dns_answer() -> laravel::Result<()> {
        with_tracking_move(async |tx| {
            let fleet = capture_fleet_sites(tx).await?;
            let sites: Vec<_> = fleet.iter().map(dns::Site::from).collect();
            let before = dns::capture(tx, &sites, &[]).await?;
            let inventory = inventory(tx, 7).await?.expect("tracking inventory");
            let mut caddy = BTreeMap::new();
            for &node in &inventory.caddy {
                let bytes = serde_json::to_vec(&json!({"node_id": node, "sites": []}))?;
                caddy.insert(node, Contributions::from_provider(node, &bytes)?);
            }
            let plan = capture(
                tx,
                7,
                9,
                inventory,
                None,
                None,
                PublicationContributions {
                    caddy,
                    dns: Vec::new(),
                    root: String::new(),
                },
            )
            .await?;
            let files = plan.dns.get(&12).expect("DNS artifacts");
            let [records, catalog] = files.as_slice() else {
                panic!("expected DNS records and catalog artifacts");
            };
            assert!(records.accepted.contains(&digest(&before.records)));
            assert!(catalog.accepted.contains(&digest(&before.catalog)));
            assert!(
                records
                    .desired
                    .contains("host-record=service.example,10.44.0.11\n")
            );
            let catalog: Value = serde_json::from_str(&catalog.desired)?;
            assert_eq!(catalog["records"]["service.example"], "10.44.0.11");
            assert!(catalog["records"]["stats.test"].is_null());
            Ok(())
        })
        .await
    }

    #[test]
    fn accepts_the_live_dns_catalog_from_either_existing_writer() {
        let before = "{\"suffixes\":[],\"records\":{\"track.test\":\"10.45.0.2\"}}\n";
        let artifact = Artifact::dns_catalog(before, "{\"suffixes\":[],\"records\":[]}\n".into())
            .expect("DNS catalog");
        for live in [
            "{\"records\":{\"track.test\":\"10.45.0.2\"},\"suffixes\":[]}\n",
            "{\"records\":{\"track.test\":\"10.45.0.2\"},\"suffixes\":{}}\n",
        ] {
            let live_digest = digest(live);
            let outputs = Outputs::from([(
                "dns-read".into(),
                route_engine::StepOutput {
                    output: Some(
                        json!({"state":"present","type":"file","sha256":live_digest}).to_string(),
                    ),
                    done_ms: None,
                },
            )]);
            assert_eq!(
                preimage(&artifact, &outputs, "dns-read").unwrap(),
                live_digest
            );
        }
    }
}
