//! Capture stored Node site sources for a whole-Node Caddy render.

use std::{net::Ipv4Addr, path::Path};

use laravel::db::AnyTransaction;
use serde_json::Value;

use super::{
    CaddyNode,
    caddy::{ActivationOrigin, Catalog, GatewaySite, MetricsSite, RouteSite, WebSocketSite},
    certificates::{CertificateMarkers, RoleCertificate},
    contributions::Contributions,
};
use crate::route_engine::invalid;

#[derive(Clone, Copy)]
pub struct Config<'a> {
    pub gateway_checkout: &'a str,
    pub gateway_web: &'a str,
    pub gateway_home: &'a Path,
    pub gateway_release_node: Option<i64>,
    pub websocket_port: u16,
    pub activation: Option<ActivationOrigin<'a>>,
}

#[derive(laravel::db::FromRow)]
struct Node {
    name: String,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
    instance_bridge: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Role {
    node_id: i64,
    role: String,
    status: String,
    failed_step: Option<String>,
    wireguard_ip: Option<String>,
}

impl Role {
    fn active_or_provisioning(&self) -> bool {
        matches!(self.status.as_str(), "active" | "provisioning")
    }

    fn serves(&self) -> bool {
        self.active_or_provisioning()
            || (self.status == "failed"
                && self
                    .failed_step
                    .as_deref()
                    .is_some_and(|step| step.starts_with("converge:")))
    }
}

/// A snapshot of the Node's stored attachments and role sites. Admissions can render
/// the same snapshot with replacement Route sites or prospective certificate markers.
pub struct StoredCatalog<'a> {
    config: Config<'a>,
    node_id: i64,
    wireguard: Option<Ipv4Addr>,
    lan: Option<Ipv4Addr>,
    bridge: Option<Ipv4Addr>,
    subnet: String,
    ingress: bool,
    expects_caddy: bool,
    gateway_hostname: Option<String>,
    prepared_gateway: bool,
    prepared_metrics: bool,
    metrics_upstreams: Vec<Option<String>>,
    service_metrics: Option<Ipv4Addr>,
    websocket: Option<WebSocketSite>,
    analytics: bool,
    pub certificates: CertificateMarkers,
    contributions: Contributions,
    routes: Vec<RouteSite>,
}

impl<'a> StoredCatalog<'a> {
    /// Capture built-in role sources and the extension descriptors for this Node.
    /// Use the same writer transaction for the stored Route and role projections.
    pub async fn capture(
        tx: &mut AnyTransaction<'_>,
        node_id: i64,
        config: Config<'a>,
    ) -> laravel::Result<Self> {
        let contributions = Contributions::read(node_id).await?;
        Self::capture_with_contributions(tx, node_id, config, contributions).await
    }

    /// Use the Node-bound contributions fetched from the worker before opening the writer.
    pub async fn capture_with_contributions(
        tx: &mut AnyTransaction<'_>,
        node_id: i64,
        config: Config<'a>,
        contributions: Contributions,
    ) -> laravel::Result<Self> {
        contributions.check_node(node_id)?;
        let routes = super::catalog_routes::capture_caddy(tx, node_id).await?;
        let mut catalog = Self::from_sources(tx, node_id, config, contributions).await?;
        catalog.routes = routes;
        Ok(catalog)
    }

    async fn from_sources(
        tx: &mut AnyTransaction<'_>,
        node_id: i64,
        config: Config<'a>,
        contributions: Contributions,
    ) -> laravel::Result<Self> {
        let node = tx
            .query("select name,wireguard_ip,lan_ip,instance_bridge from nodes where id=?")
            .bind(node_id)
            .select_one_as::<Node>()
            .await?
            .ok_or_else(|| invalid("caddy.node_missing"))?;
        let roles = tx
            .query(
                "select r.node_id,r.role,r.status,r.failed_step,n.wireguard_ip
            from node_roles r join nodes n on n.id=r.node_id order by r.id",
            )
            .select_as::<Role>()
            .await?;
        let local = |role: &str| {
            roles
                .iter()
                .any(|entry| entry.node_id == node_id && entry.role == role && entry.serves())
        };
        let release_node = config.gateway_release_node.or_else(|| {
            roles
                .iter()
                .find(|entry| entry.role == "gateway" && entry.status == "active")
                .map(|entry| entry.node_id)
        });
        let prepared = |marker: &str| {
            release_node == Some(node_id) && config.gateway_home.join(marker).is_file()
        };
        let certificates = CertificateMarkers::capture(tx, node_id).await?;
        let subnet = vpn_setting(tx, "vpn.subnet", "10.44.0.0/24").await?;
        let gateway_hostname = if local("gateway") {
            Some(format!(
                "{}.{}",
                node.name,
                vpn_setting(tx, "vpn.domain", "orbit").await?
            ))
        } else {
            None
        };
        let metrics_roles: Vec<_> = roles
            .iter()
            .filter(|role| role.role == "metrics" && role.serves())
            .collect();
        let metrics_upstreams = metrics_roles
            .iter()
            .map(|role| role.wireguard_ip.clone())
            .collect();
        let service_metrics = match metrics_roles.as_slice() {
            [metrics]
                if local("ingress")
                    && service_metrics_selected(tx, node_id, metrics.node_id).await? =>
            {
                address(metrics.wireguard_ip.as_deref())?
            }
            _ => None,
        };
        let websocket = if roles
            .iter()
            .any(|role| role.role == "websocket" && role.serves())
        {
            let gateway = roles
                .iter()
                .find(|role| role.role == "gateway" && role.status == "active");
            Some(WebSocketSite {
                port: config.websocket_port,
                gateway_address: address(gateway.and_then(|role| role.wireguard_ip.as_deref()))?
                    .map(Into::into),
            })
        } else {
            None
        };
        Ok(Self {
            config,
            node_id,
            wireguard: address(node.wireguard_ip.as_deref())?,
            lan: address(node.lan_ip.as_deref())?,
            bridge: bridge(node.instance_bridge.as_deref())?,
            subnet,
            ingress: local("ingress"),
            expects_caddy: roles.iter().any(|role| {
                role.node_id == node_id
                    && role.active_or_provisioning()
                    && matches!(
                        role.role.as_str(),
                        "gateway"
                            | "router"
                            | "ingress"
                            | "app-dev"
                            | "app-prod"
                            | "websocket"
                            | "analytics"
                            | "swamp"
                    )
            }),
            gateway_hostname,
            prepared_gateway: prepared("gateway-site-prepared"),
            prepared_metrics: prepared("gateway-metrics-prepared"),
            metrics_upstreams,
            service_metrics,
            websocket,
            analytics: local("analytics"),
            certificates,
            contributions,
            routes: Vec::new(),
        })
    }

    pub fn routes(&self) -> &[RouteSite] {
        &self.routes
    }

    pub fn render_stored(&self) -> laravel::Result<Value> {
        self.render(&self.routes, &self.certificates)
    }

    pub fn render(
        &self,
        routes: &[RouteSite],
        certificates: &CertificateMarkers,
    ) -> laravel::Result<Value> {
        if certificates.node_id() != self.node_id {
            return Err(invalid("caddy.input_invalid"));
        }
        let node = CaddyNode {
            wireguard: self.wireguard,
            lan: self.lan,
            bridge: self.bridge,
            vpn_subnet: &self.subnet,
            ingress: self.ingress,
            expects_caddy: self.expects_caddy,
        };
        let gateway = self
            .gateway_hostname
            .as_deref()
            .map(|hostname| GatewaySite {
                hostname,
                checkout: self.config.gateway_checkout,
                web_root: self.config.gateway_web,
                prepared: self.prepared_gateway,
            });
        let metrics = if gateway.is_some() && certificates.published(RoleCertificate::Metrics) {
            self.metrics_upstreams
                .iter()
                .map(|upstream| {
                    Ok(MetricsSite {
                        upstream: address(upstream.as_deref())?
                            .ok_or_else(|| invalid("caddy.listen_unavailable"))?,
                        gateway_checkout: self.config.gateway_checkout,
                        prepared: self.prepared_metrics,
                    })
                })
                .collect::<laravel::Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        self.contributions.with_sites(|contributions| {
            super::caddy::render_catalog(
                &node,
                &Catalog {
                    gateway,
                    metrics: &metrics,
                    service_metrics: self.service_metrics,
                    routes,
                    websocket: self.websocket,
                    analytics: self.analytics,
                    activation: self.config.activation,
                    contributions,
                },
                certificates,
            )
        })
    }
}

fn address(input: Option<&str>) -> laravel::Result<Option<Ipv4Addr>> {
    input
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse()
                .map_err(|_| invalid("caddy.listen_unavailable"))
        })
        .transpose()
}

fn bridge(input: Option<&str>) -> laravel::Result<Option<Ipv4Addr>> {
    let Some(input) = input.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let invalid_bridge = || invalid("caddy.listen_unavailable");
    let (address, prefix) = input.split_once('/').ok_or_else(invalid_bridge)?;
    let address: Ipv4Addr = address.parse().map_err(|_| invalid_bridge())?;
    let prefix = prefix
        .parse::<u32>()
        .ok()
        .filter(|n| *n < 31)
        .ok_or_else(invalid_bridge)?;
    let host_mask = u32::MAX >> prefix;
    Ok(Some(Ipv4Addr::from_bits(
        (address.to_bits() & !host_mask) + 1,
    )))
}

async fn vpn_setting(
    tx: &mut AnyTransaction<'_>,
    key: &str,
    default: &str,
) -> laravel::Result<String> {
    Ok(tx.query("select value from settings where scope_type='gateway' and scope_id=0 and key=? and is_secret=0")
        .bind(key).scalar::<String>().await?.unwrap_or_else(|| default.to_owned()))
}

async fn service_metrics_selected(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    metrics: i64,
) -> laravel::Result<bool> {
    let selected = tx.query("select n.id from nodes n
        where n.id=? and n.status='active' and n.platform='linux'
        and nullif(n.wireguard_ip,'') is not null and nullif(n.ssh_host_fingerprint,'') is not null
        and (n.id=? or coalesce((select case value when 'enabled' then 1 when 'disabled' then 0 end
            from settings where scope_type='node' and scope_id=n.id and key='metrics.exporter.preference' and is_secret=0),
            exists(select 1 from node_roles r where r.node_id=n.id and r.role not in ('agent','swamp') and r.status in ('active','provisioning'))))
        and exists(select 1 from routes r where r.status='active' and r.publication='public'
            and n.id=(select role.node_id from node_roles role where role.cluster_id=r.cluster_id and role.role='ingress'
                and (role.status in ('active','provisioning') or (role.status='failed' and role.failed_step like 'converge:%'))
                order by role.id limit 1))")
        .bind(node).bind(metrics).scalar::<i64>().await?;
    Ok(selected.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stored_role_sources_share_a_render_with_committed_extension_sites()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let home = tempfile::tempdir()?;
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for sql in include_str!("../../tests/fixtures/caddy-publication.sql").split(';') {
                if !sql.trim().is_empty() {
                    db.query(sql).statement().await?;
                }
            }
            for sql in [
                "alter table nodes add column ssh_host_fingerprint text",
                "alter table node_roles add column cluster_id integer",
                "create table routes (id integer primary key,domain text,status text,publication text,cluster_id integer,node_id integer,sites_published integer,replacement_step text,transition_node_id integer,transition_cluster_id integer)",
                "create table clusters (id integer,state text)",
                "create table websocket_app_targets (id integer,route_id integer,websocket_app_id integer)",
                "create table websocket_apps (id integer,key text,app_id text)",
                "insert into node_roles (id,node_id,role,status) values (8,11,'analytics','active')",
                "insert into routes values (22,'stats.fleet.test','active','private',null,10,1,null,null,null)",
            ] {
                db.query(sql).statement().await?;
            }
            db.query("insert into settings values (5,'gateway',0,'vpn.domain','fleet.test',0)")
                .statement().await?;
            db.query("update settings set value='published' where id=4").statement().await?;
            let config = Config {
                gateway_checkout: "/srv/gateway",
                gateway_web: "/srv/web",
                gateway_home: home.path(),
                gateway_release_node: Some(10),
                websocket_port: 8790,
                activation: None,
            };
            std::fs::write(home.path().join("gateway-site-prepared"), "")?;
            let contributions = Contributions::from_provider(10, br#"{
                "node_id":10,
                "sites":[{"source":"ai-router","name":"collector","listener":"wireguard","hosts":["collector.orbit"],"port":8443,
                "body":"https://collector.orbit:8443 {\n    bind __BIND__\n    respond 204\n}","bindPlaceholder":"__BIND__","unixSockets":[],"client":null}]
            }"#)?;
            let mut tx = db.begin().await?;
            let catalog = StoredCatalog::from_sources(&mut tx, 10, config, contributions).await?;
            let before = catalog.render(&[], &catalog.certificates)?;
            let tracking = super::super::catalog_tracking::capture(&mut tx, 22, 10).await?;
            let after = catalog.render(&tracking, &catalog.certificates)?;
            let before = before["content"].as_str().unwrap();
            let after = after["content"].as_str().unwrap();
            assert!(before.contains("gateway.fleet.test"));
            assert!(before.contains("import /etc/caddy/orbit-gateway-handlers.caddy"));
            assert!(before.contains("metrics.orbit"));
            assert!(before.contains("reverb.orbit"));
            assert!(before.contains("analytics.orbit"));
            assert!(after.contains("stats.fleet.test"));
            let extension = "# orbit: ai-router ";
            assert_eq!(before.split_once(extension).unwrap().1, after.split_once(extension).unwrap().1);
            Ok(())
        })
        .await
    }
}
