use crate::route_publication::{
    CaddyNode,
    caddy::{ActivationOrigin, Catalog, render_catalog},
    certificates::CertificateMarkers,
};

use crate::route_publication::{caddy::RouteSite, catalog_routes::capture};
use laravel::db::AnyTransaction;

async fn with_catalog(
    test: impl AsyncFnOnce(&mut AnyTransaction<'_>) -> laravel::Result<()>,
) -> laravel::Result<()> {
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
            "create table routes (id integer primary key,node_id integer,domain text,kind text,publication text,cluster_id integer,web_root text, status text, sites_published integer, transition_node_id integer, transition_cluster_id integer, replaces_route_id integer, replaced_by_route_id integer, replacement_step text)",
            "create table route_targets (route_id integer,instance_id integer,position integer,id integer)",
            "create table projects (id integer,root text)",
            "create table instances (id integer,node_id integer,project_id integer,checkout_path text,root text,selected_php_version text,development_release_layout integer,vite_port integer,status text,clone_candidate_id integer,clone_completed_at text)",
            "create table nodes (id integer,cluster_id integer,status text,lan_ip text,wireguard_ip text,tld text,wireguard_public_key text)",
            "create table node_roles (node_id integer,role text,id integer,status text,cluster_id integer,failed_step text,error_code text)",
            "create table instance_runtimes (instance_id integer, clone_source_instance_id integer, bridge_address text, t3_port integer)",
            "alter table instances add column ssr_port integer",
            "create table operations (id integer primary key,target_type text,target_id integer,kind text,status text,result text)",
            "create table processes (id integer primary key,owner_type text,owner_id integer,status text,runtime_config text)",
            "create table websocket_app_targets (id integer,route_id integer,websocket_app_id integer)",
            "create table websocket_apps (id integer,key text,app_id text)",
            "create table settings (key text,scope_type text,scope_id integer,value text)",
            "create table instance_removal_members (route_id integer,node_id integer,row_deleted_at text,abandoned_at text)",
            "create table instance_transfers (source_route_id integer,destination_route_id integer,cutover_at text)",
            "insert into routes values (6,2,'secondary.test','app','private',null,'docs/public','active',1,null,null,null,null,null)",
            "insert into route_targets values (6,4,0,1)",
            "insert into projects values (1,'public')",
            "insert into instances values (4,2,1,'/srv/checkout',null,'8.5',1,null,'active',null,null,null)",
            "create table clusters (id integer,state text,tld text)",
            "insert into clusters (id,state) values (1,'active')",
            "insert into nodes (id,cluster_id,status,lan_ip,wireguard_ip) values (2,null,'active','192.0.2.2','10.44.0.2'), (9,1,'active','192.0.2.9','10.44.0.9')",
            "insert into node_roles values (2,'app-dev',1,'active',null,null,null)",
        ] {
            db.query(sql).statement().await?;
        }
        let mut tx = db.begin().await?;
        test(&mut tx).await
    }).await
}

async fn render(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    sites: &[RouteSite],
) -> laravel::Result<String> {
    let catalog = Catalog {
        routes: sites,
        gateway: None,
        metrics: &[],
        service_metrics: None,
        websocket: None,
        analytics: false,
        activation: Some(ActivationOrigin {
            origin: "https://gateway.orbit",
            host: "gateway.orbit",
        }),
        contributions: &[],
    };
    let node = CaddyNode {
        wireguard: Some("10.45.0.2".parse().unwrap()),
        lan: None,
        bridge: Some("10.253.1.1".parse().unwrap()),
        vpn_subnet: "10.45.0.0/24",
        ingress: sites.iter().any(|site| site.public_listener),
        expects_caddy: true,
    };
    let certificates = CertificateMarkers::capture(tx, node_id).await?;
    let caddy = render_catalog(&node, &catalog, &certificates)?;
    Ok(caddy["content"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn stored_secondary_checkout_uses_shared_caddy_renderer() -> laravel::Result<()> {
    with_catalog(async |tx| {
        let sites = capture(tx, 2).await?;
        let [site] = sites.as_slice() else { panic!("expected one checkout site") };
        let socket = site.php_socket.as_ref().unwrap();
        assert!(socket.starts_with("/run/php/orbit-app-instance-4-"));
        let bytes = render(tx, 2, &sites).await?;
        assert!(bytes.contains("/etc/caddy/orbit-certificates/route-6/current/cert.pem"));
        assert!(bytes.contains("root * /srv/checkout/current/docs/public"));
        assert!(bytes.contains(&format!("php_fastcgi unix/{socket}")));
        assert!(bytes.contains("resolve_root_symlink"));
        tx.query("update routes set node_id=null,cluster_id=1 where id=6")
            .statement().await?;
        tx.query("insert into node_roles values (9,'router',2,'active',1,null,null)")
            .statement().await?;
        let router = capture(tx, 9).await?;
        assert_eq!(router.len(), 1);
        assert_eq!(router[0].scope, "route-6-router");
        assert_eq!(router[0].upstreams, ["192.0.2.2"]);

        for sql in [
            "alter table instances add column production_home text",
            "alter table instances add column production_php_socket text",
            "alter table instances add column production_release text",
            "update instances set production_home='/srv/production/app',production_php_socket='/run/php/production.sock' where id=4",
            "update node_roles set role='app-prod' where node_id=2",
        ] {
            tx.query(sql).statement().await?;
        }
        let prod = capture(tx, 2).await?;
        assert_eq!(prod[0].production_instance_id, Some(4));
        assert_eq!(prod[0].checkout_path, "/srv/production/app/current");
        assert_eq!(prod[0].php_socket.as_deref(), Some("/run/php/production.46b42b42.sock"));
        assert!(render(tx, 2, &prod).await?.contains("php_fastcgi unix//run/php/production.46b42b42.sock"));
        tx.query("update routes set web_root='public' where id=6").statement().await?;
        assert_eq!(capture(tx, 2).await?[0].php_socket.as_deref(), Some("/run/php/production.sock"));
        tx.query("update routes set transition_node_id=9 where id=6").statement().await?;
        assert!(capture(tx, 2).await.is_err());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn whole_node_keeps_checkout_and_container_sites() -> laravel::Result<()> {
    with_catalog(async |tx| {
        for sql in [
            "insert into routes values (7,2,'clone.test','app','private',null,null,'active',1,null,null,null,null,null)",
            "insert into route_targets values (7,5,0,2)",
            "insert into instances values (5,2,1,'/srv/old',null,'8.5',0,5174,'reserved',null,null,null)",
            "insert into instance_runtimes values (5,4,'10.253.1.5',3801)",
            r#"insert into processes values (1,'instance',5,'active','{"preset":"vp-dev"}')"#,
        ] {
            tx.query(sql).statement().await?;
        }
        let sites = capture(tx, 2).await?;
        assert_eq!(sites.len(), 2);
        let container = &sites[1];
        assert_eq!(container.local_http_upstream.as_deref(), Some("10.253.1.5:8080"));
        assert_eq!(container.vite_upstream.as_deref(), Some("10.253.1.5:5174"));
        assert_eq!(container.dev_upstream, Some("10.253.1.5".parse().unwrap()));
        assert_eq!(container.asleep_marker.as_deref(), Some("/data/caddy/orbit/hibernation/app-instance-5.asleep"));
        let bytes = render(tx, 2, &sites).await?;
        for fragment in ["https://clone.test:444", "10.253.1.5:8080", "10.253.1.5:5174", "/srv/checkout/current/docs/public", "root /data/caddy/orbit/hibernation", "try_files /app-instance-5.asleep"] {
            assert!(bytes.contains(fragment), "missing {fragment}");
        }

        tx.query("update processes set status='removing' where id=1").statement().await?;
        tx.query("update instance_runtimes set t3_port=null where instance_id=5").statement().await?;
        let ordinary = capture(tx, 2).await?;
        assert!(ordinary[1].vite_upstream.is_none() && ordinary[1].dev_upstream.is_none());
        assert_eq!(ordinary[1].local_http_upstream.as_deref(), Some("10.253.1.5:8080"));

        tx.query("insert into operations values (1,'instance',5,'instance.migrate','running',null)").statement().await?;
        let sites = capture(tx, 2).await?;
        assert_eq!(sites[1].checkout_path, "/srv/old");
        assert!(sites[1].local_http_upstream.is_none());
        Ok(())
    }).await
}

#[tokio::test]
async fn bound_route_renders_reverb_on_separate_router_and_ingress() -> laravel::Result<()> {
    with_catalog(async |tx| {
        for sql in [
            "alter table instances add column production_home text",
            "alter table instances add column production_php_socket text",
            "alter table instances add column production_release text",
            "update instances set production_home='/srv/production/app',production_php_socket='/run/php/production.sock' where id=4",
            "update nodes set cluster_id=1 where id=2",
            "update node_roles set role='app-prod',cluster_id=1 where node_id=2",
            "update routes set node_id=null,cluster_id=1,publication='public',replacement_step='public-activated' where id=6",
            "insert into nodes (id,cluster_id,status,lan_ip,wireguard_ip) values (10,1,'active','192.0.2.10','10.44.0.10')",
            "insert into node_roles values (9,'router',2,'active',1,null,null),(10,'ingress',3,'active',1,null,null)",
            "insert into websocket_apps values (1,'app-key','app42')",
            "insert into websocket_app_targets values (1,6,1)",
        ] {
            tx.query(sql).statement().await?;
        }
        for (node_id,scope,upstream) in [(9,"route-6-router","192.0.2.2"), (10,"route-6-ingress","192.0.2.9")] {
            let sites = capture(tx, node_id).await?;
            assert_eq!(sites.len(), 1);
            assert_eq!(sites[0].scope, scope);
            assert_eq!(sites[0].upstreams, [upstream]);
            let bytes = render(tx, node_id, &sites).await?;
            let prospective = crate::route_publication::catalog_app::capture_prospective(tx, 6, node_id).await?;
            assert_eq!(render(tx, node_id, &prospective).await?, bytes);
            for fragment in ["/app/app-key","^/apps/app42/","reverse_proxy https://reverb.orbit:443"] {
                assert!(bytes.contains(fragment), "missing {fragment} on {scope}");
            }
        }
        Ok(())
    }).await
}

async fn assert_cluster_container_dns(shared_ingress: bool) -> laravel::Result<()> {
    use crate::{
        families::instance::alias_intents::route::capture_fleet_sites, route_publication::dns,
    };

    with_catalog(async |tx| {
        for sql in [
            "update nodes set cluster_id=1 where id=2",
            "update node_roles set cluster_id=1 where node_id=2",
            "insert into node_roles values (9,'router',2,'active',1,null,null)",
            "insert into routes values (7,null,'clone.test','app','private',1,null,'active',1,null,null,null,null,null)",
            "insert into route_targets values (7,5,0,2)",
            "insert into instances values (5,2,1,'/srv/old',null,'8.5',0,null,'active',null,null,null)",
            "insert into instance_runtimes values (5,4,'10.253.1.5',null)",
            "alter table routes add column failed_step text",
        ] {
            tx.query(sql).statement().await?;
        }
        if shared_ingress {
            tx.query("update routes set publication='public',replacement_step='public-activated' where id=7")
                .statement().await?;
            tx.query("insert into node_roles values (9,'ingress',3,'active',1,null,null)")
                .statement().await?;
        }
        let fleet = capture_fleet_sites(tx).await?;
        let sites: Vec<_> = fleet.iter().filter(|site| site.domain == "clone.test").collect();
        let [workload, router] = sites.as_slice() else { panic!("expected workload and Router sites") };
        assert_eq!(workload.node_id, 2);
        assert_eq!(workload.local_http_upstream.as_deref(), Some("10.253.1.5:8080"));
        assert_eq!(router.node_id, 9);
        assert_eq!(router.public_listener, shared_ingress);
        let sites: Vec<_> = sites.into_iter().map(dns::Site::from).collect();
        let publication = dns::capture(tx, &sites, &[]).await?;
        let answer = publication.records.lines().find(|line| line.starts_with("host-record=clone.test,"));
        assert_eq!(answer, Some("host-record=clone.test,10.44.0.9"));

        for sql in [
            "insert into nodes (id,cluster_id,status,lan_ip,wireguard_ip) values (3,1,'active','192.0.2.3','10.44.0.3')",
            "insert into node_roles values (3,'router',4,'provisioning',1,'router-caddy',null)",
        ] {
            tx.query(sql).statement().await?;
        }
        let fleet = capture_fleet_sites(tx).await?;
        let sites: Vec<_> = fleet.iter()
            .filter(|site| site.domain == "clone.test")
            .map(dns::Site::from)
            .collect();
        assert_eq!(sites.iter().map(|site| site.node).collect::<Vec<_>>(), [2, 3, 9]);
        assert!(sites[1].cluster_router && sites[1].secondary);
        let publication = dns::capture(tx, &sites, &[]).await?;
        assert!(publication.records.lines().any(|line| line == "host-record=clone.test,10.44.0.9"));

        tx.query("update node_roles set failed_step='dns-publication' where id=4").statement().await?;
        let publication = dns::capture(tx, &sites, &[]).await?;
        assert!(publication.records.lines().any(|line| line == "host-record=clone.test,10.44.0.3"));
        Ok(())
    }).await
}

#[tokio::test]
async fn cluster_container_dns_prefers_router() -> laravel::Result<()> {
    assert_cluster_container_dns(false).await
}

#[tokio::test]
async fn cluster_container_dns_prefers_colocated_ingress_router() -> laravel::Result<()> {
    assert_cluster_container_dns(true).await
}
