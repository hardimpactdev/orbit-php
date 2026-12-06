//! Site bodies drawn from the projected Route catalog, as in DevelopmentCaddyConfigRenderer.
use serde::{Deserialize, Serialize};

use super::{BIND, ROOT_CA, Site};
use crate::route_publication::CaddyListener;

const DEV_PORT: u16 = 444;
const SYSTEM_ROOTS: &str = "/etc/ssl/certs/ca-certificates.crt";
const UNAVAILABLE: &str = r#"header Cache-Control "no-store"
header Content-Type "text/plain; charset=utf-8"
respond "Orbit Route unavailable\n" 503"#;
const UNDEPLOYED: &str = r#"header Cache-Control "no-store"
header Content-Type "text/plain; charset=utf-8"
respond "Orbit Route unavailable" 503"#;

/// Qualified workload, Router, Ingress or service site from the caller's current or prospective topology.
/// The caller resolves the effective PHP socket with the workload's pool and production release state.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct RouteSite {
    pub node_id: i64,
    pub scope: String,
    pub domain: String,
    pub checkout_path: String,
    pub document_root: String,
    pub php_socket: Option<String>,
    pub production: bool,
    pub production_instance_id: Option<i64>,
    pub undeployed: bool,
    pub certificate_scope: Option<String>,
    pub public_listener: bool,
    pub unavailable: bool,
    /// This site serves the Route on its Cluster Router, including a shared Ingress.
    pub cluster_router: bool,
    /// A second placement that can serve traffic during a Router or Route move.
    pub secondary: bool,
    pub upstreams: Vec<String>,
    pub local_unix_upstream: Option<String>,
    pub local_http_upstream: Option<String>,
    pub managed_tls_upstream: Option<String>,
    pub analytics_upstream: Option<String>,
    pub analytics_trusted_proxies: Vec<String>,
    pub preserve_forwarded_identity: bool,
    pub upstream_system_roots: bool,
    pub vite_port: Option<u16>,
    pub vite_upstream: Option<String>,
    pub dev_upstream: Option<std::net::Ipv4Addr>,
    pub asleep_marker: Option<String>,
    pub websocket: Option<WebSocketAttachment>,
}

/// The two public identifiers used by Caddy's Reverb request matchers.
#[derive(Clone, Deserialize, Serialize, laravel::db::FromRow)]
pub struct WebSocketAttachment {
    pub key: String,
    pub app_id: String,
}

/// The configured Gateway origin and its Host header for the runtime activation proxy.
#[derive(Clone, Copy, Deserialize)]
pub struct ActivationOrigin<'a> {
    pub origin: &'a str,
    pub host: &'a str,
}

impl RouteSite {
    pub fn leaf_scope(&self) -> Option<&str> {
        (!self.public_listener).then(|| self.certificate_scope.as_deref().unwrap_or(&self.scope))
    }

    fn source(&self) -> &'static str {
        if self.public_listener {
            "ingress"
        } else if self.production {
            "app-prod"
        } else {
            "app-dev"
        }
    }

    fn certificate(&self) -> String {
        let scope = self.certificate_scope.as_deref().unwrap_or(&self.scope);
        let directory = format!("/etc/caddy/orbit-certificates/{scope}/current");
        format!("tls {directory}/cert.pem {directory}/key.pem")
    }

    fn instance_id(&self) -> Option<i64> {
        let id = self.scope.strip_prefix("app-instance-")?;
        if id.starts_with('0') || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        id.parse().ok()
    }
}

pub(super) fn sites<'a>(
    routes: &'a [RouteSite],
    gateway: Option<ActivationOrigin<'_>>,
) -> Vec<Site<'a>> {
    let mut sorted: Vec<_> = routes.iter().collect();
    sorted.sort_by_key(|route| (&route.domain, &route.scope));
    let mut output = Vec::new();
    for route in &sorted {
        let mut site = ordinary(route, gateway);
        site.unix_socket = route
            .local_unix_upstream
            .as_deref()
            .filter(|value| !value.is_empty());
        output.push(site);
    }
    for route in sorted.iter().filter(|route| route.dev_upstream.is_some()) {
        output.push(dev(route, CaddyListener::WireGuard, "dev"));
    }
    for route in sorted {
        if let Some(client) = route.dev_upstream {
            let mut site = ordinary(route, gateway);
            site.name.push_str("-bridge");
            site.listener = CaddyListener::Bridge { client };
            output.push(site);
            output.push(dev(route, CaddyListener::Bridge { client }, "dev-bridge"));
        }
    }
    output
}

fn ordinary<'a>(route: &'a RouteSite, gateway: Option<ActivationOrigin<'_>>) -> Site<'a> {
    let domain = &route.domain;
    let (listen, address, tls) = if route.public_listener {
        (
            CaddyListener::Public,
            domain.to_string(),
            "tls force_automate".to_owned(),
        )
    } else {
        (
            CaddyListener::Private,
            format!("https://{domain}"),
            route.certificate(),
        )
    };
    let handler = handler(route, gateway);
    let websocket = route
        .websocket
        .as_ref()
        .map(websocket_handler)
        .unwrap_or_default();
    let mut body = local_unix(route).unwrap_or_default();
    body.push_str(&format!(
        "{address} {{\n    bind {BIND}\n    {tls}\n    {websocket}{handler}\n}}"
    ));
    Site::new(
        route.source(),
        route.scope.clone(),
        domain.as_str(),
        443,
        body,
        listen,
    )
}

fn dev<'a>(route: &'a RouteSite, listener: CaddyListener, suffix: &str) -> Site<'a> {
    let domain = &route.domain;
    let certificate = route.certificate();
    let upstream = route
        .dev_upstream
        .expect("development site has a bridge upstream");
    let body = format!(
        r#"https://{domain}:{DEV_PORT} {{
    bind {BIND}
    {certificate}
    @orbit_dev_port expression `string({{http.request.port}}).matches('^[0-9]+$') && int({{http.request.port}}) >= 1024 && int({{http.request.port}}) <= 65535`
    handle @orbit_dev_port {{
        reverse_proxy {upstream}:{{http.request.port}} {{
            flush_interval -1
            transport http {{
                read_timeout 1h
            }}
        }}
    }}
    respond "Orbit development port refused" 404
}}"#
    );
    Site::new(
        route.source(),
        format!("{}-{suffix}", route.scope),
        domain.as_str(),
        DEV_PORT,
        body,
        listener,
    )
}

fn handler(route: &RouteSite, gateway: Option<ActivationOrigin<'_>>) -> String {
    if route.unavailable {
        return UNAVAILABLE.to_owned();
    }
    if let Some(upstream) = route
        .analytics_upstream
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        return analytics_handler(upstream, &route.analytics_trusted_proxies);
    }
    if let Some(upstream) = route.managed_tls_upstream.as_deref().or_else(|| {
        route
            .local_http_upstream
            .as_deref()
            .filter(|value| !value.is_empty())
    }) {
        let application = service_proxy(route, upstream);
        let handlers = route.vite_upstream.as_deref().map_or_else(
            || application.clone(),
            |vite| with_development_server(&application, Some(vite)),
        );
        return container_wake(route, handlers, gateway);
    }
    if !route.upstreams.is_empty() || route.local_unix_upstream.is_some() {
        return router_proxy(route);
    }

    let mut directives = vec![format!(
        "root * {}/{}",
        route.checkout_path, route.document_root
    )];
    if route.undeployed {
        directives.push(UNDEPLOYED.to_owned());
    }
    directives.push("encode zstd gzip".to_owned());
    directives.extend(php_handler(route));
    directives.push("file_server".to_owned());
    let application = directives.join("\n");
    if route.production {
        return production_handlers(route, application);
    }
    let vite = route.vite_port.map(|port| format!("127.0.0.1:{port}"));
    let handlers = with_development_server(&application, vite.as_deref());
    match (route.instance_id(), gateway) {
        (Some(id), Some(gateway)) => checkout_wake(id, gateway, &handlers),
        _ => handlers,
    }
}

fn service_proxy(route: &RouteSite, upstream: &str) -> String {
    let (upstream, host, tls) = if route.managed_tls_upstream.is_some() {
        let domain = &route.domain;
        (
            format!("https://{upstream}"),
            format!("\n    header_up Host {domain}"),
            format!(
                "\n        tls_server_name {domain}\n        tls_trusted_ca_certs {ROOT_CA}\n        versions 1.1"
            ),
        )
    } else {
        (upstream.to_owned(), String::new(), String::new())
    };
    format!(
        "reverse_proxy {upstream} {{{host}\n    flush_interval -1\n    transport http {{{tls}\n        read_timeout 1h\n        response_header_timeout 1h\n    }}\n}}"
    )
}

fn router_proxy(route: &RouteSite) -> String {
    let domain = &route.domain;
    let mut addresses = Vec::new();
    addresses.extend(
        route
            .local_unix_upstream
            .as_deref()
            .filter(|value| !value.is_empty()),
    );
    addresses.extend(route.upstreams.iter().map(String::as_str));
    let mut remote = false;
    let upstreams = addresses
        .iter()
        .map(|address| {
            if address.starts_with("unix/") {
                (*address).to_owned()
            } else {
                remote = true;
                format!("https://{address}")
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let identity = if route.preserve_forwarded_identity {
        format!(
            "\n    header_up X-Forwarded-Proto https\n    header_up X-Forwarded-For {{remote_host}}\n    header_up X-Forwarded-Host {domain}"
        )
    } else {
        String::new()
    };
    let roots = if route.upstream_system_roots {
        SYSTEM_ROOTS
    } else {
        ROOT_CA
    };
    let trust = if route.public_listener || route.preserve_forwarded_identity || remote {
        format!("\n        tls_trusted_ca_certs {roots}")
    } else {
        String::new()
    };
    let (pool, unavailable) = if addresses.len() > 1 {
        (
            "\n    lb_policy round_robin\n    lb_retries 0\n    fail_duration 10s",
            r#"
handle_errors {
    @orbit_unavailable `{err.status_code} == 502`
    handle @orbit_unavailable {
        header Cache-Control "no-store"
        header Content-Type "text/plain; charset=utf-8"
        respond "Orbit Route unavailable\n" 503
    }
}"#,
        )
    } else {
        ("", "")
    };
    format!(
        "reverse_proxy {upstreams} {{\n    header_up Host {domain}{identity}{pool}\n    transport http {{\n        tls_server_name {domain}{trust}\n    }}\n}}{unavailable}"
    )
}

fn local_unix(route: &RouteSite) -> Option<String> {
    let socket = route
        .local_unix_upstream
        .as_deref()
        .filter(|value| !value.is_empty())?;
    let mut directives = Vec::new();
    if !route.checkout_path.is_empty() {
        directives.push(format!(
            "root * {}/{}",
            route.checkout_path, route.document_root
        ));
    }
    directives.extend(php_handler(route));
    if !route.checkout_path.is_empty() {
        directives.push("file_server".to_owned());
    }
    let application = production_handlers(route, directives.join("\n"));
    Some(format!(
        "http://{socket} {{\n    bind {socket}\n    {application}\n}}\n\n"
    ))
}

fn php_handler(route: &RouteSite) -> Option<String> {
    let socket = route.php_socket.as_ref()?;
    if route.production || route.checkout_path.ends_with("/current") {
        Some(format!(
            "php_fastcgi unix/{socket} {{\n    resolve_root_symlink\n}}"
        ))
    } else {
        Some(format!("php_fastcgi unix/{socket}"))
    }
}

fn production_handlers(route: &RouteSite, application: String) -> String {
    match route.production_instance_id {
        Some(id) => format!(
            "route {{\n    import /var/lib/orbit/production/{id}/selected/*.caddy\n{application}\n}}"
        ),
        None => application,
    }
}

fn analytics_handler(upstream: &str, proxies: &[String]) -> String {
    let proxy = if proxies.is_empty() {
        format!("reverse_proxy http://{upstream}")
    } else {
        let proxies = proxies.join(" ");
        format!(
            "reverse_proxy http://{upstream} {{\n            trusted_proxies {proxies}\n        }}"
        )
    };
    format!(
        "handle /js/* {{\n        {proxy}\n    }}\n    handle /api/event {{\n        {proxy}\n    }}\n    respond 404"
    )
}

fn with_development_server(application: &str, upstream: Option<&str>) -> String {
    let mut body = match upstream {
        Some(upstream) => format!(
            "@orbit_vite {{\n    path /__orbit/vite /__orbit/vite/*\n}}\nhandle @orbit_vite {{\n    reverse_proxy {upstream}\n}}\n"
        ),
        None => String::new(),
    };
    body.push_str(&format!("handle {{\n    {application}\n}}"));
    body
}

fn activation(id: i64, gateway: ActivationOrigin<'_>, matcher: &str) -> String {
    let ActivationOrigin { origin, host } = gateway;
    format!(
        "forward_auth {matcher}{origin} {{\n        uri /api/v1/runtime-activations/app-instance/{id}\n        header_up Host {host}\n        transport http {{\n            tls_trusted_ca_certs {ROOT_CA}\n            tls_server_name {host}\n        }}\n    }}"
    )
}

fn checkout_wake(id: i64, gateway: ActivationOrigin<'_>, handlers: &str) -> String {
    let activation = activation(id, gateway, "");
    format!(
        r#"@orbit_probe header X-Orbit-Probe 1
log_skip @orbit_probe
@orbit_asleep {{
    not header X-Orbit-Probe 1
    not file {{
        root /dev/shm/orbit/hibernation
        try_files /app-instance-{id}.awake
    }}
}}
handle @orbit_asleep {{
    {activation}
}}
log {{
    output file /data/caddy/orbit/hibernation/app-instance-{id}.log
}}
{handlers}"#
    )
}

fn container_wake(
    route: &RouteSite,
    handlers: String,
    gateway: Option<ActivationOrigin<'_>>,
) -> String {
    let (Some(marker), Some(id), Some(gateway)) =
        (route.asleep_marker.as_deref(), route.instance_id(), gateway)
    else {
        return handlers;
    };
    let (directory, marker) = marker.rsplit_once('/').unwrap_or((".", marker));
    let directory = if directory.is_empty() { "/" } else { directory };
    let activation = activation(id, gateway, "@orbit_asleep ");
    format!(
        r#"@orbit_probe header X-Orbit-Probe 1
log_skip @orbit_probe
log_skip @orbit_asleep
log {{
    output file /data/caddy/orbit/hibernation/app-instance-{id}.log {{
        roll_size 1MiB
        roll_keep 1
    }}
}}
@orbit_asleep {{
    not header X-Orbit-Probe 1
    file {{
        root {directory}
        try_files /{marker}
    }}
}}
route {{
    {activation}
    {handlers}
}}"#
    )
}

fn websocket_handler(attachment: &WebSocketAttachment) -> String {
    let key = &attachment.key;
    let id: String = attachment
        .app_id
        .chars()
        .flat_map(|ch| {
            let escape = r".\+*?[^]$(){}=!<>|:-#~".contains(ch);
            escape
                .then_some('\\')
                .into_iter()
                .chain(std::iter::once(ch))
        })
        .collect();
    let proxy = format!(
        "reverse_proxy https://reverb.orbit:443 {{\n    header_up Host reverb.orbit\n    transport http {{\n        tls_server_name reverb.orbit\n        tls_trusted_ca_certs {ROOT_CA}\n    }}\n}}"
    );
    format!(
        r#"route {{
    @orbit_reverb_socket {{
        method GET
        vars {{http.request.uri.path}} /app/{key}
        header_regexp Connection (?i)(^|,)\s*upgrade\s*(,|$)
        header_regexp Upgrade (?i)^websocket$
    }}
    handle @orbit_reverb_socket {{
        {proxy}
    }}
    @orbit_reverb_publish {{
        method POST
        vars_regexp {{http.request.uri.path}} ^/apps/{id}/(events|batch_events|users/[^/]+/terminate_connections)$
        vars {{http.request.uri.query.auth_key}} {key}
        query auth_signature=* auth_timestamp=* auth_version=1.0
    }}
    handle @orbit_reverb_publish {{
        {proxy}
    }}
    @orbit_reverb_read {{
        method GET
        vars_regexp {{http.request.uri.path}} ^/apps/{id}/(connections|channels|channels/[^/]+|channels/[^/]+/users)$
        vars {{http.request.uri.query.auth_key}} {key}
        query auth_signature=* auth_timestamp=* auth_version=1.0
    }}
    handle @orbit_reverb_read {{
        {proxy}
    }}
    @orbit_reverb_reserved path /app /app/* /apps /apps/*
    respond @orbit_reverb_reserved 404
}}
"#
    )
}
