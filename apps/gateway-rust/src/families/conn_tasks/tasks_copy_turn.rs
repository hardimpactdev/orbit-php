use serde_json::{Value, json};

use crate::{
    activity_http::gateway_db,
    engine::{
        self, OpRow, StepRow, WRITER,
        receipt_bound::{self, Receipt},
    },
    families::EngineHandler,
};

const KIND: &str = "tasks.copy_turn";
pub(crate) const PLAN: &str = "tasks.copy_turn.r1";
const SEND: &str = "send-turn";
const OBSERVE: &str = "observe-turn";
const STOP: &str = "stop-turn";

pub(super) const ENGINE_HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, _deadline| Box::pin(advance(id)),
    on_receipt: |node, line| Box::pin(on_receipt(node, line)),
};

enum Work {
    Publish(StepRow, Value, String, i64),
    Observe(StepRow, Value),
}

fn step<'a>(steps: &'a [StepRow], name: &str) -> laravel::Result<&'a StepRow> {
    steps
        .iter()
        .find(|step| step.name == name)
        .ok_or_else(|| engine::fail("engine.steps_missing"))
}

fn plan<'a>(row: &OpRow, state: &'a Value) -> laravel::Result<&'a Value> {
    let plan = &state["engine"]["receipt_plan"];
    if row.kind != KIND
        || state["engine"]["owner"] != "rust"
        || state["swamp_run_id"] != format!("engine-{}", row.id)
        || plan["kind"] != KIND
        || row.lock_key.is_none()
        || row.lock_key.as_deref() != plan["fence"].as_str()
    {
        return Err(engine::fail("engine.fence_missing"));
    }
    Ok(plan)
}

fn output(step: &StepRow) -> Value {
    step.output
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

fn run_over(result: &Value) -> bool {
    matches!(
        result["run_status"].as_str(),
        Some("completed" | "failed" | "cancelled" | "interrupted" | "rolled_back")
    )
}

fn matching(result: &Value, request: &Value) -> bool {
    result["thread_id"] == request["thread_id"]
        && result["thread_id"].is_string()
        && if result["run_id"].is_string() {
            result["message_id"] == request["message_id"] && result["message_id"].is_string()
        } else {
            result["run_id"].is_null() && result["message_id"].is_null()
        }
}

fn thought_level(spec: &Value) -> Option<&str> {
    spec["options"]
        .as_array()?
        .iter()
        .find(|option| option["id"] == "thought_level")?["value"]
        .as_str()
        .filter(|value| !value.is_empty())
}

async fn finish(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    mut state: Value,
    spec: &Value,
    step: &StepRow,
    result: Value,
    flags: (bool, bool),
) -> laravel::Result<()> {
    let (timeout, asked) = flags;
    let sent = step.first_order_expires_ms.is_some() && output(step)["declined"] != true;
    // Stock's bounded wait has no run receipt when cut. Leave the thread for the next turn to settle.
    let run = if timeout {
        None
    } else {
        result["run_id"].as_str()
    };
    let ended = !sent
        || (run.is_some()
            && run_over(&result)
            && (result["idle"] == true || (asked && result["active"] == false)));
    let cancel = row.cancel_requested_at.is_some();
    let succeeded = !timeout
        && !cancel
        && ended
        && result["settings_match"] == true
        && (result["run_status"] == "completed" || asked);
    state["engine"]["receipt_plan"]["steps"] = Value::Null;
    state["engine"]["receipt_publication"] = Value::Null;
    state["engine"]["receipt_journal"] = Value::Null;
    state["engine"]["finished_ms"] = json!(engine::now_ms());
    // When cancellation leaves an unverified run, keep a failed turn result for the stock
    // earlier-turn reconciliation. A cancelled result is never used to update the thread.
    let mut turn = json!({
        "state": if asked && !timeout { "asking_for_input" } else if succeeded { "done" } else { "failed" },
        "sent":sent, "launched":run.is_some(), "ended":ended,
        "t3_thread_id":spec["thread_id"], "run_id":run,
        "provider_instance":spec["provider"], "model":spec["model"],
        "questions":[], "settled":[], "spent":[], "transcript":[], "usage":result["usage"],
        "sealed_result":result["sealed_result"], "receipts":{"delivery":null},
    });
    if let Some(thought_level) = thought_level(spec) {
        turn["thought_level"] = json!(thought_level);
    }
    if !succeeded {
        turn["error_code"] = json!(if timeout {
            "tasks.turn_timeout"
        } else if asked {
            "tasks.copy_question_unstopped"
        } else if result["pending"] == true {
            "tasks.copy_question_unread"
        } else if ended && sent {
            "tasks.turn_failed"
        } else {
            "tasks.copy_turn_failed"
        });
    }
    state["engine"]["receipt_outcome"] = json!({
        "status": if succeeded { "succeeded" } else if cancel && ended { "cancelled" } else { "failed" },
        "turn": turn,
    });
    engine::change(tx, row.id, false, "state=?, current_step=null", vec![state]).await
}

async fn advance(id: i64) -> laravel::Result<()> {
    loop {
        let work = {
            let _guard = WRITER.lock().await;
            let mut tx = gateway_db()?.begin().await?;
            engine::claim(&mut tx, id).await?;
            let Some(row) = engine::operation(&mut tx, id).await? else {
                return Ok(());
            };
            let mut state = engine::state_of(&row);
            if engine::TERMINAL.contains(&row.status.as_str())
                || !state["engine"]["finished_ms"].is_null()
            {
                return Ok(());
            }
            let now = engine::now_ms();
            if row.status == "queued" {
                state["engine"]["started_ms"] = json!(now);
                state["engine"]["start_pending"] = json!(false);
                engine::change(
                    &mut tx,
                    id,
                    false,
                    "status='running', started_at=?, dispatched_at=?, state=?",
                    vec![json!(engine::now()), json!(engine::now()), state.clone()],
                )
                .await?;
            }
            let plan = plan(&row, &state)?;
            let steps = engine::steps(&mut tx, id).await?;
            let send = step(&steps, SEND)?;
            let observe = step(&steps, OBSERVE)?;
            let stop = step(&steps, STOP)?;
            if apply_journal(&mut tx, id, &state, plan, &[send, stop]).await? {
                tx.commit().await?;
                continue;
            }

            let deadline = state["engine"]["deadline_ms"]
                .as_i64()
                .ok_or_else(|| engine::fail("engine.order_invalid"))?;
            let duration = serde_json::from_str::<Value>(&row.input).map_err(engine::fail)?["turn"]
                ["seconds"]
                .as_i64()
                .filter(|seconds| (60..=3600).contains(seconds))
                .ok_or_else(|| engine::fail("engine.order_invalid"))?;
            let started = state["engine"]["started_ms"]
                .as_i64()
                .ok_or_else(|| engine::fail("engine.order_invalid"))?;
            let timed_out = now >= (started + duration * 1_000).min(deadline);
            let cancelling = row.cancel_requested_at.is_some();
            let input = |step: &StepRow| {
                let spec = &plan["steps"][&step.name];
                if spec["action"] != step.action
                    || spec["node"] != step.node_id
                    || step.target != step.node_id.to_string()
                    || !spec["input"].is_object()
                {
                    return Err(engine::fail("engine.order_invalid"));
                }
                Ok(spec["input"].clone())
            };
            let spec = input(send)?["request"].clone();
            let send_done = matches!(send.status.as_str(), "done" | "failed");
            let prior = output(observe);
            let asked = prior["question_ids"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty())
                && prior["sealed_result"].is_string();
            let stopped = output(stop);
            let stop_ended = stop.status == "done" && run_over(&stopped);
            let result = if stop_ended {
                let mut stopped = stopped;
                stopped["sealed_result"] = prior["sealed_result"].clone();
                stopped["usage"] = prior["usage"].clone();
                stopped
            } else {
                prior.clone()
            };
            // Wait out any in-flight dispatch order before releasing the fence for a bound cut.
            let publication_pending = !send_done
                && state["engine"]["receipt_publication"]["step"] == SEND
                && state["engine"]["receipt_publication"]["expires_ms"]
                    .as_i64()
                    .is_some_and(|expires| now < expires);
            let work = if timed_out && publication_pending {
                None
            } else if timed_out
                || (!send_done && cancelling && send.first_order_expires_ms.is_none())
                || (send_done
                    && (send.first_order_expires_ms.is_none() || output(send)["declined"] == true))
                || (send_done && run_over(&result))
                || (send_done && result["pending"] == true && !cancelling && !asked)
                || (asked && (stop.status == "failed" || output(stop)["blocked"] == true))
            {
                finish(
                    &mut tx,
                    &row,
                    state.clone(),
                    &spec,
                    send,
                    result,
                    (timed_out, asked),
                )
                .await?;
                None
            } else if !send_done {
                if send.resend_at_ms.is_some_and(|at| at > now) {
                    None
                } else {
                    Some(Work::Publish(
                        mark(&mut tx, send, now, send.resend_ms).await?,
                        input(send)?,
                        row.lock_key.clone().unwrap_or_default(),
                        (started + duration * 1_000).min(deadline),
                    ))
                }
            } else if (cancelling || asked)
                && result["run_id"].is_string()
                && matches!(stop.status.as_str(), "pending" | "sent")
            {
                if stop.resend_at_ms.is_some_and(|at| at > now) {
                    None
                } else {
                    let mut stop_input = input(stop)?;
                    stop_input["request"]["run_id"] = result["run_id"].clone();
                    if asked {
                        stop_input["request"]["question_ids"] = prior["question_ids"].clone();
                    }
                    stop_input["request"]["command_id"] = json!(format!(
                        "interrupt:{}",
                        spec["message_id"].as_str().unwrap_or_default()
                    ));
                    Some(Work::Publish(
                        mark(&mut tx, stop, now, stop.resend_ms).await?,
                        stop_input,
                        row.lock_key.clone().unwrap_or_default(),
                        i64::MAX,
                    ))
                }
            } else if observe.resend_at_ms.is_some_and(|at| at > now) {
                None
            } else {
                Some(Work::Observe(
                    mark(&mut tx, observe, now, 5_000).await?,
                    input(observe)?,
                ))
            };
            if let Some(Work::Publish(ref current, ..) | Work::Observe(ref current, ..)) = work {
                engine::change(
                    &mut tx,
                    id,
                    false,
                    "current_step=?",
                    vec![json!(current.name)],
                )
                .await?;
            }
            tx.commit().await?;
            work
        };
        match work {
            Some(Work::Publish(current, mut input, fence, deadline)) => {
                if !receipt_bound::within_replay_window(
                    current.first_order_expires_ms,
                    engine::now_ms() + engine::EXPIRES_AFTER_MS as i64,
                ) {
                    return Ok(());
                }
                engine::put_content(current.node_id, &mut input).await?;
                if !receipt_bound::publish_step_before(id, &current, input, &fence, deadline)
                    .await?
                {
                    return Ok(());
                }
            }
            Some(Work::Observe(current, input)) => {
                engine::schedule_deadline(
                    id,
                    OBSERVE,
                    current.sends,
                    current.resend_at_ms.unwrap_or_default(),
                )
                .await?;
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(4),
                    engine::request_read(
                        id,
                        current.node_id,
                        OBSERVE,
                        &current.action,
                        input.clone(),
                    ),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .filter(|line| line["status"] == "output")
                .and_then(|line| serde_json::from_str::<Value>(line["stdout"].as_str()?).ok())
                .filter(|result| matching(result, &input["request"]));
                if let Some(result) = result {
                    let _guard = WRITER.lock().await;
                    let mut tx = gateway_db()?.begin().await?;
                    engine::claim(&mut tx, id).await?;
                    let steps = engine::steps(&mut tx, id).await?;
                    let latest = step(&steps, OBSERVE)?;
                    if latest.sends == current.sends && latest.status == "sent" {
                        // A later partial or contradictory read cannot erase an exact run observation.
                        let prior = output(latest);
                        if !prior["run_id"].is_string() || prior["run_id"] == result["run_id"] {
                            let status = if run_over(&result) { "done" } else { "sent" };
                            engine::step_update(
                                &mut tx,
                                latest.id,
                                "status=?, done_ms=?, output=?",
                                vec![
                                    json!(status),
                                    json!(engine::now_ms()),
                                    json!(result.to_string()),
                                ],
                            )
                            .await?;
                        }
                    }
                    tx.commit().await?;
                }
                return Box::pin(advance(id)).await;
            }
            None => return Ok(()),
        }
    }
}

async fn mark(
    tx: &mut laravel::db::AnyTransaction<'_>,
    step: &StepRow,
    now: i64,
    interval: i64,
) -> laravel::Result<StepRow> {
    let mut current = step.clone();
    current.sends += 1;
    current.resend_at_ms = Some(now + interval);
    engine::step_update(
        tx,
        step.id,
        "status='sent', sends=?, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
        vec![
            json!(current.sends),
            json!(now),
            json!(current.resend_at_ms),
        ],
    )
    .await?;
    Ok(current)
}

fn checked_receipt(id: i64, current: &StepRow, line: &Value, plan: &Value) -> Option<Receipt> {
    let request = &plan["steps"][&current.name]["input"]["request"];
    receipt_bound::result(
        current,
        line,
        &format!("{id}:{}", current.name),
        "output",
        |text| {
            serde_json::from_str::<Value>(text)
                .ok()
                .is_some_and(|result| matching(&result, request))
        },
    )
}

async fn apply_journal(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    state: &Value,
    plan: &Value,
    steps: &[&StepRow],
) -> laravel::Result<bool> {
    let publication = &state["engine"]["receipt_publication"];
    let journal = &state["engine"]["receipt_journal"];
    if publication.is_null() || journal["publication"] != *publication {
        return Ok(false);
    }
    let Some(current) = steps.iter().find(|current| {
        current.name == publication["step"]
            && current.status == "sent"
            && current.first_order_expires_ms.is_some()
    }) else {
        return Ok(false);
    };
    let receipt = if journal["result"] == "absent" {
        engine::step_update(tx, current.id, "first_order_expires_ms=null", vec![]).await?;
        Some(Receipt::Failed {
            code: "engine.order_not_run".into(),
        })
    } else {
        checked_receipt(id, current, &journal["result"], plan)
    };
    if let Some(receipt) = receipt {
        receipt_bound::record(tx, current, receipt).await?;
        return Ok(true);
    }
    Ok(false)
}

async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    if name != SEND && name != STOP {
        return Ok(());
    }
    {
        let _guard = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let Some(row) = engine::operation(&mut tx, id).await? else {
            return Ok(());
        };
        let state = engine::state_of(&row);
        if row.status != "running" || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let plan = plan(&row, &state)?;
        let steps = engine::steps(&mut tx, id).await?;
        let current = step(&steps, &name)?;
        if current.status != "sent" || current.node_id != node {
            return Ok(());
        }
        let Some(receipt) = checked_receipt(id, current, &line, plan) else {
            return Ok(());
        };
        receipt_bound::record(&mut tx, current, receipt).await?;
        tx.commit().await?;
    }
    advance(id).await
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_thought_level_from_order_options() {
        let request = json!({"options":[{"id":"thought_level","value":"high"}]});
        assert_eq!(thought_level(&request), Some("high"));
        let request = json!({"options":[{"id":"reasoningEffort","value":"medium"}]});
        assert_eq!(thought_level(&request), None);
    }
}

crate::families::engine_handler!(ENGINE_HANDLER);
