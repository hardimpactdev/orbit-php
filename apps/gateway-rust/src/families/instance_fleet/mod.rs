pub(crate) use power::matches_power_intent;
pub(crate) mod complete;
mod env_import;
pub(crate) mod instance_destroy;
pub(crate) mod instance_finalize;
pub(crate) mod instance_fleet_worker;
pub(crate) mod instance_php_index;
mod instance_php_index_policy;
mod instance_readiness;
pub(crate) mod instance_sync_environment;
mod node_steps;
pub(crate) mod peer_dns;
pub(super) mod power;
mod power_bus;
pub(crate) mod reboot;
mod register;
mod run_steps;
mod unregister;
mod wake;

use laravel::{db::AnyTransaction, routing::Routing};
use serde_json::{Value, json};

use crate::{activity_http::gateway_db, engine::now_ms};

pub(crate) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/private/instance-power/sleep/admit", power::admit);
        route.post("/v1/private/instance-power/wake/admit", wake::admit);
    });
}

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    operation_version: i64,
    parent_operation_id: Option<i64>,
    target_type: String,
    target_id: i64,
    node_id: i64,
    triggered_by: Option<String>,
    lock_key: Option<String>,
    status: String,
    cancel_requested_at: Option<String>,
    input: String,
    state: String,
}

fn incompatible() -> laravel::Error {
    laravel::abort_with(503, "engine.instance_plan_mismatch")
}

fn timestamp() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

async fn load(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    kind: &str,
    plan: &str,
) -> laravel::Result<Option<(Operation, Value, Value)>> {
    tx.query("update operations set id = id where id = ?")
        .bind(id)
        .statement()
        .await?;
    let Some(row) = tx
        .query(
            "select kind, operation_version, parent_operation_id, target_type,
        target_id, node_id, triggered_by, lock_key, status, cancel_requested_at, input, state
        from operations where id = ?",
        )
        .bind(id)
        .select_one_as::<Operation>()
        .await?
    else {
        return Ok(None);
    };
    if !matches!(row.status.as_str(), "queued" | "running") {
        return Ok(None);
    }
    let input: Value = serde_json::from_str(&row.input).map_err(|_| incompatible())?;
    let state: Value = serde_json::from_str(&row.state).map_err(|_| incompatible())?;
    if row.kind != kind
        || row.operation_version != 1
        || row.parent_operation_id.is_some()
        || row.target_type != "instance"
        || row.target_id <= 0
        || row.node_id <= 0
        || input["instance_id"] != row.target_id
        || input["node_id"] != row.node_id
        || state["swamp_run_id"] != format!("engine-{id}")
        || state["engine"]["owner"] != "rust"
        || state["engine"]["instance_plan"] != plan
    {
        return Err(incompatible());
    }
    Ok(Some((row, input, state)))
}

async fn claim(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    row: &Operation,
    state: &mut Value,
) -> laravel::Result<()> {
    if row.status == "queued" {
        let at = timestamp();
        state["engine"]["started_ms"] = json!(now_ms());
        state["engine"]["start_pending"] = false.into();
        tx.query(
            "update operations set status = 'running', started_at = ?, dispatched_at = ?,
            sequence = sequence + 1, updated_at = ?, state = ? where id = ?",
        )
        .bind(&at)
        .bind(&at)
        .bind(&at)
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    }
    if state["engine"]["started_ms"].as_i64().is_none() {
        return Err(incompatible());
    }
    Ok(())
}

/// The PHP subscriber still owns terminal projection and acknowledgement of projection retries.
async fn end(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    mut state: Value,
    outcome: Value,
) -> laravel::Result<()> {
    state["engine"]["finished_ms"] = json!(now_ms());
    state["engine"]["instance_outcome"] = outcome;
    tx.query(
        "update operations set state = ?, sequence = sequence + 1, updated_at = ? where id = ?",
    )
    .bind(state.to_string())
    .bind(timestamp())
    .bind(id)
    .statement()
    .await?;
    Ok(())
}
