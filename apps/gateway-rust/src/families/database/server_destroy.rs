use std::{net::SocketAddr, time::Duration};

use laravel::{
    axum::{
        Extension,
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, Method, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
    routing::Routing,
};
use orbit_executor_core::action::Action;
use orbit_nats::machine::{NodeCapabilities, Outcome};
use serde_json::{Value, json};

use super::{
    engine as worker,
    server_create::{accepted, missing, reject, server},
    user_public::{fingerprint_for, replay_kind},
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    firewall_ingress::PhpIngress,
    public_http::{CommandAudit, PublicInput},
};

pub(super) const KIND: &str = "database_server.destroy";
const COMMAND: &str = "database:server:destroy";
const NOT_OWNED: &str = "database.server_container_not_owned";
crate::firewall_notices::activity_command!("database:server:destroy");

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.delete("/v1/database-servers/{slug}", dispatch);
    });
}

async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = activity_http::request_id(&headers);
    let response_id = id.clone();
    laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, body) {
            Ok(input) => input,
            Err(answer) => {
                return CommandAudit::refuse_unparsed(
                    COMMAND,
                    &id,
                    peer,
                    &Method::DELETE,
                    &uri,
                    answer,
                )
                .await;
            }
        };
        let (status, mut data, _) = match prepare(
            peer,
            &headers,
            ingress
                .as_ref()
                .and_then(|ingress| ingress.fingerprint.as_deref()),
            &input.bytes,
            slug,
            &id,
        )
        .await
        {
            Ok(answer) => answer,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let replayed = data
            .as_object_mut()
            .and_then(|body| body.remove("_replayed"))
            .is_some();
        if status == StatusCode::ACCEPTED && !replayed {
            let audit = async {
                CommandAudit::start_for(COMMAND, &id, peer, &Method::DELETE, &uri, &input.fields)
                    .await?
                    .finish(None, status.as_u16(), &data)
                    .await
            };
            if let Err(error) = audit.await {
                tracing::error!(%error, "Database server removal Activity failed");
            }
        }
        activity_http::respond(status, &id, data)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = executor_unavailable();
        activity_http::respond(status, &response_id, body)
    })
}

async fn prepare(
    peer: SocketAddr,
    headers: &HeaderMap,
    signed_fingerprint: Option<&str>,
    body: &[u8],
    slug: String,
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    let replay = match credential_admission::untargeted_replay(headers, body, &[]) {
        Ok(replay) => replay.map(|mut key| {
            key.fingerprint = signed_fingerprint
                .map(str::to_owned)
                .unwrap_or_else(|| fingerprint_for("database_server", slug.as_str(), body, None));
            key
        }),
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::ServerDestroy { slug },
    })
    .await
    .unwrap_or_else(executor_unavailable))
}

fn executor_unavailable() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot run this database server removal on its executor.",
    )
}

fn container_not_owned() -> Answer {
    reject(
        StatusCode::CONFLICT,
        NOT_OWNED,
        "The container at this server's name could not be verified as belonging to its Process.",
    )
}

fn target_busy() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns this target.",
    )
}

#[derive(PartialEq, Eq)]
struct Target {
    server: i64,
    node: i64,
    process: Option<Container>,
}

#[derive(PartialEq, Eq)]
struct Container {
    process: i64,
    name: String,
}

struct Admission<'a> {
    slug: &'a str,
    id: &'a str,
    caller: i64,
    replay: Option<&'a Replay>,
}

impl Admission<'_> {
    async fn target(&self, tx: &mut AnyTransaction<'_>) -> laravel::Result<Result<Target, Answer>> {
        // Obtain the SQLite write reservation before checking replay and dependents.
        tx.query("update database_servers set id=id where 0")
            .statement()
            .await?;
        let Some(actor) = tx
            .query("select id,name from nodes where id=? and status='active'")
            .bind(self.caller)
            .select_one_as::<activity_http::NodeRow>()
            .await?
        else {
            return Ok(Err(reject(
                StatusCode::FORBIDDEN,
                "peer.identity_unknown",
                "Active WireGuard peer identity required.",
            )));
        };
        if let Some(answer) = activity_http::gateway_access(&actor).await? {
            return Ok(Err(answer));
        }
        if let Some(replay) = self.replay
            && let Some(mut answer) = replay_kind(KIND, tx, replay, self.id).await?
        {
            if answer.0 == StatusCode::ACCEPTED {
                answer.1["_replayed"] = json!(true);
            }
            return Ok(Err(answer));
        }
        let Some(server) = server(tx, self.slug).await? else {
            return Ok(Err(missing()));
        };
        if tx
            .query("select id from database_connections where database_server_id=? limit 1")
            .bind(server.id)
            .scalar::<i64>()
            .await?
            .is_some()
        {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "database.server_in_use",
                "The server still holds databases. Destroy their connections first.",
            )));
        }
        if let Some(kind) = tx
            .query(
                "select kind from operations where target_type='database_server'
             and target_id=? and status in ('queued','running','waiting')
             and kind in ('database_server.create','database_server.destroy') order by id limit 1",
            )
            .bind(server.id)
            .scalar::<String>()
            .await?
        {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "database.server_busy",
                pending_message(&kind),
            )));
        }
        let process = if let Some(id) = server.process_id {
            tx.query("select id, name, runtime, owner_type, owner_id from processes where id=?")
                .bind(id)
                .select_one_as::<Process>()
                .await?
        } else {
            None
        };
        let process = if let Some(process) = process {
            if lock_held(tx, format!("process:{}", process.id)).await? {
                return Ok(Err(reject(
                    StatusCode::CONFLICT,
                    "operation.target_busy",
                    "An engine run holds a Process this removal would delete.",
                )));
            }
            let Some(name) = process.container(server.node_id) else {
                return Ok(Err(reject(
                    StatusCode::CONFLICT,
                    "database.server_intent_invalid",
                    "Server removal does not match its admitted Node and Process.",
                )));
            };
            Some(Container {
                process: process.id,
                name,
            })
        } else {
            None
        };
        if lock_held(tx, format!("database_server:{}", server.id)).await? {
            return Ok(Err(target_busy()));
        }
        Ok(Ok(Target {
            server: server.id,
            node: server.node_id,
            process,
        }))
    }

    fn key(&self) -> Option<(&str, &str)> {
        self.replay
            .map(|replay| (replay.key.as_str(), replay.fingerprint.as_str()))
    }
}

async fn lock_held(tx: &mut AnyTransaction<'_>, lock: String) -> laravel::Result<bool> {
    Ok(tx.query("select id from operations where lock_key=? and
        (status in ('queued','running','waiting') or json_extract(state,'$.engine.hold_resource')=1) limit 1")
        .bind(lock).scalar::<i64>().await?.is_some())
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    slug: &str,
) -> laravel::Result<Answer> {
    let admission = Admission {
        slug,
        id,
        caller,
        replay: replay.as_ref(),
    };
    let db = gateway_db()?;
    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    let target = match admission.target(&mut tx).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let Some(container) = &target.process else {
        let operation =
            remove_record(&mut tx, target.server, target.node, id, admission.key()).await?;
        let data = firewall::operation_data(&mut tx, operation, false).await?;
        crate::credential_admission::commit(tx).await?;
        return Ok(accepted(data, id));
    };
    tx.rollback().await?;
    drop(writer);

    // The point read must finish before an Operation or Activity is recorded. Recheck every
    // admission guard under the writer after the network round trip.
    let expected_id = match attest(target.node, container).await {
        Ok(expected_id) => expected_id,
        Err(answer) => return Ok(answer),
    };
    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    match admission.target(&mut tx).await? {
        Ok(current) if current == target => {}
        Ok(_) => return Ok(target_busy()),
        Err(answer) => return Ok(answer),
    }
    let operation = admit_container(&mut tx, &target, container, expected_id, &admission).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    crate::credential_admission::commit(tx).await?;
    drop(writer);
    if let Err(error) = engine::publish_start(operation).await {
        tracing::error!(operation, %error, "Database server removal start publish was not confirmed");
    }
    Ok(accepted(data, id))
}

async fn attest(node: i64, container: &Container) -> Result<Value, Answer> {
    if !executor_ready(node).await {
        return Err(executor_unavailable());
    }
    let name = format!("database-server-destroy-{}", uuid::Uuid::new_v4());
    let read = engine::request_read(
        node,
        node,
        &name,
        Action::DockerContainerRead.name(),
        json!({"name":container.name, "timeout_seconds":3, "presence":true, "labels":OWNER_LABELS}),
    );
    let line = tokio::time::timeout(Duration::from_secs(4), read)
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .ok_or_else(executor_unavailable)?;
    let observed = (line["status"] == "output")
        .then(|| serde_json::from_str::<Value>(line["stdout"].as_str()?).ok())
        .flatten()
        .ok_or_else(executor_unavailable)?;
    owned_id(container.process, &observed).ok_or_else(container_not_owned)
}

#[derive(laravel::db::FromRow)]
struct Process {
    id: i64,
    name: String,
    runtime: String,
    owner_type: String,
    owner_id: i64,
}

impl Process {
    fn container(&self, node: i64) -> Option<String> {
        let safe_name = self
            .name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && self
                .name
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && self
                .name
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'));
        let container = format!("orbit-process-{}-{}", self.id, self.name);
        (safe_name
            && container.len() <= 128
            && self.runtime == "docker"
            && self.id > 0
            && self.owner_type == r"App\Models\Node"
            && self.owner_id == node)
            .then_some(container)
    }
}

const OWNER_LABELS: [&str; 3] = ["orbit.managed", "orbit.container.kind", "orbit.process.id"];
const CONTRACT_FEATURES: [&str; 4] = [
    "docker.container.expected_id",
    "docker.container.read_presence",
    "docker.container.read_membership",
    "docker.container.read_replay",
];

async fn executor_ready(node: i64) -> bool {
    tokio::time::timeout(Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|row| serde_json::from_value::<NodeCapabilities>(row).ok())
        .is_some_and(|report| {
            [Action::DockerContainerRead, Action::DockerContainerEnsure]
                .iter()
                .all(|action| {
                    report.actions.iter().any(|entry| entry == action.name())
                        && report
                            .node_targets
                            .iter()
                            .any(|entry| entry == action.name())
                })
                && CONTRACT_FEATURES
                    .iter()
                    .all(|feature| report.features.iter().any(|entry| entry == feature))
        })
}

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.server_intent_invalid")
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
            order_input: inspect_input,
            evidence: inspect_evidence,
            failure_code: |_| "database.server_remove_failed",
        },
        worker::StepDefinition {
            name: "remove-container",
            action: Action::DockerContainerEnsure,
            budget_ms: 120_000,
            resend_ms: 100_000,
            order_input: remove_input,
            evidence: remove_evidence,
            failure_code: removal_failure,
        },
    ],
    project: |tx, intent, _| Box::pin(project_success(tx, intent)),
    project_failure: Some(|tx, intent, status, step, code| {
        Box::pin(project_failure(tx, intent, status, step, code))
    }),
};

fn inspect_input(intent: &Value, _: Option<&Value>) -> laravel::Result<Value> {
    let name = intent["container"].as_str().ok_or_else(intent_invalid)?;
    Ok(
        json!({"name":name, "timeout_seconds":5, "presence":true, "replay":"first", "labels":OWNER_LABELS}),
    )
}

fn inspect_evidence(intent: &Value, _: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    let observed: Value = serde_json::from_str(&stdout).ok()?;
    // The admission read fixed the identity. Never adopt a different ID after admission.
    // Previously admitted Rust runs used the worker's ownership read to fix it.
    let id = match intent["ownership"].get("expected_id") {
        Some(id) => id.clone(),
        None => owned_id(intent["process_id"].as_i64()?, &observed)?,
    };
    Some(json!({"expected_id":id}))
}

fn owned_id(process: i64, observed: &Value) -> Option<Value> {
    if observed.is_null() {
        return Some(Value::Null);
    }
    let id = observed["id"].as_str().filter(|id| full_id(id))?;
    let labels = &observed["labels"];
    if labels[OWNER_LABELS[0]] != "true"
        || labels[OWNER_LABELS[1]] != "process"
        || labels[OWNER_LABELS[2]].as_str() != Some(&process.to_string())
    {
        return None;
    }
    Some(json!(id))
}

fn full_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn remove_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let name = intent["container"].as_str().ok_or_else(intent_invalid)?;
    let expected = previous
        .and_then(|proof| proof.get("expected_id"))
        .ok_or_else(intent_invalid)?;
    if !expected.is_null() && !expected.as_str().is_some_and(full_id) {
        return Err(intent_invalid());
    }
    Ok(
        json!({"name":name, "state":"absent", "expected_id":expected, "force":true, "timeout_seconds":90}),
    )
}

fn remove_evidence(_: &Value, _: Option<&Value>, outcome: Outcome) -> Option<Value> {
    matches!(outcome, Outcome::Applied { changes: 0 | 1 }).then(|| json!({"backend":"absent"}))
}

fn removal_failure(executor_code: Option<&str>) -> &'static str {
    match executor_code {
        Some("docker.container_id_mismatch") => NOT_OWNED,
        Some("docker.readback_mismatch") => "database.server_remove_incomplete",
        _ => "database.server_remove_failed",
    }
}

async fn admit_container(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    container: &Container,
    expected_id: Value,
    admission: &Admission<'_>,
) -> laravel::Result<i64> {
    let now = timestamp();
    let Target { server, node, .. } = *target;
    let keyed = admission.key();
    let input = json!({
        "server_id":server, "process_id":container.process, "container":container.name, "ownership":{"expected_id":expected_id}
    });
    let operation = tx.query("insert into operations
        (operation_version, kind, target_type, target_id, node_id, input, state, status, sequence, attempts,
         triggered_by, request_id, idempotency_key, idempotency_fingerprint, lock_key, created_at, updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(server).bind(node).bind(input.to_string()).bind(admission.id)
        .bind(keyed.map(|(key, _)| key)).bind(keyed.map(|(_, digest)| digest))
        .bind(format!("database_server:{server}")).bind(&now).bind(&now)
        .insert_returning_id().await?.ok_or_else(intent_invalid)?;
    tx.query("update database_servers set status='removing', updated_at=? where id=?")
        .bind(&now)
        .bind(server)
        .statement()
        .await?;
    worker::record_start(tx, operation, &ENGINE).await?;
    crate::firewall_notices::operation(tx, operation, true, true).await?;
    Ok(operation)
}

async fn project_success(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<Value> {
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let process = intent["process_id"].as_i64().ok_or_else(intent_invalid)?;
    let deleted = tx
        .query("delete from database_servers where id=? and process_id=?")
        .bind(server)
        .bind(process)
        .statement()
        .await?;
    if deleted.rows_affected() != 1 {
        return Err(intent_invalid());
    }
    tx.query("delete from processes where id=?")
        .bind(process)
        .statement()
        .await?;
    Ok(json!({"backend":"absent"}))
}

async fn project_failure(
    tx: &mut AnyTransaction<'_>,
    intent: &Value,
    status: &str,
    step: &str,
    code: &str,
) -> laravel::Result<&'static str> {
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let process = intent["process_id"].as_i64().ok_or_else(intent_invalid)?;
    let name = match step {
        "remove-container" if code == "database.server_remove_incomplete" => "Check it is gone",
        "inspect-container" | "remove-container" => "Remove the container",
        _ => return Err(intent_invalid()),
    };
    tx.query(
        "update database_servers set status='failed', error_code=?, failed_step=?, updated_at=?
              where id=? and process_id=?",
    )
    .bind(code)
    .bind((status == "failed").then_some(name))
    .bind(timestamp())
    .bind(server)
    .bind(process)
    .statement()
    .await?;
    Ok(name)
}

fn timestamp() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub(super) fn pending_message(kind: &str) -> &'static str {
    if kind == "database_server.create" {
        "The server has an unfinished create intent."
    } else {
        "The server has an unfinished removal intent."
    }
}

async fn remove_record(
    tx: &mut AnyTransaction<'_>,
    server: i64,
    node: i64,
    request: &str,
    keyed: Option<(&str, &str)>,
) -> laravel::Result<i64> {
    let now = timestamp();
    let input = json!({"server_id":server,"process_id":null,"container":null});
    let result = json!({"backend":"absent"});
    let operation = tx.query("insert into operations
        (operation_version, kind, target_type, target_id, node_id, input, state, status, sequence, attempts,
         triggered_by, request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
        values (1,?,'database_server',?,?,?,'{\"engine\":{\"owner\":\"rust\"}}','queued',1,0,'operator',?,?,?, ?,?) returning id")
        .bind(KIND).bind(server).bind(node).bind(input.to_string()).bind(request)
        .bind(keyed.map(|(key, _)| key)).bind(keyed.map(|(_, digest)| digest))
        .bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(intent_invalid)?;
    crate::firewall_notices::operation(tx, operation, true, true).await?;
    tx.query("update operations set status='succeeded',sequence=2,result=?,started_at=?,finished_at=? where id=?")
        .bind(result.to_string()).bind(&now).bind(&now).bind(operation).statement().await?;
    crate::firewall_notices::operation(tx, operation, false, true).await?;
    let deleted = tx
        .query("delete from database_servers where id=? and
                (process_id is null or not exists (select 1 from processes where processes.id=database_servers.process_id))")
        .bind(server)
        .statement()
        .await?;
    if deleted.rows_affected() != 1 {
        return Err(laravel::abort_with(
            500,
            "database server changed during record removal",
        ));
    }
    Ok(operation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expired_admission_leaves_the_server_and_allows_one_same_key_retry() {
        use crate::credential_admission::{self, Operation, Request};
        use laravel::axum::{Json, body::to_bytes};

        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .try_create()
            .unwrap();
        app.scope(async || {
            let conn = gateway_db().unwrap();
            for sql in [
                "create table nodes (id integer primary key, name text, status text)",
                "create table node_roles (node_id integer, role text, status text)",
                "create table database_servers (id integer primary key, node_id integer, process_id integer,
                    slug text, driver text, status text, default_open integer, tag text, port integer)",
                "create table database_connections (id integer primary key, database_server_id integer)",
                "create table processes (id integer primary key)",
                "create table operations (
                    id integer primary key, operation_version integer, kind text, target_type text, target_id integer,
                    node_id integer, input text, state text, result text, status text, sequence integer, attempts integer,
                    triggered_by text, request_id text, idempotency_key text, idempotency_fingerprint text,
                    started_at text, finished_at text, created_at text, updated_at text, lock_key text,
                    current_step text, failed_step text, error_code text, cancel_requested_at text)",
                "create table operation_idempotency_aliases (kind text, key text, operation_id integer, fingerprint text)",
                "create table activity_log (operation_id integer)",
                "create trigger record_activity after insert on operations
                    begin insert into activity_log values (new.id); end",
                "insert into nodes values (1,'gateway','active')",
                "insert into node_roles values (1,'gateway','active')",
                "insert into processes values (9)",
                "insert into database_servers values
                    (1,1,null,'fixture','mysql','active',1,'8.4',3306),
                    (2,1,9,'other','mysql','active',1,'8.4',3306)",
            ] {
                conn.query(sql).statement().await.unwrap();
            }
            let request = || Json(Request {
                request_id: uuid::Uuid::new_v4().to_string(),
                caller: 1,
                replay: Some(Replay { key: "key".into(), fingerprint: "a".repeat(64) }),
                operation: Operation::ServerDestroy { slug: "fixture".into() },
            });

            let writer = engine::WRITER.lock().await;
            let mut headers = HeaderMap::new();
            headers.insert(credential_admission::DEADLINE_HEADER, (engine::now_ms() + 30).into());
            let response = tokio::time::timeout(
                Duration::from_secs(2),
                credential_admission::admit(headers, Ok(request())),
            ).await.expect("admission returns while the writer is blocked");
            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
            drop(writer);

            let count = |sql| {
                let conn = &conn;
                async move { conn.query(sql).scalar::<i64>().await.unwrap().unwrap() }
            };
            assert_eq!(count("select count(*) from operations").await, 0);
            assert_eq!(count("select count(*) from activity_log").await, 0);
            assert_eq!(count("select count(*) from database_servers").await, 2);

            let mut first = None;
            for _ in 0..2 {
                let response = credential_admission::admit(HeaderMap::new(), Ok(request())).await;
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                let body = to_bytes(response.into_body(), 8192).await.unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                let id = body["data"]["id"].as_i64().unwrap();
                assert_eq!(*first.get_or_insert(id), id);
            }
            assert_eq!(count("select count(*) from operations where status='succeeded' and
                idempotency_key='key' and sequence=2").await, 1);
            assert_eq!(count("select count(*) from activity_log").await, 1);
            assert_eq!(count("select count(*) from database_servers where id=1").await, 0);

            let mut tx = conn.begin().await.unwrap();
            assert!(remove_record(&mut tx, 2, 1, "request", None).await.is_err());
            tx.rollback().await.unwrap();
            assert_eq!(count("select count(*) from operations").await, 1);
            assert_eq!(count("select count(*) from database_servers where id=2 and process_id=9").await, 1);
        }).await;
    }

    #[test]
    fn read_receipt_only_binds_owned_immutable_identity_or_authoritative_absence() {
        let intent = json!({"process_id":9,"container":"example"});
        let id = "a".repeat(64);
        let receipt = |labels: Value| Outcome::Output {
            stdout: json!({"id":id,"labels":labels}).to_string(),
        };
        let observed = inspect_evidence(
            &intent,
            None,
            receipt(json!({
                "orbit.managed":"true", "orbit.container.kind":"process", "orbit.process.id":"9"
            })),
        )
        .unwrap();
        assert_eq!(
            remove_input(&intent, Some(&observed)).unwrap()["expected_id"],
            id
        );
        assert!(inspect_evidence(&intent, None, receipt(json!({
            "orbit.managed":"true", "orbit.container.kind":"process", "orbit.process.id":"19"
        }))).is_none());
        assert!(inspect_evidence(&intent, None, Outcome::Applied { changes: 0 }).is_none());
        let absent = inspect_evidence(
            &intent,
            None,
            Outcome::Output {
                stdout: "null".into(),
            },
        )
        .unwrap();
        assert_eq!(
            remove_input(&intent, Some(&absent)).unwrap()["expected_id"],
            Value::Null
        );
        assert!(remove_input(&intent, Some(&json!({}))).is_err());
    }

    #[test]
    fn remove_uses_the_admitted_id_even_when_the_name_now_resolves_elsewhere() {
        let admitted = "a".repeat(64);
        let replacement = "b".repeat(64);
        let intent =
            json!({"process_id":9, "container":"example", "ownership":{"expected_id":admitted}});
        let receipt = Outcome::Output {
            stdout: json!({"id":replacement, "labels":{}}).to_string(),
        };
        let observed = inspect_evidence(&intent, None, receipt).unwrap();
        assert_eq!(
            remove_input(&intent, Some(&observed)).unwrap()["expected_id"],
            admitted
        );
        assert_eq!(
            removal_failure(Some("docker.container_id_mismatch")),
            NOT_OWNED
        );
    }

    #[test]
    fn removal_readback_failure_has_its_own_terminal_code() {
        assert_eq!(
            removal_failure(Some("docker.readback_mismatch")),
            "database.server_remove_incomplete"
        );
        assert_eq!(
            removal_failure(Some("docker.container_auto_remove")),
            "database.server_remove_failed"
        );
    }

    #[test]
    fn pending_server_intents_keep_distinct_stock_messages() {
        assert_eq!(
            pending_message("database_server.create"),
            "The server has an unfinished create intent."
        );
        assert_eq!(
            pending_message(KIND),
            "The server has an unfinished removal intent."
        );
    }
}
