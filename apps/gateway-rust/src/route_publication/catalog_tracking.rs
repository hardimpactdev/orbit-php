use std::net::Ipv4Addr;

use laravel::db::AnyTransaction;

use super::caddy::{
    RouteSite, WebSocketAttachment,
    tracking::{TrackingIngress, TrackingRoute, TrackingRouter},
};
use crate::route_engine::invalid;

#[derive(laravel::db::FromRow)]
struct StoredTracking {
    id: i64,
    domain: String,
    sites_published: bool,
    status: String,
    publication: String,
    replacement_step: Option<String>,
    node_id: Option<i64>,
    cluster_id: Option<i64>,
    transition_node_id: Option<i64>,
    transition_cluster_id: Option<i64>,
    cluster_active: bool,
}

#[derive(laravel::db::FromRow)]
struct Address {
    id: i64,
    status: String,
    lan_ip: Option<String>,
    wireguard_ip: Option<String>,
}

impl Address {
    fn router(self, cluster_router: bool) -> Option<TrackingRouter> {
        let wireguard = self.wireguard_ip.filter(|v| !v.is_empty())?;
        let ingress_upstream = self.lan_ip.filter(|v| !v.is_empty()).unwrap_or(wireguard);
        Some(TrackingRouter {
            node: self.id,
            cluster_router,
            ingress_upstream,
        })
    }

    fn ingress(self) -> laravel::Result<TrackingIngress> {
        Ok(TrackingIngress {
            node: self.id,
            lan: ip(self.lan_ip.as_deref())?,
            wireguard: ip(self.wireguard_ip.as_deref())?,
        })
    }
}

fn ip(address: Option<&str>) -> laravel::Result<Option<Ipv4Addr>> {
    address
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse()
                .map_err(|_| invalid("caddy.listen_unavailable"))
        })
        .transpose()
}

async fn assigned(
    tx: &mut AnyTransaction<'_>,
    node: Option<i64>,
    cluster: Option<i64>,
    ingress: bool,
) -> laravel::Result<Option<Address>> {
    tx.query(
        "select n.id,n.status,n.lan_ip,n.wireguard_ip from nodes n
         where n.id=coalesce(?, (select r.node_id from node_roles r where r.cluster_id=?
           and ( (?=0 and r.role='router' and r.status='active')
              or (?=1 and r.role='ingress' and (r.status in ('active','provisioning')
                    or (r.status='failed' and r.failed_step like 'converge:%'))))
           order by r.id limit 1))",
    )
    .bind(node)
    .bind(cluster)
    .bind(ingress)
    .bind(ingress)
    .select_one_as()
    .await
}

pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    node: i64,
) -> laravel::Result<Vec<RouteSite>> {
    capture_on_node(tx, route, node, false).await
}

pub(super) async fn capture_confirmed(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    node: i64,
) -> laravel::Result<Vec<RouteSite>> {
    capture_on_node(tx, route, node, true).await
}

async fn capture_on_node(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    node: i64,
    confirmed: bool,
) -> laravel::Result<Vec<RouteSite>> {
    let stored = tx.query(
        "select r.id,r.domain,r.sites_published,r.status,r.publication,r.replacement_step,r.node_id,
            r.cluster_id,r.transition_node_id,r.transition_cluster_id,coalesce(c.state='active',0) as cluster_active
         from routes r left join clusters c on c.id=r.cluster_id where r.id=?",
    ).bind(route).select_one_as::<StoredTracking>().await?
        .ok_or_else(|| invalid("caddy.route_catalog_unavailable"))?;
    if (!stored.sites_published && !confirmed) || stored.status == "retiring" {
        return Ok(Vec::new());
    }
    let upstream = tx.query(
        "select n.wireguard_ip from nodes n where n.status='active' and nullif(n.wireguard_ip,'') is not null
         and n.id=(select r.node_id from node_roles r where r.role='analytics'
            and r.status in ('active','provisioning') order by r.status='active' desc,r.id limit 1)",
    ).scalar::<String>().await?.map(|address| format!("{address}:8000"));
    let router = assigned(tx, stored.node_id, stored.cluster_id, false).await?;
    let public = stored.publication == "public"
        && stored.node_id.is_none()
        && stored.cluster_active
        && matches!(stored.status.as_str(), "active" | "activating")
        && matches!(
            stored.replacement_step.as_deref(),
            Some("public-activated" | "ingress-firewall" | "cleanup")
        )
        && router
            .as_ref()
            .is_some_and(|router| router.status == "active");
    let ingress = if public {
        assigned(tx, None, stored.cluster_id, true)
            .await?
            .filter(|node| node.status == "active")
            .map(Address::ingress)
            .transpose()?
    } else {
        None
    };
    let mut secondary = Vec::new();
    if stored.replacement_step.as_deref() != Some("cleanup")
        && let Some(previous) = assigned(
            tx,
            stored.transition_node_id,
            stored.transition_cluster_id,
            false,
        )
        .await?
        .and_then(|host| host.router(stored.transition_cluster_id.is_some()))
    {
        secondary.push(previous);
    }
    secondary.extend(
        super::catalog_router::secondary(tx, stored.cluster_id)
            .await?
            .into_iter()
            .map(|role| TrackingRouter {
                node: role.node,
                cluster_router: true,
                ingress_upstream: role.upstream,
            }),
    );
    let router = router.and_then(|host| host.router(stored.cluster_id.is_some()));
    let mut sites = TrackingRoute {
        id: stored.id,
        domain: &stored.domain,
        sites_published: stored.sites_published || confirmed,
        retiring: false,
        analytics_upstream: upstream.as_deref(),
        router: router.as_ref(),
        ingress: ingress.as_ref(),
        secondary: &secondary,
    }
    .sites_on(node);
    if !sites.is_empty() {
        let websocket = tx.query(
            "select a.key, a.app_id from websocket_app_targets t join websocket_apps a on a.id=t.websocket_app_id
             where t.route_id=? order by t.id limit 1",
        ).bind(route).select_one_as::<WebSocket>().await?;
        if let Some(websocket) = websocket {
            for site in &mut sites {
                site.websocket = Some(WebSocketAttachment {
                    key: websocket.key.clone(),
                    app_id: websocket.app_id.clone(),
                });
            }
        }
    }
    Ok(sites)
}

#[derive(laravel::db::FromRow)]
struct WebSocket {
    key: String,
    app_id: String,
}
