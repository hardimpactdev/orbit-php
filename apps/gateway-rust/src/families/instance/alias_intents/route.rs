use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    path::PathBuf,
};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{Answer, error},
    route_plan::{self, Caddy, ClusterLan, Snapshot, Ssh, VpnCapture},
    route_publication::{
        caddy::{ActivationOrigin, RouteSite},
        catalog::{Config, StoredCatalog},
        catalog_app, catalog_routes,
        certificates::{self, CertificateNode, PublicRoot, RouteLeaf},
        checkout,
        contributions::Contributions,
        dns,
    },
};

pub(crate) struct PreparedRouteContributions {
    pub(crate) caddy: BTreeMap<i64, Contributions>,
    pub(crate) dns: Vec<dns::Hostname>,
    pub(crate) root: PublicRoot,
    pub(crate) agent_pins: BTreeMap<String, String>,
    pub(crate) gateway_checkout: String,
    pub(crate) gateway_web: String,
    pub(crate) gateway_home: PathBuf,
    pub(crate) websocket_port: u16,
}

#[derive(laravel::db::FromRow)]
struct NodeMeta {
    id: i64,
    platform: String,
    architecture: Option<String>,
    user: String,
    lan_ip: Option<String>,
}

impl NodeMeta {
    fn agent_key(&self) -> String {
        let arch = match self.architecture.as_deref() {
            Some("amd64" | "x86_64") => "x86_64",
            Some("arm64" | "aarch64") if self.platform == "macos" => "aarch64",
            other => other.unwrap_or_default(),
        };
        format!("{}-{arch}", self.platform)
    }
}

/// Collect extension-supplied Caddy/DNS contributions, CA root, and pinned agent digests
/// on the private worker BEFORE opening the SQLite writer transaction.
pub(crate) async fn prepare_contributions(
    db: &laravel::db::AnyConnection,
    workload_node: i64,
) -> laravel::Result<PreparedRouteContributions> {
    let mut node_ids = BTreeSet::from([workload_node]);
    if let Some(router) = db
        .query(
            "select r.node_id from nodes n
             join clusters c on c.id=n.cluster_id and c.state='active'
             join node_roles r on r.cluster_id=c.id and r.role='router' and r.status='active'
             join nodes rn on rn.id=r.node_id and rn.status='active'
             where n.id=? order by r.id limit 1",
        )
        .bind(workload_node)
        .scalar::<i64>()
        .await?
    {
        node_ids.insert(router);
    }
    let vpns = db
        .query(
            "select n.id from nodes n where n.status='active' and exists (
                select 1 from node_roles r where r.node_id=n.id and r.role='vpn' and r.status='active'
             ) order by n.id",
        )
        .select_as::<Vpn>()
        .await?;
    for vpn in vpns {
        node_ids.insert(vpn.id);
    }

    let mut caddy = BTreeMap::new();
    for id in node_ids {
        caddy.insert(id, Contributions::read(id).await?);
    }
    let dns = dns::read_contributions().await?;
    let gateway_home = std::env::var_os("ORBIT_HOME")
        .map(PathBuf::from)
        .ok_or_else(|| crate::route_engine::invalid("certificate.signer_unavailable"))?;
    let root = PublicRoot::load(&gateway_home).await?;
    let gateway_checkout = std::env::var("ORBIT_GATEWAY_CHECKOUT")
        .unwrap_or_else(|_| "/home/orbit/orbit/apps/gateway".into());
    let gateway_web =
        std::env::var("ORBIT_GATEWAY_WEB").unwrap_or_else(|_| "/home/orbit/web".into());
    let websocket_port = std::env::var("ORBIT_WEBSOCKET_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(8081);
    let agent_pins = load_agent_pins(&gateway_checkout)?;
    Ok(PreparedRouteContributions {
        caddy,
        dns,
        root,
        agent_pins,
        gateway_checkout,
        gateway_web,
        gateway_home,
        websocket_port,
    })
}

fn load_agent_pins(gateway_checkout: &str) -> laravel::Result<BTreeMap<String, String>> {
    let manifest_path = std::env::var("ORBIT_AGENT_DELIVERY")
        .ok()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(gateway_checkout).join("../agent/delivery/manifest.json"));
    let raw = std::fs::read_to_string(&manifest_path)
        .map_err(|_| crate::route_engine::invalid("certificate.scope_invalid"))?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|_| crate::route_engine::invalid("certificate.scope_invalid"))?;
    let mut pins = BTreeMap::new();
    if let Some(artifacts) = parsed["artifacts"].as_object() {
        for (key, value) in artifacts {
            if let Some(sha) = value["sha256"].as_str() {
                pins.insert(key.clone(), sha.to_owned());
            }
        }
    }
    Ok(pins)
}

/// Mirror `CreateRouteAction::ensureOwned($instance, null)` + `assertRouteDomain` for a
/// web-serving Conn clone.
pub(crate) async fn ensure_generated_private_route(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
    dns_contributions: &[dns::Hostname],
) -> laravel::Result<Result<(i64, String), Answer>> {
    #[derive(laravel::db::FromRow)]
    struct InstanceRouteMeta {
        project_id: i64,
        node_id: i64,
        name: String,
        status: String,
        project_slug: String,
        node_tld: Option<String>,
        cluster_id: Option<i64>,
        cluster_name: Option<String>,
        cluster_state: Option<String>,
        cluster_tld: Option<String>,
    }
    let meta = tx
        .query(
            "select i.project_id,i.node_id,i.name,i.status,p.slug as project_slug,
                    n.tld as node_tld,n.cluster_id,c.name as cluster_name,c.state as cluster_state,c.tld as cluster_tld
             from instances i join projects p on p.id=i.project_id
             join nodes n on n.id=i.node_id
             left join clusters c on c.id=n.cluster_id
             where i.id=?",
        )
        .bind(instance_id)
        .select_one_as::<InstanceRouteMeta>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;

    if !matches!(
        meta.status.as_str(),
        "reserved" | "checkout_prepared" | "source_resolved" | "active"
    ) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.instance_inactive",
            "A Route can be created only during Instance provisioning or after activation.",
            json!([]),
        )));
    }

    #[derive(laravel::db::FromRow)]
    struct ExistingRoute {
        id: i64,
        domain: String,
        provenance: String,
    }
    if let Some(existing) = tx
        .query(
            "select r.id,r.domain,r.provenance from routes r join route_targets t on t.route_id=r.id
             where t.instance_id=? and r.web_root is null order by r.id limit 1",
        )
        .bind(instance_id)
        .select_one_as::<ExistingRoute>()
        .await?
    {
        if existing.provenance != "generated" {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "route.retry_conflict",
                "The Instance Route already exists with different immutable input.",
                json!([]),
            )));
        }
        if existing.domain.len() > 64 {
            return Ok(Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "route.domain_invalid",
                "The Instance Route domain exceeds the live CSR common-name limit of 64 characters.",
                json!([]),
            )));
        }
        return Ok(Ok((existing.id, existing.domain)));
    }

    let (route_node_id, route_cluster_id, effective_tld) = if meta.cluster_state.as_deref()
        == Some("active")
        && let Some(cluster_id) = meta.cluster_id
    {
        let has_router = tx
                .query(
                    "select r.id from node_roles r join nodes n on n.id=r.node_id
                     where r.cluster_id=? and r.role='router' and r.status='active' and n.status='active' limit 1",
                )
                .bind(cluster_id)
                .scalar::<i64>()
                .await?
                .is_some();
        if !has_router {
            let cluster_name = meta.cluster_name.as_deref().unwrap_or_default();
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "route.router_required",
                &format!("Cluster [{cluster_name}] requires one active Router for its Routes."),
                json!([]),
            )));
        }
        (None, Some(cluster_id), meta.cluster_tld.or(meta.node_tld))
    } else {
        (Some(meta.node_id), None, meta.node_tld)
    };

    let Some(tld) = effective_tld.filter(|value| !value.is_empty()) else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.tld_required",
            "A generated Route requires a Node TLD or active Cluster TLD.",
            json!([]),
        )));
    };
    let domain = if meta.name == "default" {
        format!("{}.{tld}", meta.project_slug)
    } else {
        format!("{}.{}.{tld}", meta.name, meta.project_slug)
    }
    .to_ascii_lowercase();
    if !crate::route_engine::valid_domain(&domain) {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "route.domain_invalid",
            "The Route domain is invalid.",
            json!([]),
        )));
    }
    if domain.len() > 64 {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "route.domain_invalid",
            "The Instance Route domain exceeds the live CSR common-name limit of 64 characters.",
            json!([]),
        )));
    }
    let reserved = matches!(
        domain.as_str(),
        "gateway.orbit" | "metrics.orbit" | "reverb.orbit" | "analytics.orbit"
    ) || dns_contributions
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(&domain));
    if reserved {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.domain_conflict",
            &format!("Route domain [{domain}] is reserved."),
            json!([]),
        )));
    }
    if tx
        .query("select id from routes where domain=? limit 1")
        .bind(&domain)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.domain_conflict",
            &format!("Route domain [{domain}] is already owned."),
            json!([]),
        )));
    }
    let now = crate::engine::now();
    let route_id = tx
        .query(
            "insert into routes
                (kind,project_id,node_id,cluster_id,generation_basis_node_id,domain,web_root,
                 provenance,publication,status,sites_published,failed_step,error_code,created_at,updated_at)
             values ('app',?,?,?,?,?,null,'generated','private','pending',0,null,null,?,?) returning id",
        )
        .bind(meta.project_id)
        .bind(route_node_id)
        .bind(route_cluster_id)
        .bind(meta.node_id)
        .bind(&domain)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    tx.query(
        "insert into route_targets (route_id,instance_id,position,created_at,updated_at)
         values (?,?,0,?,?)",
    )
    .bind(route_id)
    .bind(instance_id)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    Ok(Ok((route_id, domain)))
}

/// Capture an unpublished standalone or clustered private container Route directly from SQLite
/// and the pre-fetched worker contributions.
pub(crate) async fn capture_unpublished(
    tx: &mut AnyTransaction<'_>,
    route_id: i64,
    instance_id: i64,
    prepared: &PreparedRouteContributions,
) -> laravel::Result<Option<Map<String, Value>>> {
    let invalid = || crate::route_engine::invalid("caddy.route_catalog_unavailable");
    let stored = tx
        .query(
            "select sites_published,publication,node_id,cluster_id,
             transition_node_id,transition_cluster_id,replaces_route_id,replaced_by_route_id
             from routes where id=? and kind='app'",
        )
        .bind(route_id)
        .select_one_as::<StoredRoute>()
        .await?
        .ok_or_else(invalid)?;
    if stored.sites_published {
        return Ok(None);
    }
    if stored.publication != "private"
        || stored.transition_node_id.is_some()
        || stored.transition_cluster_id.is_some()
        || stored.replaces_route_id.is_some()
        || stored.replaced_by_route_id.is_some()
    {
        return Err(route_plan::unavailable());
    }
    let workload_id = tx
        .query("select node_id from instances where id=?")
        .bind(instance_id)
        .scalar::<i64>()
        .await?
        .ok_or_else(invalid)?;
    let config = Config {
        gateway_checkout: &prepared.gateway_checkout,
        gateway_web: &prepared.gateway_web,
        gateway_home: &prepared.gateway_home,
        gateway_release_node: None,
        websocket_port: prepared.websocket_port,
        activation: Some(ActivationOrigin {
            origin: "https://gateway.orbit",
            host: "gateway.orbit",
        }),
    };
    let control_node = tx
        .query("select node_id from node_roles where role='swamp' and status in ('active','provisioning') limit 1")
        .scalar::<i64>()
        .await?
        .ok_or_else(|| crate::route_engine::invalid("swamp.node_missing"))?;
    let probe_ssh = node_ssh(tx, control_node).await?;
    let vpn_nodes = tx
        .query(
            "select n.id from nodes n where n.status='active' and exists (
                select 1 from node_roles r where r.node_id=n.id and r.role='vpn' and r.status='active'
             ) order by n.id",
        )
        .select_as::<Vpn>()
        .await?;
    let vpn_ids: Vec<i64> = vpn_nodes.into_iter().map(|v| v.id).collect();

    let all_stored_sites = capture_fleet_sites(tx).await?;
    let before_dns: Vec<dns::Site<'_>> = all_stored_sites
        .iter()
        .map(|site| dns::Site {
            domain: site.domain.as_str(),
            node: site.node_id,
            proxy: site.local_http_upstream.is_some() || !site.upstreams.is_empty(),
            secondary: false,
        })
        .collect();

    if let Some(cluster_id) = stored.cluster_id {
        let router_id = tx
            .query(
                "select node_id from node_roles where role='router' and status='active'
                 and cluster_id=? order by id limit 1",
            )
            .bind(cluster_id)
            .scalar::<i64>()
            .await?
            .ok_or_else(invalid)?;
        let mut participating = BTreeSet::from([workload_id, router_id]);
        for &vpn_id in &vpn_ids {
            participating.insert(vpn_id);
        }
        let mut after_sites = all_stored_sites.clone();
        let domain = tx
            .query("select domain from routes where id=?")
            .bind(route_id)
            .scalar::<String>()
            .await?
            .ok_or_else(invalid)?;
        after_sites.retain(|site| site.domain != domain);
        for id in [workload_id, router_id] {
            after_sites.extend(catalog_app::capture_prospective(tx, route_id, id).await?);
        }
        let mut node_metas = BTreeMap::new();
        for &id in &participating {
            node_metas.insert(id, load_node_meta(tx, id).await?);
        }
        let mut cluster_nodes = Vec::with_capacity(participating.len());
        for &id in &participating {
            let meta = &node_metas[&id];
            let contributions = prepared
                .caddy
                .get(&id)
                .cloned()
                .ok_or_else(|| laravel::abort_with(503, "caddy.contributions_unavailable"))?;
            let cert_node = if id == workload_id || id == router_id {
                let pin = prepared
                    .agent_pins
                    .get(&meta.agent_key())
                    .ok_or_else(|| crate::route_engine::invalid("certificate.scope_invalid"))?;
                Some(CertificateNode {
                    id: meta.id,
                    platform: &meta.platform,
                    user: &meta.user,
                    agent_sha256: pin,
                })
            } else {
                None
            };
            let before_lan = lan_rules_for_node(tx, meta, &all_stored_sites).await?;
            let after_lan = lan_rules_for_node(tx, meta, &after_sites).await?;
            cluster_nodes.push(ClusterNodeCapture {
                contributions,
                certificate_node: cert_node,
                pools: Vec::new(),
                ssh: node_ssh(tx, id).await?,
                before_lan,
                after_lan,
                publishes_dns: vpn_ids.contains(&id),
            });
        }
        let capture = ClusterCapture {
            config,
            root: &prepared.root,
            workload: workload_id,
            router: router_id,
            nodes: cluster_nodes,
            probe_ssh,
            before_dns,
            dns_contributions: prepared.dns.clone(),
        };
        return capture.plan(tx, route_id, instance_id).await;
    }

    // Standalone private container Route (with optional co-located or separate VPN DNS).
    let meta = load_node_meta(tx, workload_id).await?;
    let pin = prepared
        .agent_pins
        .get(&meta.agent_key())
        .ok_or_else(|| crate::route_engine::invalid("certificate.scope_invalid"))?;
    let contributions = prepared
        .caddy
        .get(&workload_id)
        .cloned()
        .ok_or_else(|| laravel::abort_with(503, "caddy.contributions_unavailable"))?;
    let certificate_node = CertificateNode {
        id: meta.id,
        platform: &meta.platform,
        user: &meta.user,
        agent_sha256: pin,
    };
    let Some(captured) = renders(
        tx,
        route_id,
        instance_id,
        config,
        contributions,
        &certificate_node,
        &prepared.root,
    )
    .await?
    else {
        return Ok(None);
    };
    let ssh = node_ssh(tx, workload_id).await?;
    let domain = captured.leaf.domain.clone();
    let mut after_dns: Vec<dns::Site<'_>> = before_dns
        .iter()
        .filter(|site| site.domain != domain)
        .map(|site| dns::Site {
            domain: site.domain,
            node: site.node,
            proxy: site.proxy,
            secondary: site.secondary,
        })
        .collect();
    after_dns.push(dns::Site {
        domain: &domain,
        node: workload_id,
        proxy: false,
        secondary: false,
    });

    let mut before = Snapshot {
        caddy: serde_json::from_value(captured.previous)?,
        pools: Vec::new(),
        dns: None,
        certificate_scopes: captured.before_scopes,
    };
    let mut after = Snapshot {
        caddy: serde_json::from_value(captured.proposed)?,
        pools: Vec::new(),
        dns: None,
        certificate_scopes: captured.after_scopes,
    };

    let mut readonly_vpn = None;
    if vpn_ids.contains(&workload_id) {
        if vpn_ids.len() > 1 {
            return Err(route_plan::unavailable());
        }
        before
            .capture_private_dns(tx, workload_id, &before_dns, &prepared.dns)
            .await?;
        after
            .capture_private_dns(tx, workload_id, &after_dns, &prepared.dns)
            .await?;
    } else if let Some(&vpn_id) = vpn_ids.first() {
        if vpn_ids.len() > 1 {
            return Err(route_plan::unavailable());
        }
        let vpn_contributions = prepared
            .caddy
            .get(&vpn_id)
            .cloned()
            .ok_or_else(|| laravel::abort_with(503, "caddy.contributions_unavailable"))?;
        let vpn_catalog =
            StoredCatalog::capture_with_contributions(tx, vpn_id, config, vpn_contributions)
                .await?;
        let vpn_caddy: Caddy = serde_json::from_value(vpn_catalog.render_stored()?)?;
        let mut vpn_scopes: Vec<String> = vpn_catalog
            .routes()
            .iter()
            .filter_map(|site| site.leaf_scope().map(str::to_owned))
            .collect();
        vpn_scopes.sort();
        vpn_scopes.dedup();
        let mut vpn_before = Snapshot {
            caddy: serde_json::from_value(serde_json::to_value(&vpn_caddy)?)?,
            pools: Vec::new(),
            dns: None,
            certificate_scopes: vpn_scopes.clone(),
        };
        let mut vpn_after = Snapshot {
            caddy: vpn_caddy,
            pools: Vec::new(),
            dns: None,
            certificate_scopes: vpn_scopes,
        };
        vpn_before
            .capture_private_dns(tx, vpn_id, &before_dns, &prepared.dns)
            .await?;
        vpn_after
            .capture_private_dns(tx, vpn_id, &after_dns, &prepared.dns)
            .await?;
        readonly_vpn = Some(VpnCapture {
            ssh: node_ssh(tx, vpn_id).await?,
            before: vpn_before,
            after: vpn_after,
        });
    }

    let input = route_plan::Input {
        route: route_id,
        instance: instance_id,
        domain,
        checkout: String::new(),
        relative_root: String::new(),
        application: String::new(),
        laravel: false,
        container: true,
        wake: false,
        serving_nodes: vec![workload_id],
        ingress: None,
        readonly_vpn,
        before,
        after,
        previous_leaf: None,
        leaf: captured.leaf,
        root_certificate: prepared.root.pem().to_owned(),
        ssh,
        probe_ssh,
    };
    let payload = route_plan::build(&input)?;
    Ok(Some(serde_json::from_str(&serde_json::to_string(
        &payload,
    )?)?))
}

/// Capture the exact `NativeRouteMutationInput::capture` withdrawal payload for the Routes
/// attached to an Instance being destroyed (standalone, clustered, or clustered-with-VPN).
pub(crate) async fn capture_withdrawal(
    tx: &mut AnyTransaction<'_>,
    attached_route_ids: &[i64],
    prepared: &PreparedRouteContributions,
) -> laravel::Result<route_plan::WithdrawalResult> {
    #[derive(laravel::db::FromRow)]
    struct RouteRow {
        id: i64,
        domain: String,
        node_id: Option<i64>,
        cluster_id: Option<i64>,
        web_root: Option<String>,
        replaces_route_id: Option<i64>,
        transition_node_id: Option<i64>,
        transition_cluster_id: Option<i64>,
        generation_basis_node_id: Option<i64>,
        sites_published: bool,
    }

    let invalid = || crate::route_engine::invalid("caddy.route_catalog_unavailable");
    let config = Config {
        gateway_checkout: &prepared.gateway_checkout,
        gateway_web: &prepared.gateway_web,
        gateway_home: &prepared.gateway_home,
        gateway_release_node: None,
        websocket_port: prepared.websocket_port,
        activation: Some(ActivationOrigin {
            origin: "https://gateway.orbit",
            host: "gateway.orbit",
        }),
    };
    let mut before_sites = capture_fleet_sites(tx).await?;
    let mut attached_domains: BTreeSet<String> = BTreeSet::new();
    let mut extra_node_ids: BTreeSet<i64> = BTreeSet::new();
    let mut withdrawal_routes: Vec<route_plan::WithdrawalRoute> = Vec::new();
    let mut meta_cache: BTreeMap<i64, NodeMeta> = BTreeMap::new();

    for &route_id in attached_route_ids {
        let Some(route) = tx
            .query(
                "select id,domain,node_id,cluster_id,web_root,replaces_route_id,
                        transition_node_id,transition_cluster_id,generation_basis_node_id,sites_published
                 from routes where id=?",
            )
            .bind(route_id)
            .select_one_as::<RouteRow>()
            .await?
        else {
            return Err(invalid());
        };
        attached_domains.insert(route.domain.clone());

        let mut route_node_ids: Vec<i64> = Vec::new();
        let mut leaves: Vec<route_plan::WithdrawalLeaf> = Vec::new();
        let mut add_leaf = |meta: &NodeMeta, scope: String| -> laravel::Result<()> {
            let pin = prepared
                .agent_pins
                .get(&meta.agent_key())
                .ok_or_else(|| crate::route_engine::invalid("certificate.scope_invalid"))?;
            let leaf = route_plan::WithdrawalLeaf {
                node_id: meta.id,
                user: meta.user.clone(),
                scope,
                agent_sha256: pin.clone(),
            };
            if !leaves.contains(&leaf) {
                leaves.push(leaf);
            }
            Ok(())
        };

        let targets = tx
            .query(
                "select t.instance_id,i.node_id from route_targets t join instances i on i.id=t.instance_id
                 where t.route_id=? order by t.id",
            )
            .bind(route_id)
            .select_as::<(i64, i64)>()
            .await?;

        let mut candidate_site_nodes: Vec<i64> = Vec::new();
        let is_unactivated_replacement =
            route.replaces_route_id.is_some() && !route.sites_published;
        let has_transition =
            route.transition_node_id.is_some() || route.transition_cluster_id.is_some();

        for (target_instance, target_node) in &targets {
            if !route_node_ids.contains(target_node) {
                route_node_ids.push(*target_node);
            }
            if !candidate_site_nodes.contains(target_node) {
                candidate_site_nodes.push(*target_node);
            }
            if !meta_cache.contains_key(target_node) {
                meta_cache.insert(*target_node, load_node_meta(tx, *target_node).await?);
            }
            if route.web_root.is_some() {
                add_leaf(&meta_cache[target_node], format!("route-{route_id}"))?;
            }
            if is_unactivated_replacement || has_transition {
                add_leaf(
                    &meta_cache[target_node],
                    format!("app-instance-{target_instance}-hostname-change"),
                )?;
            }
        }
        for maybe_node in [
            route.node_id,
            route.transition_node_id,
            route.generation_basis_node_id,
        ]
        .into_iter()
        .flatten()
        {
            if !route_node_ids.contains(&maybe_node) {
                route_node_ids.push(maybe_node);
            }
            if !candidate_site_nodes.contains(&maybe_node) {
                candidate_site_nodes.push(maybe_node);
            }
        }
        for maybe_cluster in [route.cluster_id, route.transition_cluster_id]
            .into_iter()
            .flatten()
        {
            if let Some(router_id) = tx
                .query(
                    "select node_id from node_roles where cluster_id=? and role='router' and status='active' order by id limit 1",
                )
                .bind(maybe_cluster)
                .scalar::<i64>()
                .await?
            {
                if !route_node_ids.contains(&router_id) {
                    route_node_ids.push(router_id);
                }
                if !candidate_site_nodes.contains(&router_id) {
                    candidate_site_nodes.push(router_id);
                }
                if let std::collections::btree_map::Entry::Vacant(e) = meta_cache.entry(router_id) {
                    e.insert(load_node_meta(tx, router_id).await?);
                }
                add_leaf(&meta_cache[&router_id], format!("route-{route_id}-router"))?;
                add_leaf(
                    &meta_cache[&router_id],
                    format!("route-{route_id}-router-hostname-change"),
                )?;
            }
        }

        // Capture prospective sites for this route (matching `DevelopmentSiteRepository::routeSites`).
        let mut route_sites: Vec<RouteSite> = Vec::new();
        for site_node in candidate_site_nodes {
            if let Ok(prospective) = catalog_app::capture_prospective(tx, route_id, site_node).await
            {
                route_sites.extend(prospective);
            }
        }
        for site in &route_sites {
            if !before_sites
                .iter()
                .any(|existing| existing.node_id == site.node_id && existing.domain == site.domain)
            {
                before_sites.push(site.clone());
            }
            if !site.public_listener {
                if !route_node_ids.contains(&site.node_id) {
                    route_node_ids.push(site.node_id);
                }
                if let std::collections::btree_map::Entry::Vacant(e) =
                    meta_cache.entry(site.node_id)
                {
                    e.insert(load_node_meta(tx, site.node_id).await?);
                }
                if let Some(scope) = site.leaf_scope() {
                    add_leaf(&meta_cache[&site.node_id], scope.to_owned())?;
                }
            }
        }

        route_node_ids.sort_unstable();
        route_node_ids.dedup();
        for &nid in &route_node_ids {
            extra_node_ids.insert(nid);
        }
        withdrawal_routes.push(route_plan::WithdrawalRoute {
            route_id: route.id,
            domain: route.domain,
            node_ids: route_node_ids,
            leaves,
        });
    }

    let after_sites: Vec<RouteSite> = before_sites
        .iter()
        .filter(|site| !attached_domains.contains(&site.domain))
        .cloned()
        .collect();

    let vpn_ids: Vec<i64> = tx
        .query(
            "select n.id from nodes n where n.status='active' and exists (
                select 1 from node_roles r where r.node_id=n.id and r.role='vpn' and r.status='active'
             ) order by n.id",
        )
        .select_as::<Vpn>()
        .await?
        .into_iter()
        .map(|v| v.id)
        .collect();

    let mut participating: BTreeSet<i64> = extra_node_ids;
    for site in &before_sites {
        if attached_domains.contains(&site.domain) {
            participating.insert(site.node_id);
        }
    }
    for &vpn_id in &vpn_ids {
        participating.insert(vpn_id);
    }

    let before_dns: Vec<dns::Site<'_>> = before_sites
        .iter()
        .map(|site| dns::Site {
            domain: &site.domain,
            node: site.node_id,
            proxy: site.local_http_upstream.is_some() || !site.upstreams.is_empty(),
            secondary: false,
        })
        .collect();
    let after_dns: Vec<dns::Site<'_>> = after_sites
        .iter()
        .map(|site| dns::Site {
            domain: &site.domain,
            node: site.node_id,
            proxy: site.local_http_upstream.is_some() || !site.upstreams.is_empty(),
            secondary: false,
        })
        .collect();

    let mut nodes: Vec<route_plan::WithdrawalNode> = Vec::with_capacity(participating.len());
    for &node_id in &participating {
        if let std::collections::btree_map::Entry::Vacant(e) = meta_cache.entry(node_id) {
            e.insert(load_node_meta(tx, node_id).await?);
        }
        let meta = &meta_cache[&node_id];
        let contributions = prepared
            .caddy
            .get(&node_id)
            .cloned()
            .ok_or_else(|| laravel::abort_with(503, "caddy.contributions_unavailable"))?;
        let catalog =
            StoredCatalog::capture_with_contributions(tx, node_id, config, contributions).await?;
        let node_before_sites: Vec<RouteSite> = before_sites
            .iter()
            .filter(|site| site.node_id == node_id)
            .cloned()
            .collect();
        let node_after_sites: Vec<RouteSite> = after_sites
            .iter()
            .filter(|site| site.node_id == node_id)
            .cloned()
            .collect();
        let mut before_scopes: Vec<String> = node_before_sites
            .iter()
            .filter(|site| !site.public_listener)
            .filter_map(|site| site.leaf_scope().map(str::to_owned))
            .collect();
        before_scopes.sort();
        before_scopes.dedup();
        let mut after_scopes: Vec<String> = node_after_sites
            .iter()
            .filter(|site| !site.public_listener)
            .filter_map(|site| site.leaf_scope().map(str::to_owned))
            .collect();
        after_scopes.sort();
        after_scopes.dedup();
        let mut before = Snapshot {
            caddy: serde_json::from_value(
                catalog.render(&node_before_sites, &catalog.certificates)?,
            )?,
            pools: Vec::new(),
            dns: None,
            certificate_scopes: before_scopes,
        };
        let mut after = Snapshot {
            caddy: serde_json::from_value(
                catalog.render(&node_after_sites, &catalog.certificates)?,
            )?,
            pools: Vec::new(),
            dns: None,
            certificate_scopes: after_scopes,
        };
        if vpn_ids.contains(&node_id) {
            before
                .capture_private_dns(tx, node_id, &before_dns, &prepared.dns)
                .await?;
            after
                .capture_private_dns(tx, node_id, &after_dns, &prepared.dns)
                .await?;
        }
        let serves_routes = node_before_sites
            .iter()
            .any(|site| attached_domains.contains(&site.domain));
        let before_lan = lan_rules_for_node(tx, meta, &before_sites).await?;
        let after_lan = lan_rules_for_node(tx, meta, &after_sites).await?;
        nodes.push(route_plan::WithdrawalNode {
            ssh: node_ssh(tx, node_id).await?,
            serves_routes,
            before,
            after,
            before_lan,
            after_lan,
        });
    }

    let swamp_node_id = tx
        .query(
            "select r.node_id from node_roles r join nodes n on n.id=r.node_id
             where r.role='swamp' and r.status='active' and n.status='active' order by r.id limit 1",
        )
        .scalar::<i64>()
        .await?;

    route_plan::build_withdrawal(&withdrawal_routes, nodes, swamp_node_id)
}

async fn load_node_meta(tx: &mut AnyTransaction<'_>, node_id: i64) -> laravel::Result<NodeMeta> {
    tx.query("select id,platform,architecture,user,lan_ip from nodes where id=?")
        .bind(node_id)
        .select_one_as::<NodeMeta>()
        .await?
        .ok_or_else(|| crate::route_engine::invalid("caddy.node_missing"))
}

async fn node_ssh(tx: &mut AnyTransaction<'_>, node_id: i64) -> laravel::Result<Ssh> {
    let raw = crate::swamp_start::ssh_input(tx, node_id)
        .await?
        .map_err(|_| crate::route_engine::invalid("swamp.ssh_target_unavailable"))?;
    Ok(serde_json::from_value(raw)?)
}

pub(crate) async fn capture_fleet_sites(
    tx: &mut AnyTransaction<'_>,
) -> laravel::Result<Vec<RouteSite>> {
    #[derive(laravel::db::FromRow)]
    struct NodeId {
        id: i64,
    }
    let nodes = tx
        .query("select id from nodes order by id")
        .select_as::<NodeId>()
        .await?;
    let mut sites = Vec::new();
    for node in nodes {
        sites.extend(catalog_routes::capture(tx, node.id).await?);
    }
    // Mirror `DevelopmentSiteRepository::projectRouteSites`: workload sites precede router proxy sites.
    sites.sort_by_key(|site| !site.upstreams.is_empty());
    Ok(sites)
}

async fn lan_rules_for_node(
    tx: &mut AnyTransaction<'_>,
    node: &NodeMeta,
    sites: &[RouteSite],
) -> laravel::Result<Vec<ClusterLan>> {
    let Some(lan) = node.lan_ip.as_deref().filter(|ip| !ip.is_empty()) else {
        return Ok(Vec::new());
    };
    let domains: BTreeSet<&str> = sites
        .iter()
        .filter(|site| site.node_id == node.id)
        .map(|site| site.domain.as_str())
        .collect();
    let mut tuples: BTreeMap<String, ClusterLan> = BTreeMap::new();
    for site in sites {
        if site.node_id == node.id
            || !domains.contains(site.domain.as_str())
            || !site.upstreams.iter().any(|u| upstream_host(u) == Some(lan))
        {
            continue;
        }
        let router_lan = tx
            .query("select lan_ip from nodes where id=?")
            .bind(site.node_id)
            .scalar::<String>()
            .await?;
        let Some(source) = router_lan
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        else {
            return Err(laravel::abort_with(409, "route.lan_unreachable"));
        };
        tuples.insert(
            source.to_string(),
            ClusterLan {
                port: 443,
                protocol: "tcp".into(),
                source,
            },
        );
    }
    Ok(tuples.into_values().collect())
}

fn upstream_host(upstream: &str) -> Option<&str> {
    let rest = upstream
        .strip_prefix("https://")
        .or_else(|| upstream.strip_prefix("http://"))
        .unwrap_or(upstream);
    let authority = rest.split('/').next()?;
    Some(authority.split(':').next().unwrap_or(authority))
}

/// The capture inputs available before the Instance writer opens. The
/// contribution RPC runs before this value is handed to transaction admission.
#[allow(
    dead_code,
    reason = "The Conn alias HTTP handlers prepare publication facts"
)]
pub(crate) struct StandaloneCapture<'a> {
    pub(crate) config: Config<'a>,
    pub(crate) contributions: Contributions,
    pub(crate) certificate_node: CertificateNode<'a>,
    pub(crate) root: &'a PublicRoot,
    pub(crate) pools: Vec<(String, String)>,
    pub(crate) ssh: crate::route_plan::Ssh,
    pub(crate) probe_ssh: crate::route_plan::Ssh,
}

impl StandaloneCapture<'_> {
    #[allow(
        dead_code,
        reason = "The Conn aliases compose the resulting Route payload"
    )]
    pub(crate) async fn plan(
        self,
        tx: &mut AnyTransaction<'_>,
        route: i64,
        instance: i64,
    ) -> laravel::Result<Option<serde_json::Map<String, serde_json::Value>>> {
        let captured = renders(
            tx,
            route,
            instance,
            self.config,
            self.contributions,
            &self.certificate_node,
            self.root,
        )
        .await?;
        captured
            .map(|captured| {
                captured.plan(
                    route,
                    instance,
                    self.root,
                    self.pools,
                    self.ssh,
                    self.probe_ssh,
                )
            })
            .transpose()
    }
}

#[allow(
    dead_code,
    reason = "The Conn alias HTTP handlers select publication placement"
)]
pub(crate) enum Capture<'a> {
    Standalone(StandaloneCapture<'a>),
    Cluster(ClusterCapture<'a>),
}

impl Capture<'_> {
    pub(crate) async fn plan(
        self,
        tx: &mut AnyTransaction<'_>,
        route: i64,
        instance: i64,
    ) -> laravel::Result<Option<serde_json::Map<String, serde_json::Value>>> {
        match self {
            Self::Standalone(capture) => capture.plan(tx, route, instance).await,
            Self::Cluster(capture) => capture.plan(tx, route, instance).await,
        }
    }
}

#[allow(
    dead_code,
    reason = "The Conn aliases supply the admitted cluster and VPN Nodes"
)]
pub(crate) struct ClusterCapture<'a> {
    pub(crate) config: Config<'a>,
    pub(crate) root: &'a PublicRoot,
    pub(crate) workload: i64,
    pub(crate) router: i64,
    pub(crate) nodes: Vec<ClusterNodeCapture<'a>>,
    pub(crate) probe_ssh: crate::route_plan::Ssh,
    pub(crate) before_dns: Vec<crate::route_publication::dns::Site<'a>>,
    pub(crate) dns_contributions: Vec<crate::route_publication::dns::Hostname>,
}

pub(crate) struct ClusterNodeCapture<'a> {
    pub(crate) contributions: Contributions,
    pub(crate) certificate_node: Option<CertificateNode<'a>>,
    pub(crate) pools: Vec<(String, String)>,
    pub(crate) ssh: crate::route_plan::Ssh,
    pub(crate) before_lan: Vec<crate::route_plan::ClusterLan>,
    pub(crate) after_lan: Vec<crate::route_plan::ClusterLan>,
    pub(crate) publishes_dns: bool,
}

impl ClusterCapture<'_> {
    async fn plan(
        mut self,
        tx: &mut AnyTransaction<'_>,
        route: i64,
        instance: i64,
    ) -> laravel::Result<Option<serde_json::Map<String, serde_json::Value>>> {
        use crate::route_plan::{self, Caddy, ClusterNode, Clustered, Input, Snapshot};
        use crate::route_publication::{catalog_app, dns};

        let invalid = || crate::engine::fail("engine.instance_plan_mismatch");
        let Some((domain, published, actual_router)) = tx
            .query(
                "select r.domain,r.sites_published,
            (select node_id from node_roles where role='router' and status='active'
             and cluster_id=r.cluster_id order by id limit 1) as router
            from routes r join route_targets t on t.route_id=r.id
            join instances i on i.id=t.instance_id
            where r.id=? and t.instance_id=? and i.node_id=? and r.kind='app'
              and r.publication='private' and r.cluster_id is not null
              and (select count(*) from route_targets where route_id=r.id)=1",
            )
            .bind(route)
            .bind(instance)
            .bind(self.workload)
            .select_one_as::<(String, bool, Option<i64>)>()
            .await?
        else {
            return Err(invalid());
        };
        if published {
            return Ok(None);
        }
        if actual_router != Some(self.router) {
            return Err(invalid());
        }
        let mut projected = Vec::new();
        for id in [self.workload, self.router] {
            let sites = catalog_app::capture_prospective(tx, route, id).await?;
            let [site] = sites.as_slice() else {
                return Err(route_plan::unavailable());
            };
            if site.public_listener || site.scope.is_empty() || site.domain != domain {
                return Err(route_plan::unavailable());
            }
            projected.push(sites.into_iter().next().ok_or_else(invalid)?);
        }
        let mut after_dns = self
            .before_dns
            .iter()
            .filter(|site| site.domain != domain)
            .map(|site| dns::Site {
                domain: site.domain,
                node: site.node,
                proxy: site.proxy,
                secondary: site.secondary,
            })
            .collect::<Vec<_>>();
        after_dns.extend(projected.iter().map(|site| dns::Site {
            domain: &domain,
            node: site.node_id,
            proxy: site.local_http_upstream.is_some() || !site.upstreams.is_empty(),
            secondary: false,
        }));

        let vpn = tx
            .query(
                "select n.id from nodes n where n.status='active' and exists (
            select 1 from node_roles r where r.node_id=n.id and r.role='vpn' and r.status='active'
        ) order by n.id",
            )
            .select_as::<Vpn>()
            .await?;
        let mut prepared_vpn = self
            .nodes
            .iter()
            .filter(|node| node.publishes_dns)
            .map(|node| node.ssh.target.node_id)
            .collect::<Vec<_>>();
        prepared_vpn.sort_unstable();
        if !vpn.iter().map(|node| node.id).eq(prepared_vpn) {
            return Err(invalid());
        }

        let mut leaves = Vec::new();
        let mut nodes = Vec::new();
        let mut root_input = None;
        self.nodes.sort_by_key(|node| {
            if node.ssh.target.node_id == self.workload {
                0
            } else {
                1
            }
        });
        for node in self.nodes {
            let id = node.ssh.target.node_id;
            let catalog =
                StoredCatalog::capture_with_contributions(tx, id, self.config, node.contributions)
                    .await?;
            let before_caddy: Caddy = serde_json::from_value(catalog.render_stored()?)?;
            let mut candidates = catalog.routes().to_vec();
            candidates.retain(|site| site.domain != domain);
            if let Some(site) = projected.iter().find(|site| site.node_id == id) {
                let certificate = node
                    .certificate_node
                    .as_ref()
                    .filter(|certificate| certificate.id == id)
                    .ok_or_else(invalid)?;
                let leaf = certificates::route_leaf(
                    certificate,
                    site.leaf_scope().ok_or_else(invalid)?,
                    &domain,
                    self.root,
                )?;
                if id == self.workload {
                    root_input = Some((
                        serde_json::to_value(&node.ssh)?,
                        serde_json::to_value(&leaf)?,
                        serde_json::to_value(&before_caddy)?,
                    ));
                }
                leaves.push(leaf);
                candidates.push(site.clone());
            }
            let mut before = Snapshot {
                caddy: before_caddy,
                pools: node.pools.clone(),
                dns: None,
                certificate_scopes: Vec::new(),
            };
            let mut after = Snapshot {
                caddy: serde_json::from_value(catalog.render(&candidates, &catalog.certificates)?)?,
                pools: node.pools,
                dns: None,
                certificate_scopes: Vec::new(),
            };
            if node.publishes_dns {
                before
                    .capture_private_dns(tx, id, &self.before_dns, &self.dns_contributions)
                    .await?;
                after
                    .capture_private_dns(tx, id, &after_dns, &self.dns_contributions)
                    .await?;
            }
            let mut before_scopes = catalog
                .routes()
                .iter()
                .filter_map(|site| site.leaf_scope().map(str::to_owned))
                .collect::<Vec<_>>();
            before_scopes.sort();
            before_scopes.dedup();
            nodes.push(ClusterNode {
                before,
                after,
                ssh: node.ssh,
                before_scopes,
                before_lan: node.before_lan,
                after_lan: node.after_lan,
            });
        }
        let (ssh, leaf, caddy) = root_input.ok_or_else(invalid)?;
        let input = Input {
            route,
            instance,
            domain,
            checkout: String::new(),
            relative_root: String::new(),
            application: String::new(),
            laravel: false,
            container: true,
            wake: false,
            serving_nodes: vec![self.workload, self.router],
            ingress: None,
            readonly_vpn: None,
            before: Snapshot {
                caddy: serde_json::from_value(caddy.clone())?,
                pools: vec![],
                dns: None,
                certificate_scopes: Vec::new(),
            },
            after: Snapshot {
                caddy: serde_json::from_value(caddy)?,
                pools: vec![],
                dns: None,
                certificate_scopes: Vec::new(),
            },
            previous_leaf: None,
            leaf: serde_json::from_value(leaf)?,
            root_certificate: self.root.pem().to_owned(),
            ssh: serde_json::from_value(ssh)?,
            probe_ssh: self.probe_ssh,
        };
        let payload = route_plan::build_clustered(
            &input,
            &Clustered {
                router: self.router,
                nodes,
                leaves,
            },
        )?;
        Ok(Some(serde_json::from_str(&serde_json::to_string(
            &payload,
        )?)?))
    }
}

#[derive(laravel::db::FromRow)]
struct Vpn {
    id: i64,
}

/// Add the same Route plan to the clone create envelope and its direct
/// provisioning input. The caller owns Route reservation and publication holds.
#[allow(
    dead_code,
    reason = "The Conn create admission composes its prepared intent"
)]
pub(crate) async fn attach_to_create(
    capture: Capture<'_>,
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
    intent: &mut serde_json::Value,
) -> laravel::Result<()> {
    let invalid = || crate::engine::fail("engine.instance_plan_mismatch");
    if intent["route_id"].as_i64() != Some(route)
        || intent["instance_id"].as_i64() != Some(instance)
        || !intent["direct_provisioning"].is_object()
    {
        return Err(invalid());
    }
    let Some(publication) = capture.plan(tx, route, instance).await? else {
        return Ok(());
    };
    let fields = intent.as_object_mut().ok_or_else(invalid)?;
    if publication.keys().any(|key| fields.contains_key(key)) {
        return Err(invalid());
    }
    fields.extend(publication);
    intent["direct_provisioning"]["route"] = intent["route_create"].clone();
    Ok(())
}

#[derive(laravel::db::FromRow)]
struct StoredRoute {
    sites_published: bool,
    publication: String,
    node_id: Option<i64>,
    cluster_id: Option<i64>,
    transition_node_id: Option<i64>,
    transition_cluster_id: Option<i64>,
    replaces_route_id: Option<i64>,
    replaced_by_route_id: Option<i64>,
}

#[allow(dead_code, reason = "The Conn aliases consume all publication inputs")]
pub(crate) struct RouteRenders {
    pub(crate) previous: serde_json::Value,
    pub(crate) proposed: serde_json::Value,
    pub(crate) leaf: RouteLeaf,
    pub(crate) before_scopes: Vec<String>,
    pub(crate) after_scopes: Vec<String>,
}

#[allow(dead_code, reason = "The Conn aliases consume these catalog renders")]
pub(crate) async fn renders(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
    config: Config<'_>,
    contributions: Contributions,
    certificate_node: &CertificateNode<'_>,
    root: &PublicRoot,
) -> laravel::Result<Option<RouteRenders>> {
    let invalid = || crate::route_engine::invalid("caddy.route_catalog_unavailable");
    let stored = tx
        .query(
            "select sites_published,publication,node_id,cluster_id,
        transition_node_id,transition_cluster_id,replaces_route_id,replaced_by_route_id
        from routes where id=? and kind='app'",
        )
        .bind(route)
        .select_one_as::<StoredRoute>()
        .await?
        .ok_or_else(invalid)?;
    if stored.sites_published {
        return Ok(None);
    }
    if stored.publication != "private"
        || stored.cluster_id.is_some()
        || stored.transition_node_id.is_some()
        || stored.transition_cluster_id.is_some()
        || stored.replaces_route_id.is_some()
        || stored.replaced_by_route_id.is_some()
    {
        return Err(crate::route_plan::unavailable());
    }
    let Some(node) = stored.node_id else {
        return Err(invalid());
    };
    let sole_target = tx
        .query(
            "select i.id from route_targets t join instances i on i.id=t.instance_id
        join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
        where t.route_id=? and i.node_id=? and r.clone_source_instance_id is not null
        and i.status in ('reserved','source_resolved')
        and (select count(*) from route_targets where route_id=t.route_id)=1",
        )
        .bind(route)
        .bind(node)
        .scalar::<i64>()
        .await?;
    if sole_target != Some(instance) {
        return Err(invalid());
    }
    let mut site = checkout::placed(tx, route, instance, checkout::WorkloadSite::Instance)
        .await?
        .filter(|site| site.node_id == node && node == certificate_node.id)
        .ok_or_else(invalid)?;
    crate::route_publication::catalog_routes::attach_websocket(
        tx,
        route,
        std::slice::from_mut(&mut site),
    )
    .await?;
    let scope = site.leaf_scope().ok_or_else(invalid)?;
    let leaf = certificates::route_leaf(certificate_node, scope, &site.domain, root)?;
    let catalog =
        StoredCatalog::capture_with_contributions(tx, node, config, contributions).await?;
    let previous = catalog.render_stored()?;
    let mut before_scopes: Vec<String> = catalog
        .routes()
        .iter()
        .filter_map(|site| site.leaf_scope().map(str::to_owned))
        .collect();
    before_scopes.sort();
    before_scopes.dedup();
    let mut sites = catalog.routes().to_vec();
    if let Some(previous) = sites
        .iter_mut()
        .find(|previous| previous.domain == site.domain)
    {
        *previous = site;
    } else {
        sites.push(site);
    }
    let mut after_scopes: Vec<String> = sites
        .iter()
        .filter_map(|site| site.leaf_scope().map(str::to_owned))
        .collect();
    after_scopes.sort();
    after_scopes.dedup();
    let proposed = catalog.render(&sites, &catalog.certificates)?;
    Ok(Some(RouteRenders {
        previous,
        proposed,
        leaf,
        before_scopes,
        after_scopes,
    }))
}

impl RouteRenders {
    /// Build the native Route payload from the captured container renders.
    /// Container publication adds no Node PHP pools or checkout ACLs.
    #[allow(
        dead_code,
        reason = "The Conn aliases compose the resulting Route payload"
    )]
    pub(crate) fn plan(
        self,
        route: i64,
        instance: i64,
        root: &PublicRoot,
        pools: Vec<(String, String)>,
        ssh: crate::route_plan::Ssh,
        probe_ssh: crate::route_plan::Ssh,
    ) -> laravel::Result<serde_json::Map<String, serde_json::Value>> {
        use crate::route_plan::{Input, Snapshot, build};

        let input = Input {
            route,
            instance,
            domain: self.leaf.domain.clone(),
            checkout: String::new(),
            relative_root: String::new(),
            application: String::new(),
            laravel: false,
            container: true,
            wake: false,
            serving_nodes: vec![self.leaf.placement.node_id],
            ingress: None,
            readonly_vpn: None,
            before: Snapshot {
                caddy: serde_json::from_value(self.previous)?,
                pools: pools.clone(),
                dns: None,
                certificate_scopes: self.before_scopes,
            },
            after: Snapshot {
                caddy: serde_json::from_value(self.proposed)?,
                pools,
                dns: None,
                certificate_scopes: self.after_scopes,
            },
            previous_leaf: None,
            leaf: self.leaf,
            root_certificate: root.pem().to_owned(),
            ssh,
            probe_ssh,
        };
        let payload = build(&input)?;
        Ok(serde_json::from_str(&serde_json::to_string(&payload)?)?)
    }
}
