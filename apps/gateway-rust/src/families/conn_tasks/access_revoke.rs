//! Receipt plan for revision-bound cleanup of a registered provider's Gateway sessions.

use std::time::Duration;

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use orbit_executor_core::{
    action::Action,
    conn_access::{Request, Selection},
    seal,
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{
    activity_http::{Answer, error, gateway_db},
    engine::{self, StepRow},
    public_http::accepted_operation,
};

use super::conn::public::{self, relay::Deadline};
use crate::families::{EngineHandler, receipt_plan};

pub(crate) const CLEANUP: &str = "conn.gateway_sessions_revoke";
const ACTION: Action = Action::ConnAccessRevoke;
const STEP: &str = "revoke-access";
const BUDGET_SECONDS: i64 = 240;

const ENGINE_HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == CLEANUP,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};
crate::families::engine_handler!(ENGINE_HANDLER);
crate::families::local_plan!("conn.gateway_sessions_revoke.r1");

#[derive(laravel::db::FromRow)]
struct Environment {
    url: String,
    cleanup_version: i64,
    cleanup_completed_version: i64,
    admin_session: String,
    runnable: bool,
}

const ENVIRONMENT: &str = "select e.url, e.cleanup_version, e.cleanup_completed_version, e.admin_session,
    (e.instance_id is null or exists(select 1 from instances i where i.id=e.instance_id and i.status != 'removing'
        and not exists(select 1 from instance_runtimes r where r.instance_id=i.id and r.power_state='stopped'))) as runnable
    from conn_environments e where e.id = ?";
const GATEWAY: &str = "select n.id from nodes n join node_roles r on r.node_id = n.id
    where n.status = 'active' and r.role = 'gateway' and r.status = 'active' order by n.id limit 1";

/// Private entry for the registration and Instance after-commit hooks, sweep, and owed work.
pub(crate) async fn admit_cleanup(
    deadline: Deadline,
    request_id: &str,
    caller: i64,
    environment: i64,
    deferred: bool,
) -> laravel::Result<Answer> {
    deadline.check()?;
    if !public::enabled().await? {
        return Ok(conflict(
            "operation.kind_unavailable",
            "This integration needs its matching executor capability.",
        ));
    }
    let db = gateway_db()?;
    let Some(gateway) = db.query(GATEWAY).scalar::<i64>().await? else {
        return Ok(gateway_missing());
    };
    if db.query("select 1 from conn_environments where id = ? and cleanup_version > cleanup_completed_version")
        .bind(environment).scalar::<i64>().await?.is_none() {
        return Ok(no_work());
    }
    // NATS qualification happens outside SQLite's writer transaction. The Node and its key are checked again there.
    let recipient = executor_recipient(gateway).await?;
    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    engine::claim(&mut tx, 0).await?;
    let Some(current_gateway) = tx.query(GATEWAY).scalar::<i64>().await? else {
        return Ok(gateway_missing());
    };
    let Some(env) = tx
        .query(ENVIRONMENT)
        .bind(environment)
        .select_one_as::<Environment>()
        .await?
        .filter(|env| env.runnable && env.cleanup_version > env.cleanup_completed_version)
    else {
        return Ok(no_work());
    };
    if tx
        .query(
            "select 1 from operations where kind in ('conn.pairing_create', 'conn.session_hold')
        and json_extract(input,'$.conn_environment_id') = ?
        and status not in ('succeeded','failed','cancelled','interrupted') limit 1",
        )
        .bind(environment)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(conflict(
            "conn.pairing_in_progress",
            "A pairing on this server still runs with the earlier session. Clean up after it ends.",
        ));
    }
    if deferred && tx.query("select (status='failed' and julianday(coalesce(finished_at, updated_at)) > julianday('now','-15 minutes'))
        from operations where kind in ('conn.pairing_revoke','conn.gateway_sessions_revoke')
        and json_extract(input,'$.conn_environment_id') = ? order by id desc limit 1")
        .bind(environment).scalar::<bool>().await?.unwrap_or_default() {
        return Ok(no_work());
    }
    let Some(recipient) = recipient.filter(|_| gateway == current_gateway) else {
        return Ok(executor_unavailable());
    };
    let current_recipient =
        super::super::database::credentials::recipient_in(&mut tx, gateway).await?;
    if current_recipient.as_ref() != Some(&recipient) || admin(&env.admin_session).is_none() {
        return Ok(executor_unavailable());
    }
    let lock = format!("conn_environment:{environment}");
    let input = json!({
        "conn_environment_id": environment, "cleanup_version": env.cleanup_version,
        "caller_node_id": caller, "intent": {"url": env.url},
    });
    let now = engine::now();
    let operation = tx.query("insert into operations
        (operation_version, kind, target_type, target_id, node_id, input, state,
         status, sequence, attempts, triggered_by, lock_key, created_at, updated_at)
        values (1, ?, 'conn_environment', ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?, ?) returning id")
        .bind(CLEANUP).bind(environment).bind(gateway).bind(input.to_string()).bind(&lock)
        .bind(&now).bind(&now).insert_returning_id().await;
    let operation = match operation {
        Ok(Some(id)) => id,
        Err(error) if error.to_string().contains("operations.lock_key") => {
            return Ok(conflict(
                "operation.target_busy",
                "Another Operation owns this target.",
            ));
        }
        Err(error) if error.to_string().contains("operation.version_deprecated") => {
            return Ok(conflict(
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
            ));
        }
        Err(error) => return Err(error),
        Ok(None) => return Err(engine::fail("conn.cleanup_operation_missing")),
    };
    let order = Request {
        url: env.url,
        environment_id: environment,
        selection: Selection::GatewayCleanup {
            revision: env.cleanup_version,
            label: "Orbit Gateway".into(),
        },
    };
    let expect = json!({"mode": "gateway_cleanup", "environment_id": environment, "revision": env.cleanup_version});
    bind(&mut tx, operation, gateway, &lock, order, expect, recipient).await?;
    crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
    let answer = accepted_operation(&mut tx, operation, false, request_id).await?;
    deadline.commit(tx).await?;
    drop(writer);
    if engine::publish_start(operation).await.is_err() {
        tracing::warn!(operation, "Conn cleanup start remains pending");
    }
    Ok(answer)
}

async fn executor_recipient(node: i64) -> laravel::Result<Option<String>> {
    let Some(recipient) = super::super::database::credentials::recipient(node).await? else {
        return Ok(None);
    };
    let report = tokio::time::timeout(Duration::from_secs(2), engine::node_report(node)).await;
    if !matches!(report, Ok(Ok(report)) if ["actions", "node_targets"].iter().all(|field|
        report[field].as_array().is_some_and(|actions| actions.iter().any(|action| action == ACTION.name()))))
    {
        return Ok(None);
    }
    Ok(engine::node_consumer_live(node).await.then_some(recipient))
}

async fn bind(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    node: i64,
    fence: &str,
    order: Request,
    expect: Value,
    recipient: String,
) -> laravel::Result<()> {
    let now = engine::now_ms();
    let state = json!({
        "swamp_run_id": format!("engine-{operation}"),
        "engine": {"owner": "rust", "start_pending": true, "admitted_ms": now,
            "budget_seconds": BUDGET_SECONDS, "deadline_ms": now + BUDGET_SECONDS * 1000,
            "receipt_plan": {"kind": CLEANUP, "fence": fence, "steps": {STEP: {
                "node": node, "action": ACTION.name(), "input": order, "receipt_expect": expect,
                "conn_recipient": recipient,
            }}},
        },
    });
    tx.query("insert into operation_engine_steps
        (operation_id, name, node_id, action, target, \"after\", status, sends, budget_ms, resend_ms,
         optional, success, created_at, updated_at)
        values (?, ?, ?, ?, ?, '[]', 'pending', 0, 120000, 10000, 0, 'output', datetime('now'), datetime('now'))")
        .bind(operation).bind(STEP).bind(node).bind(ACTION.name()).bind(node.to_string())
        .statement().await?;
    tx.query("update operations set state = ?, sequence = sequence + 1 where id = ?")
        .bind(state.to_string())
        .bind(operation)
        .statement()
        .await?;
    Ok(())
}

/// Recheck the live revision before publishing. The Operation fence prevents a concurrent product write.
pub(in crate::families) async fn sign(
    id: i64,
    step: &StepRow,
    input: Value,
    recipient: &Value,
) -> laravel::Result<(String, String, u64)> {
    let unavailable = || engine::fail("conn.revocation_failed");
    let recipient = recipient.as_str().ok_or_else(unavailable)?;
    let encrypted = gateway_db()?
        .query(
            "select e.admin_session from operations o
        join conn_environments e on e.id = o.target_id
        join nodes n on n.id = o.node_id
        where o.id = ? and o.kind = ? and o.status = 'running' and o.node_id = ?
        and o.lock_key = ('conn_environment:' || e.id) and n.executor_database_recipient = ?
        and e.id = json_extract(o.input, '$.conn_environment_id') and e.url = ?
        and e.cleanup_version = json_extract(o.input, '$.cleanup_version')
        and e.cleanup_version > e.cleanup_completed_version",
        )
        .bind(id)
        .bind(CLEANUP)
        .bind(step.node_id)
        .bind(recipient)
        .bind(input["url"].as_str().ok_or_else(unavailable)?)
        .scalar::<String>()
        .await?
        .ok_or_else(unavailable)?;
    let token = admin(&encrypted).ok_or_else(unavailable)?;
    engine::sign_order_with(
        id,
        &step.name,
        step.node_id,
        &step.action,
        &step.target,
        input,
        |order| {
            let binding = json!({"action": order.action, "operation": order.operation.as_str(),
            "node": order.node.as_str(), "nonce": order.nonce.to_string(), "input": order.input});
            let plaintext = Zeroizing::new(
                serde_json::to_vec(&json!({"binding": binding,
            "secret": {"admin_session": token.as_str()}}))
                .map_err(|_| unavailable())?,
            );
            order.input["sealed"] =
                json!(seal::seal(recipient, &plaintext).map_err(|_| unavailable())?);
            Ok(())
        },
    )
}

fn admin(encrypted: &str) -> Option<Zeroizing<String>> {
    let admin = Zeroizing::new(laravel::crypt::decrypt_string(encrypted).ok()?);
    (!admin.is_empty() && admin.len() <= 16384 && admin.bytes().all(|byte| byte.is_ascii_graphic()))
        .then_some(admin)
}

fn no_work() -> Answer {
    (StatusCode::NO_CONTENT, Value::Null, None)
}

fn gateway_missing() -> Answer {
    conflict(
        "conn.gateway_missing",
        "Cleanup needs one active Gateway Node.",
    )
}

fn executor_unavailable() -> Answer {
    conflict(
        "conn.executor_unavailable",
        "The Gateway Node cannot run this revocation on its executor.",
    )
}

fn conflict(code: &'static str, detail: &'static str) -> Answer {
    error(StatusCode::CONFLICT, code, detail, json!({}))
}
