use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use laravel::db::AnyTransaction;
use orbit_executor_core::action::Action;
use orbit_nats::machine::{NodeCapabilities, Outcome};
use serde_json::{Value, json};

use laravel::{
    axum::{
        Extension,
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    routing::Routing,
};
use serde::Deserialize;

use super::server_create::{
    accepted, authorize, blocked, invalid, key, missing, outside_scope, parse, reject, replay,
    server,
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    engine as bus,
    firewall::operation_data,
    firewall_ingress::PhpIngress,
};

use super::engine as worker;

const KIND: &str = "database_server.close";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.patch(
            "/v1/database-servers/{slug}",
            super::server_close_public::dispatch,
        );
    });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    require_password: serde_json::Value,
}

fn validate(raw: &[u8]) -> Result<(), Answer> {
    if parse::<Input>(raw)?.require_password != true {
        return Err(invalid(
            "require_password",
            "The require password field must be true.",
        ));
    }
    Ok(())
}

pub(super) async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let request = activity_http::request_id(&headers);
    activity_http::gateway_response(
        KIND,
        &request,
        async {
            if let Some(denied) = authorize(peer).await? {
                return Ok(denied);
            }
            let writer = bus::WRITER.lock().await;
            let mut tx = gateway_db()?.begin().await?;
            tx.query("update database_servers set id=id where 0").statement().await?;
            if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
                return Ok(answer);
            }
            if let Err(answer) = validate(&raw) {
                return Ok(answer);
            }
            let Some(server) = server(&mut tx, &slug).await? else {
                return Ok(missing());
            };
            if server.driver != "redis" {
                return Ok(reject(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "database.driver_unsupported",
                    "Only a redis server can close its default user.",
                ));
            }
            if server.status != "active" {
                return Ok(reject(
                    StatusCode::CONFLICT,
                    "database.server_inactive",
                    "The Database server is not active.",
                ));
            }
            let connections = tx.query("select password from database_connections where database_server_id=?")
                .bind(server.id).select_as::<ConnectionPassword>().await?;
            if connections.into_iter().any(|row| !row.filled()) {
                return Ok(reject(
                    StatusCode::CONFLICT,
                    "database.server_in_use",
                    "A connection still has no password. Move its clients first.",
                ));
            }
            let Some(process_id) = server.process_id.filter(|_| server.default_open == Some(true)) else {
                return Ok(outside_scope());
            };
            let Some(target) = tx.query("select p.name, n.wireguard_ip, s.port, s.root_password
                 from database_servers s join nodes n on n.id=s.node_id
                 join processes p on p.id=s.process_id
                 where s.id=? and n.status='active' and p.runtime='docker' and p.status='active'
                 and p.desired_state='running' and p.owner_type=? and p.owner_id=s.node_id")
                .bind(server.id).bind(r"App\Models\Node").select_one_as::<Target>().await?
            else { return Ok(outside_scope()); };
            let Some(endpoint) = target.endpoint() else { return Ok(outside_scope()); };
            if !target.name.split('-').all(|segment| !segment.is_empty()
                && segment.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())) {
                return Ok(outside_scope());
            }
            if password(&target.root_password).is_err() {
                return Ok(reject(StatusCode::CONFLICT, "database.credentials_unavailable",
                    "The Gateway could not decrypt the database credentials."));
            }
            let fence = format!("database_server:{}", server.id);
            if tx.query("select id from operations where status in ('queued','running','waiting')
                and (lock_key in (?,?) or (target_type='database_server' and target_id=?)) limit 1")
                .bind(&fence).bind(format!("process:{process_id}")).bind(server.id).scalar::<i64>().await?.is_some() {
                return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
            }
            if super::credentials::recipient_in(&mut tx, server.node_id).await?.is_none() || !executor_ready(server.node_id).await {
                tx.rollback().await?;
                drop(writer);
                return Ok(blocked(server.node_id, &ACTIONS,
                    "sealed Valkey ACL mutation and fresh endpoint proof bound to the exact run").await);
            }
            let intent = json!({"server_id":server.id,"driver":"redis","node_id":server.node_id,
                "process_id":process_id,"container":format!("orbit-process-{process_id}-{}", target.name),
                "endpoint":endpoint});
            let keyed = key(&headers, &ingress);
            let now = bus::now();
            let id = tx.query("insert into operations
                (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
                 triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
                values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
                .bind(KIND).bind(server.id).bind(server.node_id).bind(intent.to_string()).bind(&request)
                .bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,digest)| digest))
                .bind(fence).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(intent_invalid)?;
            worker::record_start(&mut tx, id, &ENGINE).await?;
            crate::firewall_notices::operation(&mut tx, id, true, true).await?;
            let data = operation_data(&mut tx, id, false).await?;
            tx.commit().await?;
            drop(writer);
            if bus::publish_start(id).await.is_err() {
                tracing::error!(operation = id, "Database close start publish was not confirmed");
            }
            Ok(accepted(data, &request))

        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_strict_true_patch_closes_default_access() {
        assert!(validate(br#"{"require_password":true}"#).is_ok());
        for body in [
            "{}",
            "[]",
            r#"{"require_password":1}"#,
            r#"{"require_password":"true"}"#,
            r#"{"require_password":true,"require_password":true}"#,
        ] {
            assert!(validate(body.as_bytes()).is_err());
        }
    }
}

const ACTIONS: [&str; 3] = [
    "docker.container.read",
    "valkey.acl_user.ensure",
    "valkey.endpoint.read",
];
const LABELS: [&str; 3] = ["orbit.managed", "orbit.container.kind", "orbit.process.id"];

#[derive(laravel::db::FromRow)]
struct ConnectionPassword {
    password: Option<String>,
}

impl ConnectionPassword {
    fn filled(self) -> bool {
        self.password
            .and_then(|ciphertext| laravel::crypt::decrypt_string(&ciphertext).ok())
            .is_some_and(|password| {
                !password
                    .trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b'])
                    .is_empty()
            })
    }
}

#[derive(laravel::db::FromRow)]
struct Target {
    name: String,
    wireguard_ip: String,
    port: i64,
    root_password: String,
}

impl Target {
    fn endpoint(&self) -> Option<SocketAddr> {
        let address: IpAddr = self.wireguard_ip.parse().ok()?;
        let port = u16::try_from(self.port).ok().filter(|port| *port > 0)?;
        Some(SocketAddr::new(address, port))
    }
}

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.server_intent_invalid")
}

fn password(ciphertext: &str) -> laravel::Result<String> {
    laravel::crypt::decrypt_string(ciphertext)
        .ok()
        .filter(|value| !value.is_empty() && value.len() <= 1024 && !value.contains('\0'))
        .ok_or_else(|| laravel::abort_with(503, "database.credentials_unavailable"))
}

pub(super) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    if action != Action::ValkeyAclUserEnsure {
        return Ok(None);
    }
    let node = intent["node_id"].as_i64().ok_or_else(intent_invalid)?;
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let recipient = super::credentials::recipient(node)
        .await?
        .ok_or_else(intent_invalid)?;
    let ciphertext = gateway_db()?
        .query("select root_password from database_servers where id=? and node_id=? and default_open=1")
        .bind(server).bind(node).scalar::<String>().await?.ok_or_else(intent_invalid)?;
    let password = password(&ciphertext)?;
    Ok(Some((
        recipient,
        json!({"password":password,"new_password":password}),
    )))
}

async fn executor_ready(node: i64) -> bool {
    tokio::time::timeout(Duration::from_secs(2), bus::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok())
        .is_some_and(|report| {
            ACTIONS.iter().all(|action| {
                report.actions.iter().any(|entry| entry == action)
                    && report.node_targets.iter().any(|entry| entry == action)
            }) && [
                "docker.container.read_membership",
                "docker.container.read_replay",
            ]
            .iter()
            .all(|feature| report.features.iter().any(|entry| entry == feature))
        })
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| {
        intent["server_id"]
            .as_i64()
            .map(|id| format!("database_server:{id}"))
    },
    steps: &[
        worker::StepDefinition {
            name: "inspect-container",
            action: Action::DockerContainerRead,
            budget_ms: 30_000,
            resend_ms: 10_000,
            order_input: |intent, _| {
                Ok(
                    json!({"name":intent["container"],"timeout_seconds":5,"replay":"first","labels":LABELS}),
                )
            },
            evidence: inspect_evidence,
            failure_code: close_failure,
        },
        worker::StepDefinition {
            name: "close-acl",
            action: Action::ValkeyAclUserEnsure,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |_, previous| {
                let proof = previous.ok_or_else(intent_invalid)?;
                Ok(
                    json!({"run":{"id":proof["id"],"started_at":proof["started_at"],"port":6379,"user":"default"},
                    "acl_file":"/data/users.acl"}),
                )
            },
            evidence: |_, previous, outcome| {
                let proof = previous?;
                let output = output(outcome)?;
                (output["id"] == proof["id"]
                    && output["started_at"] == proof["started_at"]
                    && output["saved"] == true)
                    .then(|| proof.clone())
            },
            failure_code: close_failure,
        },
        worker::StepDefinition {
            name: "probe-endpoint",
            action: Action::ValkeyEndpointRead,
            budget_ms: 30_000,
            resend_ms: 10_000,
            order_input: |intent, previous| {
                let proof = previous.ok_or_else(intent_invalid)?;
                Ok(
                    json!({"id":proof["id"],"started_at":proof["started_at"],"port":6379,"endpoint":intent["endpoint"]}),
                )
            },
            evidence: |intent, previous, outcome| {
                let proof = previous?;
                let output = output(outcome)?;
                (output["id"] == proof["id"]
                    && output["started_at"] == proof["started_at"]
                    && output["endpoint"] == intent["endpoint"]
                    && output["requires_password"] == true)
                    .then_some(json!({"default_open":false}))
            },
            failure_code: close_failure,
        },
    ],
    project: |tx, intent, proof| Box::pin(project(tx, intent, proof)),
    project_failure: Some(|_, _, _, step, code| {
        Box::pin(async move {
            Ok(if code == "database.server_in_use" {
                "Prove no other client"
            } else if step == "probe-endpoint" {
                "Prove the published endpoint closed"
            } else {
                "Close the default user"
            })
        })
    }),
};

fn output(outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    serde_json::from_str(&stdout).ok()
}

pub(super) fn inspect_evidence(
    intent: &Value,
    _: Option<&Value>,
    outcome: Outcome,
) -> Option<Value> {
    let observed = output(outcome)?;
    let process = intent["process_id"].as_i64()?.to_string();
    let id = observed["id"].as_str().filter(|id| {
        id.len() == 64 && id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    })?;
    let started = observed["started_at"]
        .as_str()
        .filter(|stamp| !stamp.is_empty())?;
    let labels = &observed["labels"];
    if observed["status"] != "running"
        || labels[LABELS[0]] != "true"
        || labels[LABELS[1]] != "process"
        || labels[LABELS[2]].as_str() != Some(&process)
    {
        return None;
    }
    Some(json!({"id":id,"started_at":started}))
}

async fn project(
    tx: &mut AnyTransaction<'_>,
    intent: &Value,
    proof: &Value,
) -> laravel::Result<Value> {
    let result = tx.query("update database_servers set default_open=0, updated_at=? where id=? and process_id=? and default_open=1")
        .bind(bus::now()).bind(intent["server_id"].as_i64().ok_or_else(intent_invalid)?)
        .bind(intent["process_id"].as_i64().ok_or_else(intent_invalid)?)
        .statement().await?;
    if result.rows_affected() != 1 {
        return Err(intent_invalid());
    }
    Ok(proof.clone())
}

fn close_failure(code: Option<&str>) -> &'static str {
    if code == Some("valkey.acl_in_use") {
        "database.server_in_use"
    } else {
        "database.server_command_failed"
    }
}

pub(crate) use super::server_close_public::commit;
