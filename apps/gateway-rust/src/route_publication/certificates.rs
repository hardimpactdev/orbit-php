//! Public certificate metadata for Gateway admission. The signer owns the CA key.
use std::{collections::BTreeSet, path::Path, sync::LazyLock, time::Duration};

use laravel::db::AnyTransaction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::route_engine::{invalid, openssl, valid_domain};

const ROOT_UNAVAILABLE: &str = "certificate.signer_unavailable";

/// Ensure each directory explicitly: `file.ensure` creates implicit parents as root.
pub(crate) const ACCOUNT_LEAF_DIRECTORIES: [&str; 5] =
    ["orbitdir", "certdir", "scopedir", "versions", "folder"];

pub(crate) fn account_leaf_directory(
    step: &str,
    home: &str,
    scope: &str,
    target: &str,
    user: &str,
    group: &str,
) -> laravel::Result<Value> {
    let orbit = format!("{}/.orbit", home.trim_end_matches('/'));
    let (path, mode) = match step {
        "orbitdir" => (orbit, "0755"),
        "certdir" => (format!("{orbit}/certificates"), "0755"),
        "scopedir" => (format!("{orbit}/certificates/{scope}"), "0755"),
        "versions" => (format!("{orbit}/certificates/{scope}/versions"), "0700"),
        "folder" => (format!("{orbit}/certificates/{scope}/{target}"), "0700"),
        _ => return Err(invalid("route.step_unknown")),
    };
    Ok(json!({"state":"directory","path":path,"owner":{"user":user,"group":group,"mode":mode}}))
}

pub struct PublicRoot {
    pub(super) pem: String,
    pub(super) sha256: String,
}

impl PublicRoot {
    /// Reads only ca/root.pem and pins its exact bytes after the PHP public-root checks.
    pub async fn load(orbit_home: &Path) -> laravel::Result<Self> {
        let pem = super::read_root_certificate(&orbit_home.join("ca/root.pem")).await?;
        let parsed = openssl(
            &["x509", "-noout", "-text", "-dateopt", "iso_8601", "-dates"],
            Some(pem.as_bytes()),
            Duration::from_secs(10),
        )
        .await
        .map_err(|_| invalid(ROOT_UNAVAILABLE))?;
        let info = std::str::from_utf8(&parsed.stdout).map_err(|_| invalid(ROOT_UNAVAILABLE))?;
        if !parsed.status.success() || !root_is_current(info, jiff::Timestamp::now()) {
            return Err(invalid(ROOT_UNAVAILABLE));
        }
        Ok(Self {
            sha256: hex::encode(Sha256::digest(pem.as_bytes())),
            pem,
        })
    }

    pub fn pem(&self) -> &str {
        &self.pem
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

fn root_is_current(info: &str, now: jiff::Timestamp) -> bool {
    let now = now.as_second();
    let lines = || info.lines().map(str::trim);
    let date = |prefix| {
        lines()
            .find_map(|line| line.strip_prefix(prefix))
            .and_then(|date| date.parse::<jiff::Timestamp>().ok())
    };
    lines().any(|line| line == "Public Key Algorithm: rsaEncryption")
        && lines().any(|line| line == "Public-Key: (4096 bit)")
        && lines().zip(lines().skip(1)).any(|(label, value)| {
            label.starts_with("X509v3 Basic Constraints:") && value.contains("CA:TRUE")
        })
        && date("notBefore=").is_some_and(|start| start.as_second() <= now)
        && date("notAfter=").is_some_and(|end| now <= end.as_second())
}

fn version() -> laravel::Result<String> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|_| invalid(ROOT_UNAVAILABLE))?;
    Ok(hex::encode(bytes))
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum RoleCertificate {
    #[serde(rename = "role-websocket")]
    WebSocket,
    #[serde(rename = "role-analytics")]
    Analytics,
    #[serde(rename = "role-metrics")]
    Metrics,
}

impl RoleCertificate {
    fn marker(self) -> &'static str {
        match self {
            Self::WebSocket => "caddy.certificate.websocket",
            Self::Analytics => "caddy.certificate.analytics",
            Self::Metrics => "caddy.certificate.metrics",
        }
    }

    fn domain(self) -> &'static str {
        match self {
            Self::WebSocket => "reverb.orbit",
            Self::Analytics => "analytics.orbit",
            Self::Metrics => "metrics.orbit",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct RoleLeaf {
    pub node_id: i64,
    pub scope: RoleCertificate,
    pub domain: String,
    pub version: String,
    pub root_hash: String,
}

#[derive(Serialize, Deserialize)]
pub struct RoleWithdrawal {
    pub node_id: i64,
    pub scope: RoleCertificate,
}

#[derive(Default, Serialize, Deserialize)]
pub struct RoleCertificatePlan {
    pub leaves: Vec<RoleLeaf>,
    pub withdrawals: Vec<RoleWithdrawal>,
}

/// Capture after the role assignment records the intended state in this transaction.
/// A relocation identifies the old publisher through `source`. SSH placement and signing remain with the caller.
pub async fn capture_role_plan(
    tx: &mut AnyTransaction<'_>,
    orbit_home: &Path,
    node_id: i64,
    role: &str,
    source: Option<i64>,
    removing: bool,
) -> laravel::Result<RoleCertificatePlan> {
    let mut plan = RoleCertificatePlan::default();
    let (publisher, scope, withdraw) = match role {
        "websocket" => (
            node_id,
            RoleCertificate::WebSocket,
            removing || source.is_some(),
        ),
        "analytics" => (
            node_id,
            RoleCertificate::Analytics,
            removing || source.is_some(),
        ),
        "metrics" => {
            #[derive(laravel::db::FromRow)]
            struct Gateway {
                id: i64,
            }
            let gateways = tx.query(
                "select n.id from nodes n where n.status = 'active' and exists (
                    select 1 from node_roles r where r.node_id = n.id and r.role = 'gateway' and r.status = 'active'
                ) limit 2",
            ).select_as::<Gateway>().await?;
            let [gateway] = gateways.as_slice() else {
                return Err(invalid("metrics.gateway_ambiguous"));
            };
            (
                gateway.id,
                RoleCertificate::Metrics,
                removing && !serving_metrics(tx).await?,
            )
        }
        "gateway" if serving_metrics(tx).await? => (
            node_id,
            RoleCertificate::Metrics,
            removing || source.is_some(),
        ),
        _ => return Ok(plan),
    };
    if !removing {
        let root = PublicRoot::load(orbit_home).await?;
        plan.leaves.push(RoleLeaf {
            node_id: publisher,
            scope,
            domain: scope.domain().to_owned(),
            version: version()?,
            root_hash: root.sha256,
        });
    }
    if withdraw {
        plan.withdrawals.push(RoleWithdrawal {
            node_id: if role == "metrics" {
                publisher
            } else {
                source.unwrap_or(publisher)
            },
            scope,
        });
    }
    Ok(plan)
}

async fn serving_metrics(tx: &mut AnyTransaction<'_>) -> laravel::Result<bool> {
    Ok(tx.query(
        "select id from node_roles where role = 'metrics' and
            (status in ('active', 'provisioning') or (status = 'failed' and substr(failed_step, 1, 9) = 'converge:'))
         limit 1",
    ).scalar::<i64>().await?.is_some())
}

/// Recorded readiness for the Node's built-in role sites.
#[derive(Clone)]
pub struct CertificateMarkers {
    node_id: i64,
    published: BTreeSet<RoleCertificate>,
}

impl CertificateMarkers {
    pub(super) fn node_id(&self) -> i64 {
        self.node_id
    }

    pub async fn capture(tx: &mut AnyTransaction<'_>, node_id: i64) -> laravel::Result<Self> {
        #[derive(laravel::db::FromRow)]
        struct Marker {
            key: String,
        }
        let keys = tx.query(
            "select key from settings where scope_type = 'node' and scope_id = ? and value is not null
                and key in (?, ?, ?)",
        )
        .bind(node_id)
        .bind(RoleCertificate::WebSocket.marker())
        .bind(RoleCertificate::Analytics.marker())
        .bind(RoleCertificate::Metrics.marker())
        .select_as::<Marker>().await?;
        let published = [
            RoleCertificate::WebSocket,
            RoleCertificate::Analytics,
            RoleCertificate::Metrics,
        ]
        .into_iter()
        .filter(|role| keys.iter().any(|row| row.key == role.marker()))
        .collect();
        Ok(Self { node_id, published })
    }

    /// Prospective publication sees installed leaves and withdrawals without writing their markers.
    /// Withdrawals take precedence over a leaf for the same scope, as in RouteRenderContext.
    pub fn prospective(&self, plan: &RoleCertificatePlan) -> Self {
        let mut next = self.clone();
        for leaf in plan
            .leaves
            .iter()
            .filter(|leaf| leaf.node_id == self.node_id)
        {
            next.published.insert(leaf.scope);
        }
        for leaf in plan
            .withdrawals
            .iter()
            .filter(|leaf| leaf.node_id == self.node_id)
        {
            next.published.remove(&leaf.scope);
        }
        next
    }

    pub fn published(&self, scope: RoleCertificate) -> bool {
        self.published.contains(&scope)
    }
}

pub struct CertificateNode<'a> {
    pub id: i64,
    pub platform: &'a str,
    pub user: &'a str,
    pub agent_sha256: &'a str,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub struct RouteCertificateScope {
    pub node_id: i64,
    pub user: String,
    pub scope: String,
    pub agent_sha256: String,
}

#[derive(Deserialize, Serialize)]
pub struct RouteLeaf {
    #[serde(flatten)]
    pub placement: RouteCertificateScope,
    pub domain: String,
    pub version: String,
    pub root_hash: String,
}

/// The Scope and participant are part of the authority granted to a Route leaf.
pub fn route_scope(
    node: &CertificateNode<'_>,
    scope: &str,
) -> laravel::Result<RouteCertificateScope> {
    static VALID_SCOPE: LazyLock<pcre2::bytes::Regex> = LazyLock::new(|| {
        pcre2::bytes::Regex::new(
        r"\A(?:app-instance-[1-9][0-9]*(?:-hostname-change)?|route-[1-9][0-9]*(?:-router(?:-hostname-change)?|-ingress)?)\z",
    ).expect("static Route scope")
    });
    static VALID_USER: LazyLock<pcre2::bytes::Regex> = LazyLock::new(|| {
        pcre2::bytes::Regex::new(r"\A[a-z_][a-z0-9_-]{0,31}\z").expect("static Linux user")
    });
    if node.id < 1
        || node.platform != "linux"
        || !VALID_USER.is_match(node.user.as_bytes()).unwrap_or(false)
        || !VALID_SCOPE.is_match(scope.as_bytes()).unwrap_or(false)
        || node.agent_sha256.len() != 64
        || !node
            .agent_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("certificate.scope_invalid"));
    }
    Ok(RouteCertificateScope {
        node_id: node.id,
        user: node.user.to_owned(),
        scope: scope.to_owned(),
        agent_sha256: node.agent_sha256.to_owned(),
    })
}

pub fn route_leaf(
    node: &CertificateNode<'_>,
    scope: &str,
    domain: &str,
    root: &PublicRoot,
) -> laravel::Result<RouteLeaf> {
    let placement = route_scope(node, scope)?;
    let domain = domain
        .trim_matches([' ', '\t', '\n', '\r', '\0', '\u{b}'])
        .to_lowercase();
    if !valid_domain(&domain) {
        return Err(invalid("route.domain_invalid"));
    }
    Ok(RouteLeaf {
        placement,
        domain,
        version: version()?,
        root_hash: root.sha256.clone(),
    })
}

/// Capture the distinct private leaves of the selected sites in publication order.
pub fn capture_route_leaves<'a>(
    sites: impl IntoIterator<Item = &'a super::caddy::RouteSite>,
    nodes: &[CertificateNode<'_>],
    root: &PublicRoot,
) -> laravel::Result<Vec<RouteLeaf>> {
    let mut seen = BTreeSet::new();
    let mut leaves = Vec::new();
    for site in sites {
        if let Some(scope) = site.leaf_scope()
            && seen.insert((site.node_id, scope))
        {
            let node = nodes
                .iter()
                .find(|node| node.id == site.node_id)
                .ok_or_else(|| invalid("certificate.scope_invalid"))?;
            leaves.push(route_leaf(node, scope, &site.domain, root)?);
        }
    }
    Ok(leaves)
}

/// Cluster Router transitions renew only leaves whose participant, domain or root has changed.
pub fn changed_route_leaves<'a>(
    desired: &'a [RouteLeaf],
    previous: &[RouteLeaf],
) -> Vec<&'a RouteLeaf> {
    desired
        .iter()
        .filter(|leaf| {
            !previous.iter().any(|old| {
                old.placement == leaf.placement
                    && old.domain == leaf.domain
                    && old.root_hash == leaf.root_hash
            })
        })
        .collect()
}

pub fn withdrawn_route_scopes<'a>(
    previous: &'a [RouteLeaf],
    desired: &[RouteLeaf],
) -> Vec<&'a RouteCertificateScope> {
    previous
        .iter()
        .map(|leaf| &leaf.placement)
        .filter(|scope| {
            !desired.iter().any(|new| {
                new.placement.node_id == scope.node_id && new.placement.scope == scope.scope
            })
        })
        .collect()
}
