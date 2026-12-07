//! Shared receipt-bound publication and acknowledgement rules used by the signed worker.
use orbit_executor_core::{
    executor::ORDER_EXPIRED, journal::DONE_RETENTION_MS, order::MAX_EXPIRY_AHEAD_MS,
};
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use super::{
    StepRow, WRITER, claim, ensure_node, gateway_db, headers, now, now_ms, publish,
    schedule_deadline, sign,
};

pub(crate) fn within_replay_window(first: Option<i64>, next: i64) -> bool {
    first.is_none_or(|first| next <= first - MAX_EXPIRY_AHEAD_MS as i64 + DONE_RETENTION_MS as i64)
}

/// Keep the same step identity after any possible first publication. A send or ACK failure leaves the
/// claim and resend deadline intact. Only a terminal receipt can clear a published step.
pub(crate) async fn publish_step(
    id: i64,
    step: &StepRow,
    input: Value,
    fence: &str,
) -> laravel::Result<bool> {
    publish_step_before(id, step, input, fence, i64::MAX).await
}

pub(crate) async fn publish_step_before(
    id: i64,
    step: &StepRow,
    input: Value,
    fence: &str,
    first_dispatch_deadline: i64,
) -> laravel::Result<bool> {
    publish_bound_step(id, step, input, Some(fence), first_dispatch_deadline).await
}

pub(crate) async fn publish_plan_step(
    id: i64,
    step: &StepRow,
    input: Value,
    fence: Option<&str>,
) -> laravel::Result<bool> {
    publish_bound_step(id, step, input, fence, i64::MAX).await
}

async fn publish_bound_step(
    id: i64,
    step: &StepRow,
    input: Value,
    fence: Option<&str>,
    first_dispatch_deadline: i64,
) -> laravel::Result<bool> {
    let signed = if (step.name == "power-transition"
        && matches!(step.action.as_str(), "sleep" | "wake"))
        || (step.name == "sleep" && step.action == "sleep")
    {
        use orbit_nats::machine::PowerCheck;
        let check = match (step.action.as_str(), input["power_check"].as_str()) {
            ("sleep", Some("route")) => PowerCheck::Route,
            ("sleep" | "wake", Some("no_web")) => PowerCheck::NoWeb,
            _ => PowerCheck::Default,
        };
        let payload = if step.name == "sleep" {
            input["input"].clone()
        } else if input["input"]["web"].is_object() {
            json!({"web": input["input"]["web"]})
        } else {
            Value::Null
        };
        super::sign_order_with(
            id,
            &step.name,
            step.node_id,
            &step.action,
            &step.target,
            payload,
            |order| {
                order.power_check = check;
                Ok(())
            },
        )
    } else {
        sign(id, step, input).await
    };
    publish_signed_step_with_fence(id, step, signed, fence, first_dispatch_deadline).await
}

pub(crate) async fn publish_signed_step(
    id: i64,
    step: &StepRow,
    signed: laravel::Result<(String, String, u64)>,
    fence: &str,
    first_dispatch_deadline: i64,
) -> laravel::Result<bool> {
    publish_signed_step_with_fence(id, step, signed, Some(fence), first_dispatch_deadline).await
}

async fn publish_signed_step_with_fence(
    id: i64,
    step: &StepRow,
    signed: laravel::Result<(String, String, u64)>,
    fence: Option<&str>,
    first_dispatch_deadline: i64,
) -> laravel::Result<bool> {
    let (wire, nonce, expiry) = match signed {
        Ok(signed) => signed,
        Err(_) => return fail_unpublished(step).await,
    };
    schedule_deadline(
        id,
        &step.name,
        step.sends,
        step.resend_at_ms.unwrap_or_default(),
    )
    .await?;
    ensure_node(step.node_id).await?;
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let expiry = expiry as i64;
        let current = now_ms();
        if current >= expiry
            || (step.first_order_expires_ms.is_none() && current >= first_dispatch_deadline)
            || !within_replay_window(step.first_order_expires_ms, expiry)
        {
            return Ok(false);
        }
        let changed = stamp_publication(&mut tx, id, step, fence, expiry).await?;
        if changed != 1 {
            return Ok(false);
        }
        tx.query(
            "update operations set state=json_set(state, '$.engine.receipt_publication',
            json_object('step', ?, 'expires_ms', ?, 'sends', ?, 'node', ?, 'target', ?, 'nonce', ?)) where id=?
            and json_type(state, '$.engine.receipt_plan')='object'",
        )
        .bind(&step.name)
        .bind(expiry)
        .bind(step.sends)
        .bind(step.node_id)
        .bind(&step.target)
        .bind(&nonce)
        .bind(id)
        .statement()
        .await?;
        if step.name == "sleep" && step.action == "sleep" {
            tx.query("update operations set state=json_set(state, '$.executor_order_issued', json('true'),
                       '$.executor_orders_signed.sleep', json_object('signed_ms', ?, 'expires_ms', ?)) where id=?")
                .bind(expiry - super::EXPIRES_AFTER_MS as i64).bind(expiry).bind(id).statement().await?;
        }
        tx.commit().await?;
    }
    publish(
        orbit_nats::subjects::node_orders(&crate::engine::node_id(step.node_id)?),
        headers(&[("Nats-Msg-Id", nonce.clone())]),
        wire.into_bytes(),
    )
    .await?;
    tracing::info!(operation = id, step = %step.name, nonce, expires_ms = expiry, sends = step.sends, "order published");
    Ok(false)
}

/// Stamps the first publication of `step` when its Operation may still send it, and answers the rows changed (1 or 0). A
/// planner's recovery step (`rollback_recovery`, appended while a run stops after a failure, a cancel or its deadline) may be
/// sent like a `cleanup_after` step: without that, its order was never published and the step resent forever.
pub(crate) async fn stamp_publication(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    step: &StepRow,
    fence: Option<&str>,
    expiry: i64,
) -> laravel::Result<u64> {
    Ok(tx.query("update operation_engine_steps
            set first_order_expires_ms=coalesce(first_order_expires_ms,?), updated_at=?
            where id=? and status='sent' and sends=? and resend_at_ms is not null
            and exists (select 1 from operations where id=? and lock_key is ? and status='running'
                and (lock_key is not null or (kind='instance.deploy'
                    and json_extract(input, '$.deployment.variant')='development'
                    and json_type(input, '$.origin') is null
                    and json_extract(state, '$.engine.receipt_plan.dynamic')=1
                    and json_type(state, '$.engine.receipt_plan.fence')='null'))
                and json_extract(state,'$.engine.owner')='rust'
                and (json_extract(state,'$.swamp_run_id')='engine-' || operations.id
                    or (operations.kind='instance.register'
                        and json_type(state,'$.engine.receipt_plan.native_run')='text'
                        and json_extract(state,'$.swamp_run_id')=json_extract(state,'$.engine.receipt_plan.native_run')
                        and lock_key='process:' || json_extract(input,'$.rust_process_member')))
                and json_extract(state,'$.engine.finished_ms') is null
                and (json_extract(state,'$.engine.receipt_plan') is null
                    or json_type(state, '$.engine.receipt_plan.steps.' || operation_engine_steps.name || '.cleanup_after') = 'text'
                    or (operations.kind='process.upgrade' and json_type(state, '$.engine.receipt_plan.steps.' || operation_engine_steps.name || '.rollback_from') = 'text')
                    or json_extract(state, '$.engine.receipt_plan.steps.' || operation_engine_steps.name || '.rollback_recovery') = 1
                    or (cancel_requested_at is null and json_extract(state,'$.engine.deadline_ms') > ?))
                and (operation_engine_steps.first_order_expires_ms is not null or operation_engine_steps.on_failure=1
                    or json_type(state, '$.engine.receipt_plan.steps.' || operation_engine_steps.name || '.cleanup_after') = 'text'
                    or (operations.kind='process.upgrade' and json_type(state, '$.engine.receipt_plan.steps.' || operation_engine_steps.name || '.rollback_from') = 'text')
                    or json_extract(state, '$.engine.receipt_plan.steps.' || operation_engine_steps.name || '.rollback_recovery') = 1
                    or (cancel_requested_at is null and not exists (select 1 from operation_engine_steps failed
                        where failed.operation_id=operations.id and failed.status='failed'
                        and failed.on_failure=0 and failed.optional=0))))")
            .bind(expiry).bind(now()).bind(step.id).bind(step.sends).bind(id).bind(fence).bind(now_ms())
            .statement().await?.rows_affected())
}

pub(crate) async fn fail_unpublished(step: &StepRow) -> laravel::Result<bool> {
    let _writer = WRITER.lock().await;
    let affected = gateway_db()?
        .query(
            "update operation_engine_steps
        set status='failed', error_code='engine.order_invalid', done_ms=?, updated_at=?
        where id=? and status='sent' and sends=? and first_order_expires_ms is null",
        )
        .bind(now_ms())
        .bind(now())
        .bind(step.id)
        .bind(step.sends)
        .statement()
        .await?
        .rows_affected();
    Ok(affected > 0)
}

pub(crate) enum Receipt {
    Done(String),
    Failed { code: String },
    FailedObserved { code: String, output: String },
}

pub(crate) fn result(
    step: &StepRow,
    line: &Value,
    identity: &str,
    success: &str,
    evidence: impl FnOnce(&str) -> bool,
) -> Option<Receipt> {
    if step.first_order_expires_ms.is_none() || line["operation"] != identity {
        return None;
    }
    let mut reply = line;
    while reply["status"] == "refused" && reply["reason"] == "replayed_nonce" {
        reply = reply.get("first")?.as_object().map(|_| &reply["first"])?;
    }
    if reply["operation"] != identity
        || reply["action"] != step.action
        || reply["target"] != step.target
    {
        return None;
    }
    if success == "schedule-power" && step.action == "sleep" && reply["status"] == "done" {
        return match reply["receipt"]["sleep"].as_str() {
            Some("frozen" | "stopped") => Some(Receipt::Done(reply["receipt"].to_string())),
            _ => failure("executor.sleep_receipt_missing"),
        };
    }
    match serde_json::from_value::<Outcome>(reply.clone()).ok()? {
        Outcome::Slept { receipt } if success == "schedule-power" && step.action == "sleep" => {
            if matches!(receipt["sleep"].as_str(), Some("frozen" | "stopped")) {
                Some(Receipt::Done(receipt.to_string()))
            } else {
                failure("executor.sleep_receipt_missing")
            }
        }
        Outcome::Done | Outcome::Partial { .. }
            if success == "schedule-power" && step.action == "wake" =>
        {
            Some(Receipt::Done("{}".into()))
        }
        Outcome::Done if success == "done" => Some(Receipt::Done(String::new())),
        Outcome::Applied { changes } if success == "applied" => {
            Some(Receipt::Done(changes.to_string()))
        }
        Outcome::Output { stdout } if success == "output" && evidence(&stdout) => {
            Some(Receipt::Done(stdout))
        }
        Outcome::Failed {
            code,
            runtime_state,
            ..
        } => {
            let failed = failure(&code)?;
            match (failed, runtime_state) {
                (Receipt::Failed { code }, Some(state)) => Some(Receipt::FailedObserved {
                    code,
                    output: json!({"runtime_state": bounded(&state, 32)}).to_string(),
                }),
                (failed, _) => Some(failed),
            }
        }
        Outcome::Output { .. } | Outcome::Done | Outcome::Applied { .. } => {
            failure("engine.receipt_invalid")
        }
        _ => None,
    }
}

fn bounded(value: &str, bytes: usize) -> String {
    value[..value.floor_char_boundary(bytes.min(value.len()))].into()
}

fn failure(code: &str) -> Option<Receipt> {
    if code == ORDER_EXPIRED || code.starts_with("blob.") {
        return None;
    }
    Some(Receipt::Failed {
        code: bounded(
            if code.is_empty() {
                "executor.failed"
            } else {
                code
            },
            128,
        ),
    })
}

pub(crate) async fn record(
    tx: &mut laravel::db::AnyTransaction<'_>,
    step: &StepRow,
    receipt: Receipt,
) -> laravel::Result<()> {
    use super::step_update;

    if matches!(step.status.as_str(), "done" | "failed") {
        return step_update(tx, step.id, "late = late + 1", vec![]).await;
    }
    match receipt {
        Receipt::Done(output) => {
            step_update(
                tx,
                step.id,
                "status='done', done_ms=?, output=?",
                vec![json!(now_ms()), json!(output)],
            )
            .await
        }
        Receipt::Failed { code } => {
            step_update(
                tx,
                step.id,
                "status='failed', done_ms=?, error_code=?",
                vec![json!(now_ms()), json!(code)],
            )
            .await
        }
        Receipt::FailedObserved { code, output } => {
            step_update(
                tx,
                step.id,
                "status='failed', done_ms=?, error_code=?, output=?",
                vec![json!(now_ms()), json!(code), json!(output)],
            )
            .await
        }
    }
}
