use std::net::Ipv4Addr;

use laravel::db::AnyTransaction;

use super::{
    caddy::RouteSite,
    checkout,
    topology::{self, AppRoute, Router, Site, Workload},
};
use crate::route_engine::invalid;

#[derive(laravel::db::FromRow)]
struct StoredRoute {
    id: i64,
    domain: String,
    status: String,
    publication: String,
    replacement_step: Option<String>,
    node_id: Option<i64>,
    cluster_id: Option<i64>,
    transition_node_id: Option<i64>,
    transition_cluster_id: Option<i64>,
    replaces_route_id: Option<i64>,
    replaced_by_route_id: Option<i64>,
    cluster_active: bool,
    has_live_removal: bool,
}

#[derive(laravel::db::FromRow)]
struct Host {
    id: i64,
    status: String,
    lan_ip: Option<String>,
    wireguard_ip: Option<String>,
}

impl Host {
    fn private_address(&self) -> Option<&str> {
        self.lan_ip
            .as_deref()
            .filter(|address| !address.is_empty())
            .or(self.wireguard_ip.as_deref())
    }
}

#[derive(laravel::db::FromRow)]
struct Target {
    instance_id: i64,
    node_id: i64,
    lan_ip: Option<String>,
    wireguard_ip: Option<String>,
}

pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    node: i64,
) -> laravel::Result<Vec<RouteSite>> {
    capture_state(tx, route, node, false).await
}

/// Render the prospective private Route while its clone and publication are reserved.
#[allow(
    dead_code,
    reason = "The Conn cluster publication capture consumes this projection"
)]
pub(crate) async fn capture_prospective(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    node: i64,
) -> laravel::Result<Vec<RouteSite>> {
    let mut sites = capture_state(tx, route, node, true).await?;
    if !sites.is_empty() {
        super::catalog_routes::attach_websocket(tx, route, &mut sites).await?;
    }
    Ok(sites)
}

async fn capture_state(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    node: i64,
    prospective: bool,
) -> laravel::Result<Vec<RouteSite>> {
    let mut stored = stored_route(tx, route).await?;
    if prospective
        && stored.status == "pending"
        && stored.publication == "private"
        && stored.cluster_id.is_some()
        && stored.node_id.is_none()
    {
        stored.status = "active".into();
    }
    let handover = stored.transition_node_id.is_some()
        || stored.transition_cluster_id.is_some()
        || stored.replaces_route_id.is_some()
        || stored.replaced_by_route_id.is_some()
        || !matches!(stored.status.as_str(), "active" | "activating")
        || stored.has_live_removal;
    if handover {
        return Err(unsupported());
    }
    project(tx, stored, node).await
}

async fn stored_route(tx: &mut AnyTransaction<'_>, route: i64) -> laravel::Result<StoredRoute> {
    tx.query(
        "select r.id,r.domain,r.status,r.publication,r.replacement_step,r.node_id,r.cluster_id,
            r.transition_node_id,r.transition_cluster_id,r.replaces_route_id,r.replaced_by_route_id,
            coalesce(c.state='active',0) as cluster_active,
            exists(select 1 from instance_removal_members m where m.route_id=r.id
                and m.row_deleted_at is null and m.abandoned_at is null) as has_live_removal
         from routes r left join clusters c on c.id=r.cluster_id where r.id=?",
    )
    .bind(route)
    .select_one_as::<StoredRoute>()
    .await?
    .ok_or_else(unsupported)
}

async fn project(
    tx: &mut AnyTransaction<'_>,
    route: StoredRoute,
    node: i64,
) -> laravel::Result<Vec<RouteSite>> {
    let sql = format!(
        "select i.id as instance_id,i.node_id,n.lan_ip,n.wireguard_ip
         from route_targets t join instances i on i.id=t.instance_id join nodes n on n.id=i.node_id
         where t.route_id=? and n.wireguard_ip is not null
           and {eligible}
         order by t.position,t.id",
        eligible = super::catalog_routes::ELIGIBLE_INSTANCE,
    );
    let targets = tx
        .query(laravel::db::sqlx::AssertSqlSafe(sql))
        .bind(route.id)
        .select_as::<Target>()
        .await?;
    let workloads: Vec<_> = targets
        .iter()
        .map(|target| Workload {
            instance: target.instance_id,
            node: target.node_id,
        })
        .collect();
    let router = tx.query(
        "select n.id,n.status,n.lan_ip,n.wireguard_ip from node_roles r join nodes n on n.id=r.node_id
         where r.role='router' and r.status='active' and r.cluster_id=? order by r.id limit 1",
    ).bind(route.cluster_id).select_one_as::<Host>().await?;
    let public = route.publication == "public"
        && route.node_id.is_none()
        && route.cluster_active
        && matches!(
            route.replacement_step.as_deref(),
            Some("public-activated" | "ingress-firewall" | "cleanup")
        )
        && router
            .as_ref()
            .is_some_and(|router| router.status == "active");
    let ingress = if public {
        tx.query(
            "select n.id from nodes n where n.status='active' and n.id=(
                select r.node_id from node_roles r where r.role='ingress' and r.cluster_id=?
                and (r.status in ('active','provisioning') or (r.status='failed' and r.failed_step like 'converge:%'))
                order by r.id limit 1)",
        ).bind(route.cluster_id).scalar::<i64>().await?
    } else {
        None
    };
    let placement = AppRoute {
        targets: &workloads,
        router: router.as_ref().map(|host| Router {
            node: host.id,
            wireguard: host
                .wireguard_ip
                .as_deref()
                .and_then(|address| address.parse::<Ipv4Addr>().ok()),
        }),
        ingress,
        workload_certificate_staged: true,
        router_certificate_staged: true,
        authoritative: true,
        has_live_removal: false,
    };
    let result = topology::project(&placement);
    let mut sites = Vec::new();
    for site in result {
        if let Some(site) = materialize(tx, &route, &targets, router.as_ref(), node, site).await? {
            sites.push(site);
        }
    }
    if !sites.iter().any(|site| !site.public_listener) {
        for secondary in super::catalog_router::secondary(tx, route.cluster_id)
            .await?
            .into_iter()
            .filter(|secondary| secondary.node == node)
        {
            let alternative = AppRoute {
                router: Some(Router {
                    node,
                    wireguard: Some(secondary.wireguard),
                }),
                ..placement
            };
            for site in topology::project(&alternative) {
                if !matches!(site,
                    Site::Router { node: host, public: false, .. }
                    | Site::Pool { node: host, .. }
                    | Site::Unavailable { node: host } if host == node)
                {
                    continue;
                }
                if let Some(mut site) = materialize(tx, &route, &targets, None, node, site).await? {
                    site.secondary = true;
                    sites.push(site);
                }
            }
            if sites.iter().any(|site| !site.public_listener) {
                break;
            }
        }
    }
    Ok(sites)
}

async fn materialize(
    tx: &mut AnyTransaction<'_>,
    route: &StoredRoute,
    targets: &[Target],
    router: Option<&Host>,
    node: i64,
    site: Site,
) -> laravel::Result<Option<RouteSite>> {
    let router_scope = || format!("route-{}-router", route.id);
    let ingress_scope = || format!("route-{}-ingress", route.id);
    let base = |scope| RouteSite {
        node_id: node,
        scope,
        domain: route.domain.clone(),
        ..RouteSite::default()
    };
    let projected = match site {
        Site::Workload { target, public } if target.node == node => {
            let mut site = checkout::placed(
                tx,
                route.id,
                target.instance,
                checkout::WorkloadSite::Instance,
            )
            .await?
            .ok_or_else(unsupported)?;
            if public {
                site.scope = ingress_scope();
                site.cluster_router = router.is_some_and(|router| router.id == node);
                site.public_listener = true;
                site.preserve_forwarded_identity = true;
                // Public app Routes target production workloads.
                if site.local_http_upstream.is_some() {
                    return Err(unsupported());
                }
                site.vite_port = None;
                site.local_http_upstream = None;
                site.dev_upstream = None;
                site.vite_upstream = None;
                site.asleep_marker = None;
            }
            site
        }
        Site::Router {
            node: host,
            targets: remote,
            public,
            public_upstream,
        } if host == node => RouteSite {
            cluster_router: true,
            public_listener: public,
            upstreams: upstreams(targets, &remote),
            preserve_forwarded_identity: public,
            upstream_system_roots: public_upstream,
            ..base(if public {
                ingress_scope()
            } else {
                router_scope()
            })
        },
        Site::Pool {
            node: host,
            local,
            remote,
        } if host == node => {
            let first = local.first().ok_or_else(unsupported)?;
            let mut site = checkout::placed(
                tx,
                route.id,
                first.instance,
                checkout::WorkloadSite::RouterPool,
            )
            .await?
            .ok_or_else(unsupported)?;
            if site.certificate_scope.is_some() {
                return Err(unsupported());
            }
            site.scope = router_scope();
            site.cluster_router = true;
            site.upstreams = upstreams(targets, &remote);
            site.local_unix_upstream =
                Some(format!("unix//run/orbit/route-{}-local.sock", route.id));
            site
        }
        Site::Unavailable { node: host } if host == node => RouteSite {
            cluster_router: true,
            unavailable: true,
            ..base(router_scope())
        },
        Site::Ingress { node: host } if host == node => RouteSite {
            public_listener: true,
            upstreams: vec![
                router
                    .and_then(Host::private_address)
                    .ok_or_else(unsupported)?
                    .to_owned(),
            ],
            preserve_forwarded_identity: true,
            upstream_system_roots: true,
            ..base(ingress_scope())
        },
        _ => return Ok(None),
    };
    Ok(Some(projected))
}

fn upstreams(targets: &[Target], workloads: &[Workload]) -> Vec<String> {
    workloads
        .iter()
        .filter_map(|workload| {
            let target = targets
                .iter()
                .find(|target| target.instance_id == workload.instance)?;
            target
                .lan_ip
                .as_deref()
                .filter(|address| !address.is_empty())
                .or(target.wireguard_ip.as_deref())
                .filter(|address| !address.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

fn unsupported() -> laravel::Error {
    invalid("caddy.route_catalog_unavailable")
}
