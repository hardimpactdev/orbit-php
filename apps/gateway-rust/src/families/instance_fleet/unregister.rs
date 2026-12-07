//! Checkout removal and settlement of previously admitted bare checkouts.
use orbit_nats::machine::{NodeCapabilities, Outcome, Receipt};
use serde_json::{Value, json};

use super::{
    claim, end, gateway_db, incompatible, load,
    node_steps::{RESEND, Step, send},
    timestamp,
};
use crate::engine::{self, node_id, node_report, now_ms, request_file};
use crate::families::receipt_plan;

pub(super) const KIND: &str = "instance.unregister";
const LEGACY_PLAN: &str = "instance.unregister.host";
pub(crate) const PLAN: &str = "instance.unregister.r1";
const ENSURE: &str = "file.ensure";
const READ: &str = "file.read";
const STEPS: [&str; 3] = ["remove-awake", "remove-cold", "remove-log"];
const BUDGET: i64 = 120_000;

fn paths(target: i64) -> [String; 3] {
    [
        format!("/dev/shm/orbit/hibernation/app-instance-{target}.awake"),
        format!("/data/caddy/orbit/hibernation/app-instance-{target}.cold"),
        format!("/data/caddy/orbit/hibernation/app-instance-{target}.log"),
    ]
}

fn empty(value: &Value) -> bool {
    value.as_array().is_some_and(Vec::is_empty)
}

fn qualifies(input: &Value, target: i64, node: i64) -> bool {
    let runtime = &input["native_destroy"]["native_runtime"];
    let detail = &input["direct_destroy"];
    let database = &detail["database"];
    let member = input["members"]
        .as_array()
        .and_then(|members| match members.as_slice() {
            [member] => Some(member),
            _ => None,
        });
    let teardown = detail["teardown"]
        .as_array()
        .is_some_and(|entries| match entries.as_slice() {
            [entry] => entry["instance_id"] == target && empty(&entry["steps"]),
            _ => false,
        });
    input["unregister"] == true
        && input["force"] == false
        && input.get("container_destroy").is_some_and(Value::is_null)
        && input["removal_id"]
            .as_str()
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        && member.is_some_and(|member| {
            member["instance_id"] == target
                && member["node_id"] == node
                && member.get("route_id").is_some_and(Value::is_null)
                && member["run_teardown"] == false
        })
        && empty(&input["additional_route_ids"])
        && empty(&runtime["processes"])
        && empty(&runtime["schedules"])
        && empty(&detail["runtime"]["processes"])
        && empty(&detail["runtime"]["schedules"])
        && teardown
        && empty(&detail["routes"])
        && detail["node_id"] == node
        && input["environment"] == "development"
        && input["after_operation_id"].is_null()
        && ["connection_ids", "servers", "sqlite"]
            .iter()
            .all(|key| empty(&database[*key]))
}

async fn receipt_plan_bound(id: i64) -> laravel::Result<bool> {
    let count = gateway_db()?
        .query(
            "select count(*) from operations where id=? and kind=? and target_type='instance'
            and operation_version=1 and json_extract(state,'$.engine.receipt_plan.kind')=?",
        )
        .bind(id)
        .bind(KIND)
        .bind(KIND)
        .scalar::<i64>()
        .await?;
    Ok(count == Some(1))
}

async fn advance_owned(id: i64, deadline: bool) -> laravel::Result<()> {
    if receipt_plan_bound(id).await? {
        return receipt_plan::advance(id, deadline).await;
    }
    advance(id, deadline).await
}

async fn receipt_owned(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, _)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    if receipt_plan_bound(id).await? {
        return receipt_plan::on_receipt(node, line).await;
    }
    receipt(node, line).await
}

pub(super) async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let Some((row, input, state)) = load(&mut tx, id, KIND, LEGACY_PLAN).await? else {
        return Ok(());
    };
    if !state["engine"]["finished_ms"].is_null() {
        return Ok(());
    }
    if !qualifies(&input, row.target_id, row.node_id) {
        return Err(incompatible());
    }
    let at = now_ms();
    if row.status == "queued" {
        // Check the report before committing the claim or any host work.
        tx.rollback().await?;
        let report: NodeCapabilities =
            serde_json::from_value(node_report(row.node_id).await?).map_err(|_| incompatible())?;
        if ![ENSURE, READ].iter().all(|action| {
            report.node_targets.iter().any(|name| name == action)
                && report.actions.iter().any(|name| name == action)
        }) {
            return Err(incompatible());
        }
        let mut tx = db.begin().await?;
        let Some((current, _, mut current_state)) = load(&mut tx, id, KIND, LEGACY_PLAN).await?
        else {
            return Ok(());
        };
        if current.status == "queued"
            && current.node_id == row.node_id
            && current.input == row.input
        {
            let admitted = tx
                .query(
                    "select count(*) from instance_removals r
                join instance_removal_members m on m.instance_removal_id = r.id
                join instances i on i.id = m.instance_id
                where r.id = ? and r.requested_instance_id = i.id and r.kind = 'unregister'
                and r.status = 'removing' and r.total = 1 and r.inventory_digest = ?
                and m.route_id is null and json_array_length(m.route_ids) = 0 and i.id = ? and m.node_id = ? and i.node_id = m.node_id
                and i.status = 'removing' and not exists
                    (select 1 from instance_runtimes where instance_id = i.id)",
                )
                .bind(input["removal_id"].as_str().ok_or_else(incompatible)?)
                .bind(
                    input["inventory_digest"]
                        .as_str()
                        .ok_or_else(incompatible)?,
                )
                .bind(row.target_id)
                .bind(row.node_id)
                .scalar::<i64>()
                .await?;
            if admitted != Some(1) {
                return Err(incompatible());
            }
            claim(&mut tx, id, &current, &mut current_state).await?;
            for name in STEPS {
                tx.query("insert into operation_engine_steps (operation_id, name, node_id, action, target, after,
                    status, sends, budget_ms, resend_ms, on_failure, optional, created_at, updated_at)
                    values (?, ?, ?, ?, ?, '[]', 'pending', 0, ?, ?, 0, 0, ?, ?)")
                    .bind(id).bind(name).bind(row.node_id).bind(ENSURE).bind(row.node_id.to_string())
                    .bind(BUDGET).bind(RESEND).bind(timestamp()).bind(timestamp()).statement().await?;
            }
        }
        tx.commit().await?;
        return Box::pin(advance(id, deadline)).await;
    }
    let steps = tx
        .query(
            "select name, node_id, action, target, status, sends, first_sent_ms, resend_at_ms
        from operation_engine_steps where operation_id = ? order by id",
        )
        .bind(id)
        .select_as::<Step>()
        .await?;
    if steps.len() != STEPS.len()
        || STEPS.iter().zip(&steps).any(|(name, step)| {
            *name != step.name
                || step.node_id != row.node_id
                || step.action != ENSURE
                || step.target != row.node_id.to_string()
        })
    {
        return Err(incompatible());
    }
    if steps.iter().any(|step| {
        step.status == "failed"
            || (step.status != "done"
                && step.first_sent_ms.is_some_and(|first| at - first >= BUDGET))
    }) {
        end(&mut tx, id, state, failure("Remove hibernation files")).await?;
        tx.commit().await?;
        return Ok(());
    }
    if row.cancel_requested_at.is_some() {
        if steps
            .iter()
            .any(|step| step.status == "sent" && step.resend_at_ms.is_some_and(|until| at < until))
        {
            return Ok(());
        }
        end(
            &mut tx,
            id,
            state,
            json!({"status": "cancelled", "error_code": "operation.cancelled", "result": []}),
        )
        .await?;
        tx.commit().await?;
        return Ok(());
    }
    if steps.iter().all(|step| step.status == "done") {
        tx.commit().await?;
        let lines = futures_util::future::try_join_all(
            paths(row.target_id).map(|path| request_file(id, row.node_id, json!({"path": path}))),
        )
        .await?;
        let absent = lines.iter().all(|line| line.as_ref().is_some_and(absence));
        let mut tx = db.begin().await?;
        let Some((current, _, current_state)) = load(&mut tx, id, KIND, LEGACY_PLAN).await? else {
            return Ok(());
        };
        if current_state["engine"]["finished_ms"].is_null() {
            if current.cancel_requested_at.is_some() {
                tx.rollback().await?;
                return Box::pin(advance(id, false)).await;
            }
            let mut result = json!({"removed": true});
            for key in ["retained_git_path", "retained_git_at"] {
                if let Some(value) = input.get(key) {
                    result[key] = value.clone();
                }
            }
            end(
                &mut tx,
                id,
                current_state,
                if absent {
                    json!({"status": "succeeded", "error_code": null, "result": result})
                } else {
                    failure("Check units gone")
                },
            )
            .await?;
        }
        tx.commit().await?;
        return Ok(());
    }

    let mut ready = Vec::new();
    for (step, path) in steps.into_iter().zip(paths(row.target_id)) {
        if step.status == "pending"
            || (deadline
                && step.status == "sent"
                && step.resend_at_ms.is_some_and(|resend| at >= resend))
        {
            tx.query(
                "update operation_engine_steps set status = 'sent', sends = sends + 1,
                first_sent_ms = coalesce(first_sent_ms, ?), resend_at_ms = ?, updated_at = ?
                where operation_id = ? and name = ?",
            )
            .bind(at)
            .bind(at + RESEND)
            .bind(timestamp())
            .bind(id)
            .bind(&step.name)
            .statement()
            .await?;
            ready.push((step, path));
        }
    }
    tx.commit().await?;
    for (step, path) in ready {
        send(
            id,
            &step,
            json!({"state": "absent", "path": path}),
            at + RESEND,
        )
        .await?;
    }
    Ok(())
}

fn failure(label: &str) -> Value {
    json!({"status": "failed", "error_code": "instance.removal_incomplete",
        "result": {"removed": false, "failed_step": label, "error_code": "instance.removal_incomplete"}})
}

fn absence(line: &Value) -> bool {
    matches!(serde_json::from_value::<Outcome>(line.clone()), Ok(Outcome::Output { stdout })
        if serde_json::from_str::<Value>(&stdout).is_ok_and(|value| value == json!({"state": "absent"})))
}

pub(super) async fn receipt(node: i64, line: Value) -> laravel::Result<()> {
    let receipt = Receipt {
        node: node_id(node)?,
        line,
    };
    let Some((id, name)) = receipt.line["operation"]
        .as_str()
        .and_then(|op| op.split_once(':'))
    else {
        return Ok(());
    };
    let Ok(id) = id.parse::<i64>() else {
        return Ok(());
    };
    if !STEPS.contains(&name) {
        return Ok(());
    }
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let Some((row, _, state)) = load(&mut tx, id, KIND, LEGACY_PLAN).await? else {
        return Ok(());
    };
    if receipt.node != node_id(row.node_id)? || !state["engine"]["finished_ms"].is_null() {
        return Ok(());
    }
    let line = &receipt.line;
    let result = if line["status"] == "refused" && line["reason"] == "replayed_nonce" {
        &line["first"]
    } else {
        line
    };
    if result["operation"] != format!("{id}:{name}")
        || result["action"] != ENSURE
        || result["target"].as_str() != Some(row.node_id.to_string().as_str())
    {
        return Ok(());
    }
    let (status, error) = match serde_json::from_value::<Outcome>(result.clone()) {
        Ok(Outcome::Applied { .. }) => ("done", None),
        Ok(Outcome::Failed { code, .. })
            if code == orbit_executor_core::executor::ORDER_EXPIRED =>
        {
            ("pending", None)
        }
        Ok(Outcome::Failed { .. }) => ("failed", Some("instance.removal_incomplete")),
        _ => return Ok(()),
    };
    tx.query(
        "update operation_engine_steps set status = ?, done_ms = ?, error_code = ?, updated_at = ?
        where operation_id = ? and name = ? and node_id = ? and action = ? and status = 'sent'",
    )
    .bind(status)
    .bind((status != "pending").then(now_ms))
    .bind(error)
    .bind(timestamp())
    .bind(id)
    .bind(name)
    .bind(node)
    .bind(ENSURE)
    .statement()
    .await?;
    tx.commit().await?;
    advance(id, false).await
}

crate::families::engine_handler!(crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance_owned(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_owned(node, line)),
});

crate::families::local_plan!(PLAN);
crate::families::local_plan!("instance.unregister.r2");
crate::firewall_notices::activity_command!("instance:unregister");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_typed_absence_read_can_verify_cleanup() {
        assert!(absence(
            &json!({"status": "output", "stdout": "{\"state\":\"absent\"}"})
        ));
        assert!(!absence(&json!({"status": "applied", "changes": 0})));
        assert!(!absence(
            &json!({"status": "output", "stdout": "{\"state\":\"present\"}"})
        ));
    }
}
