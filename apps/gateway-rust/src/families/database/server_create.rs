use super::validation;
use std::{net::SocketAddr, time::Duration};

use laravel::{
    axum::http::{HeaderMap, StatusCode},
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

pub(super) const KIND: &str = "database_server.create";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post(
            "/v1/database-servers",
            super::public_server_create::dispatch,
        );
    });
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
    }
}

const PULL: &str = "pull-image";
const START: &str = "start-container";
const SCRUB: &str = "scrub-container";
const ACL_PREPARE: &str = "prepare-acl";
const ACL_REPAIR: &str = "repair-acl";
const SQL_LOGIN: &str = "check-admin";
const SQL_FINAL_LOGIN: &str = "check-scrubbed-admin";

pub(super) fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.server_intent_invalid")
}

pub(super) async fn executor_ready(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    driver: &str,
) -> laravel::Result<bool> {
    if super::credentials::recipient_in(tx, node).await?.is_none() {
        return Ok(false);
    }
    let report = tokio::time::timeout(Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
    let needed = if driver == "redis" {
        VALKEY_STEPS
    } else {
        SQL_STEPS
    };
    Ok(report.as_ref().is_some_and(|report| {
        report
            .features
            .iter()
            .any(|entry| entry == "docker.container.configured_database")
            && needed
                .iter()
                .all(|step| super::create::reports_actions(Some(report), &[step.action]))
    }))
}

pub(super) async fn order_secret(
    step: &str,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    if !matches!(
        step,
        START | ACL_PREPARE | ACL_REPAIR | SQL_LOGIN | SQL_FINAL_LOGIN
    ) {
        return Ok(None);
    }
    let node = intent["node_id"].as_i64().ok_or_else(intent_invalid)?;
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let driver = intent["driver"].as_str().ok_or_else(intent_invalid)?;
    if step == START && driver == "redis" {
        return Ok(None);
    }
    let recipient = super::credentials::recipient(node)
        .await?
        .ok_or_else(intent_invalid)?;
    let db = gateway_db()?;
    let ciphertext = db
        .query("select root_password from database_servers where id=? and node_id=? and driver=?")
        .bind(server)
        .bind(node)
        .bind(driver)
        .scalar::<String>()
        .await?
        .ok_or_else(intent_invalid)?;
    let password = laravel::crypt::decrypt_string(&ciphertext).map_err(|_| intent_invalid())?;
    if password.is_empty() || password.len() > 1024 || password.contains('\0') {
        return Err(intent_invalid());
    }
    let secret = match step {
        START => {
            let variable = intent["password_variable"]
                .as_str()
                .ok_or_else(intent_invalid)?;
            let mut env = json!({ (variable): password });
            if driver == "pgsql" {
                env["POSTGRES_INITDB_ARGS"] = json!("--auth-local=peer --auth-host=scram-sha-256");
            }
            json!({"environment":env})
        }
        ACL_PREPARE | ACL_REPAIR => {
            let rows = db.query("select dc.username, dc.password, du.privileges from database_connections dc
                left join database_users du on dc.id=du.database_connection_id and dc.username=du.username
                where dc.database_server_id=? and dc.username not in ('','default') order by dc.id")
                .bind(server).select_as::<(String, Option<String>, Option<String>)>().await?;
            let mut users = std::collections::BTreeMap::new();
            for (name, encrypted, rules) in rows {
                let password =
                    laravel::crypt::decrypt_string(&encrypted.ok_or_else(intent_invalid)?)
                        .map_err(|_| intent_invalid())?;
                users.insert(
                    name,
                    json!({"password":password, "rules":rules.ok_or_else(intent_invalid)?}),
                );
            }
            json!({"password":password, "users":users})
        }
        _ => json!({"password":password}),
    };
    Ok(Some((recipient, secret)))
}

fn output(outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    serde_json::from_str(&stdout).ok()
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn run_identity(outcome: Outcome) -> Option<Value> {
    let found = output(outcome)?;
    let id = found["id"].as_str().filter(|id| valid_id(id))?;
    let started = found["started_at"]
        .as_str()
        .filter(|started| !started.is_empty())?;
    Some(json!({"id":id,"started_at":started}))
}

fn run_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let run = previous.ok_or_else(intent_invalid)?;
    Ok(json!({"id":run["id"], "started_at":run["started_at"],
        "port":intent["container_port"], "endpoint":intent["endpoint"]}))
}

fn verified(previous: Option<&Value>, observed: &Value, flag: &str) -> Option<Value> {
    let run = previous?;
    (observed[flag] == true
        && observed["id"] == run["id"]
        && observed["started_at"] == run["started_at"])
        .then(|| run.clone())
}

fn health_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let run = previous.ok_or_else(intent_invalid)?;
    Ok(json!({"id":run["id"],"started_at":run["started_at"],"profile":intent["profile"]}))
}

fn login_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let run = previous.ok_or_else(intent_invalid)?;
    let endpoint: SocketAddr = intent["endpoint"]
        .as_str()
        .ok_or_else(intent_invalid)?
        .parse()
        .map_err(|_| intent_invalid())?;
    let (admin, database) = if intent["driver"] == "pgsql" {
        ("postgres", "postgres")
    } else {
        ("root", "mysql")
    };
    Ok(
        json!({"driver":intent["driver"], "database":database, "run":{
            "id":run["id"], "started_at":run["started_at"], "host":endpoint.ip(),
            "port":endpoint.port(), "container_port":intent["container_port"], "user":admin
        }}),
    )
}

fn login_evidence(_: &Value, previous: Option<&Value>, outcome: Outcome) -> Option<Value> {
    verified(previous, &output(outcome)?, "authenticated")
}

fn pull_evidence(intent: &Value, _: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let proof = output(outcome)?;
    let reference = proof["reference"].as_str()?;
    let (repo, digest) = reference.split_once('@')?;
    let expected = intent["profile"]["image"].as_str()?;
    let wanted_repo = expected.split([':', '@']).next()?;
    let actual_repo = repo.strip_prefix("docker.io/").unwrap_or(repo);
    let actual_repo = actual_repo.strip_prefix("library/").unwrap_or(actual_repo);
    (actual_repo == wanted_repo
        && digest.strip_prefix("sha256:").is_some_and(valid_id)
        && (!expected.contains('@') || expected.split_once('@')?.1 == digest))
        .then(|| json!({"reference":format!("{wanted_repo}@{digest}")}))
}

/// Make the selected digest durable before the first container order can use it.
pub(super) async fn pin_image(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    step: &str,
    intent: &Value,
    evidence: &Value,
) -> laravel::Result<()> {
    if step != PULL {
        return Ok(());
    }
    let image = evidence["reference"].as_str().ok_or_else(intent_invalid)?;
    let process = intent["process_id"].as_i64().ok_or_else(intent_invalid)?;
    let mut input = intent.clone();
    input["runtime"]["image"] = json!(image);
    input["profile"]["image"] = json!(image);
    let runtime = &input["runtime"];
    let profile = &input["profile"];
    let spec = format!(
        r#"{{"runtime_config":{runtime},"working_directory":{},"restart_policy":"unless-stopped","node_id":{},"healthcheck_arguments":{}}}"#,
        profile["working_directory"], input["node_id"], input["health_arguments"],
    );
    input["profile"]["labels"]["orbit.process.spec"] =
        json!(crate::process_admission::digest::spec(spec.as_bytes())?);
    tx.query("update processes set runtime_config=json_set(runtime_config,'$.image',?) where id=?")
        .bind(image)
        .bind(process)
        .statement()
        .await?;
    tx.query("update operations set input=? where id=?")
        .bind(input.to_string())
        .bind(operation)
        .statement()
        .await?;
    Ok(())
}

const PULL_STEP: worker::StepDefinition = worker::StepDefinition {
    name: PULL,
    action: Action::DockerImagePull,
    budget_ms: 240_000,
    resend_ms: 224_000,
    order_input: |intent, _| Ok(json!({"image":intent["profile"]["image"],"timeout_seconds":210})),
    evidence: pull_evidence,
    failure_code: |_| "database.server_image_pull_failed",
};
const START_STEP: worker::StepDefinition = worker::StepDefinition {
    name: START,
    action: Action::DockerContainerConfiguredCreate,
    budget_ms: 60_000,
    resend_ms: 40_000,
    order_input: |intent, _| Ok(intent["profile"].clone()),
    evidence: |_, _, outcome| run_identity(outcome),
    failure_code: |_| "database.server_start_failed",
};
const HEALTH_STEP: worker::StepDefinition = worker::StepDefinition {
    name: "wait-healthy",
    action: Action::DockerContainerConfiguredHealth,
    budget_ms: 110_000,
    resend_ms: 93_000,
    order_input: health_input,
    evidence: |_, previous, outcome| verified(previous, &output(outcome)?, "healthy"),
    failure_code: |_| "database.server_unhealthy",
};
const LOGIN_STEP: worker::StepDefinition = worker::StepDefinition {
    name: SQL_LOGIN,
    action: Action::DatabaseAdminLoginRead,
    budget_ms: 35_000,
    resend_ms: 26_000,
    order_input: login_input,
    evidence: login_evidence,
    failure_code: |_| "database.server_login_failed",
};

const SQL_STEPS: &[worker::StepDefinition] = &[
    PULL_STEP,
    START_STEP,
    HEALTH_STEP,
    LOGIN_STEP,
    worker::StepDefinition {
        name: SCRUB,
        order_input: |intent, previous| {
            let mut profile = intent["profile"].clone();
            profile["database"]["scrub"] = previous.ok_or_else(intent_invalid)?.clone();
            Ok(profile)
        },
        failure_code: |_| "database.server_scrub_failed",
        ..START_STEP
    },
    worker::StepDefinition {
        name: "wait-scrubbed",
        ..HEALTH_STEP
    },
    worker::StepDefinition {
        name: SQL_FINAL_LOGIN,
        ..LOGIN_STEP
    },
];

const VALKEY_STEPS: &[worker::StepDefinition] = &[
    PULL_STEP,
    worker::StepDefinition {
        name: ACL_PREPARE,
        action: Action::ValkeyAclFileEnsure,
        budget_ms: 45_000,
        resend_ms: 32_000,
        order_input: |intent, _| {
            Ok(json!({"profile":intent["profile"], "default_open":intent["default_open"]}))
        },
        evidence: |_, _, outcome| {
            (output(outcome)?["prepared"] == true).then(|| json!({"prepared":true}))
        },
        failure_code: |_| "database.valkey_acl_failed",
    },
    START_STEP,
    worker::StepDefinition {
        name: "wait-initial-valkey",
        ..HEALTH_STEP
    },
    worker::StepDefinition {
        name: ACL_REPAIR,
        action: Action::ValkeyAclFileEnsure,
        budget_ms: 70_000,
        resend_ms: 60_000,
        order_input: |intent, previous| {
            Ok(
                json!({"profile":intent["profile"],"default_open":intent["default_open"],
            "run":run_input(intent, previous)?}),
            )
        },
        evidence: |_, _, outcome| run_identity(outcome),
        failure_code: |_| "database.valkey_acl_failed",
    },
    HEALTH_STEP,
    worker::StepDefinition {
        name: "check-passwordless",
        action: Action::ValkeyEndpointRead,
        budget_ms: 30_000,
        resend_ms: 10_000,
        order_input: run_input,
        evidence: |intent, previous, outcome| {
            let observed = output(outcome)?;
            let run = previous?;
            (observed["id"] == run["id"]
                && observed["started_at"] == run["started_at"]
                && observed["endpoint"] == intent["endpoint"]
                && observed["requires_password"].as_bool()
                    == intent["default_open"].as_bool().map(|open| !open))
            .then(|| run.clone())
        },
        failure_code: |_| "database.server_login_failed",
    },
    worker::StepDefinition {
        name: SQL_LOGIN,
        action: Action::ValkeyEndpointAuthenticate,
        budget_ms: 30_000,
        resend_ms: 10_000,
        order_input: |intent, previous| Ok(json!({"endpoint":run_input(intent, previous)?})),
        evidence: login_evidence,
        failure_code: |_| "database.server_login_failed",
    },
];

pub(super) fn steps(intent: &Value) -> &'static [worker::StepDefinition] {
    if intent["driver"] == "redis" {
        VALKEY_STEPS
    } else {
        SQL_STEPS
    }
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| Some(format!("database_server:{}", intent["server_id"].as_i64()?)),
    steps: SQL_STEPS,
    project: |tx, intent, evidence| {
        Box::pin(async move {
            let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
            let process = intent["process_id"].as_i64().ok_or_else(intent_invalid)?;
            let now = engine::now();
            let servers = tx.query("update database_servers set status='active',failed_step=null,error_code=null,updated_at=?
                    where id=? and process_id=?")
                .bind(&now).bind(server).bind(process).statement().await?;
            let processes = tx
                .query(
                    "update processes set status='active',desired_state='running',runtime_config=?,
                working_directory=?,restart_policy='unless-stopped',failed_step=null,error_code=null,updated_at=? where id=?",
                )
                .bind(intent["runtime"].to_string())
                .bind(intent["profile"]["working_directory"].as_str())
                .bind(&now)
                .bind(process)
                .statement()
                .await?;
            if servers.rows_affected() != 1
                || processes.rows_affected() != 1
                || !evidence["id"].is_string()
            {
                return Err(intent_invalid());
            }
            Ok(json!({"backend":"active"}))
        })
    },
    project_failure: Some(|tx, intent, _, step, code| {
        Box::pin(async move {
            let public_step = match step {
                PULL => "Pull the image",
                ACL_PREPARE | ACL_REPAIR => "Write the ACL file",
                START => "Start the container",
                SCRUB | "wait-scrubbed" | SQL_FINAL_LOGIN => "Remove the startup password",
                "wait-healthy" | "wait-initial-valkey" => "Wait until healthy",
                _ => "Check the admin login",
            };
            tx.query("update database_servers set status=case when status='active' then 'active' else 'failed' end,
                failed_step=?,error_code=?,updated_at=? where id=?")
                .bind(public_step).bind(code).bind(engine::now())
                .bind(intent["server_id"].as_i64().ok_or_else(intent_invalid)?).statement().await?;
            Ok(public_step)
        })
    }),
};
