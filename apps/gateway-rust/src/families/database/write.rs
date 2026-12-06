//! Public SQL writes use a journaled action and a count-only receipt.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use orbit_executor_core::{
    action::Action,
    executor::{DATABASE_WRITE_NOT_SENT, RUN_INTERRUPTED},
};
use orbit_nats::machine::NodeCapabilities;
use serde_json::{Value, json};

use super::{engine as worker, read, server_create::reject};
use crate::{
    activity_http::{Answer, gateway_db},
    credential_admission::Replay,
    engine as bus,
};

pub(super) const KIND: &str = "database.write";
pub(super) const STEP: &str = "run-write";
pub(super) const UNKNOWN: &str = "database.write_outcome_unknown";
pub(super) const DRAIN_UNCONFIRMED: &str = "database.write_drain_unconfirmed";
pub(super) const DRAIN_STEP: &str = "drain-write";
const FEATURE: &str = "database.sql.write_receipt";

pub(super) static DRAIN: worker::StepDefinition = worker::StepDefinition {
    name: DRAIN_STEP,
    action: Action::DatabaseSqlWriteDrain,
    budget_ms: 60_000,
    resend_ms: 12_000,
    order_input: |intent, previous| (ENGINE.steps[1].order_input)(intent, previous),
    evidence: |_, _, receipt| {
        (read::output(receipt)?["drained"] == true).then(|| json!({"drained":true}))
    },
    failure_code: |_| UNKNOWN,
};

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence,
    steps: &[
        read::INSPECT,
        worker::StepDefinition {
            name: STEP,
            action: Action::DatabaseSqlWrite,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |intent, previous| {
                let mut order = json!({"driver":intent["driver"],"database":intent["database"]});
                if read::sqlite(intent) {
                    order["file"] = intent["file"].clone();
                } else if read::external(intent) {
                    order["external"] =
                        json!({"host":intent["host"],"port":intent["port"],"user":intent["user"]});
                } else {
                    let run = previous.ok_or_else(read::intent_invalid)?;
                    order["run"] = json!({"id":run["id"],"started_at":run["started_at"],
                        "container_port":intent["container_port"],"host":intent["host"],"port":intent["port"],"user":intent["user"]});
                }
                Ok(order)
            },
            evidence: |intent, previous, outcome| {
                let output = read::output(outcome)?;
                if read::sqlite(intent) {
                    (output["file"] == true).then_some(())?;
                } else if read::external(intent) {
                    (output["external"] == true).then_some(())?;
                } else {
                    read::same_run(previous, &output)?;
                }
                let count = output["row_count"].as_u64()?.min(i64::MAX as u64);
                Some(json!({"backend":"active","row_count":count,"truncated":false}))
            },
            failure_code: |code| match code {
                Some(UNKNOWN | RUN_INTERRUPTED | DATABASE_WRITE_NOT_SENT) => UNKNOWN,
                _ => "database.query_failed",
            },
        },
    ],
    project: |tx, intent, proof| {
        Box::pin(async move {
            clear_intent(tx, intent).await?;
            Ok(proof.clone())
        })
    },
    project_failure: Some(|tx, intent, _, step, _| {
        Box::pin(async move {
            clear_intent(tx, intent).await?;
            Ok(if matches!(step, STEP | DRAIN_STEP) {
                "Run the statement"
            } else {
                "Inspect the server"
            })
        })
    }),
};

pub(super) fn steps(intent: &Value) -> &'static [worker::StepDefinition] {
    if read::sqlite(intent) || read::external(intent) {
        &ENGINE.steps[1..]
    } else {
        ENGINE.steps
    }
}

/// The managed server fence is also taken by create, import and teardown. For other connections the fence names the connection.
fn fence(intent: &Value) -> Option<String> {
    intent["server_id"]
        .as_i64()
        .map(|id| format!("database_server:{id}"))
        .or_else(|| read::fence(intent))
}

pub(super) fn unavailable(reason: &'static str) -> Answer {
    let (status, mut body, header) = reject(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot run this database write on its executor. Converge the Node and try again.",
    );
    body["error"]["details"] = json!({"reason":reason});
    (status, body, header)
}

pub(super) async fn availability(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    server: Option<i64>,
    mysql: bool,
) -> laravel::Result<Option<Answer>> {
    if let Some(server) = server
        && tx
            .query(
                r"select 1 from database_servers s join processes p on p.id=s.process_id
            and p.owner_id=s.node_id and p.owner_type='App\Models\Node'
            join nodes n on n.id=s.node_id
            where s.id=? and s.status='active' and p.runtime='docker' and p.status='active'
            and p.desired_state='running' and n.status='active'",
            )
            .bind(server)
            .scalar::<i64>()
            .await?
            .is_none()
    {
        return Ok(Some(unavailable("endpoint_unavailable")));
    }
    if super::credentials::recipient_in(tx, node).await?.is_none() {
        return Ok(Some(unavailable("recipient_unavailable")));
    }
    let report = tokio::time::timeout(std::time::Duration::from_secs(2), bus::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
    let mut actions = vec![Action::DatabaseSqlWrite];
    if mysql {
        actions.push(Action::DatabaseSqlWriteDrain);
    }
    let mut features = vec![FEATURE];
    if server.is_some() {
        actions.push(Action::DockerContainerRead);
        features.extend([
            "docker.container.read_membership",
            "docker.container.read_replay",
        ]);
    }
    let ready = super::create::reports_actions(report.as_ref(), &actions)
        && report.as_ref().is_some_and(|report| {
            features
                .iter()
                .all(|feature| report.features.iter().any(|entry| entry == feature))
        });
    Ok((!ready).then(|| unavailable("missing_capability")))
}

pub(super) fn busy() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns this target.",
    )
}

pub(super) async fn pending(tx: &mut AnyTransaction<'_>, connection: i64) -> laravel::Result<bool> {
    Ok(tx.query("select id from operations where kind='database.write' and target_type='database_connection'
        and target_id=? and (lock_key is not null or status in ('queued','running','waiting')) limit 1")
        .bind(connection).scalar::<i64>().await?.is_some())
}

pub(super) async fn held(
    tx: &mut AnyTransaction<'_>,
    intent: &Value,
) -> laravel::Result<Option<Answer>> {
    let connection = intent["connection_id"]
        .as_i64()
        .ok_or_else(read::intent_invalid)?;
    let server = intent["server_id"].as_i64();
    let process = intent["process_id"].as_i64();
    let held = tx.query("select id from operations where lock_key in (?,?) or (status in ('queued','running','waiting')
        and (lock_key in (?,?) or (target_type='database_server' and target_id=?) or
        (target_type='database_connection' and target_id=? and kind<>'database.read'))) limit 1")
        .bind(fence(intent)).bind(read::fence(intent))
        .bind(server.map(|server| format!("database_user:{server}")))
        .bind(process.map(|process| format!("process:{process}")))
        .bind(server).bind(connection).scalar::<i64>().await?.is_some();
    Ok(held.then(busy))
}

/// The worker rechecks the recorded revision and exact placement before the first effect order.
/// After a send, the encrypted snapshot and recorded inspect supply the same bound input during recovery.
pub(super) async fn live(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<bool> {
    Ok(tx.query(r#"select 1 from database_connections c join nodes n on n.id=? and n.status='active'
        left join database_servers s on s.id=c.database_server_id
        left join processes p on p.id=s.process_id
        where c.id=? and coalesce(c.updated_at,'')=? and c.driver=? and c.node_id is ?
        and c.database_server_id is ? and (c.database_server_id is null or
            (s.status='active' and s.node_id=n.id and s.process_id=? and s.port=? and n.wireguard_ip=?
             and p.status='active' and p.desired_state='running' and p.runtime='docker'))"#)
        .bind(intent["node_id"].as_i64()).bind(intent["connection_id"].as_i64())
        .bind(intent["revision"].as_str()).bind(intent["driver"].as_str()).bind(intent["connection_node_id"].as_i64())
        .bind(intent["server_id"].as_i64()).bind(intent["process_id"].as_i64())
        .bind(intent["port"].as_i64()).bind(intent["host"].as_str()).scalar::<i64>().await?.is_some())
}

pub(super) async fn record(
    tx: &mut AnyTransaction<'_>,
    request: &str,
    replay: Option<&Replay>,
    connection: i64,
    node: i64,
    input: &Value,
) -> laravel::Result<(Value, i64)> {
    let fence = fence(input).ok_or_else(read::intent_invalid)?;
    let now = bus::now();
    let operation = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_connection',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(connection).bind(node).bind(input.to_string()).bind(request)
        .bind(replay.map(|value| value.key.as_str())).bind(replay.map(|value| value.fingerprint.as_str()))
        .bind(fence).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(read::intent_invalid)?;
    worker::record_start(tx, operation, &ENGINE).await?;
    crate::firewall_notices::operation(tx, operation, true, true).await?;
    Ok((
        crate::firewall::operation_data(tx, operation, false).await?,
        operation,
    ))
}

pub(super) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    let id = intent["connection_id"]
        .as_i64()
        .ok_or_else(read::intent_invalid)?;
    let node = intent["node_id"]
        .as_i64()
        .ok_or_else(read::intent_invalid)?;
    let intent_id = intent["intent_id"]
        .as_i64()
        .ok_or_else(read::intent_invalid)?;
    let recipient = super::credentials::recipient(node)
        .await?
        .ok_or_else(read::intent_invalid)?;
    let mut secret = read::intent_payload(&gateway_db()?, intent_id, id, node).await?;
    if action == Action::DatabaseSqlWriteDrain {
        secret = json!({"password": secret["password"]});
    }
    Ok(Some((recipient, secret)))
}

async fn clear_intent(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<()> {
    tx.query("delete from database_execution_intents where id=? and target_type='database_connection' and target_id=? and node_id=?")
        .bind(intent["intent_id"].as_i64()).bind(intent["connection_id"].as_i64()).bind(intent["node_id"].as_i64())
        .statement().await?;
    Ok(())
}
