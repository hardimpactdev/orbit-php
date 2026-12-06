use super::validation;
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use laravel::{
    axum::{
        Extension,
        body::Bytes,
        extract::ConnectInfo,
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
    routing::Routing,
};
use orbit_executor_core::action::Action;
use orbit_nats::machine::{NodeCapabilities, Outcome};

use super::engine as worker;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{self, Answer, error, gateway_db},
    engine, firewall,
    firewall_ingress::PhpIngress,
};

const KIND: &str = "database_server.create";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post(
            "/v1/database-servers",
            super::public_server_create::dispatch,
        );
    });
}

pub(super) async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let request = activity_http::request_id(&headers);
    activity_http::gateway_response(KIND, &request, async {
        if let Some(denied) = authorize(peer).await? {
            return Ok(denied);
        }
        let writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        tx.query("update database_servers set id=id where 0").statement().await?;
        if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
            return Ok(answer);
        }
        let input = match Input::parse(&raw) {
            Ok(input) => input,
            Err(answer) => return Ok(answer),
        };
        let input = match input.validated(&mut tx).await? {
            Ok(input) => input,
            Err(answer) => return Ok(answer),
        };
        let Some(node) = tx.query("select name, status, platform, wireguard_ip, lan_ip from nodes where id=?")
            .bind(input.node_id).select_one_as::<Node>().await? else {
            return Ok(invalid("node_id", "The selected node id is invalid."));
        };
        if let Some(answer) = node.check() {
            return Ok(answer);
        }
        if let Some(server) = server(&mut tx, &input.slug).await? {
            return Ok(if server.status == "removing" {
                reject(StatusCode::CONFLICT, "database.server_removing", "The server has an unfinished removal intent.")
            } else if server.node_id != input.node_id || server.driver != input.driver
                || server.tag != input.tag || server.port != i64::from(input.port) {
                reject(StatusCode::CONFLICT, "database.server_slug_conflict", &format!(
                    "Database server [{}] already exists with a different Node, driver, tag or port.", input.slug))
            } else {
                outside_scope()
            });
        }
        let Some(digest) = approved_digest(input.node_id).filter(|_| input.driver == "redis" && input.tag == "8.1") else {
            return Ok(outside_scope());
        };
        if tx.query("select id from operations where target_type='node' and target_id=?
            and kind in ('node.remove','node.role_remove') and status in ('queued','running','waiting') limit 1")
            .bind(input.node_id).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
        }
        if tx.query("select id from processes where owner_type=? and owner_id=? and name=?")
            .bind(r"App\Models\Node").bind(input.node_id).bind(&input.slug).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "process.name_conflict", "A Process already owns this name on the Node."));
        }
        let ports = tx.query(r"select p.name, port.value as mapping from processes p, json_each(p.runtime_config, '$.ports') port
             where p.runtime='docker' and port.type='text' and (
               (p.owner_type='App\Models\Node' and p.owner_id=?) or
               (p.owner_type in ('App\Models\Instance','instance') and p.owner_id in (select id from instances where node_id=?))
             )")
            .bind(input.node_id).bind(input.node_id).select_as::<PublishedPort>().await?;
        if let Some(process) = ports.into_iter().find(|row| published_port(&row.mapping) == Some(input.port)) {
            return Ok(reject(StatusCode::CONFLICT, "database.server_port_in_use", &format!(
                "Process [{}] on Node [{}] already publishes port {}.", process.name, node.name, input.port)));
        }
        if super::credentials::recipient_in(&mut tx, input.node_id).await?.is_none() || !executor_ready(input.node_id).await {
            tx.rollback().await?;
            drop(writer);
            return Ok(blocked(input.node_id, &ACTIONS, "fresh private Valkey provisioning").await);
        }
        let now = engine::now();
        let endpoints = node.endpoints(input.port).ok_or_else(intent_invalid)?;
        let volume = format!("orbit-{}-data", input.slug);
        let ports: Vec<_> = endpoints.iter().map(|endpoint| format!("{endpoint}:6379")).collect();
        let config = runtime_config(&volume, &ports);
        let spec = spec_hash(&config, input.node_id)?;
        let mut random = [0u8; 24];
        getrandom::fill(&mut random).map_err(|_| intent_invalid())?;
        let password = laravel::crypt::encrypt_string(&hex::encode(random)).map_err(|_| intent_invalid())?;
        let server_id = tx.query("insert into database_servers
            (slug,node_id,tag,port,root_password,status,driver,private_endpoints_managed,created_at,updated_at)
            values (?,?,?,?,?,'provisioning','redis',1,?,?) returning id")
            .bind(&input.slug).bind(input.node_id).bind(&input.tag).bind(i64::from(input.port))
            .bind(password).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(intent_invalid)?;
        let process_id = tx.query("insert into processes
            (owner_type,owner_id,name,runtime,working_directory,runtime_config,restart_policy,desired_state,status,created_at,updated_at)
            values (?,?,?,'docker','/data',?,'unless-stopped','running','provisioning',?,?) returning id")
            .bind(r"App\Models\Node").bind(input.node_id).bind(&input.slug).bind(config)
            .bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(intent_invalid)?;
        tx.query("update database_servers set process_id=? where id=?")
            .bind(process_id).bind(server_id).statement().await?;
        let container = format!("orbit-process-{process_id}-{}", input.slug);
        let volume_identity = json!({"name": volume, "labels": {
            "orbit.database.server.id": server_id.to_string(),
            "orbit.database.volume.token": uuid::Uuid::new_v4().to_string()
        }});
        let intent = json!({
            "server_id":server_id, "node_id":input.node_id, "driver":"redis", "process_id":process_id,
            "created":true, "initialize":false, "container":container, "volume":volume_identity,
            "endpoint":endpoints[0], "digest":digest,
            "profile": {
                "name":container, "image":format!("valkey/valkey@{digest}"), "command":COMMAND,
                "working_directory":"/data", "volume":volume_identity, "volume_target":"/data",
                "ports":{"6379":endpoints}, "health_command":["valkey-cli","PING"],
                "labels":{"orbit.managed":"true","orbit.container.kind":"process",
                    "orbit.process.id":process_id.to_string(),"orbit.process.spec":spec}
            }
        });
        let keyed = key(&headers, &ingress);
        let id = tx.query("insert into operations
            (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
             triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
            values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
            .bind(KIND).bind(server_id).bind(input.node_id).bind(intent.to_string()).bind(&request)
            .bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,digest)| digest))
            .bind(format!("process:{process_id}")).bind(&now).bind(&now)
            .insert_returning_id().await?.ok_or_else(intent_invalid)?;
        worker::record_start(&mut tx, id, &ENGINE).await?;
        crate::firewall_notices::operation(&mut tx, id, true, true).await?;
        let data = firewall::operation_data(&mut tx, id, false).await?;
        tx.commit().await?;
        drop(writer);
        if engine::publish_start(id).await.is_err() {
            tracing::error!(operation = id, "Database create start publish was not confirmed");
        }
        Ok(accepted(data, &request))
    }.await)
}

const CREATE_FIELDS: &[&str] = &["slug", "node_id", "driver", "tag", "port"];

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Input(Map<String, Value>);

pub(super) struct Create {
    pub(super) slug: String,
    pub(super) node_id: i64,
    pub(super) driver: String,
    pub(super) tag: String,
    pub(super) port: u16,
}

impl Input {
    pub(super) fn parse(body: &[u8]) -> Result<Self, Answer> {
        super::create::object(body, CREATE_FIELDS)
            .map(Self)
            .map_err(|message| invalid("body", message))
    }

    pub(super) async fn validated(
        &self,
        tx: &mut AnyTransaction<'_>,
    ) -> laravel::Result<Result<Create, Answer>> {
        let exists = validation::reference_exists(tx, &self.0, "node_id").await?;
        Ok(self.validate(exists))
    }

    pub(super) fn validate(&self, node_exists: bool) -> Result<Create, Answer> {
        if self
            .0
            .keys()
            .any(|key| !CREATE_FIELDS.contains(&key.as_str()))
        {
            return Err(invalid(
                "body",
                "The request body contains unsupported top-level keys.",
            ));
        }
        let slug = self.0.get("slug").unwrap_or(&Value::Null);
        let node_id = self.0.get("node_id").unwrap_or(&Value::Null);
        let mut errors = Map::new();
        validation::slug(&mut errors, "slug", slug);
        if validation::required(&mut errors, "node_id", node_id) {
            validation::integer(&mut errors, "node_id", node_id, node_exists);
        }
        let driver_value = self.0.get("driver").filter(|v| !validation::blank(v));
        let driver = driver_value.map_or("mysql", |value| value.as_str().unwrap_or_default());
        let (default_tag, default_port) = match driver {
            "mysql" => ("8.4", 3306),
            "pgsql" => ("18", 5432),
            "redis" => ("8.1", 6379),
            _ => {
                let mut messages = vec![];
                if driver_value.is_some_and(|value| !value.is_string()) {
                    messages.push("The driver field must be a string.");
                }
                messages.push("The selected driver is invalid.");
                errors.insert("driver".into(), json!(messages));
                ("", 0)
            }
        };
        if let Some(value) = self.0.get("tag").filter(|v| !validation::blank(v)) {
            validation::string(&mut errors, "tag", value, 0, 128);
            validation::format(&mut errors, "tag", value, |s| valid_tag(s, driver.trim()));
        }
        if let Some(port) = self.0.get("port").filter(|v| !validation::blank(v)) {
            validation::integer(&mut errors, "port", port, true);
        }
        if !errors.is_empty() {
            return Err(invalid_fields(Value::Object(errors)));
        }
        Ok(Create {
            slug: slug.as_str().expect("validated slug").to_owned(),
            node_id: node_id.as_i64().expect("validated node id"),
            driver: driver.to_owned(),
            tag: self
                .0
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or(default_tag)
                .to_owned(),
            port: self
                .0
                .get("port")
                .and_then(Value::as_u64)
                .map_or(default_port, |port| port as u16),
        })
    }
}

fn valid_tag(tag: &str, driver: &str) -> bool {
    if (driver != "pgsql" && tag.len() > 128)
        || !tag
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        || !tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return false;
    }
    if driver != "pgsql" {
        return true;
    }
    let (version, suffix) = tag.split_once('-').unwrap_or((tag, "0"));
    let mut parts = version.split('.');
    parts.next() == Some("18")
        && parts.all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
        && suffix
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
}

#[derive(laravel::db::FromRow)]
pub(super) struct PublishedPort {
    pub(super) name: String,
    pub(super) mapping: String,
}

pub(super) fn published_port(spec: &str) -> Option<u16> {
    fn port(value: &str) -> Option<u16> {
        let value = value.trim().trim_start_matches('+');
        if value.starts_with('0') {
            return None;
        }
        value.parse::<u16>().ok().filter(|n| *n > 0)
    }
    let spec = spec.split('/').next()?;
    let (binding, container) = spec.rsplit_once(':')?;
    port(container)?;
    port(binding.rsplit(':').next()?)
}

#[derive(laravel::db::FromRow)]
struct Node {
    name: String,
    status: String,
    platform: String,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
}

impl Node {
    fn endpoints(&self, port: u16) -> Option<Vec<SocketAddr>> {
        let wireguard = SocketAddr::from((
            self.wireguard_ip.as_deref()?.parse::<Ipv4Addr>().ok()?,
            port,
        ));
        let mut result = vec![wireguard];
        if let Some(lan) = self.lan_ip.as_deref().filter(|ip| !ip.is_empty()) {
            let endpoint = SocketAddr::from((lan.parse::<Ipv4Addr>().ok()?, port));
            if endpoint != wireguard {
                result.push(endpoint);
            }
        }
        Some(result)
    }

    fn check(&self) -> Option<Answer> {
        let wireguard = self.wireguard_ip.as_deref().unwrap_or_default();
        if self.platform != "linux" {
            return Some(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.platform_unsupported",
                &format!(
                    "Processes are not supported on [{}] nodes yet.",
                    self.platform
                ),
            ));
        }
        if self.status != "active" || wireguard.is_empty() {
            return Some(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.target_inactive",
                &format!("Node [{}] is not active.", self.name),
            ));
        }
        if !private_ipv4(wireguard)
            || self
                .lan_ip
                .as_deref()
                .is_some_and(|ip| !ip.trim().is_empty() && !private_ipv4(ip))
        {
            return Some(invalid(
                "node_id",
                "Database publication requires private IPv4 addresses.",
            ));
        }
        None
    }
}

fn private_ipv4(address: &str) -> bool {
    address.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_private())
}

pub(super) async fn authorize(peer: SocketAddr) -> laravel::Result<Option<Answer>> {
    match activity_http::active_peer(peer).await? {
        Ok(caller) => activity_http::gateway_access(&caller).await,
        Err(answer) => Ok(Some(answer)),
    }
}

pub(super) fn parse<T: for<'de> Deserialize<'de>>(raw: &[u8]) -> Result<T, Answer> {
    let raw = if raw.iter().all(u8::is_ascii_whitespace) {
        b"{}"
    } else {
        raw
    };
    if raw.iter().copied().find(|c| !c.is_ascii_whitespace()) != Some(b'{') {
        return Err(invalid(
            "body",
            "The request body must be a valid JSON object.",
        ));
    }
    serde_json::from_slice(raw).map_err(|failure| {
        let description = failure.to_string();
        let message = if description.starts_with("duplicate field") {
            "The request body contains duplicate top-level keys."
        } else if description.starts_with("unknown field") {
            "The request body contains unsupported top-level keys."
        } else if failure.is_data() {
            "The request body contains missing or invalid fields."
        } else {
            "The request body must be a valid JSON object."
        };
        invalid("body", message)
    })
}

pub(super) fn reject(status: StatusCode, code: &'static str, message: &str) -> Answer {
    error(status, code, message, json!({}))
}

pub(super) fn invalid(field: &str, message: &str) -> Answer {
    invalid_fields(json!({(field): [message]}))
}

pub(super) fn invalid_fields(details: Value) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        details,
    )
}

pub(super) fn missing() -> Answer {
    reject(StatusCode::NOT_FOUND, "http.404", "Resource not found.")
}

pub(super) fn outside_scope() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.candidate_scope_unavailable",
        "This request is outside the database candidate scope.",
    )
}

pub(super) async fn blocked(node: i64, actions: &[&str], contract: &str) -> Answer {
    let report = tokio::time::timeout(Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|row| serde_json::from_value::<NodeCapabilities>(row).ok());
    let missing_actions: Vec<_> = actions
        .iter()
        .copied()
        .filter(|action| {
            !report.as_ref().is_some_and(|report| {
                report.actions.iter().any(|entry| entry == action)
                    && report.node_targets.iter().any(|entry| entry == action)
            })
        })
        .collect();
    error(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node does not have a supported database execution contract.",
        json!({"required_contract": contract, "unconfirmed_actions": missing_actions}),
    )
}

pub(super) fn key<'a>(
    headers: &'a HeaderMap,
    ingress: &'a PhpIngress,
) -> Option<(&'a str, &'a str)> {
    headers
        .get("idempotency-key")
        .and_then(|header| header.to_str().ok())
        .zip(ingress.fingerprint.as_deref())
}

#[derive(laravel::db::FromRow)]
struct Replay {
    id: i64,
    fingerprint: Option<String>,
}

pub(super) async fn replay(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
    headers: &HeaderMap,
    ingress: &PhpIngress,
    request: &str,
) -> laravel::Result<Option<Answer>> {
    if headers.contains_key("idempotency-key") {
        let keys = headers.get_all("idempotency-key");
        if keys.iter().count() != 1
            || !key(headers, ingress).is_some_and(|(key, _)| {
                (1..=128).contains(&key.len())
                    && key
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
            })
        {
            return Ok(Some(invalid(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            )));
        }
    }
    let Some((key, digest)) = key(headers, ingress) else {
        return Ok(None);
    };
    let existing = tx.query("select id, idempotency_fingerprint as fingerprint from operations where kind=? and idempotency_key=?
        union all select operation_id as id, fingerprint from operation_idempotency_aliases where kind=? and key=? limit 1")
        .bind(kind).bind(key).bind(kind).bind(key).select_one_as::<Replay>().await?;
    match existing {
        None => Ok(None),
        Some(row) if row.fingerprint.as_deref() == Some(digest) => Ok(Some(accepted(
            firewall::operation_data(tx, row.id, false).await?,
            request,
        ))),
        Some(_) => Ok(Some(reject(
            StatusCode::CONFLICT,
            "operation.idempotency_conflict",
            "This operation kind already has the Idempotency-Key with another target or input.",
        ))),
    }
}

pub(super) fn accepted(data: Value, request: &str) -> Answer {
    (
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    )
}

#[derive(laravel::db::FromRow)]
pub(super) struct Server {
    pub id: i64,
    pub node_id: i64,
    pub process_id: Option<i64>,
    pub driver: String,
    pub status: String,
    pub default_open: Option<bool>,
    pub(super) tag: String,
    pub(super) port: i64,
}

pub(super) async fn server(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
) -> laravel::Result<Option<Server>> {
    tx.query("select id, node_id, process_id, driver, status, default_open, tag, port from database_servers where slug=?")
        .bind(slug).select_one_as::<Server>().await
}

#[cfg(test)]
#[expect(
    clippy::items_after_test_module,
    reason = "Keep the migration module layout until the formatting follow-up"
)]
mod tests {
    use super::*;

    #[test]
    fn blank_port_uses_each_drivers_default() {
        for (driver, expected_driver, port) in [
            ("", "mysql", 3306),
            ("pgsql", "pgsql", 5432),
            ("redis", "redis", 6379),
        ] {
            let body = json!({"slug":"new","node_id":2,"driver":driver,"port":""});
            let input = Input::parse(body.to_string().as_bytes())
                .unwrap()
                .validate(true)
                .unwrap();
            assert_eq!((input.driver.as_str(), input.port), (expected_driver, port));
        }
    }

    #[test]
    fn validates_create_shape_and_valkey_defaults() {
        let input = Input::parse(br#"{"slug":"cache-1","node_id":1,"driver":"redis"}"#)
            .unwrap()
            .validate(true)
            .unwrap();
        assert_eq!((input.tag.as_str(), input.port), ("8.1", 6379));
        assert!(Input::parse(br#"{"slug":"cache","node_id":1,"node_id":2}"#).is_err());
        assert!(Input::parse(br#"["cache",1]"#).is_err());
        assert!(
            Input::parse(br#"{"slug":"cache","node_id":"1"}"#)
                .unwrap()
                .validate(true)
                .is_err()
        );
        assert!(
            Input::parse(br#"{"slug":"cache","node_id":1,"port":"6379"}"#)
                .unwrap()
                .validate(true)
                .is_err()
        );
        assert!(valid_tag("18.2-alpine", "pgsql"));
        assert!(!valid_tag("18.2-", "pgsql"));
        assert_eq!(published_port("[::1]:16379:6379/tcp"), Some(16379));
        assert_eq!(published_port("16379:6379"), Some(16379));
        assert_eq!(published_port("6379"), None);
        assert!(private_ipv4("10.45.0.2"));
        assert!(!private_ipv4("100.64.0.1"));
    }
}

const COMMAND: [&str; 7] = [
    "valkey-server",
    "--appendonly",
    "yes",
    "--dir",
    "/data",
    "--aclfile",
    "/data/users.acl",
];
const HEALTH_ARGUMENTS: [&str; 10] = [
    "--health-cmd",
    "valkey-cli PING",
    "--health-interval",
    "2s",
    "--health-timeout",
    "5s",
    "--health-retries",
    "3",
    "--health-start-period",
    "300s",
];
const ACTIONS: [&str; 7] = [
    "docker.image.ensure",
    "docker.volume.dedicated",
    "valkey.acl_file.create",
    "docker.container.configured.create",
    "docker.container.configured.health",
    "valkey.endpoint.read",
    "valkey.endpoint.authenticate",
];

fn runtime_config(volume: &str, ports: &[String]) -> String {
    #[derive(serde::Serialize)]
    struct Mount<'a> {
        source: &'a str,
        target: &'static str,
        read_only: bool,
    }

    #[derive(serde::Serialize)]
    struct Runtime<'a> {
        image: &'static str,
        command: [&'static str; 7],
        environment: [(); 0],
        ports: &'a [String],
        volumes: [Mount<'a>; 1],
    }

    serde_json::to_string(&Runtime {
        image: "valkey/valkey:8.1",
        command: COMMAND,
        environment: [],
        ports,
        volumes: [Mount {
            source: volume,
            target: "/data",
            read_only: false,
        }],
    })
    .expect("runtime config contains only JSON primitives")
}

fn spec_hash(config: &str, node: i64) -> laravel::Result<String> {
    let health = serde_json::to_string(&HEALTH_ARGUMENTS).expect("fixed health arguments");
    // Match the PHP renderer's field order and JSON_UNESCAPED_SLASHES.
    let spec = format!(
        r#"{{"runtime_config":{config},"working_directory":"/data","restart_policy":"unless-stopped","node_id":{node},"healthcheck_arguments":{health}}}"#
    );
    crate::process_admission::digest::spec(spec.as_bytes())
}

fn approved_digest(node: i64) -> Option<String> {
    std::env::var(format!("SPIKE_VALKEY_81_DIGEST_{node}"))
        .ok()
        .filter(|digest| digest.strip_prefix("sha256:").is_some_and(valid_id))
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.server_intent_invalid")
}

async fn executor_ready(node: i64) -> bool {
    tokio::time::timeout(Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok())
        .is_some_and(|report| {
            ACTIONS.iter().all(|action| {
                report.actions.iter().any(|entry| entry == action)
                    && report.node_targets.iter().any(|entry| entry == action)
            })
        })
}

pub(super) async fn order_secret(intent: &Value) -> laravel::Result<Option<(String, Value)>> {
    let node = intent["node_id"].as_i64().ok_or_else(intent_invalid)?;
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let recipient = super::credentials::recipient(node)
        .await?
        .ok_or_else(intent_invalid)?;
    let ciphertext = gateway_db()?
        .query("select root_password from database_servers where id=? and node_id=? and driver='redis' and default_open=0 and status='provisioning'")
        .bind(server).bind(node).scalar::<String>().await?.ok_or_else(intent_invalid)?;
    let password = laravel::crypt::decrypt_string(&ciphertext).map_err(|_| intent_invalid())?;
    Ok(Some((recipient, json!({"password":password}))))
}

fn output(outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    serde_json::from_str(&stdout).ok()
}

fn run_identity(outcome: Outcome) -> Option<Value> {
    let observed = output(outcome)?;
    let id = observed["id"].as_str().filter(|id| valid_id(id))?;
    let started = observed["started_at"]
        .as_str()
        .filter(|started| !started.is_empty())?;
    Some(json!({"id":id,"started_at":started}))
}

fn same_run(previous: &Value, observed: &Value) -> bool {
    observed["id"] == previous["id"] && observed["started_at"] == previous["started_at"]
}

fn endpoint_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let run = previous.ok_or_else(intent_invalid)?;
    Ok(
        json!({"id":run["id"],"started_at":run["started_at"],"port":6379,"endpoint":intent["endpoint"]}),
    )
}

fn endpoint_evidence(
    intent: &Value,
    previous: Option<&Value>,
    outcome: Outcome,
    field: &str,
) -> Option<Value> {
    let run = previous?;
    let observed = output(outcome)?;
    (same_run(run, &observed)
        && observed["endpoint"] == intent["endpoint"]
        && observed[field] == true)
        .then(|| run.clone())
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| {
        intent["process_id"]
            .as_i64()
            .map(|id| format!("process:{id}"))
    },
    steps: &[
        worker::StepDefinition {
            name: "pull-image",
            action: Action::DockerImageEnsure,
            budget_ms: 150_000,
            resend_ms: 95_000,
            order_input: |intent, _| {
                Ok(
                    json!({"name":"valkey/valkey","digest":intent["digest"],"state":"present","timeout_seconds":90}),
                )
            },
            evidence: |_, _, outcome| {
                matches!(outcome, Outcome::Applied { .. }).then(|| json!({"present":true}))
            },
            failure_code: |_| "database.server_image_pull_failed",
        },
        worker::StepDefinition {
            name: "dedicate-volume",
            action: Action::DockerVolumeDedicated,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |intent, _| Ok(intent["volume"].clone()),
            evidence: |intent, _, outcome| {
                (output(outcome)?["name"] == intent["volume"]["name"])
                    .then(|| json!({"dedicated":true}))
            },
            failure_code: |_| "database.valkey_acl_failed",
        },
        worker::StepDefinition {
            name: "write-acl",
            action: Action::ValkeyAclFileCreate,
            budget_ms: 45_000,
            resend_ms: 15_000,
            order_input: |intent, _| Ok(json!({"volume":intent["volume"],"filename":"users.acl"})),
            evidence: |_, _, outcome| {
                (output(outcome)?["created"] == true).then(|| json!({"created":true}))
            },
            failure_code: |_| "database.valkey_acl_failed",
        },
        worker::StepDefinition {
            name: "start-container",
            action: Action::DockerContainerConfiguredCreate,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |intent, _| Ok(intent["profile"].clone()),
            evidence: |_, _, outcome| run_identity(outcome),
            failure_code: |_| "database.server_start_failed",
        },
        worker::StepDefinition {
            name: "wait-healthy",
            action: Action::DockerContainerConfiguredHealth,
            budget_ms: 90_000,
            resend_ms: 65_000,
            order_input: |intent, previous| {
                let run = previous.ok_or_else(intent_invalid)?;
                Ok(
                    json!({"id":run["id"],"started_at":run["started_at"],"profile":intent["profile"]}),
                )
            },
            evidence: |_, previous, outcome| {
                let run = previous?;
                let observed = output(outcome)?;
                (same_run(run, &observed) && observed["healthy"] == true).then(|| run.clone())
            },
            failure_code: |_| "database.server_unhealthy",
        },
        worker::StepDefinition {
            name: "check-passwordless",
            action: Action::ValkeyEndpointRead,
            budget_ms: 30_000,
            resend_ms: 10_000,
            order_input: endpoint_input,
            evidence: |intent, previous, outcome| {
                endpoint_evidence(intent, previous, outcome, "requires_password")
            },
            failure_code: |_| "database.server_login_failed",
        },
        worker::StepDefinition {
            name: "check-admin",
            action: Action::ValkeyEndpointAuthenticate,
            budget_ms: 30_000,
            resend_ms: 10_000,
            order_input: |intent, previous| {
                Ok(json!({"endpoint":endpoint_input(intent, previous)?}))
            },
            evidence: |intent, previous, outcome| {
                endpoint_evidence(intent, previous, outcome, "authenticated")
            },
            failure_code: |_| "database.server_login_failed",
        },
    ],
    project: |tx, intent, _| {
        Box::pin(async move {
            let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
            let process = intent["process_id"].as_i64().ok_or_else(intent_invalid)?;
            let now = engine::now();
            let servers = tx.query("update database_servers set status='active',updated_at=? where id=? and process_id=? and status='provisioning'")
            .bind(&now).bind(server).bind(process).statement().await?;
            let processes = tx.query("update processes set status='active',updated_at=? where id=? and status='provisioning'")
            .bind(&now).bind(process).statement().await?;
            if servers.rows_affected() != 1 || processes.rows_affected() != 1 {
                return Err(intent_invalid());
            }
            Ok(json!({"backend":"active"}))
        })
    },
    project_failure: Some(|tx, intent, _, step, code| {
        Box::pin(async move {
            let public_step = match step {
                "pull-image" => "Pull the image",
                "dedicate-volume" | "write-acl" => "Write the ACL file",
                "start-container" => "Start the container",
                "wait-healthy" => "Wait until healthy",
                _ => "Check the admin login",
            };
            tx.query("update database_servers set status='failed',failed_step=?,error_code=?,updated_at=? where id=? and status='provisioning'")
            .bind(public_step).bind(code).bind(engine::now())
            .bind(intent["server_id"].as_i64().ok_or_else(intent_invalid)?).statement().await?;
            Ok(public_step)
        })
    }),
};
