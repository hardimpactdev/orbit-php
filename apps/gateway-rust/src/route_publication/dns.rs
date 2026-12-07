//! Render a private DNS publication from stored Gateway facts and extension hostnames.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr},
};

use laravel::db::AnyTransaction;

use serde::{Serialize, Serializer, ser::SerializeMap};
use sha2::{Digest, Sha256};

#[derive(Default)]
struct OrderedMap<V>(Vec<(String, V)>);

impl<V> OrderedMap<V> {
    fn insert(&mut self, key: String, value: V) {
        if let Some((_, current)) = self.0.iter_mut().find(|(name, _)| *name == key) {
            *current = value;
        } else {
            self.0.push((key, value));
        }
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }
}

impl<V: Serialize> Serialize for OrderedMap<V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.is_empty() {
            return serializer.collect_seq(std::iter::empty::<V>());
        }
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

type Answers = OrderedMap<String>;

#[derive(Default)]
struct Facts {
    records: BTreeSet<String>,
    requesters: OrderedMap<i64>,
    suffixes: Answers,
    overrides: OrderedMap<Answers>,
    retired: OrderedMap<Answers>,
}

#[derive(Serialize)]
struct Catalog {
    requesters: OrderedMap<i64>,
    records: Answers,
    suffixes: Answers,
    overrides: OrderedMap<Answers>,
}

pub struct Publication {
    pub records: String,
    pub catalog: String,
    pub digest: String,
    pub retired: serde_json::Value,
}

fn normalize(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn host_record(line: &str) -> Option<(String, &str)> {
    let (name, address) = line.strip_prefix("host-record=")?.split_once(',')?;
    (!name.is_empty()
        && !address.is_empty()
        && !address.contains(|c: char| c == ',' || c == '#' || c.is_ascii_whitespace()))
    .then(|| (normalize(name), address))
}

fn address_rule(line: &str) -> Option<(bool, String, &str)> {
    let (name, address) = line.strip_prefix("address=/")?.split_once('/')?;
    let dotted = name.starts_with('.');
    (!name.is_empty() && name != "." && !address.is_empty()).then(|| {
        (
            dotted,
            normalize(name.strip_prefix('.').unwrap_or(name)),
            address,
        )
    })
}

fn matches_suffix(name: &str, suffix: &str) -> bool {
    name == suffix
        || name
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

impl Facts {
    pub(super) fn register(&mut self, id: i64, address: IpAddr) {
        self.requesters.insert(address.to_string(), id);
    }

    pub(super) fn cluster_suffix(&mut self, name: String, address: Ipv4Addr) {
        self.records.insert(format!("address=/.{name}/{address}"));
        self.records.insert(format!("local=/{name}/"));
        self.suffixes.insert(name, address.to_string());
    }

    pub(super) fn requester_overrides(
        &mut self,
        requester: String,
        names: impl IntoIterator<Item = String>,
        address: Ipv4Addr,
    ) {
        let mut answers = Answers::default();
        for name in names {
            answers.insert(name, address.to_string());
        }
        self.overrides.insert(requester, answers);
    }

    fn render(self) -> serde_json::Result<Publication> {
        let mut rules = Answers::default();
        let mut suffixes = Answers::default();
        for (dotted, name, address) in self.records.iter().filter_map(|line| address_rule(line)) {
            rules.insert(name.clone(), address.to_owned());
            if dotted {
                suffixes.insert(name, address.to_owned());
            }
        }
        for (name, address) in self.suffixes.0 {
            suffixes.insert(name, address);
        }

        let mut records = Answers::default();
        let mut lines = Vec::new();
        for line in &self.records {
            if let Some((name, address)) = host_record(line) {
                if redundant(&name, address, &suffixes, &rules, &self.overrides) {
                    continue;
                }
                records.insert(name, address.to_owned());
            }
            lines.push(line.as_str());
        }
        let content = format!("# Managed by Orbit.\n{}\n", lines.join("\n"));

        let mut overrides = self.overrides;
        for (_, answers) in &mut overrides.0 {
            let removed: BTreeSet<_> = answers
                .0
                .iter()
                .filter_map(|(name, address)| {
                    if suffixes.get(name).is_some() || records.get(name).is_some() {
                        return None;
                    }
                    let (suffix, default) = suffixes
                        .0
                        .iter()
                        .find(|(suffix, _)| matches_suffix(name, suffix))?;
                    (answers.get(suffix).unwrap_or(default) == address).then(|| name.clone())
                })
                .collect();
            answers.0.retain(|(name, _)| !removed.contains(name));
        }
        let catalog_value = Catalog {
            requesters: self.requesters,
            records,
            suffixes,
            overrides,
        };
        let catalog = format!("{}\n", serde_json::to_string(&catalog_value)?);
        let digest = hex::encode(Sha256::digest(&catalog));
        let mut retired = serde_json::Map::new();
        for (requester, mut answers) in self.retired.0 {
            if let Some(current) = catalog_value.overrides.get(&requester) {
                answers.0.retain(|(name, _)| current.get(name).is_none());
            }
            if !answers.0.is_empty() {
                retired.insert(requester, serde_json::to_value(answers)?);
            }
        }
        Ok(Publication {
            retired: serde_json::Value::Object(retired),
            records: content,
            catalog,
            digest,
        })
    }
}

fn redundant(
    name: &str,
    address: &str,
    suffixes: &Answers,
    rules: &Answers,
    overrides: &OrderedMap<Answers>,
) -> bool {
    let Some((suffix, default)) = suffixes
        .0
        .iter()
        .find(|(suffix, _)| matches_suffix(name, suffix))
    else {
        return false;
    };
    default == address
        && rules
            .0
            .iter()
            .filter(|(rule, _)| matches_suffix(name, rule))
            .max_by_key(|(rule, _)| rule.len())
            .is_some_and(|(_, value)| value == address)
        && overrides.0.iter().all(|(_, answers)| {
            answers.get(name).is_some() || answers.get(suffix).unwrap_or(default) == address
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_exact_records_when_a_requester_or_dnsmasq_would_answer_differently() {
        let mut facts = Facts::default();
        facts.cluster_suffix("example.test".into(), Ipv4Addr::new(10, 0, 0, 1));
        facts.register(7, Ipv4Addr::new(10, 0, 0, 2).into());
        facts.requester_overrides(
            "node:7".into(),
            ["example.test".into(), "omit.example.test".into()],
            Ipv4Addr::new(192, 168, 0, 1),
        );
        facts.records.extend([
            "address=/specific.example.test/10.0.0.3".into(),
            "host-record=omit.example.test,10.0.0.1".into(),
            "host-record=keep.example.test,10.0.0.1".into(),
            "host-record=specific.example.test,10.0.0.1".into(),
        ]);
        let rendered = facts.render().unwrap();
        assert_eq!(
            rendered.records,
            concat!(
                "# Managed by Orbit.\naddress=/.example.test/10.0.0.1\n",
                "address=/specific.example.test/10.0.0.3\n",
                "host-record=keep.example.test,10.0.0.1\n",
                "host-record=specific.example.test,10.0.0.1\nlocal=/example.test/\n",
            )
        );
        assert_eq!(
            rendered.catalog,
            concat!(
                "{\"requesters\":{\"10.0.0.2\":7},",
                "\"records\":{\"keep.example.test\":\"10.0.0.1\",\"specific.example.test\":\"10.0.0.1\"},",
                "\"suffixes\":{\"example.test\":\"10.0.0.1\"},",
                "\"overrides\":{\"node:7\":{\"example.test\":\"192.168.0.1\"}}}\n",
            )
        );
        assert_eq!(
            rendered.digest,
            hex::encode(Sha256::digest(rendered.catalog))
        );
    }
}

#[derive(Clone, serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hostname {
    pub(crate) name: String,
    address: String,
}

pub(crate) fn decode_contributions(bytes: &[u8]) -> laravel::Result<Vec<Hostname>> {
    let unavailable = || crate::route_engine::invalid("private_dns.contributions_unavailable");
    if bytes.len() > super::contributions::MAX_BYTES {
        return Err(unavailable());
    }
    let entries: Vec<Hostname> = serde_json::from_slice(bytes).map_err(|_| unavailable())?;
    if entries.iter().any(|entry| {
        entry.name.is_empty()
            || entry.name.contains([',', '\r', '\n', '\0'])
            || entry.address.contains([',', '\r', '\n', '\0'])
    }) {
        return Err(unavailable());
    }
    Ok(entries)
}

pub(crate) async fn read_contributions() -> laravel::Result<Vec<Hostname>> {
    let bytes = super::contributions::provider(
        "dns-contributions",
        None,
        "private_dns.contributions_unavailable",
    )
    .await?;
    decode_contributions(&bytes)
}

/// A site from the caller's stored or prospective Route publication.
#[derive(Clone, Copy)]
pub struct Site<'a> {
    pub domain: &'a str,
    pub node: i64,
    pub proxy: bool,
    pub cluster_router: bool,
    pub secondary: bool,
}

impl<'a> From<&'a super::caddy::RouteSite> for Site<'a> {
    fn from(site: &'a super::caddy::RouteSite) -> Self {
        Self {
            domain: &site.domain,
            node: site.node_id,
            proxy: site.local_http_upstream.is_some() || !site.upstreams.is_empty(),
            cluster_router: site.cluster_router,
            secondary: site.secondary,
        }
    }
}

#[derive(laravel::db::FromRow)]
struct Node {
    id: i64,
    cluster_id: Option<i64>,
    status: String,
    tld: Option<String>,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
    wireguard_public_key: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Role {
    node_id: i64,
    cluster_id: Option<i64>,
    role: String,
    status: String,
    failed_step: Option<String>,
    error_code: Option<String>,
}

impl Role {
    fn answers_cluster_dns(&self) -> bool {
        matches!(self.status.as_str(), "provisioning" | "failed")
            && match self.failed_step.as_deref() {
                Some("dns-publication") => self.error_code.is_none(),
                Some("database" | "cleanup") => true,
                _ => false,
            }
    }
}

#[derive(laravel::db::FromRow)]
struct Cluster {
    id: i64,
    tld: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct RouteName {
    cluster_id: i64,
    domain: String,
    kind: String,
}

/// Build the DNS files using the admission transaction's Node, role and Route state.
/// Supply the before or projected fleet sites in publication order.
pub async fn capture(
    tx: &mut AnyTransaction<'_>,
    sites: &[Site<'_>],
    contributions: &[Hostname],
) -> laravel::Result<Publication> {
    capture_excluding(tx, sites, contributions, &BTreeSet::new()).await
}

pub(crate) async fn capture_excluding(
    tx: &mut AnyTransaction<'_>,
    sites: &[Site<'_>],
    contributions: &[Hostname],
    excluded: &BTreeSet<&str>,
) -> laravel::Result<Publication> {
    let nodes = tx
        .query(
            "select id,cluster_id,status,tld,wireguard_ip,lan_ip,wireguard_public_key
            from nodes order by id",
        )
        .select_as::<Node>()
        .await?;
    let roles = tx
        .query(
            "select node_id,cluster_id,role,status,failed_step,error_code
            from node_roles order by id",
        )
        .select_as::<Role>()
        .await?;
    let clusters = tx
        .query("select id,tld from clusters where state='active' order by id")
        .select_as::<Cluster>()
        .await?;
    let names = tx.query("select cluster_id,domain,kind from routes
        where cluster_id is not null and status in ('active','activating','retiring','pending','failed')
        and (status not in ('retiring','failed') or exists (select 1 from route_targets t where t.route_id=routes.id))
        and not (sites_published=0 and (status='retiring' or coalesce(failed_step like 'targeted:%',0)))
        order by id").select_as::<RouteName>().await?;
    let candidates = tx.query("select transition_cluster_id as cluster_id,domain,kind from routes
        where transition_cluster_id is not null and failed_step is null and replacement_step in (
            'router-caddy','laravel-url','environment-synchronized','ingress-certificate','ingress-caddy',
            'public-edge-verified','dns-published')
        order by id").select_as::<RouteName>().await?;
    let mut facts = Facts::default();
    let node_by_id: BTreeMap<_, _> = nodes.iter().map(|node| (node.id, node)).collect();
    let mut selected = BTreeMap::new();
    for role in roles
        .iter()
        .filter(|role| role.role == "router" && role.answers_cluster_dns())
    {
        if let Some(cluster) = role.cluster_id {
            selected.insert(cluster, role.node_id);
        }
    }

    let mut cluster_tlds = BTreeSet::new();
    for cluster in &clusters {
        let router = selected
            .get(&cluster.id)
            .and_then(|id| node_by_id.get(id))
            .copied()
            .or_else(|| {
                roles
                    .iter()
                    .find(|role| {
                        role.role == "router"
                            && role.status == "active"
                            && role.cluster_id == Some(cluster.id)
                    })
                    .and_then(|role| node_by_id.get(&role.node_id))
                    .copied()
            });
        let Some(router) = router else { continue };
        let tld = cluster
            .tld
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(normalize);
        cluster_tlds.extend(tld.iter().cloned());
        let Some(wireguard) = router
            .wireguard_ip
            .as_deref()
            .and_then(|ip| ip.parse().ok())
        else {
            continue;
        };
        if let Some(tld) = &tld {
            facts.cluster_suffix(tld.clone(), wireguard);
        }
        let Some(lan) = router
            .lan_ip
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        else {
            continue;
        };
        let mut current: Vec<_> = tld.into_iter().collect();
        let mut retired = Vec::new();
        for name in names.iter().filter(|name| {
            name.cluster_id == cluster.id && !excluded.contains(name.domain.as_str())
        }) {
            if name.kind == "custom_proxy" {
                retired.push(normalize(&name.domain));
            } else {
                current.push(normalize(&name.domain));
            }
        }
        current.extend(
            candidates
                .iter()
                .filter(|name| {
                    name.cluster_id == cluster.id && !excluded.contains(name.domain.as_str())
                })
                .map(|name| normalize(&name.domain)),
        );
        retired.retain(|name| !current.contains(name));
        for member in nodes.iter().filter(|node| {
            node.cluster_id == Some(cluster.id)
                && node.status == "active"
                && node
                    .lan_ip
                    .as_deref()
                    .is_some_and(|ip| ip.parse::<Ipv4Addr>().is_ok())
                && node
                    .wireguard_ip
                    .as_deref()
                    .is_some_and(|ip| ip.parse::<Ipv4Addr>().is_ok())
                && node
                    .wireguard_public_key
                    .as_ref()
                    .is_some_and(|key| !key.is_empty())
        }) {
            let key = format!("node:{}", member.id);
            facts.requester_overrides(key.clone(), current.iter().cloned(), lan);
            if !retired.is_empty() {
                let mut answers = Answers::default();
                for name in &retired {
                    answers.insert(name.clone(), lan.to_string());
                }
                facts.retired.insert(key, answers);
            }
        }
    }

    for node in nodes.iter().filter(|node| node.status == "active") {
        let Some(address) = &node.wireguard_ip else {
            continue;
        };
        if let Ok(ip) = address.parse() {
            facts.register(node.id, ip);
        }
        let Some(tld) = &node.tld else { continue };
        let has_role = |name| {
            roles.iter().any(|role| {
                role.node_id == node.id
                    && role.role == name
                    && matches!(role.status.as_str(), "active" | "provisioning")
            })
        };
        if has_role("app-dev") || (node.cluster_id.is_none() && has_role("app-prod")) {
            facts.records.insert(format!("local=/{tld}/"));
            if !cluster_tlds.contains(&normalize(tld)) {
                facts.records.insert(format!("address=/.{tld}/{address}"));
            }
        }
    }

    let singleton = |name| {
        ["active", "provisioning"].into_iter().find_map(|status| {
            nodes.iter().find(|node| {
                node.status == "active"
                    && node.wireguard_ip.is_some()
                    && roles.iter().any(|role| {
                        role.node_id == node.id && role.role == name && role.status == status
                    })
            })
        })
    };
    let gateway = singleton("gateway");
    let websocket = websocket_target(tx, &nodes, singleton("websocket")).await?;
    for (name, node) in [
        ("gateway.orbit", gateway),
        (
            "metrics.orbit",
            gateway.filter(|_| singleton("metrics").is_some()),
        ),
        ("analytics.orbit", singleton("analytics")),
        ("reverb.orbit", websocket),
    ] {
        if let Some(address) = node.and_then(|node| node.wireguard_ip.as_ref()) {
            facts
                .records
                .insert(format!("host-record={name},{address}"));
        }
    }

    let selected: BTreeSet<_> = selected.into_values().collect();
    let mut by_domain = BTreeMap::new();
    for site in sites {
        let priority = match (
            selected.contains(&site.node),
            site.secondary,
            site.cluster_router,
            site.proxy,
        ) {
            (true, _, _, true) => 0,
            (true, _, _, false) => 1,
            (false, false, true, _) => 2,
            (false, false, false, true) => 3,
            (false, false, false, false) => 4,
            (false, true, _, _) => 5,
        };
        let (rank, address) = by_domain.entry(site.domain).or_insert((u8::MAX, ""));
        if priority < *rank {
            *rank = priority;
            *address = node_by_id
                .get(&site.node)
                .and_then(|node| node.wireguard_ip.as_deref())
                .unwrap_or_default();
        }
    }
    for (name, (_, address)) in by_domain {
        facts
            .records
            .insert(format!("host-record={name},{address}"));
    }
    for entry in contributions {
        facts
            .records
            .insert(format!("host-record={},{}", entry.name, entry.address));
    }
    Ok(facts.render()?)
}

async fn websocket_target<'a>(
    tx: &mut AnyTransaction<'_>,
    nodes: &'a [Node],
    role: Option<&'a Node>,
) -> laravel::Result<Option<&'a Node>> {
    let Some(node) = role else { return Ok(None) };
    let serving = tx
        .query(
            "select scope_id from settings where scope_type='node' and scope_id=?
        and key='websocket.serving' and value is not null",
        )
        .bind(node.id)
        .scalar::<i64>()
        .await?;
    if serving.is_some() {
        return Ok(role);
    }
    let previous = tx
        .query(
            "select n.id from nodes n join settings s on s.scope_id=n.id
        where n.id<>? and n.status='active' and n.wireguard_ip is not null
        and s.scope_type='node' and s.key='caddy.certificate.websocket' and s.value is not null
        order by n.id limit 1",
        )
        .bind(node.id)
        .scalar::<i64>()
        .await?;
    Ok(nodes.iter().find(|node| Some(node.id) == previous).or(role))
}

#[cfg(test)]
mod parity {
    use serde_json::Value;

    use super::*;

    #[tokio::test]
    async fn stored_dns_artifacts_match_php_before_and_after_tracking_publication()
    -> laravel::Result<()> {
        let database = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", database.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application
            .scope(async || {
                let mut tx = crate::activity_http::gateway_db()?.begin().await?;
                for statement in
                    include_str!("../../tests/fixtures/private-dns-publication.sql").split(';')
                {
                    if !statement.trim().is_empty() {
                        tx.query(laravel::db::sqlx::AssertSqlSafe(statement))
                            .statement()
                            .await?;
                    }
                }
                let expected: Value = serde_json::from_str(include_str!(
                    "../../tests/fixtures/private-dns-publication.json"
                ))?;
                let contributions = decode_contributions(
                    br#"[{"name":"collector.example","address":"10.44.0.6"}]"#,
                )?;
                let mut sites = vec![
                    Site {
                        domain: "shop.dev.test",
                        node: 3,
                        proxy: false,
                        cluster_router: false,
                        secondary: false,
                    },
                    Site {
                        domain: "shop.dev.test",
                        node: 2,
                        proxy: true,
                        cluster_router: true,
                        secondary: false,
                    },
                    Site {
                        domain: "shop.dev.test",
                        node: 5,
                        proxy: true,
                        cluster_router: true,
                        secondary: true,
                    },
                    Site {
                        domain: "public.example",
                        node: 1,
                        proxy: false,
                        cluster_router: false,
                        secondary: false,
                    },
                ];
                for stage in ["before", "after"] {
                    if stage == "after" {
                        sites.push(Site {
                            domain: "stats.example",
                            node: 5,
                            proxy: true,
                            cluster_router: true,
                            secondary: false,
                        });
                    }
                    let actual = capture(&mut tx, &sites, &contributions).await?;
                    let expected = &expected[stage];
                    assert_eq!(actual.records, expected["records"], "{stage} dnsmasq");
                    assert_eq!(actual.catalog, expected["catalog"], "{stage} catalog");
                    assert_eq!(actual.digest, expected["digest"], "{stage} digest");
                    assert_eq!(
                        actual.retired, expected["retired"],
                        "{stage} retired overrides"
                    );
                }
                Ok(())
            })
            .await
    }
}
