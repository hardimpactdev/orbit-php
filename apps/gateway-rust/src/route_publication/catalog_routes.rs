//! Stored Route catalog on the same connection as the admission writer.

use laravel::db::AnyTransaction;

use super::{
    caddy::{RouteSite, WebSocketAttachment},
    checkout, discover_route_ids,
};
use crate::route_engine::invalid;

pub(super) const ELIGIBLE_INSTANCE: &str = "(i.status in ('active','source_resolved') or (i.clone_candidate_id is not null and i.clone_completed_at is null)
               or (i.status='reserved' and exists (select 1 from instance_runtimes runtime
                    where runtime.instance_id=i.id and runtime.clone_source_instance_id is not null)))";

#[derive(laravel::db::FromRow)]
struct CheckoutTarget {
    instance_id: i64,
    eligible: i64,
}

pub(crate) async fn capture_caddy(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
) -> laravel::Result<Vec<RouteSite>> {
    let mut sites = capture(tx, node_id).await?;
    if tx.query("select id from routes where kind='analytics_tracking' and sites_published=0 and status<>'retiring' limit 1")
        .scalar::<i64>().await?.is_none() {
        return Ok(sites);
    }
    #[derive(laravel::db::FromRow)]
    struct Confirmed {
        id: i64,
    }
    let confirmed = tx
        .query(
            "select r.id from analytics_confirmed_caddy c join routes r on r.id=c.route_id
        where c.node_id=? and r.sites_published=0 and r.status<>'retiring' order by r.id",
        )
        .bind(node_id)
        .select_as::<Confirmed>()
        .await?;
    for route in confirmed {
        sites.extend(super::catalog_tracking::capture_confirmed(tx, route.id, node_id).await?);
    }
    Ok(sites)
}

/// Qualify every stored Route before a whole-Node publication. A Node with a Route
/// that the Rust projectors cannot resolve must retain its last published build.
pub(crate) async fn capture(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
) -> laravel::Result<Vec<RouteSite>> {
    let mut sites = Vec::new();
    for route in discover_route_ids(tx, Some(node_id)).await? {
        let kind = tx
            .query("select kind from routes where id=?")
            .bind(route)
            .scalar::<String>()
            .await?;
        match kind.as_deref() {
            Some("analytics_tracking") => {
                sites.extend(super::catalog_tracking::capture(tx, route, node_id).await?);
                continue;
            }
            Some("custom_proxy") => {
                sites.extend(super::catalog_proxy::capture(tx, route, node_id).await?);
                continue;
            }
            Some("app") => {}
            _ => return Err(invalid("caddy.route_catalog_unavailable")),
        }
        let standalone = tx
            .query(
                "select id from routes where id=? and kind='app' and publication='private'
                 and status='active' and sites_published=1 and node_id=?
                 and cluster_id is null and transition_node_id is null
                 and transition_cluster_id is null and replaces_route_id is null
                 and replaced_by_route_id is null",
            )
            .bind(route)
            .bind(node_id)
            .scalar::<i64>()
            .await?;
        let mut projected = if standalone.is_some() {
            vec![standalone_site(tx, route).await?]
        } else {
            super::catalog_app::capture(tx, route, node_id).await?
        };
        attach_websocket(tx, route, &mut projected).await?;
        sites.extend(projected);
    }
    Ok(sites)
}

pub(crate) async fn attach_websocket(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    sites: &mut [RouteSite],
) -> laravel::Result<()> {
    let binding = websocket(tx, route).await?;
    for site in sites {
        site.websocket = binding.clone();
    }
    Ok(())
}

pub(super) async fn websocket(
    tx: &mut AnyTransaction<'_>,
    route: i64,
) -> laravel::Result<Option<WebSocketAttachment>> {
    tx.query("select app.key,app.app_id from websocket_app_targets t join websocket_apps app on app.id=t.websocket_app_id
        where t.route_id=? order by t.id limit 1")
        .bind(route).select_one_as::<WebSocketAttachment>().await
}

async fn standalone_site(tx: &mut AnyTransaction<'_>, route: i64) -> laravel::Result<RouteSite> {
    let sql = format!(
            "select t.instance_id,case when {ELIGIBLE_INSTANCE} then 1 else 0 end as eligible from route_targets t join instances i on i.id=t.instance_id
             where t.route_id=? order by t.position,t.id",
        );
    let targets = tx
        .query(laravel::db::sqlx::AssertSqlSafe(sql))
        .bind(route)
        .select_as::<CheckoutTarget>()
        .await?;
    let [target] = targets.as_slice() else {
        return Err(invalid("caddy.route_catalog_unavailable"));
    };
    if target.eligible == 0 {
        return Err(invalid("caddy.route_catalog_unavailable"));
    }
    checkout::placed(
        tx,
        route,
        target.instance_id,
        checkout::WorkloadSite::Instance,
    )
    .await?
    .ok_or_else(|| invalid("caddy.route_catalog_unavailable"))
}
