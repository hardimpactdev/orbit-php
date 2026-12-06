//! Existing host checkout repair with only environment protection selected.
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use super::node_steps::{RESEND, Step, send};
use super::{claim, end, gateway_db, incompatible, load, timestamp};
use crate::engine::now_ms;
use crate::families::EngineHandler;
use crate::families::instance::admission::{
    registration_protection_available, registration_protection_order,
    registration_reservation_matches,
};

const KIND: &str = "instance.register";
const PLAN: &str = "instance.register.protect_environment";
const ACTION: &str = "file.ensure";
const STEP: &str = "protect-environment";
const LABEL: &str = "Protect the .env";
const ERROR: &str = "instance.environment_protection_failed";
const BUDGET: i64 = 120_000;

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt(node, line)),
};

async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let Some((row, input, mut state)) = load(&mut tx, id, KIND, PLAN).await? else {
        return Ok(());
    };
    if !state["engine"]["finished_ms"].is_null() {
        return Ok(());
    }
    let order = registration_protection_order(&input).ok_or_else(incompatible)?;
    if row.triggered_by.as_deref() != Some("operator") {
        return Err(incompatible());
    }
    if row.status == "queued" {
        tx.rollback().await?;
        if !registration_protection_available(row.node_id).await? {
            return Err(incompatible());
        }
        let mut tx = db.begin().await?;
        let Some((current, _, mut current_state)) = load(&mut tx, id, KIND, PLAN).await? else {
            return Ok(());
        };
        if current.status == "queued"
            && current.input == row.input
            && current.node_id == row.node_id
        {
            if !registration_reservation_matches(&mut tx, row.target_id, row.node_id, &input)
                .await?
            {
                return Err(incompatible());
            }
            if current.cancel_requested_at.is_some() {
                end(&mut tx, id, current_state, cancelled()).await?;
                return tx.commit().await;
            }
            claim(&mut tx, id, &current, &mut current_state).await?;
            tx.query("insert into operation_engine_steps (operation_id, name, node_id, action, target, after,
                status, sends, budget_ms, resend_ms, on_failure, optional, created_at, updated_at)
                values (?, ?, ?, ?, ?, '[]', 'pending', 0, ?, ?, 0, 0, ?, ?)")
                .bind(id).bind(STEP).bind(row.node_id).bind(ACTION).bind(row.node_id.to_string())
                .bind(BUDGET).bind(RESEND).bind(timestamp()).bind(timestamp()).statement().await?;
        }
        tx.commit().await?;
        return Box::pin(advance(id, deadline)).await;
    }
    let step = tx.query("select name, node_id, action, target, status, sends, first_sent_ms, resend_at_ms
        from operation_engine_steps where operation_id=? and name=? and action=? and node_id=? and target=?")
        .bind(id).bind(STEP).bind(ACTION).bind(row.node_id).bind(row.node_id.to_string())
        .select_one_as::<Step>().await?.ok_or_else(incompatible)?;
    let now = now_ms();
    let outcome = if row.cancel_requested_at.is_some() {
        if step.status == "sent" && step.resend_at_ms.is_some_and(|until| now < until) {
            return Ok(());
        }
        cancelled()
    } else if step.status == "done" {
        json!({"status":"succeeded","error_code":null,"result":{"steps":{(LABEL):{"status":"succeeded"}}}})
    } else if step.status == "failed"
        || step
            .first_sent_ms
            .or(state["engine"]["started_ms"].as_i64())
            .is_some_and(|at| now - at >= BUDGET)
    {
        json!({"status":"failed","error_code":ERROR,"failure":{"failed_step":LABEL},
            "result":{"steps":{(LABEL):{"status":"failed"}}}})
    } else {
        if step.status == "pending"
            || (deadline
                && step.status == "sent"
                && step.resend_at_ms.is_some_and(|until| now >= until))
        {
            tx.query("update operation_engine_steps set status='sent', sends=sends+1,
                first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?, updated_at=? where operation_id=? and name=?")
                .bind(now).bind(now + RESEND).bind(timestamp()).bind(id).bind(STEP).statement().await?;
            tx.commit().await?;
            return send(id, &step, order, now + RESEND).await;
        }
        return Ok(());
    };
    end(&mut tx, id, std::mem::take(&mut state), outcome).await?;
    tx.commit().await
}

fn cancelled() -> Value {
    json!({"status":"cancelled","error_code":"operation.cancelled","result":{}})
}

async fn receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some(id) = line["operation"]
        .as_str()
        .and_then(|op| op.strip_suffix(":protect-environment"))
        .and_then(|id| id.parse::<i64>().ok())
    else {
        return Ok(());
    };
    let result = if line["status"] == "refused" && line["reason"] == "replayed_nonce" {
        &line["first"]
    } else {
        &line
    };
    if result["operation"] != format!("{id}:{STEP}")
        || result["action"] != ACTION
        || result["target"].as_str() != Some(node.to_string().as_str())
    {
        return Ok(());
    }
    let (status, error) = match serde_json::from_value::<Outcome>(result.clone()) {
        Ok(Outcome::Applied { changes: 0 | 1 }) => ("done", None),
        Ok(Outcome::Failed { code, .. })
            if code == orbit_executor_core::executor::ORDER_EXPIRED =>
        {
            ("pending", None)
        }
        Ok(Outcome::Failed { .. } | Outcome::Applied { .. }) => ("failed", Some(ERROR)),
        _ => return Ok(()),
    };
    let mut tx = gateway_db()?.begin().await?;
    let Some((row, _, state)) = load(&mut tx, id, KIND, PLAN).await? else {
        return Ok(());
    };
    if row.node_id != node || !state["engine"]["finished_ms"].is_null() {
        return Ok(());
    }
    tx.query(
        "update operation_engine_steps set status=?, done_ms=?, error_code=?, updated_at=?
        where operation_id=? and name=? and status='sent'",
    )
    .bind(status)
    .bind((status != "pending").then(now_ms))
    .bind(error)
    .bind(timestamp())
    .bind(id)
    .bind(STEP)
    .statement()
    .await?;
    tx.commit().await?;
    advance(id, false).await
}

crate::families::engine_handler!(HANDLER);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_metadata_protection_of_a_file_within_the_checkout_is_selected() {
        let input = json!({"protect_environment":true,"run_setup":false,"setup":null,"members":[],
            "route_id":null,"facts":{"registered":true},"checkout":"/srv/checkout",
            "application":"/srv/checkout/public","user":"orbit"});
        assert_eq!(
            registration_protection_order(&input).unwrap()["path"],
            "/srv/checkout/public/.env"
        );
        for (field, invalid) in [
            ("application", json!("/srv/checkout2")),
            ("application", json!("/srv/checkout/..")),
            ("run_setup", json!(true)),
            ("members", json!([{}])),
            ("route_id", json!(1)),
        ] {
            let mut changed = input.clone();
            changed[field] = invalid;
            assert!(registration_protection_order(&changed).is_none());
        }
    }
}
