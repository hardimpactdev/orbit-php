//! Project Analytics tracking sites from qualified Route placements.
use std::net::Ipv4Addr;

use super::RouteSite;

pub struct TrackingIngress {
    pub node: i64,
    pub lan: Option<Ipv4Addr>,
    pub wireguard: Option<Ipv4Addr>,
}

pub struct TrackingRouter {
    pub node: i64,
    pub cluster_router: bool,
    /// Qualified Router address for the Ingress upstream.
    pub ingress_upstream: String,
}

pub struct TrackingRoute<'a> {
    pub id: i64,
    pub domain: &'a str,
    pub sites_published: bool,
    pub retiring: bool,
    pub analytics_upstream: Option<&'a str>,
    pub router: Option<&'a TrackingRouter>,
    pub ingress: Option<&'a TrackingIngress>,
    /// Retained placement until the cleanup checkpoint withdraws it.
    pub secondary: &'a [TrackingRouter],
}

impl TrackingRoute<'_> {
    pub fn sites_on(&self, node: i64) -> Vec<RouteSite> {
        let Some(upstream) = self.analytics_upstream else {
            return Vec::new();
        };
        if !self.sites_published || self.retiring {
            return Vec::new();
        }

        let mut sites = Vec::new();
        if let Some(router) = self.router {
            let shared = self
                .ingress
                .is_some_and(|ingress| ingress.node == router.node);
            if router.node == node {
                let mut site = self.proxy(router, upstream);
                if shared {
                    site.scope = format!("route-{}-ingress", self.id);
                    site.public_listener = true;
                } else if let Some(ingress) = self.ingress {
                    site.analytics_trusted_proxies = [ingress.lan, ingress.wireguard]
                        .into_iter()
                        .flatten()
                        .map(|address| address.to_string())
                        .collect();
                }
                sites.push(site);
            }
            if !shared && self.ingress.is_some_and(|ingress| ingress.node == node) {
                sites.push(RouteSite {
                    node_id: node,
                    scope: format!("route-{}-ingress", self.id),
                    domain: self.domain.to_owned(),
                    public_listener: true,
                    upstreams: vec![router.ingress_upstream.clone()],
                    preserve_forwarded_identity: true,
                    upstream_system_roots: true,
                    ..RouteSite::default()
                });
            }
        }
        if sites.iter().all(|site| site.public_listener)
            && let Some(router) = self.secondary.iter().find(|router| router.node == node)
        {
            let mut site = self.proxy(router, upstream);
            site.secondary = router.cluster_router;
            sites.push(site);
        }
        sites
    }

    fn proxy(&self, router: &TrackingRouter, upstream: &str) -> RouteSite {
        RouteSite {
            node_id: router.node,
            scope: format!("route-{}-router", self.id),
            domain: self.domain.to_owned(),
            cluster_router: router.cluster_router,
            analytics_upstream: Some(upstream.to_owned()),
            ..RouteSite::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_projection_keeps_the_old_router_private_and_trusts_only_the_ingress() {
        let router = TrackingRouter {
            node: 1,
            cluster_router: true,
            ingress_upstream: "192.168.10.1".to_owned(),
        };
        let ingress = TrackingIngress {
            node: 2,
            lan: Some(Ipv4Addr::new(192, 168, 10, 2)),
            wireguard: Some(Ipv4Addr::new(10, 44, 0, 2)),
        };
        let old = [TrackingRouter {
            node: 3,
            cluster_router: true,
            ingress_upstream: "192.168.10.3".to_owned(),
        }];
        let mut tracking = TrackingRoute {
            id: 58,
            domain: "stats.example.com",
            sites_published: true,
            retiring: false,
            analytics_upstream: Some("10.44.0.4:8000"),
            router: Some(&router),
            ingress: Some(&ingress),
            secondary: &old,
        };
        let primary = tracking.sites_on(1);
        assert_eq!(primary[0].scope, "route-58-router");
        assert!(primary[0].cluster_router);
        assert_eq!(
            primary[0].analytics_trusted_proxies,
            ["192.168.10.2", "10.44.0.2"]
        );
        let edge = tracking.sites_on(2);
        assert!(edge[0].public_listener);
        assert!(edge[0].upstream_system_roots);
        assert!(edge[0].preserve_forwarded_identity);
        assert_eq!(edge[0].upstreams, ["192.168.10.1"]);
        let previous = tracking.sites_on(3);
        assert!(!previous[0].public_listener);
        assert!(previous[0].secondary);
        assert!(previous[0].analytics_trusted_proxies.is_empty());

        let shared = TrackingIngress { node: 1, ..ingress };
        tracking.ingress = Some(&shared);
        let edge = tracking.sites_on(1);
        assert_eq!(edge.len(), 1);
        assert_eq!(edge[0].scope, "route-58-ingress");
        assert!(edge[0].public_listener);
        assert!(edge[0].cluster_router);
        assert_eq!(
            edge[0].analytics_upstream.as_deref(),
            Some("10.44.0.4:8000")
        );
        tracking.retiring = true;
        assert!(tracking.sites_on(1).is_empty());
        assert!(tracking.sites_on(3).is_empty());
    }
}
