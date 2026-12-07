//! `database.read` on the executor (docs/reference/database-connections.md): a caller's query, the table names, the schema or
//! one table's columns, read as the connection's own user through the `database.sql.read` action of a Node's host family: on
//! one exact managed PostgreSQL or MySQL run, on a registered external server from the Gateway Node, or on a SQLite file as
//! its owner on the file's Node.
//!
//! The run inspects the exact container run, then reads. Each read takes its own fence, so reads of one connection run side
//! by side, as they did before. The executor answers the rows as text; the Gateway shapes them into PHP's result (rows for a
//! query, names for tables, columns for describe and schema) within the same limits, and redacts the password from it.
//! An external or SQLite read is one step, with no container read before it.
//!
//! The shared step pieces of the other database kinds also live here: the exact-run inspect, the connection fence and the
//! order secrets of `postgres.row.update` and `valkey.config.read`.

use std::net::SocketAddr;

use laravel::axum::{
    Extension as AxumExtension,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::db::AnyTransaction;
use orbit_executor_core::action::Action;
use orbit_nats::machine::{NodeCapabilities, Outcome};
use serde_json::{Map, Value, json};

use super::{
    engine as worker,
    engine::{Extension, Verdict},
    server_create::reject,
};
use crate::{
    activity_http::{
        Answer, active_peer, error, gateway_db, gateway_nodes_access, request_id, respond,
    },
    credential_admission::Replay,
    engine as bus,
    firewall::operation_data,
    firewall_ingress::PhpIngress,
};

pub(super) const KIND: &str = "database.read";

const INSPECT_STEP: &str = "inspect-container";
pub(super) const READ_STEP: &str = "run-read";
/// PHP's public name of the failed step.
const FAILED_STEP: &str = "Run the read";

/// The actions a Node must report, as Node targets, to run a read.
const REQUIRED: &[Action] = &[Action::DockerContainerRead, Action::DatabaseSqlRead];

/// The capability features the exact-run container read needs.
const FEATURES: &[&str] = &[
    "docker.container.read_membership",
    "docker.container.read_replay",
];

/// The candidate admission other database kinds share (database.update): authorization, replay, the executor gate.
pub(super) struct Candidate {
    pub kind: &'static str,
    pub driver: &'static str,
    pub definition: &'static worker::Definition,
}

#[derive(laravel::db::FromRow)]
pub(super) struct Connection {
    id: i64,
    driver: String,
    pub database: Option<String>,
    node_id: Option<i64>,
    connection_node_id: Option<i64>,
    server_id: Option<i64>,
    process_id: Option<i64>,
    process_name: Option<String>,
    username: Option<String>,
    credentials: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct StoredOperation {
    id: i64,
    idempotency_fingerprint: Option<String>,
    target_id: i64,
    target_type: String,
}

pub(super) async fn handle(
    peer: SocketAddr,
    slug: &str,
    ingress: Option<AxumExtension<PhpIngress>>,
    headers: &HeaderMap,
    candidate: Candidate,
    validate: impl FnOnce(&Connection) -> Result<Value, Answer>,
) -> Response {
    let request = request_id(headers);
    let answer = admit(peer, slug, ingress, headers, &request, candidate, validate)
        .await
        .unwrap_or_else(|_| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
    respond(answer.0, &request, answer.1)
}

// The stock controller authorizes against the active Gateway before admitting
// any of these operations. The managed server supplies placement, not authority.
async fn admit(
    peer: SocketAddr,
    slug: &str,
    ingress: Option<AxumExtension<PhpIngress>>,
    headers: &HeaderMap,
    request: &str,
    candidate: Candidate,
    validate: impl FnOnce(&Connection) -> Result<Value, Answer>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = gateway_nodes_access(&caller).await? {
        return Ok(answer);
    }
    let writer = bus::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update database_connections set id=id where 0")
        .statement()
        .await?;
    let connection = tx
        .query(
            "select c.id, c.driver, c.database, c.node_id as connection_node_id, c.username,
                s.id as server_id, p.id as process_id, p.name as process_name,
                case when c.driver='redis' then s.root_password else c.password end as credentials,
                case when c.owner_instance_id is null and s.status = 'active'
                     and n.status = 'active' and s.driver = c.driver and p.runtime = 'docker'
                     and p.owner_type = ? and p.owner_id = s.node_id
                     and p.status = 'active' and p.desired_state = 'running'
                     and p.id > 0 and p.name glob '[a-z0-9]*' and p.name glob '*[a-z0-9]'
                     and p.name not glob '*[^a-z0-9-]*'
                     and case when json_valid(p.runtime_config)
                         then json_type(p.runtime_config, '$.image') = 'text'
                            and json_extract(p.runtime_config, '$.image') <> '' else 0 end
                     and c.database is not null and c.database <> ''
                     and (c.driver <> 'pgsql' or
                        (c.username is not null and c.username <> '' and c.password is not null))
                     and (c.driver <> 'redis' or s.root_password <> '')
                then s.node_id end as node_id
             from database_connections c
             left join database_servers s on s.id = c.database_server_id
             left join processes p on p.id = s.process_id
             left join nodes n on n.id = s.node_id
             where c.slug = ?",
        )
        .bind(r"App\Models\Node")
        .bind(slug.to_owned())
        .select_one_as::<Connection>()
        .await?;
    let Some(connection) = connection else {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        ));
    };
    let keys = headers.get_all("idempotency-key");
    let mut keys = keys.iter();
    let mut keyed = None;
    if let Some(header) = keys.next() {
        let key = header.to_str().ok().filter(|key| valid_key(key));
        let Some(key) = key.filter(|_| keys.next().is_none()) else {
            return Ok(validation(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            ));
        };
        // The private listener installs the fingerprint made by PHP from the
        // original request. A TCP caller cannot supply this trusted value.
        let Some(fingerprint) = ingress.and_then(|AxumExtension(ingress)| ingress.fingerprint)
        else {
            return Ok(validation(
                "Idempotency-Key",
                "A keyed request requires PHP Gateway ingress.",
            ));
        };
        let existing = tx
            .query(
                "select id, idempotency_fingerprint, target_id, target_type from operations
                 where kind = ? and idempotency_key = ? limit 1",
            )
            .bind(candidate.kind)
            .bind(key.to_owned())
            .select_one_as::<StoredOperation>()
            .await?;
        if let Some(existing) = existing {
            if existing.idempotency_fingerprint.as_deref() != Some(fingerprint.as_str())
                || existing.target_type != "database_connection"
                || existing.target_id != connection.id
            {
                return Ok(error(
                    StatusCode::CONFLICT,
                    "operation.idempotency_conflict",
                    "This operation kind already has the Idempotency-Key with another target or input.",
                    json!({}),
                ));
            }
            let data = operation_data(&mut tx, existing.id, true).await?;
            tx.commit().await?;
            return Ok((
                StatusCode::ACCEPTED,
                json!({"data": data, "meta": {"request_id": request}}),
                None,
            ));
        }
        keyed = Some((key, fingerprint));
    }

    let Some(node) = connection
        .node_id
        .filter(|_| connection.driver == candidate.driver)
    else {
        return Ok(outside_scope());
    };
    let mut intent = match validate(&connection) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let (Some(server), Some(process), Some(name), Some(database), Some(ciphertext)) = (
        connection.server_id,
        connection.process_id,
        connection.process_name,
        connection.database,
        connection.credentials,
    ) else {
        return Ok(outside_scope());
    };
    let user = if candidate.driver == "redis" {
        "default".to_owned()
    } else {
        let Some(user) = connection.username else {
            return Ok(outside_scope());
        };
        user
    };
    if credential(&ciphertext).is_none() {
        return Ok(candidate_unavailable("credentials_unavailable"));
    }
    let report = tokio::time::timeout(std::time::Duration::from_secs(3), bus::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
    let action = candidate.definition.steps[1].action;
    if !advertises(report.as_ref(), action.name()) {
        return Ok(candidate_unavailable("missing_capability"));
    }
    if super::credentials::recipient_in(&mut tx, node)
        .await?
        .is_none()
    {
        return Ok(candidate_unavailable("recipient_unavailable"));
    }
    let fence = format!("database_connection:{}", connection.id);
    if tx
        .query(
            "select id from operations where status in ('queued','running','waiting')
        and (lock_key in (?,?,?) or (target_type='database_connection' and target_id=?)) limit 1",
        )
        .bind(&fence)
        .bind(format!("database_server:{server}"))
        .bind(format!("process:{process}"))
        .bind(connection.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
            json!({}),
        ));
    }
    let now = bus::now();
    if let Some(assignment) = intent
        .as_object_mut()
        .and_then(|input| input.remove("assignment"))
    {
        let encrypted = laravel::crypt::encrypt_string(&assignment.to_string())
            .map_err(|_| intent_invalid())?;
        let id = tx
            .query(
                "insert into database_execution_intents
            (target_type,target_id,node_id,payload,created_at,updated_at)
            values ('database_connection',?,?,?,?,?) returning id",
            )
            .bind(connection.id)
            .bind(node)
            .bind(encrypted)
            .bind(&now)
            .bind(&now)
            .insert_returning_id()
            .await?
            .ok_or_else(intent_invalid)?;
        intent["intent_id"] = json!(id);
    }
    intent["connection_id"] = json!(connection.id);
    intent["connection_node_id"] = json!(connection.connection_node_id);
    intent["driver"] = json!(candidate.driver);
    intent["server_id"] = json!(server);
    intent["node_id"] = json!(node);
    intent["process_id"] = json!(process);
    intent["container"] = json!(format!("orbit-process-{process}-{name}"));
    intent["database"] = json!(database);
    intent["user"] = json!(user);
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_connection',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(candidate.kind).bind(connection.id).bind(node).bind(intent.to_string()).bind(request)
        .bind(keyed.as_ref().map(|(key,_)| *key)).bind(keyed.as_ref().map(|(_,digest)| digest.as_str()))
        .bind(fence).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(intent_invalid)?;
    worker::record_start(&mut tx, id, candidate.definition).await?;
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let data = operation_data(&mut tx, id, false).await?;
    tx.commit().await?;
    drop(writer);
    if bus::publish_start(id).await.is_err() {
        tracing::error!(
            operation = id,
            "Database connection start publish was not confirmed"
        );
    }
    Ok((
        StatusCode::ACCEPTED,
        json!({"data":data,"meta":{"request_id":request}}),
        None,
    ))
}

fn advertises(report: Option<&NodeCapabilities>, action: &str) -> bool {
    report.is_some_and(|report| {
        report
            .actions
            .iter()
            .any(|name| name == "docker.container.read")
            && report
                .features
                .iter()
                .any(|name| name == "docker.container.read_replay")
            && report
                .features
                .iter()
                .any(|name| name == "docker.container.read_membership")
            && report.actions.iter().any(|name| name == action)
    })
}

fn candidate_unavailable(reason: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot execute this database operation through the candidate Gateway.",
        json!({"reason": reason}),
    )
}

fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub(super) fn validation(field: &'static str, message: &'static str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({(field): [message]}),
    )
}

pub(super) fn outside_scope() -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.candidate_scope_unsupported",
        "This database request is outside the candidate operation scope.",
        json!({}),
    )
}

/// PHP's limits on what a read answers (DatabaseRead): rows and columns, the rows' JSON, the whole result's JSON.
const ROW_LIMIT: usize = 500;
const ROWS_JSON_LIMIT: usize = 11_000;
const RESULT_JSON_LIMIT: usize = 15_000;

pub(super) const INSPECT: worker::StepDefinition = worker::StepDefinition {
    name: "inspect-container",
    action: Action::DockerContainerRead,
    budget_ms: 30_000,
    resend_ms: 10_000,
    order_input: |intent, _| {
        Ok(
            json!({"name":intent["container"],"timeout_seconds":5,"replay":"first",
        "labels":["orbit.managed","orbit.container.kind","orbit.process.id"]}),
        )
    },
    evidence: super::server_close::inspect_evidence,
    failure_code: |_| "database.server_command_failed",
};

pub(super) fn fence(intent: &Value) -> Option<String> {
    intent["connection_id"]
        .as_i64()
        .map(|id| format!("database_connection:{id}"))
}

pub(super) fn run(intent: &Value, previous: Option<&Value>, port: u16) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(intent_invalid)?;
    Ok(json!({"id":proof["id"],"started_at":proof["started_at"],"port":port,"user":intent["user"]}))
}

pub(super) fn output(outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    serde_json::from_str(&stdout).ok()
}

pub(super) fn same_run(previous: Option<&Value>, output: &Value) -> Option<()> {
    let proof = previous?;
    (proof["id"] == output["id"] && proof["started_at"] == output["started_at"]).then_some(())
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: read_fence,
    steps: &[
        INSPECT,
        worker::StepDefinition {
            name: READ_STEP,
            action: Action::DatabaseSqlRead,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |intent, previous| {
                let mut order = json!({
                    "driver": intent["driver"], "database": intent["database"],
                    "mode": intent["mode"], "table": intent["table"],
                });
                if sqlite(intent) {
                    order["file"] = intent["file"].clone();
                } else if external(intent) {
                    order["external"] = json!({"host":intent["host"], "port":intent["port"], "user":intent["user"]});
                } else {
                    let run = previous.ok_or_else(intent_invalid)?;
                    order["run"] = json!({"id":run["id"], "started_at":run["started_at"],
                        "container_port":intent["container_port"], "host":intent["host"],
                        "port":intent["port"], "user":intent["user"]});
                }
                Ok(order)
            },
            // The extension reads every receipt of this kind.
            evidence: |_, _, _| None,
            failure_code: |_| "database.query_failed",
        },
    ],
    project: project_result,
    project_failure: Some(|_, _, _, _, _| Box::pin(async { Ok(FAILED_STEP) })),
};

/// How the engine reads this kind's receipts: the inspect proves the exact run, the read answers rows that become the
/// result, or a failure with PHP's code.
pub(super) static EXTENSION: Extension = Extension {
    // No step of a read is polled.
    poll_step: "",
    poll_ms: 0,
    verdict,
    step_record,
    failure_result: |_| json!({"error_code": "database.query_failed"}),
};

/// What a read keeps in its step row: the inspect's run proof, and for the read only its counts. The rows exist only in
/// the in-flight receipt and the Operation's result, as they did on the Swamp path.
fn step_record(step: &str, proof: &Value) -> Value {
    if step != READ_STEP {
        return proof.clone();
    }
    let count = |key: &str| proof[key].as_array().map_or(0, Vec::len);
    let rows = proof["row_count"]
        .as_u64()
        .unwrap_or_else(|| count("tables").max(count("columns")) as u64);
    json!({"row_count": rows, "truncated": proof["truncated"] == true, "columns": count("columns")})
}

/// Whether a read is of a registered external server: it runs on the Gateway Node's executor with no container to inspect.
pub(super) fn external(intent: &Value) -> bool {
    intent["external"] == true
}

/// Whether a read is of a SQLite file: it runs on the file's Node, in the executor's helper, as the file's owner.
pub(super) fn sqlite(intent: &Value) -> bool {
    intent["driver"] == "sqlite"
}

/// The steps of one read: an external read has no container, so it skips the inspect.
pub(super) fn steps(intent: &Value) -> &'static [worker::StepDefinition] {
    if external(intent) || sqlite(intent) {
        &ENGINE.steps[1..]
    } else {
        ENGINE.steps
    }
}

/// One fence per read: reads of one connection never wait on each other.
fn read_fence(intent: &Value) -> Option<String> {
    intent["read"]
        .as_str()
        .filter(|read| read.len() == 32 && read.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|read| format!("database_read:{read}"))
}

fn failed(code: &'static str) -> Verdict {
    Verdict::Failed {
        code,
        result: json!({"error_code": code}),
    }
}

fn verdict(step: &str, intent: &Value, previous: Option<&Value>, outcome: Outcome) -> Verdict {
    if step == INSPECT_STEP {
        if matches!(outcome, Outcome::Failed { .. }) {
            return failed("database.query_failed");
        }
        return (INSPECT.evidence)(intent, previous, outcome)
            .map_or_else(|| failed("database.query_failed"), Verdict::Proof);
    }
    let Some(output) = output(outcome) else {
        return failed("database.query_failed");
    };
    let ran_here = if sqlite(intent) {
        output["file"] == true
    } else if external(intent) {
        output["external"] == true
    } else {
        same_run(previous, &output).is_some()
    };
    if !ran_here || output["database"] != intent["database"] {
        return failed("database.query_failed");
    }
    match shape(
        intent["mode"].as_str().unwrap_or_default(),
        intent["table"].as_str().unwrap_or_default(),
        &output,
    ) {
        Ok(result) => Verdict::Proof(result),
        Err(code) => failed(code),
    }
}

/// The executor's rows as PHP's result: rows for a query, names for tables, columns for describe and schema.
fn shape(mode: &str, table: &str, output: &Value) -> Result<Value, &'static str> {
    let columns: Vec<String> = output["columns"]
        .as_array()
        .ok_or("database.query_failed")?
        .iter()
        .map(|name| {
            name.as_str()
                .map(str::to_owned)
                .ok_or("database.query_failed")
        })
        .collect::<Result<_, _>>()?;
    let mut records = Vec::new();
    for row in output["rows"].as_array().ok_or("database.query_failed")? {
        let values = row
            .as_array()
            .filter(|values| values.len() == columns.len())
            .ok_or("database.query_failed")?;
        let mut record = Map::new();
        for (name, value) in columns.iter().zip(values) {
            if !(value.is_null() || value.is_string()) {
                return Err("database.query_failed");
            }
            // As PHP's array_combine: a repeated column name keeps its last value.
            record.insert(name.clone(), value.clone());
        }
        records.push(record);
    }
    let truncated = output["truncated"]
        .as_bool()
        .ok_or("database.query_failed")?;
    let result = match mode {
        "query" => rows(&columns, records, truncated)?,
        "tables" => {
            json!({"tables": records.iter().map(|record| text(record, "name")).collect::<Vec<_>>()})
        }
        "describe" if records.is_empty() => return Err("database.table_missing"),
        "describe" => {
            json!({"table": table, "columns": records.iter().map(column).collect::<Vec<_>>()})
        }
        "schema" => json!({"tables": schema(&records)}),
        _ => return Err("database.query_failed"),
    };
    if php_json_len(&result) > RESULT_JSON_LIMIT {
        return Err("database.query_failed");
    }
    Ok(result)
}

/// A query's rows, within PHP's row count and rows-JSON limits; beyond them the result says `truncated`.
fn rows(
    columns: &[String],
    records: Vec<Map<String, Value>>,
    mut truncated: bool,
) -> Result<Value, &'static str> {
    if columns.len() > ROW_LIMIT {
        return Err("database.query_failed");
    }
    let mut kept: Vec<Value> = Vec::new();
    for record in records {
        let record = Value::Object(record);
        if kept.len() >= ROW_LIMIT
            || php_json_len(&json!([columns, kept, record])) > ROWS_JSON_LIMIT
        {
            truncated = true;
            break;
        }
        kept.push(record);
    }
    Ok(json!({"columns": columns, "row_count": kept.len(), "rows": kept, "truncated": truncated}))
}

fn text(record: &Map<String, Value>, name: &str) -> String {
    record
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// One catalog row as PHP's column: PostgreSQL answers `t`, MySQL `1`, for true.
fn column(record: &Map<String, Value>) -> Value {
    let truth = |name: &str| {
        matches!(
            record.get(name).and_then(Value::as_str),
            Some("1" | "t" | "true")
        )
    };
    json!({"name": text(record, "name"), "type": text(record, "type"), "nullable": truth("nullable"),
        "default": record.get("default_value").cloned().unwrap_or(Value::Null), "primary": truth("is_primary")})
}

/// Every table's columns, in the order the catalog answered them.
fn schema(records: &[Map<String, Value>]) -> Vec<Value> {
    let mut tables: Vec<(String, Vec<Value>)> = Vec::new();
    for record in records {
        let name = text(record, "table_name");
        match tables.iter_mut().find(|(table, _)| *table == name) {
            Some((_, columns)) => columns.push(column(record)),
            None => tables.push((name, vec![column(record)])),
        }
    }
    tables
        .into_iter()
        .map(|(name, columns)| json!({"name": name, "columns": columns}))
        .collect()
}

/// The length of PHP's `json_encode` of the value: serde's JSON, plus PHP's escaped slashes and its `\uXXXX` for every
/// non-ASCII character.
fn php_json_len(value: &Value) -> usize {
    let encoded = value.to_string();
    let extra: usize = encoded
        .chars()
        .map(|c| match c {
            '/' => 1,
            c if !c.is_ascii() => 6 * c.len_utf16() - c.len_utf8(),
            _ => 0,
        })
        .sum();
    encoded.len() + extra
}

/// Redacts a result as PHP did: the connection's password, then the sanitizer's secret patterns, in every key and string.
fn redact(value: Value, password: &str) -> Value {
    let text = |text: &str| {
        let text = if password.is_empty() {
            text.to_owned()
        } else {
            text.replace(password, "[REDACTED]")
        };
        crate::sanitizer::redact_text(&text)
    };
    match value {
        Value::String(value) => Value::String(text(&value)),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| redact(value, password))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (text(&key), redact(value, password)))
                .collect(),
        ),
        other => other,
    }
}

/// The read's result with the password redacted; other kinds' runs answer their proof as it is.
pub(super) fn project_result<'a>(
    _: &'a mut AnyTransaction<'_>,
    intent: &'a Value,
    proof: &'a Value,
) -> worker::Projection<'a> {
    Box::pin(async move {
        if intent["read"].is_null() {
            return Ok(proof.clone());
        }
        Ok(redact(proof.clone(), &connection_password(intent).await?))
    })
}

async fn connection_password(intent: &Value) -> laravel::Result<String> {
    let ciphertext = gateway_db()?
        .query("select password from database_connections where id=?")
        .bind(
            intent["connection_id"]
                .as_i64()
                .ok_or_else(intent_invalid)?,
        )
        .scalar::<Option<String>>()
        .await?
        .ok_or_else(intent_invalid)?;
    stored_password(ciphertext.as_deref())
}

/// The stored password to redact, or none: a SQLite connection has no password (its column is NULL), so its result gets
/// only the general credential redaction. A stored value that does not decrypt is refused.
fn stored_password(ciphertext: Option<&str>) -> laravel::Result<String> {
    match ciphertext.filter(|ciphertext| !ciphertext.is_empty()) {
        None => Ok(String::new()),
        Some(ciphertext) => credential(ciphertext).ok_or_else(intent_invalid),
    }
}

pub(super) async fn intent_payload(
    db: &laravel::db::AnyConnection,
    intent_id: i64,
    connection: i64,
    node: i64,
) -> laravel::Result<Value> {
    let encrypted = db
        .query(
            "select payload from database_execution_intents
        where id=? and target_type='database_connection' and target_id=? and node_id=?",
        )
        .bind(intent_id)
        .bind(connection)
        .bind(node)
        .scalar::<String>()
        .await?
        .ok_or_else(intent_invalid)?;
    let decrypted = laravel::crypt::decrypt_string(&encrypted).map_err(|_| intent_invalid())?;
    serde_json::from_str(&decrypted).map_err(|_| intent_invalid())
}

/// The refusal while a read cannot run on its server's executor, with nothing recorded.
pub(super) fn executor_unavailable(reason: &'static str) -> Answer {
    let (status, mut body, header) = reject(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot run this database read on its executor.",
    );
    body["error"]["details"] = json!({"reason": reason});
    (status, body, header)
}

/// What the read needs from its server's Node before anything is recorded: the server's running Docker Process, the
/// Node's recorded recipient key and its report of the read actions. Answers the recipient key.
pub(super) async fn executor_ready(
    tx: &mut AnyTransaction<'_>,
    server: i64,
    node: i64,
) -> laravel::Result<Option<String>> {
    let ready = tx
        .query(
            r"select 1 from database_servers s join processes p on p.id=s.process_id
            and p.owner_id=s.node_id and p.owner_type='App\Models\Node'
            where s.id=? and p.runtime='docker' and p.status='active' and p.desired_state='running'",
        )
        .bind(server)
        .scalar::<i64>()
        .await?
        .is_some();
    let Some(recipient) = super::credentials::recipient_in(tx, node)
        .await?
        .filter(|_| ready)
    else {
        return Ok(None);
    };
    let report = tokio::time::timeout(std::time::Duration::from_secs(2), bus::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
    let featured = report.as_ref().is_some_and(|report| {
        FEATURES
            .iter()
            .all(|feature| report.features.iter().any(|entry| entry == feature))
    });
    Ok(
        (featured && super::create::reports_actions(report.as_ref(), REQUIRED))
            .then_some(recipient),
    )
}

/// What an external or SQLite read needs from the Node that runs it before anything is recorded: its recorded recipient key and its report
/// of the read action. Answers the recipient key.
pub(super) async fn node_ready(
    tx: &mut AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Option<String>> {
    let Some(recipient) = super::credentials::recipient_in(tx, node).await? else {
        return Ok(None);
    };
    let report = tokio::time::timeout(std::time::Duration::from_secs(2), bus::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
    Ok(
        super::create::reports_actions(report.as_ref(), &[Action::DatabaseSqlRead])
            .then_some(recipient),
    )
}

/// Records the engine-run Operation under its own read fence and admits its first step. The caller commits, then
/// publishes the start with [`publish`].
pub(super) async fn record(
    tx: &mut AnyTransaction<'_>,
    request: &str,
    replay: Option<&Replay>,
    connection: i64,
    node: i64,
    input: &Value,
) -> laravel::Result<(Value, i64)> {
    let fence = read_fence(input).ok_or_else(intent_invalid)?;
    let now = bus::now();
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_connection',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(connection)
        .bind(node)
        .bind(input.to_string())
        .bind(request)
        .bind(replay.map(|value| value.key.as_str()))
        .bind(replay.map(|value| value.fingerprint.as_str()))
        .bind(&fence)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database read Operation"))?;
    worker::record_start(tx, operation, &ENGINE).await?;
    crate::firewall_notices::operation(tx, operation, true, true).await?;
    let data = crate::firewall::operation_data(tx, operation, false).await?;
    Ok((data, operation))
}

pub(super) async fn publish(id: i64) {
    if bus::publish_start(id).await.is_err() {
        tracing::error!(
            operation = id,
            "Database read start publish was not confirmed"
        );
    }
}

/// The sealed secret of an external or SQLite read, for the Node that runs it: the connection's own password (an external
/// server's; a SQLite file has none) and a query's SQL.
async fn local_secret(intent: &Value, id: i64) -> laravel::Result<(String, Value)> {
    let node = intent["node_id"].as_i64().ok_or_else(intent_invalid)?;
    let recipient = super::credentials::recipient(node)
        .await?
        .ok_or_else(intent_invalid)?;
    let db = gateway_db()?;
    let mut secret = json!({});
    if !sqlite(intent) {
        let ciphertext = db
            .query("select password from database_connections where id=? and database_server_id is null")
            .bind(id)
            .scalar::<String>()
            .await?
            .ok_or_else(intent_invalid)?;
        secret["password"] = json!(credential(&ciphertext).ok_or_else(intent_invalid)?);
    }
    if let Some(intent_id) = intent["intent_id"].as_i64() {
        let payload = intent_payload(&db, intent_id, id, node).await?;
        secret["sql"] = payload["sql"]
            .as_str()
            .map(Value::from)
            .ok_or_else(intent_invalid)?;
    }
    Ok((recipient, secret))
}

pub(super) fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.connection_intent_invalid")
}

fn credential(ciphertext: &str) -> Option<String> {
    laravel::crypt::decrypt_string(ciphertext)
        .ok()
        .filter(|value| !value.is_empty() && value.len() <= 1024 && !value.contains('\0'))
}

pub(super) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    if !matches!(
        action,
        Action::DatabaseSqlRead | Action::PostgresRowUpdate | Action::ValkeyConfigRead
    ) {
        return Ok(None);
    }
    let id = intent["connection_id"]
        .as_i64()
        .ok_or_else(intent_invalid)?;
    if action == Action::DatabaseSqlRead && (external(intent) || sqlite(intent)) {
        return local_secret(intent, id).await.map(Some);
    }
    let server = intent["server_id"].as_i64().ok_or_else(intent_invalid)?;
    let node = intent["node_id"].as_i64().ok_or_else(intent_invalid)?;
    let recipient = super::credentials::recipient(node)
        .await?
        .ok_or_else(intent_invalid)?;
    let db = gateway_db()?;
    let ciphertext = db
        .query(
            "select case when c.driver='redis' then s.root_password else c.password end
         from database_connections c join database_servers s on s.id=c.database_server_id
         where c.id=? and s.id=? and s.node_id=? and s.process_id=?",
        )
        .bind(id)
        .bind(server)
        .bind(node)
        .bind(intent["process_id"].as_i64().ok_or_else(intent_invalid)?)
        .scalar::<String>()
        .await?
        .ok_or_else(intent_invalid)?;
    let password = credential(&ciphertext).ok_or_else(intent_invalid)?;
    let mut secret = json!({"password":password});
    if action == Action::DatabaseSqlRead {
        // A query's SQL is a protected input: it waits encrypted in the execution intent and reaches only the sealed secret.
        if let Some(intent_id) = intent["intent_id"].as_i64() {
            let payload = intent_payload(&db, intent_id, id, node).await?;
            secret["sql"] = payload["sql"]
                .as_str()
                .map(Value::from)
                .ok_or_else(intent_invalid)?;
        }
        return Ok(Some((recipient, secret)));
    }
    if action == Action::PostgresRowUpdate {
        let intent_id = intent["intent_id"].as_i64().ok_or_else(intent_invalid)?;
        let assignment = intent_payload(&db, intent_id, id, node).await?;
        for key in ["key", "value"] {
            secret[key] = json!(assignment[key].as_i64().ok_or_else(intent_invalid)?);
        }
    }
    Ok(Some((recipient, secret)))
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
