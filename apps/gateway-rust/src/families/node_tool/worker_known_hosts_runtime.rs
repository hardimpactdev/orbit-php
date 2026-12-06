use serde_json::{Value, json};

use super::super::EngineHandler;
use super::matches_step;
use super::worker_known_hosts::{Input, KIND, PLAN};
use crate::activity_http::gateway_db;
use crate::engine::{
    EXPIRES_AFTER_MS, OpRow, StepRow, TERMINAL, WRITER, change, claim, fail, now, now_ms,
    operation, progress, put_content, receipt_bound, receipt_step, state_of, step_update, steps,
};

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(on_receipt(node, line)),
};

async fn checked_graph(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    state: &Value,
) -> laravel::Result<(Input, Vec<StepRow>)> {
    let input: Input = serde_json::from_str(&row.input).map_err(fail)?;
    let target: Option<(Option<i64>, i64, String)> = tx
        .query("select node_id, target_id, target_type from operations where id=?")
        .bind(row.id)
        .select_one_as()
        .await?;
    if row.kind != KIND
        || state["engine"]["owner"] != "rust"
        || state["engine"]["plan"] != PLAN
        || state["swamp_run_id"] != format!("engine-{}", row.id)
        || !target.is_some_and(|(node, id, kind)| {
            kind == "node" && input.matches(node, id, &state["engine"]["deadline_ms"])
        })
        || (!TERMINAL.contains(&row.status.as_str())
            && row.lock_key.as_deref() != Some(input.hold().as_str()))
    {
        return Err(fail("engine.owner_mismatch"));
    }
    let graph = steps(tx, row.id).await?;
    let expected = input.steps();
    if graph.len() != expected.len() {
        return Err(fail("engine.steps_missing"));
    }
    for (row, spec) in graph.iter().zip(expected) {
        let saved = row.spec()?;
        if !matches_step(&saved, &spec)
            || saved.resend_ms != spec.resend_ms
            || saved.budget_ms != spec.budget_ms
            || row.optional != 0
            || row.on_failure != 0
        {
            return Err(fail("engine.steps_invalid"));
        }
    }
    Ok((input, graph))
}

async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = receipt_step(&line)? else {
        return Ok(());
    };
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        let (input, graph) = checked_graph(&mut tx, &row, &state_of(&row)).await?;
        if let Some((index, step)) = graph.iter().enumerate().find(|(_, step)| step.name == name)
            && step.node_id == node
            && let Some(receipt) = receipt_bound::result(
                step,
                &line,
                &format!("{id}:{name}"),
                if index == 0 { "applied" } else { "output" },
                |stdout| input.verified_metadata(stdout),
            )
        {
            receipt_bound::record(&mut tx, step, receipt).await?;
        }
        tx.commit().await?;
    }
    advance(id, false).await
}

async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    let Some((input, step)) = reserve(id, deadline).await? else {
        return Ok(());
    };
    crate::engine::crash("crash-after-send-commit");
    let mut order = input.order_input(&step.spec()?)?;
    if step.action == "file.ensure" {
        let (_, bytes) = input.blob(&step.spec()?)?;
        order["content"]["blob"]["content"] = json!(std::str::from_utf8(bytes).map_err(fail)?);
        put_content(step.node_id, &mut order).await?;
    }
    crate::engine::check_signer(input.signer())?;
    if receipt_bound::publish_step_before(id, &step, order, &input.hold(), input.deadline()).await?
    {
        Box::pin(advance(id, false)).await?;
    }
    Ok(())
}

async fn reserve(id: i64, deadline: bool) -> laravel::Result<Option<(Input, StepRow)>> {
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    claim(&mut tx, id).await?;
    let Some(row) = operation(&mut tx, id).await? else {
        return Ok(None);
    };
    let mut state = state_of(&row);
    let (input, mut graph) = checked_graph(&mut tx, &row, &state).await?;
    if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
        return Ok(None);
    }

    let now_ms = now_ms();
    if state["engine"]["started_ms"].is_null() {
        state["engine"]["started_ms"] = json!(now_ms);
    }
    state["engine"]["start_pending"] = json!(false);
    let cancel = row.cancel_requested_at.is_some();
    let expired = now_ms >= input.deadline();
    let mut send = None;
    let mut outcome = Value::Null;
    let next = graph.iter_mut().find(|step| step.status != "done");
    if let Some(step) = next {
        let outstanding = step.status == "sent" && step.first_order_expires_ms.is_some();
        if step.status == "failed" {
            outcome = json!({"status":"failed","error_code":step.error_code});
        } else if !outstanding && (cancel || expired) {
            outcome = if cancel {
                json!({"status":"cancelled","error_code":"operation.cancelled"})
            } else {
                json!({"status":"failed","error_code":"operation.timed_out"})
            };
        } else if step.status == "pending"
            || (deadline
                && step.status == "sent"
                && step.resend_at_ms.is_some_and(|at| at <= now_ms))
        {
            if receipt_bound::within_replay_window(
                step.first_order_expires_ms,
                now_ms + EXPIRES_AFTER_MS as i64,
            ) {
                let resend = now_ms + step.resend_ms;
                step_update(&mut tx, step.id,
                    "status='sent', sends=sends+1, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
                    vec![json!(now_ms), json!(resend)]).await?;
                step.status = "sent".into();
                step.sends += 1;
                step.first_sent_ms.get_or_insert(now_ms);
                step.resend_at_ms = Some(resend);
                send = Some(step.clone());
            } else {
                step_update(&mut tx, step.id, "resend_at_ms=null", vec![]).await?;
            }
        }
    } else {
        outcome = json!({"status":"succeeded","result":input.ready_result()});
    }
    let finished = !outcome.is_null();
    if finished {
        state["engine"]["finished_ms"] = json!(now_ms);
        state["engine"]["node_outcome"] = outcome;
    }
    state["native_progress"] = progress(id, &graph);
    let active = if !finished {
        send.as_ref()
            .map(|step| step.name.clone())
            .or(row.current_step)
    } else {
        None
    };
    change(
        &mut tx,
        id,
        false,
        "status='running', started_at=coalesce(started_at,?), state=?, current_step=?",
        vec![json!(now()), state, json!(active)],
    )
    .await?;
    tx.commit().await?;
    Ok(send.map(|step| (input, step)))
}

crate::families::engine_handler!(HANDLER);
