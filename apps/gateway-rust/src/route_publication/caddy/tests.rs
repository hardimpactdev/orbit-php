use std::{collections::BTreeMap, fs};

use super::*;
use crate::route_publication::certificates::{
    CertificateNode, PublicRoot, capture_role_plan, capture_route_leaves, changed_route_leaves,
    withdrawn_route_scopes,
};

const REFERENCE: &str = include_str!("../../../tests/fixtures/caddy-publication.json");
const SCHEMA: &str = include_str!("../../../tests/fixtures/caddy-publication.sql");
const ROOT: &str = include_str!("../../../tests/fixtures/publication-root.pem");

#[derive(Deserialize)]
struct Fixture<'a> {
    agent_sha256: &'a str,
    role_plans: Value,
    route_leaves: Value,
    #[serde(borrow)]
    cases: Vec<Case<'a>>,
}

#[derive(Deserialize)]
struct Case<'a> {
    name: &'a str,
    node_id: i64,
    wireguard: Ipv4Addr,
    lan: Ipv4Addr,
    bridge: Option<Ipv4Addr>,
    ingress: bool,
    plan: Option<&'a str>,
    #[serde(borrow)]
    catalog: Sources<'a>,
    expected: Value,
    contributions: Option<Value>,
}

#[derive(Deserialize)]
struct Sources<'a> {
    #[serde(borrow)]
    gateway: Option<GatewaySite<'a>>,
    #[serde(default, borrow)]
    metrics: Vec<MetricsSite<'a>>,
    service_metrics: Option<Ipv4Addr>,
    routes: Vec<RouteSite>,
    websocket: Option<WebSocketSite>,
    #[serde(default)]
    analytics: bool,
    activation: Option<ActivationOrigin<'a>>,
}

fn normalize_leaf(leaf: &mut Value) {
    let version = leaf.as_object_mut().unwrap().remove("version").unwrap();
    let version = version.as_str().unwrap();
    assert_eq!(version.len(), 16);
    assert!(
        version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
}

fn assert_caddy(name: &str, actual: &Value, expected: &Value) {
    let actual_bytes = actual["content"].as_str().unwrap();
    let expected_bytes = expected["content"].as_str().unwrap();
    if actual_bytes != expected_bytes {
        let line = actual_bytes
            .lines()
            .zip(expected_bytes.lines())
            .position(|(actual, expected)| actual != expected)
            .unwrap_or_else(|| {
                actual_bytes
                    .lines()
                    .count()
                    .min(expected_bytes.lines().count())
            });
        panic!(
            "{name}, Caddy line {}\nPHP  {:?}\nRust {:?}",
            line + 1,
            expected_bytes.lines().nth(line),
            actual_bytes.lines().nth(line)
        );
    }
    assert_eq!(actual, expected, "{name}");
}

#[tokio::test]
async fn certificate_capture_and_caddy_bytes_match_php_for_all_callers() -> laravel::Result<()> {
    let fixture: Fixture<'_> = serde_json::from_str(REFERENCE)?;
    let home = tempfile::tempdir()?;
    fs::create_dir(home.path().join("ca"))?;
    fs::write(home.path().join("ca/root.pem"), ROOT)?;
    let root = PublicRoot::load(home.path()).await?;
    assert_eq!(root.pem(), ROOT);
    let path = format!("sqlite://{}", home.path().join("gateway.sqlite").display());
    fs::File::create(home.path().join("gateway.sqlite"))?;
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
        let mut tx = db.begin().await?;
        for statement in SCHEMA
            .split(';')
            .map(str::trim)
            .filter(|statement| !statement.is_empty())
        {
            tx.query(statement).statement().await?;
        }

        let mut plans = BTreeMap::new();
        for (name, node, role, source, removing) in [
            ("add", 10, "websocket", None, false),
            ("move", 10, "websocket", Some(11), false),
            ("remove", 10, "websocket", None, true),
            ("metrics", 11, "metrics", None, false),
            ("metrics_removal_while_serving", 11, "metrics", None, true),
        ] {
            let plan =
                capture_role_plan(&mut tx, home.path(), node, role, source, removing).await?;
            let mut observed = serde_json::to_value(&plan)?;
            for leaf in observed["leaves"].as_array_mut().unwrap() {
                normalize_leaf(leaf);
            }
            assert_eq!(observed, fixture.role_plans[name], "{name}");
            plans.insert(name, plan);
        }
        let before = CertificateMarkers::capture(&mut tx, 10).await?;
        assert!(!before.published(RoleCertificate::WebSocket));
        assert!(
            before
                .prospective(&plans["add"])
                .published(RoleCertificate::WebSocket)
        );

        let nodes = [11, 12].map(|id| CertificateNode {
            id,
            platform: "linux",
            user: "orbit",
            agent_sha256: fixture.agent_sha256,
        });
        let selected_sites = fixture
            .cases
            .iter()
            .filter(|case| {
                matches!(
                    case.name,
                    "cluster_router_set" | "registration_reserved_domain"
                )
            })
            .flat_map(|case| &case.catalog.routes);
        let leaves = capture_route_leaves(selected_sites.clone(), &nodes, &root)?;
        let renewed = capture_route_leaves(selected_sites, &nodes, &root)?;
        let mut observed = serde_json::to_value(&leaves)?;
        for leaf in observed.as_array_mut().unwrap() {
            assert_eq!(leaf["root_hash"], root.sha256());
            normalize_leaf(leaf);
        }
        assert_eq!(observed, fixture.route_leaves);
        assert!(changed_route_leaves(&renewed, &leaves).is_empty());
        assert!(withdrawn_route_scopes(&leaves, &renewed).is_empty());
        assert_eq!(withdrawn_route_scopes(&leaves, &renewed[1..]).len(), 1);
        assert_eq!(changed_route_leaves(&leaves, &renewed[1..]).len(), 1);

        let mut extension_site = None;
        for case in fixture.cases {
            if case.name == "role_remove" {
                tx.query("update settings set value = 'published' where id = 4")
                    .statement()
                    .await?;
                assert!(
                    CertificateMarkers::capture(&mut tx, case.node_id)
                        .await?
                        .published(RoleCertificate::WebSocket)
                );
            }
            let node = CaddyNode {
                wireguard: Some(case.wireguard),
                lan: Some(case.lan),
                bridge: case.bridge,
                vpn_subnet: "10.44.0.0/24",
                ingress: case.ingress,
                expects_caddy: true,
            };
            let routes = if case.name == "analytics_tracking_after" {
                use super::tracking::{TrackingRoute, TrackingRouter};

                let mut routes = case.catalog.routes;
                routes.retain(|route| route.scope != "route-58-router");
                let router = TrackingRouter {
                    node: case.node_id,
                    cluster_router: false,
                    ingress_upstream: "10.44.0.10".to_owned(),
                };
                routes.extend(
                    TrackingRoute {
                        id: 58,
                        domain: "analytics.checkout.orbit",
                        sites_published: true,
                        retiring: false,
                        analytics_upstream: Some("10.44.0.10:8000"),
                        router: Some(&router),
                        ingress: None,
                        secondary: &[],
                    }
                    .sites_on(case.node_id),
                );
                routes
            } else {
                case.catalog.routes
            };
            let catalog = Catalog {
                gateway: case.catalog.gateway,
                metrics: &case.catalog.metrics,
                service_metrics: case.catalog.service_metrics,
                routes: &routes,
                websocket: case.catalog.websocket,
                analytics: case.catalog.analytics,
                activation: case.catalog.activation,
                ..Catalog::default()
            };
            let plan = case.plan.map(|plan| &plans[plan]);
            let actual = if let Some(contributions) = case.contributions {
                let contributions = super::super::contributions::Contributions::from_provider(
                    case.node_id,
                    &serde_json::to_vec(&contributions)?,
                )?;
                let markers = CertificateMarkers::capture(&mut tx, case.node_id).await?;
                let actual = contributions.with_sites(|sites| {
                    render_catalog(
                        &node,
                        &Catalog {
                            contributions: sites,
                            ..catalog
                        },
                        &markers,
                    )
                })?;
                let site = actual["content"]
                    .as_str()
                    .unwrap()
                    .split_once("# orbit: ai-router ")
                    .expect("extension site is absent")
                    .1
                    .to_owned();
                if let Some(before) = &extension_site {
                    assert_eq!(
                        &site, before,
                        "adding Analytics tracking changed the AI Router site"
                    );
                } else {
                    extension_site = Some(site);
                }
                actual
            } else {
                capture_catalog(&mut tx, case.node_id, &node, &catalog, plan).await?
            };
            assert_caddy(case.name, &actual, &case.expected);
            super::super::validate_caddy_snapshot(&actual)?;
            if case.name == "role_add" {
                assert!(
                    !CertificateMarkers::capture(&mut tx, case.node_id)
                        .await?
                        .published(RoleCertificate::WebSocket)
                );
            }
            if case.name == "role_remove" {
                assert!(
                    CertificateMarkers::capture(&mut tx, case.node_id)
                        .await?
                        .published(RoleCertificate::WebSocket)
                );
            }
            for hold in [
                "insert into route_publication_holds values (?, 99)",
                "insert into route_withdrawal_holds values (?, 99)",
            ] {
                tx.query(hold).bind(case.node_id).statement().await?;
            }
            match capture_catalog(&mut tx, case.node_id, &node, &catalog, plan).await {
                Err(error) => assert_eq!(error.status().as_u16(), 409),
                Ok(_) => panic!("a second admission rendered on held Node {}", case.node_id),
            }
            tx.query("delete from route_publication_holds")
                .statement()
                .await?;
            tx.query("delete from route_withdrawal_holds")
                .statement()
                .await?;
            if case.name == "role_remove" {
                tx.query("update settings set value = null where id = 4")
                    .statement()
                    .await?;
            }
        }
        tx.rollback().await
    })
    .await
}

#[tokio::test]
async fn public_root_unavailable_for_missing_or_invalid_pem() -> laravel::Result<()> {
    let home = tempfile::tempdir()?;
    fs::create_dir(home.path().join("ca"))?;
    assert!(PublicRoot::load(home.path()).await.is_err());
    fs::write(home.path().join("ca/root.pem"), "fixture invalid root")?;
    assert!(PublicRoot::load(home.path()).await.is_err());
    Ok(())
}
