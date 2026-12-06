use std::time::Duration;

use laravel::axum::{Json, http::StatusCode};
use orbit_nats::machine::Outcome;

use super::{
    dns_grace_deadline,
    graph::{Graph, features},
    *,
};
use crate::{
    engine::{
        self, OpRow, StepRow, WRITER,
        receipt_bound::{self, Receipt},
    },
    families::EngineHandler,
};

pub(crate) const PLAN: &str = "node.role_relocate.r1";
const KIND: &str = "node.role_relocate";
const COMPOSE: &str = "node.relocation_dns_compose";
const VERIFY: &str = "node.relocation_dns_verify";
const GRACE: &str = "node.relocation_dns_grace";

pub(in crate::families::node_tool) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(on_receipt(node, line)),
};

pub(crate) async fn describe(Json(input): Json<Value>) -> Result<Json<Value>, StatusCode> {
    let graph = build(&input).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    Ok(Json(
        json!({"plan":PLAN,"steps":graph.steps.iter().map(|step| json!({
        "name":step.name,"node":step.node_id,"target":step.target,"action":step.action,"after":step.after,
        "features":features(step),"budget_ms":step.budget_ms,"resend_ms":step.resend_ms,
        "success":success(&step.action)
    })).collect::<Vec<_>>()}),
    ))
}

fn build(input: &Value) -> laravel::Result<Graph> {
    let address = text(input, "address")?.parse().map_err(engine::fail)?;
    Graph::freeze(&input["intent"], address)
}

fn success(action: &str) -> &'static str {
    match action {
        "file.download.ensure" => "output",
        _ => "applied",
    }
}

fn check_plan(row: &OpRow, state: &Value) -> laravel::Result<()> {
    let binding = &state["engine"]["receipt_plan"];
    if row.kind != KIND
        || state["engine"]["owner"] != "rust"
        || binding["revision"] != PLAN
        || binding["kind"] != KIND
        || row.lock_key.as_deref() != binding["fence"].as_str()
        || row.lock_key.is_none()
        || state["swamp_run_id"] != format!("engine-{}", row.id)
    {
        return Err(engine::fail("engine.fence_missing"));
    }
    Ok(())
}

async fn held(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    state: &Value,
    graph: &Graph,
) -> laravel::Result<()> {
    let expected = state["engine"]["receipt_plan"]["holds"]
        .as_array()
        .ok_or_else(|| engine::fail("engine.fence_missing"))?;
    #[derive(laravel::db::FromRow)]
    struct Hold {
        node_id: i64,
    }
    let holds = tx.query("select node_id from route_publication_holds where operation_id=? and lease_until is null order by node_id")
        .bind(row.id).select_as::<Hold>().await?;
    let actual: Vec<i64> = holds.into_iter().map(|hold| hold.node_id).collect();
    if *expected != actual.iter().map(|id| json!(id)).collect::<Vec<_>>()
        || graph
            .steps
            .iter()
            .any(|step| step.node_id > 0 && !actual.contains(&step.node_id))
    {
        return Err(engine::fail("engine.fence_missing"));
    }
    Ok(())
}

fn matches(step: &Step, spec: &Step) -> bool {
    step.name == spec.name
        && step.node_id == spec.node_id
        && step.action == spec.action
        && step.target == spec.target
        && step.after == spec.after
        && step.budget_ms == spec.budget_ms
        && step.resend_ms == spec.resend_ms
}

async fn reserve(
    id: i64,
    deadline: bool,
) -> laravel::Result<Option<(Graph, StepRow, Outputs, String)>> {
    let _writer = WRITER.lock().await;
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    engine::claim(&mut tx, id).await?;
    let Some(row) = engine::operation(&mut tx, id).await? else {
        return Ok(None);
    };
    let mut state = engine::state_of(&row);
    if engine::TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null()
    {
        return Ok(None);
    }
    check_plan(&row, &state)?;
    let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
    let graph =
        build(&json!({"intent":input["intent"],"address":input["_relocate"]["target_address"]}))?;
    held(&mut tx, &row, &state, &graph).await?;
    let now = engine::now_ms();
    if row.status == "queued" {
        state["engine"]["start_pending"] = json!(false);
        state["engine"]["started_ms"] = json!(now);
        engine::change(
            &mut tx,
            id,
            true,
            "status='running', started_at=?, dispatched_at=?, state=?",
            vec![json!(engine::now()), json!(engine::now()), state.clone()],
        )
        .await?;
    }
    let mut steps = engine::steps(&mut tx, id).await?;
    if steps.len() != graph.steps.len()
        || steps
            .iter()
            .zip(&graph.steps)
            .any(|(row, spec)| !row.spec().is_ok_and(|step| matches(&step, spec)))
    {
        return Err(engine::fail("engine.steps_missing"));
    }
    let digest = text(&input["intent"]["ingress"]["caddy_package"], "sha256")?;
    if journal(&mut tx, id, &state, &steps, digest).await? {
        steps = engine::steps(&mut tx, id).await?;
    }
    let timed_out = now
        >= state["engine"]["deadline_ms"]
            .as_i64()
            .ok_or_else(|| engine::fail("engine.deadline_missing"))?;
    let cancelled = row.cancel_requested_at.is_some();
    let failed = steps.iter().find(|step| step.status == "failed");
    let stopping = timed_out || cancelled || failed.is_some();
    let waiting = steps.iter().find(|step| step.status == "sent");
    if stopping
        || steps
            .iter()
            .all(|step| matches!(step.status.as_str(), "done" | "skipped"))
    {
        if let Some(step) = waiting.filter(|step| step.first_order_expires_ms.is_some()) {
            let at = now + step.resend_ms;
            let sends = step.sends + 1;
            engine::step_update(
                &mut tx,
                step.id,
                "sends=?, resend_at_ms=?",
                vec![json!(sends), json!(at)],
            )
            .await?;
            tx.commit().await?;
            engine::schedule_deadline(id, &step.name, sends, at).await?;
            return Ok(None);
        }
        let status = if timed_out || failed.is_some() {
            "failed"
        } else if cancelled {
            "cancelled"
        } else {
            "succeeded"
        };
        state["engine"]["finished_ms"] = json!(now);
        state["engine"]["receipt_outcome"] = json!({
            "status":status,"timed_out":timed_out,
            "failed_step":failed.or(waiting).map(|step| step.name.as_str()),
            "error_code":failed.and_then(|step| step.error_code.as_deref()),
            "published":steps.iter().any(|step| step.first_order_expires_ms.is_some()),
            "dns_started":steps.iter().any(|step| step.name.starts_with("dns-")
                && step.first_order_expires_ms.is_some())
        });
        state["engine"]["receipt_publication"] = Value::Null;
        state["engine"]["receipt_journal"] = Value::Null;
        engine::change(
            &mut tx,
            id,
            false,
            "state=?, current_step=null",
            vec![state],
        )
        .await?;
        tx.commit().await?;
        return Ok(None);
    }

    let next = match waiting {
        Some(step) if deadline && step.resend_at_ms.is_some_and(|at| now >= at) => Some(step),
        Some(_) => None,
        None => steps.iter().find(|step| step.status == "pending"),
    };
    let Some(mut step) = next.cloned() else {
        return Ok(None);
    };
    if step.action != GRACE
        && step.first_order_expires_ms.is_none()
        && step
            .first_sent_ms
            .is_some_and(|first| now >= first + step.budget_ms)
    {
        receipt_bound::record(
            &mut tx,
            &step,
            Receipt::Failed {
                code: "engine.step_budget_exceeded".into(),
            },
        )
        .await?;
        tx.commit().await?;
        drop(_writer);
        return Box::pin(reserve(id, false)).await;
    }
    let outputs = engine::completed_outputs(&steps);
    if step.action == GRACE {
        let until = dns_grace_deadline(&step.spec()?, &outputs)?;
        if now < until {
            let done = step.sends + 1;
            engine::step_update(
                &mut tx,
                step.id,
                "status='sent', sends=?, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
                vec![json!(done), json!(now), json!(until)],
            )
            .await?;
            engine::change(&mut tx, id, false, "current_step=?", vec![json!(step.name)]).await?;
            tx.commit().await?;
            engine::schedule_deadline(id, &step.name, done, until).await?;
            return Ok(None);
        }
    }
    let at = now + step.resend_ms;
    step.status = "sent".into();
    step.sends += 1;
    step.first_sent_ms.get_or_insert(now);
    step.resend_at_ms = Some(at);
    engine::step_update(
        &mut tx,
        step.id,
        "status='sent', sends=?, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
        vec![json!(step.sends), json!(now), json!(at)],
    )
    .await?;
    engine::change(&mut tx, id, false, "current_step=?", vec![json!(step.name)]).await?;
    tx.commit().await?;
    engine::schedule_deadline(id, &step.name, step.sends, at).await?;
    Ok(Some((
        graph,
        step,
        outputs,
        row.lock_key
            .ok_or_else(|| engine::fail("engine.fence_missing"))?,
    )))
}

async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    while let Some((graph, step, outputs, fence)) = reserve(id, deadline).await? {
        let spec = step.spec()?;
        let result = match spec.action.as_str() {
            GRACE => Ok(Some(Receipt::Done(String::new()))),
            COMPOSE => graph
                .publisher(&spec)
                .ok_or_else(|| invalid("node.relocation_manifest_invalid"))?
                .compose_live(id)
                .await
                .map(|output| Some(Receipt::Done(output))),
            VERIFY => graph
                .publisher(&spec)
                .ok_or_else(|| invalid("node.relocation_manifest_invalid"))?
                .verify(&outputs)
                .map(|()| Some(Receipt::Done(String::new()))),
            _ => match graph.input(&spec, &outputs) {
                Err(error) => Err(error),
                Ok(None) => Ok(Some(Receipt::Done(String::new()))),
                Ok(Some(input)) if spec.action.parse::<Action>().is_ok_and(Action::read_only) => {
                    read(id, &graph, &step, &spec, &outputs, input).await
                }
                Ok(Some(mut input)) => {
                    engine::put_content(step.node_id, &mut input).await?;
                    if !receipt_bound::publish_step(id, &step, input, &fence).await? {
                        return Ok(());
                    }
                    continue;
                }
            },
        };
        let Some(result) = result.unwrap_or_else(|_| {
            Some(Receipt::Failed {
                code: "node.relocation_verification_failed".into(),
            })
        }) else {
            return Ok(());
        };
        complete_read(id, &step, result).await?;
    }
    Ok(())
}

async fn read(
    id: i64,
    graph: &Graph,
    step: &StepRow,
    spec: &Step,
    outputs: &Outputs,
    input: Value,
) -> laravel::Result<Option<Receipt>> {
    let result = tokio::time::timeout(
        Duration::from_secs(12),
        engine::request_read(id, spec.node_id, &spec.name, &spec.action, input),
    )
    .await;
    let Ok(Ok(Some(line))) = result else {
        return Ok(None);
    };
    let answer = serde_json::from_value::<Outcome>(line).map_err(engine::fail)?;
    Ok(Some(match answer {
        Outcome::Applied { .. } if spec.action == "http.probe" => Receipt::Done(String::new()),
        Outcome::Output { stdout } if spec.action != "http.probe" => {
            let evidence = serde_json::from_str(&stdout).map_err(engine::fail)?;
            graph.verify_read(spec, outputs, &evidence)?;
            Receipt::Done(stdout)
        }
        Outcome::Failed { code, .. }
            if spec.name.starts_with("target-public-tls-")
                && code == "http.probe_unmet"
                && step
                    .first_sent_ms
                    .is_some_and(|first| engine::now_ms() < first + step.budget_ms) =>
        {
            return Ok(None);
        }
        Outcome::Failed { code, .. } => Receipt::Failed { code },
        _ => Receipt::Failed {
            code: "engine.receipt_invalid".into(),
        },
    }))
}

async fn complete_read(id: i64, step: &StepRow, receipt: Receipt) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    engine::claim(&mut tx, id).await?;
    if let Some(current) = engine::steps(&mut tx, id)
        .await?
        .into_iter()
        .find(|current| {
            current.id == step.id
                && current.status == "sent"
                && current.sends == step.sends
                && current.first_order_expires_ms.is_none()
        })
    {
        receipt_bound::record(&mut tx, &current, receipt).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    {
        let _writer = WRITER.lock().await;
        let mut tx = crate::activity_http::gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let Some(row) = engine::operation(&mut tx, id).await? else {
            return Ok(());
        };
        let state = engine::state_of(&row);
        if row.status != "running" || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        check_plan(&row, &state)?;
        let steps = engine::steps(&mut tx, id).await?;
        let Some(step) = steps
            .iter()
            .find(|step| step.name == name && step.node_id == node && step.status == "sent")
        else {
            return Ok(());
        };
        let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
        let digest = text(&input["intent"]["ingress"]["caddy_package"], "sha256")?;
        if !record_mutation(
            &mut tx,
            &steps,
            step,
            &line,
            &format!("{id}:{name}"),
            digest,
        )
        .await?
        {
            return Ok(());
        }
        tx.commit().await?;
    }
    advance(id, false).await
}

async fn record_mutation(
    tx: &mut laravel::db::AnyTransaction<'_>,
    steps: &[StepRow],
    step: &StepRow,
    line: &Value,
    identity: &str,
    digest: &str,
) -> laravel::Result<bool> {
    let Some(receipt) =
        receipt_bound::result(step, line, identity, success(&step.action), |stdout| {
            serde_json::from_str::<Value>(stdout).is_ok_and(|observation| {
                observation["sha256"] == digest
                    && observation["uid"] == 0
                    && observation["gid"] == 0
                    && observation["mode"] == 0o644
            })
        })
    else {
        return Ok(false);
    };
    // Stock retries only transport failures on the alternate pinned mirror. A digest failure remains terminal.
    if step.name == "target-package-download-0"
        && matches!(&receipt, Receipt::Failed {code} if code == "file.download_failed")
        && steps
            .iter()
            .any(|step| step.name == "target-package-download-1")
    {
        engine::step_update(
            tx,
            step.id,
            "status='skipped', done_ms=?, error_code=?",
            vec![json!(engine::now_ms()), json!("file.download_failed")],
        )
        .await?;
    } else {
        receipt_bound::record(tx, step, receipt).await?;
    }
    Ok(true)
}

async fn journal(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    state: &Value,
    steps: &[StepRow],
    digest: &str,
) -> laravel::Result<bool> {
    let published = &state["engine"]["receipt_publication"];
    let journal = &state["engine"]["receipt_journal"];
    if published.is_null() || journal["publication"] != *published {
        return Ok(false);
    }
    let Some(step) = steps.iter().find(|step| {
        step.status == "sent"
            && published["step"] == step.name
            && step.first_order_expires_ms.is_some()
    }) else {
        return Ok(false);
    };
    if journal["result"] == "absent" {
        receipt_bound::record(
            tx,
            step,
            Receipt::Failed {
                code: "engine.order_not_run".into(),
            },
        )
        .await?;
        return Ok(true);
    }
    record_mutation(
        tx,
        steps,
        step,
        &journal["result"],
        &format!("{id}:{}", step.name),
        digest,
    )
    .await
}

crate::families::engine_handler!(HANDLER);

crate::families::local_plan!(PLAN);
