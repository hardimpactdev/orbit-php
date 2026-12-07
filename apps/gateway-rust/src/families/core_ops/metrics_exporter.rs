//! Settlement of a bound Gateway plan with no engine steps.
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

pub(crate) const METRICS_EXPORTER: &str = "metrics.exporter_preference";

fn for_kind(kind: &str) -> bool {
    matches!(kind, "metrics.exporter_enable" | "metrics.exporter_disable")
}

/// The receipt-bound plan of an exporter change: its member and Metrics Node steps.
pub(crate) const RECEIPT_PLAN: &str = "metrics.exporter_enable.r1";

pub(crate) const DISABLE_PLAN: &str = "metrics.exporter_disable.r1";

const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: for_kind,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(on_receipt(node, line)),
};

crate::families::local_plan!(METRICS_EXPORTER);
crate::families::local_plan!(RECEIPT_PLAN);
crate::families::local_plan!(DISABLE_PLAN);
crate::families::engine_handler!(HANDLER);
crate::firewall_notices::activity_command!("metrics:exporter:disable");

/// An exporter Operation bound to a receipt plan (members and the Metrics Node) runs the shared receipt engine; one with no
/// Metrics role is the preference-only local plan, settled here.
async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    if receipt_bound(id).await? {
        return crate::families::receipt_plan::advance(id, deadline).await;
    }
    let _writer = crate::engine::WRITER.lock().await;
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    crate::engine::claim(&mut tx, id).await?;
    settle(&mut tx, id, deadline).await?;
    tx.commit().await?;
    Ok(())
}

/// Whether the Operation carries a receipt plan of its own kind, rather than the preference-only local plan.
async fn receipt_bound(id: i64) -> laravel::Result<bool> {
    let state = crate::activity_http::gateway_db()?
        .query("select state from operations where id = ?")
        .bind(id)
        .scalar::<String>()
        .await?
        .and_then(|state| serde_json::from_str::<Value>(&state).ok());
    Ok(state.is_some_and(|state| state["engine"]["receipt_plan"].is_object()))
}

/// Receipts belong to receipt-bound exporter plans; the preference-only plan sends no order.
async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, _)) = crate::engine::receipt_step(&line)? else {
        return Ok(());
    };
    if receipt_bound(id).await? {
        super::super::receipt_plan::on_receipt(node, line).await?;
    }
    Ok(())
}

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    operation_version: i64,
    parent_operation_id: Option<i64>,
    target_type: String,
    target_id: i64,
    node_id: Option<i64>,
    input: String,
    state: String,
    status: String,
    sequence: i64,
    cancel_ms: Option<i64>,
}

fn metrics_result(id: i64, row: &Operation, state: &Value) -> Option<Value> {
    let node = row.node_id?;
    let input: Value = serde_json::from_str(&row.input).ok()?;
    let enabled = row.kind == "metrics.exporter_enable";
    let preference = if enabled { "enabled" } else { "disabled" };
    (for_kind(&row.kind)
        && row.operation_version == 1
        && row.parent_operation_id.is_none()
        && row.target_type == "metrics"
        && row.target_id == node
        && input["exporter_node_id"].as_i64() == Some(node)
        && input["enabled"].as_bool() == Some(enabled)
        && ["metrics_address", "runtime", "service"]
            .iter()
            .all(|&key| input.get(key).is_some_and(Value::is_null))
        && state["engine"]["observed_preference"] == preference
        && state["engine"]["owner"] == "rust"
        && state["swamp_run_id"] == format!("engine-{id}"))
    .then(|| json!({"node_id": node, "status": preference, "preference_only": true}))
}

enum Outcome {
    Succeeded,
    Cancelled,
    TimedOut,
}

fn outcome(
    deadline_event: bool,
    cancel_ms: Option<i64>,
    deadline_ms: i64,
    now: i64,
) -> Option<Outcome> {
    if cancel_ms.is_some_and(|cancel| cancel < deadline_ms) {
        Some(Outcome::Cancelled)
    } else if now >= deadline_ms {
        Some(Outcome::TimedOut)
    } else if !deadline_event {
        Some(Outcome::Succeeded)
    } else {
        None
    }
}

/// The caller has claimed the SQLite writer. A lost event can retry this same plan without a step or another admission.
async fn settle(tx: &mut AnyTransaction<'_>, id: i64, deadline_event: bool) -> laravel::Result<()> {
    let invalid = || crate::engine::fail("engine.local_plan_mismatch");
    let row = tx.query("select kind, operation_version, parent_operation_id, target_type, target_id, node_id,
        input, state, status, sequence, cast(round(unixepoch(cancel_requested_at, 'subsec') * 1000) as integer) as cancel_ms
        from operations where id = ?")
        .bind(id).select_one_as::<Operation>().await?.ok_or_else(invalid)?;
    let mut state: Value = serde_json::from_str(&row.state).map_err(|_| invalid())?;
    let result = match state["engine"]["local_plan"].as_str() {
        Some(METRICS_EXPORTER) => metrics_result(id, &row, &state).ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    let deadline_ms = state["engine"]["deadline_ms"]
        .as_i64()
        .filter(|ms| *ms > 0)
        .ok_or_else(invalid)?;
    let budget = state["engine"]["budget_seconds"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .ok_or_else(invalid)?;
    let pending = state["engine"]["start_pending"]
        .as_bool()
        .ok_or_else(invalid)?;
    if matches!(
        row.status.as_str(),
        "succeeded" | "failed" | "cancelled" | "interrupted"
    ) {
        return Ok(());
    }
    if row.status != "queued" || !pending {
        return Err(invalid());
    }

    let started_ms = crate::engine::now_ms();
    let finished_ms = crate::engine::now_ms();
    let (status, error, result, start, cancel) = match outcome(
        deadline_event,
        row.cancel_ms,
        deadline_ms,
        finished_ms,
    ) {
        Some(Outcome::Succeeded) => ("succeeded", None, Some(result), Some(started_ms), None),
        Some(Outcome::Cancelled) => ("cancelled", None, None, None, None),
        Some(Outcome::TimedOut) => {
            let code = "operation.timed_out";
            state["native_failure"] = json!({"detail": format!("The Operation exceeded its {budget}-second run budget.")});
            (
                "failed",
                Some(code),
                Some(json!({"error_code": code})),
                None,
                Some(finished_ms),
            )
        }
        None => return Ok(()),
    };
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["started_ms"] = json!(start);
    state["engine"]["finished_ms"] = json!(finished_ms);
    let updated = tx.query("update operations set status = ?, error_code = ?, result = ?, state = ?,
        started_at = datetime(? / 1000, 'unixepoch'), finished_at = datetime(? / 1000, 'unixepoch'),
        cancel_requested_at = coalesce(cancel_requested_at, datetime(? / 1000, 'unixepoch')),
        current_step = null, failed_step = null, lock_key = null, sequence = sequence + 1,
        updated_at = datetime(? / 1000, 'unixepoch')
        where id = ? and sequence = ? and status = 'queued' and json_extract(state, '$.engine.start_pending') = 1")
        .bind(status).bind(error).bind(result.map(|result| result.to_string())).bind(state.to_string())
        .bind(start).bind(finished_ms).bind(cancel).bind(finished_ms).bind(id).bind(row.sequence)
        .statement().await?;
    if updated.rows_affected() != 1 {
        return Err(crate::engine::fail("engine.local_settlement_unconfirmed"));
    }
    crate::firewall_notices::operation(tx, id, false, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_exporter_kinds_project_only_the_bound_preference() {
        for (kind, enabled, preference) in [
            ("metrics.exporter_enable", true, "enabled"),
            ("metrics.exporter_disable", false, "disabled"),
        ] {
            let input = json!({
                "exporter_node_id": 2, "enabled": enabled,
                "metrics_address": null, "runtime": null, "service": null,
            });
            let state = json!({
                "engine": {"owner": "rust", "observed_preference": preference},
                "swamp_run_id": "engine-7",
            });
            let mut row = Operation {
                kind: kind.into(),
                operation_version: 1,
                parent_operation_id: None,
                target_type: "metrics".into(),
                target_id: 2,
                node_id: Some(2),
                input: input.to_string(),
                state: state.to_string(),
                status: "queued".into(),
                sequence: 1,
                cancel_ms: None,
            };
            assert_eq!(
                metrics_result(7, &row, &state),
                Some(json!({"node_id": 2, "status": preference, "preference_only": true})),
            );
            assert_eq!(metrics_result(8, &row, &state), None);
            row.input = json!({"exporter_node_id": 2, "enabled": enabled}).to_string();
            assert_eq!(metrics_result(7, &row, &state), None);
        }
    }
}
