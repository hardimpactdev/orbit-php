//! Shared Route publication checks for Gateway admissions.
pub mod caddy;
pub mod catalog;
pub(crate) mod catalog_app;
mod catalog_proxy;
mod catalog_router;
pub(crate) mod catalog_routes;
mod catalog_tracking;
pub mod certificates;
pub mod checkout;
mod container_site;
pub mod contributions;
pub mod dns;
pub mod topology;

use std::{collections::BTreeSet, io::Write as _, net::Ipv4Addr, path::PathBuf, time::Duration};

use laravel::db::AnyTransaction;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::route_engine::{invalid, openssl, text};

/// Check both kinds of publication hold in the caller's admission transaction.
pub(crate) async fn held(tx: &mut AnyTransaction<'_>, node: i64) -> laravel::Result<bool> {
    Ok(tx
        .query(
            "select operation_id from route_publication_holds where node_id = ? union all
             select operation_id from route_withdrawal_holds where node_id = ? limit 1",
        )
        .bind(node)
        .bind(node)
        .scalar::<i64>()
        .await?
        .is_some())
}

/// Reserve the Node for the admitted Operation in the same writer transaction.
pub(crate) async fn acquire(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    node: i64,
    at: &str,
) -> laravel::Result<()> {
    tx.query(
        "insert into route_publication_holds (node_id,operation_id,created_at) values (?, ?, ?)",
    )
    .bind(node)
    .bind(operation)
    .bind(at)
    .statement()
    .await?;
    Ok(())
}

/// Discover stored Routes eligible to contribute sites, in catalog order.
pub async fn discover_route_ids(
    tx: &mut AnyTransaction<'_>,
    node_id: Option<i64>,
) -> laravel::Result<Vec<i64>> {
    #[derive(laravel::db::FromRow)]
    struct RouteId {
        id: i64,
    }

    // A replacement under preparation can render before it becomes authoritative.
    // Once a transfer cuts over, its retiring source must leave the fresh catalog.
    let rows = tx
        .query(
            "with router_progress as (
                 select id, cluster_id, node_id, status, failed_step, error_code,
                        substr(failed_step,1,9) = 'rollback:' as restoring,
                        case replacement_step_name
                          when 'router-certificate' then 1 when 'firewall-policy' then 2
                          when 'workload-verify' then 3 when 'router-caddy' then 4
                          when 'dns-publication' then 5 when 'database' then 6 when 'cleanup' then 7
                        end as step_rank
                 from (
                     select *, case when substr(failed_step,1,9) = 'rollback:'
                                    then substr(failed_step,10) else failed_step end as replacement_step_name
                     from node_roles where role = 'router' and cluster_id is not null
                 )
             ),
             scoped_node as (select ? as id)
             select r.id from routes r cross join scoped_node n
             where (r.sites_published = 1 or (r.status = 'pending' and r.replaces_route_id is not null))
               and (r.status <> 'retiring'
                 or (r.replacement_step = 'database-cutover' and exists (
                     select 1 from routes replacement
                     where replacement.id = r.replaced_by_route_id
                       and replacement.replacement_step = 'database-cutover'
                 ))
                 or (r.replaced_by_route_id is null and not exists (
                     select 1 from instance_transfers transfer
                     where transfer.source_route_id = r.id and transfer.cutover_at is not null
                       and transfer.source_route_id <> transfer.destination_route_id
                 )))
               and (n.id is null or r.node_id = n.id or r.transition_node_id = n.id
                 or exists (
                     select 1 from route_targets t join instances i on i.id = t.instance_id
                     where t.route_id = r.id and i.node_id = n.id
                 )
                 or exists (
                     select 1 from node_roles role where role.node_id = n.id and (
                         (role.role = 'router' and role.status = 'active'
                            and role.cluster_id in (r.cluster_id, r.transition_cluster_id))
                         or (role.role = 'ingress' and role.cluster_id = r.cluster_id and (
                             role.status in ('active', 'provisioning')
                             or (role.status = 'failed' and role.failed_step like 'converge:%')
                         ))
                     )
                 )
                 or exists (
                     select 1 from instance_removal_members m where m.route_id = r.id and m.node_id = n.id
                        and m.row_deleted_at is null and m.abandoned_at is null
                 )
                 or exists (
                     select 1 from router_progress p where p.cluster_id = r.cluster_id and p.node_id = n.id
                       and (
                         (p.status = 'removing' and p.failed_step is null and (
                             select active.step_rank from router_progress active where active.cluster_id = p.cluster_id
                               and active.status = 'active' order by active.id desc limit 1
                         ) >= 6)
                         or (p.status in ('provisioning', 'failed') and p.step_rank is not null and (
                             (p.restoring and p.status = 'provisioning')
                             or (not p.restoring and (
                                 (p.error_code is null and p.step_rank >= 3)
                                 or (p.error_code is not null and p.step_rank > 5)
                             ))
                         ))
                       )
                 ))
             order by r.id",
        )
        .bind(node_id)
        .select_as::<RouteId>()
        .await?;
    Ok(rows.into_iter().map(|route| route.id).collect())
}

/// Verify the rendered configuration against its version and listener metadata.
pub(crate) fn validate_caddy_snapshot(caddy: &Value) -> laravel::Result<(&str, String)> {
    let content = text(caddy, "content")?;
    let hash = hex::encode(Sha256::digest(content.as_bytes()));
    let addresses = caddy["listen_addresses"].as_array();
    if !content.starts_with("# Managed by Orbit: Node Caddy build\n")
        || caddy["version"] != hash[..32]
        || caddy["unserved"].as_bool().is_none()
        || addresses.is_none_or(|rows| {
            rows.iter().any(|row| {
                row.as_str()
                    .is_none_or(|ip| ip.parse::<std::net::Ipv4Addr>().is_err())
            })
        })
    {
        return Err(invalid("caddy.input_invalid"));
    }
    Ok((content, hash))
}

/// Snapshot the public Route DTO under the writer transaction. The broadcaster
/// reads the outbox only after this transaction commits.
pub(crate) async fn stage_record(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    created: bool,
) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        stage_snapshot(tx, route, created).await?;
    }
    Ok(())
}

async fn stage_snapshot(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    created: bool,
) -> laravel::Result<()> {
    tx.query(
        "insert into rust_broadcast_outbox(event, channel, snapshot)
         select ?, 'orbit', json_object(
            'id', r.id, 'kind', r.kind, 'project_id', r.project_id, 'node_id', r.node_id,
            'cluster_id', r.cluster_id, 'generation_basis_node_id', r.generation_basis_node_id,
            'domain', r.domain, 'provenance', r.provenance, 'publication', r.publication,
            'status', r.status, 'failed_step', r.failed_step, 'error_code', r.error_code,
            'replaces_route_id', r.replaces_route_id, 'replaced_by_route_id', r.replaced_by_route_id,
            'replacement_step', r.replacement_step, 'target_set_step', r.target_set_step,
            'target', json_extract(targets.data, '$[0]'), 'targets', json(targets.data),
            'process_id', p.process_id, 'upstream', p.upstream,
            'analytics_instance_id', a.instance_id, 'web_root', r.web_root
         )
         from routes r
         join (select json_group_array(json_object('id',id,'instance_id',instance_id,'position',position)) data
             from (select id, instance_id, position from route_targets where route_id = ? order by position,id)) targets
         left join route_custom_proxies p on p.route_id = r.id
         left join route_analytics_trackings a on a.route_id = r.id
         where r.id = ?",
    )
    .bind(if created { "route.created" } else { "route.updated" })
    .bind(route)
    .bind(route)
    .statement()
    .await?;
    Ok(())
}

pub(crate) async fn stage_deletion(tx: &mut AnyTransaction<'_>, route: i64) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        tx.query(
            "insert into rust_broadcast_outbox(event, channel, snapshot)
             select 'route.deleted', 'orbit', json_object('id',id,'domain',domain)
             from routes where id = ?",
        )
        .bind(route)
        .statement()
        .await?;
    }
    Ok(())
}

/// Sign a checked Route CSR using the captured Gateway root.
pub(crate) async fn sign_leaf(domain: &str, request: &str, root: &str) -> laravel::Result<String> {
    if !crate::route_engine::valid_domain(domain) || request.len() > 4096 {
        return Err(invalid("certificate.request_invalid"));
    }
    let verified = openssl(
        &["req", "-noout", "-verify"],
        Some(request.as_bytes()),
        Duration::from_secs(10),
    )
    .await?;
    let verified_text = b"Certificate request self-signature verify OK";
    if !verified.status.success()
        || ![&verified.stdout, &verified.stderr]
            .into_iter()
            .any(|stream| stream.trim_ascii() == verified_text)
    {
        return Err(invalid("certificate.request_invalid"));
    }
    let inspected = openssl(
        &["req", "-noout", "-text", "-nameopt", "RFC2253"],
        Some(request.as_bytes()),
        Duration::from_secs(10),
    )
    .await?;
    let stdout = std::str::from_utf8(&inspected.stdout)
        .map_err(|_| invalid("certificate.request_invalid"))?;
    let field = |key| {
        stdout
            .lines()
            .map(str::trim)
            .filter_map(move |line| line.strip_prefix(key))
            .collect::<Vec<_>>()
    };
    let sans = stdout
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|pair| pair[0] == "X509v3 Subject Alternative Name:")
        .map(|pair| pair[1])
        .collect::<Vec<_>>();
    if !inspected.status.success()
        || field("Subject: ") != ["CN=Orbit"]
        || field("Public Key Algorithm: ") != ["rsaEncryption"]
        || field("Public-Key: ") != ["(2048 bit)"]
        || sans != [format!("DNS:{domain}")]
    {
        return Err(invalid("certificate.request_invalid"));
    }
    let home = gateway_home()?;
    let ca = home.join("ca/root.pem");
    let key = home.join("ca/root.key");
    if read_root_certificate(&ca).await? != root {
        return Err(invalid("certificate.root_changed"));
    }
    let mut ext =
        tempfile::NamedTempFile::new().map_err(|_| invalid("certificate.signer_unavailable"))?;
    writeln!(ext, "[leaf]\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:{domain}")
        .map_err(|_| invalid("certificate.signer_unavailable"))?;
    let mut serial = [0_u8; 16];
    getrandom::fill(&mut serial).map_err(|_| invalid("certificate.signer_unavailable"))?;
    let serial = format!("0x{}", hex::encode(serial));
    let out = openssl(
        &[
            "x509",
            "-req",
            "-CA",
            &ca.to_string_lossy(),
            "-CAkey",
            &key.to_string_lossy(),
            "-set_serial",
            &serial,
            "-days",
            "397",
            "-sha256",
            "-extensions",
            "leaf",
            "-extfile",
            &ext.path().to_string_lossy(),
        ],
        Some(request.as_bytes()),
        Duration::from_secs(10),
    )
    .await?;
    if !out.status.success() || !out.stdout.starts_with(b"-----BEGIN CERTIFICATE-----") {
        return Err(invalid("certificate.sign_failed"));
    }
    String::from_utf8(out.stdout).map_err(|_| invalid("certificate.sign_failed"))
}

/// Listener policy for a qualified Caddy site.
#[derive(Clone, Copy)]
pub enum CaddyListener {
    Public,
    Private,
    WireGuard,
    Bridge { client: Ipv4Addr },
}

pub struct CaddyNode<'a> {
    pub wireguard: Option<Ipv4Addr>,
    pub lan: Option<Ipv4Addr>,
    pub bridge: Option<Ipv4Addr>,
    pub vpn_subnet: &'a str,
    pub ingress: bool,
    pub expects_caddy: bool,
}

#[derive(Clone, Copy)]
pub struct CaddySite<'a> {
    pub source: &'a str,
    pub name: &'a str,
    pub hosts: &'a [&'a str],
    pub port: u16,
    pub body: &'a str,
    pub bind_placeholder: Option<&'a str>,
    pub unix_sockets: &'a [&'a str],
    pub listener: CaddyListener,
}

pub struct PublicationCapture {
    pub caddy: Value,
    pub root_certificate: String,
    pub root_sha256: String,
}

/// Capture the rendered catalog and public trust root under an admission writer.
/// Hold acquisition follows once the caller has reserved its Operation.
pub async fn capture_publication(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    node: &CaddyNode<'_>,
    sites: &[CaddySite<'_>],
) -> laravel::Result<PublicationCapture> {
    ensure_available(tx, node_id).await?;
    let caddy = render_caddy(node, sites)?;
    let root = certificates::PublicRoot::load(&gateway_home()?).await?;
    Ok(PublicationCapture {
        caddy,
        root_certificate: root.pem,
        root_sha256: root.sha256,
    })
}

async fn ensure_available(tx: &mut AnyTransaction<'_>, node_id: i64) -> laravel::Result<()> {
    if held(tx, node_id).await? {
        return Err(laravel::abort_with(409, "route.publication_held"));
    }
    Ok(())
}

fn gateway_home() -> laravel::Result<PathBuf> {
    std::env::var_os("ORBIT_HOME")
        .map(PathBuf::from)
        .ok_or_else(|| invalid("certificate.signer_unavailable"))
}

pub(crate) async fn read_root_certificate(path: &std::path::Path) -> laravel::Result<String> {
    tokio::fs::read_to_string(path)
        .await
        .map_err(|_| invalid("certificate.signer_unavailable"))
}

/// Assemble discovered sites in source order using the Node Caddy listener policy.
/// The caller provides all core and extension sites for the Node.
pub fn render_caddy(node: &CaddyNode<'_>, sites: &[CaddySite<'_>]) -> laravel::Result<Value> {
    let explicit = [
        node.wireguard,
        node.lan.filter(|lan| Some(*lan) != node.wireguard),
    ];
    let mut listeners = Vec::new();
    let mut addresses = BTreeSet::new();
    let mut content = String::from(
        "# Managed by Orbit: Node Caddy build\n{\n    auto_https disable_certs\n    order abort first\n    metrics {\n        per_host\n    }\n}\n",
    );

    for site in sites {
        let bindings: Vec<Ipv4Addr> = match site.listener {
            CaddyListener::Public => std::iter::once(Ipv4Addr::UNSPECIFIED)
                .chain(explicit.into_iter().flatten())
                .collect(),
            CaddyListener::Private if node.wireguard.is_some() => {
                explicit.into_iter().flatten().collect()
            }
            CaddyListener::Private => Vec::new(),
            CaddyListener::WireGuard => node.wireguard.into_iter().collect(),
            CaddyListener::Bridge { .. } => node.bridge.into_iter().collect(),
        };
        if bindings.is_empty() {
            return Err(invalid("caddy.listen_unavailable"));
        }

        for ip in &bindings {
            if !matches!(site.listener, CaddyListener::Bridge { .. })
                && !ip.is_unspecified()
                && !listeners.contains(ip)
            {
                listeners.push(*ip);
            }
            for host in site.hosts {
                if !addresses.insert(format!(
                    "{}:{} on {ip}",
                    host.to_ascii_lowercase(),
                    site.port
                )) {
                    return Err(invalid("caddy.address_conflict"));
                }
            }
        }
        for socket in site.unix_sockets {
            if !addresses.insert((*socket).to_owned()) {
                return Err(invalid("caddy.address_conflict"));
            }
        }

        let clients = match site.listener {
            CaddyListener::Private if node.ingress => {
                Some(format!("private_ranges 100.64.0.0/10 {}", node.vpn_subnet))
            }
            CaddyListener::WireGuard => Some(node.vpn_subnet.to_owned()),
            CaddyListener::Bridge { client } => Some(format!("{client}/32")),
            _ => None,
        };
        let body = site.bind_placeholder.map_or_else(
            || site.body.to_owned(),
            |placeholder| {
                let bind = bindings
                    .iter()
                    .map(Ipv4Addr::to_string)
                    .collect::<Vec<_>>()
                    .join(" ");
                site.body.replace(placeholder, &bind)
            },
        );
        let body = match clients {
            Some(clients) => guard_caddy_listeners(&body, &clients),
            None => body,
        };
        content.push_str(&format!(
            "\n# orbit: {} {}\n{}\n",
            site.source,
            site.name,
            body.trim_end_matches([' ', '\t', '\n', '\r', '\0', '\u{b}'])
        ));
    }
    let version = hex::encode(Sha256::digest(content.as_bytes()));
    Ok(serde_json::json!({
        "content": content,
        "version": &version[..32],
        "listen_addresses": listeners,
        "unserved": sites.is_empty() || !node.expects_caddy,
    }))
}

fn guard_caddy_listeners(body: &str, clients: &str) -> String {
    body.split('\n').map(|line| {
        let directive = line.trim_start_matches([' ', '\t']);
        if directive.strip_prefix("bind ").is_some_and(|bind| !bind.starts_with("unix/")) {
            let indent = &line[..line.len() - directive.len()];
            format!("{line}\n{indent}@orbit_outside not remote_ip {clients}\n{indent}abort @orbit_outside")
        } else {
            line.to_owned()
        }
    }).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_listener_policy_and_refuses_duplicate_addresses() -> laravel::Result<()> {
        let node = CaddyNode {
            wireguard: Some(Ipv4Addr::new(10, 44, 0, 2)),
            lan: Some(Ipv4Addr::new(192, 168, 1, 2)),
            bridge: Some(Ipv4Addr::new(10, 50, 0, 1)),
            vpn_subnet: "10.44.0.0/24",
            ingress: true,
            expects_caddy: true,
        };
        let site = CaddySite {
            source: "app-dev",
            name: "app-instance-1",
            hosts: &["app.orbit"],
            port: 443,
            body: "app.orbit {\n    bind @bind\n    bind unix//run/orbit/app.sock\n}\n",
            bind_placeholder: Some("@bind"),
            unix_sockets: &["unix//run/orbit/app.sock"],
            listener: CaddyListener::Private,
        };
        let rendered = render_caddy(&node, std::slice::from_ref(&site))?;
        let (content, _) = validate_caddy_snapshot(&rendered)?;
        assert_eq!(
            content,
            concat!(
                "# Managed by Orbit: Node Caddy build\n",
                "{\n    auto_https disable_certs\n    order abort first\n    metrics {\n        per_host\n    }\n}\n",
                "\n# orbit: app-dev app-instance-1\n",
                "app.orbit {\n    bind 10.44.0.2 192.168.1.2\n",
                "    @orbit_outside not remote_ip private_ranges 100.64.0.0/10 10.44.0.0/24\n",
                "    abort @orbit_outside\n    bind unix//run/orbit/app.sock\n}\n",
            ),
        );
        assert_eq!(
            rendered["listen_addresses"],
            json!(["10.44.0.2", "192.168.1.2"])
        );
        assert_eq!(rendered["unserved"], false);
        assert!(
            render_caddy(
                &node,
                &[
                    CaddySite {
                        hosts: &["APP.ORBIT"],
                        ..site
                    },
                    site
                ]
            )
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn route_discovery_keeps_live_replacements_and_omits_transferred_sources()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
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
            for sql in [
                "create table routes (id integer primary key, sites_published integer, status text,
                    replaces_route_id integer, replaced_by_route_id integer, replacement_step text,
                    node_id integer, transition_node_id integer, cluster_id integer, transition_cluster_id integer)",
                "create table node_roles (id integer primary key, role text, status text, cluster_id integer, node_id integer, failed_step text, error_code text)",
                "create table route_targets (route_id integer, instance_id integer)",
                "create table instances (id integer, node_id integer)",
                "create table instance_removal_members (route_id integer, node_id integer, row_deleted_at text, abandoned_at text)",
                "create table instance_transfers (source_route_id integer, destination_route_id integer, cutover_at text)",
                "insert into routes (id,sites_published,status,replaces_route_id,replaced_by_route_id,replacement_step) values
                    (1,1,'active',null,null,null),
                    (2,1,'retiring',null,3,'database-cutover'),
                    (3,1,'active',2,null,'database-cutover'),
                    (4,1,'retiring',null,null,null),
                    (5,1,'retiring',null,null,null),
                    (6,0,'pending',1,null,null),
                    (7,0,'failed',1,null,null),
                    (8,0,'pending',null,null,null),
                    (9,1,'retiring',null,7,'database-cutover')",
                "insert into instance_transfers values (4,1,'2026-01-01'), (5,5,'2026-01-01')",
                "update routes set cluster_id = 10 where id in (1,2,3)",
                "update routes set transition_node_id = 50 where id = 5",
                "insert into route_targets values (6,20)",
                "insert into instances values (20,50)",
                "insert into node_roles values
                    (1,'router','active',10,40,'database',null),
                    (2,'router','removing',10,51,null,null),
                    (3,'router','provisioning',10,52,'workload-verify',null),
                    (4,'router','failed',10,53,'dns-publication','route.failed'),
                    (5,'router','provisioning',10,54,'rollback:router-certificate',null)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            assert_eq!(discover_route_ids(&mut tx, None).await?, [1, 2, 3, 5, 6]);
            assert_eq!(discover_route_ids(&mut tx, Some(50)).await?, [5, 6]);
            for router in [40, 51, 52, 54] {
                assert_eq!(discover_route_ids(&mut tx, Some(router)).await?, [1, 2, 3]);
            }
            assert!(discover_route_ids(&mut tx, Some(53)).await?.is_empty());
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn route_record_preserves_target_order_and_transaction_boundary() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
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
            for schema in [
                "create table routes (id integer, kind text, project_id integer, node_id integer,
                    cluster_id integer, generation_basis_node_id integer, domain text, provenance text, publication text,
                    status text, failed_step text, error_code text, replaces_route_id integer, replaced_by_route_id integer,
                    replacement_step text, target_set_step text, web_root text)",
                "create table route_targets (route_id integer,id integer, instance_id integer, position integer)",
                "create table route_custom_proxies (route_id integer, process_id integer, upstream text)",
                "create table route_analytics_trackings (route_id integer, instance_id integer)",
                "create table rust_broadcast_outbox (event text, channel text, snapshot text)",
                "insert into routes (id,kind,domain,provenance,publication,status)
                    values (2,'app','example.orbit','explicit','private','pending')",
                "insert into route_targets values (2,4,8,1), (2,9,7,0), (2,3,6,0)",
            ] {
                db.query(schema).statement().await?;
            }

            let mut tx = db.begin().await?;
            stage_snapshot(&mut tx, 2, true).await?;
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from rust_broadcast_outbox").scalar::<i64>().await?, Some(0));

            let mut tx = db.begin().await?;
            stage_snapshot(&mut tx, 2, false).await?;
            tx.commit().await?;
            let snapshot = db.query("select snapshot from rust_broadcast_outbox where event='route.updated' and channel='orbit'")
                .scalar::<String>().await?.expect("committed snapshot");
            let data: Value = serde_json::from_str(&snapshot).expect("Route DTO JSON");
            assert_eq!(data["target"], json!({"id":3,"instance_id":6,"position":0}));
            assert_eq!(data["targets"], json!([
                {"id":3,"instance_id":6,"position":0},
                {"id":9,"instance_id":7,"position":0},
                {"id":4,"instance_id":8,"position":1}
            ]));
            assert_eq!(data["process_id"], Value::Null);
            assert_eq!(data["status"], "pending");
            Ok(())
        }).await
    }
}
