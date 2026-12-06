//! Durable composed Fleet wait. PHP owns admission and the existing per-Instance settlement policy.
use std::collections::BTreeMap;

use laravel::{Result, db::AnyTransaction};
use orbit_nats::{
    ids::Nonce,
    machine::{OrderPayload, Outcome},
    subjects,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::instance_readiness::{self as plan, FAILED, READY_MS, Target};
use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, StepRow, WRITER},
};

const KIND: &str = "instance.fleet";
pub(crate) const PLAN: &str = "instance.fleet.composed";
const ADMISSION_MS: i64 = 600_000;

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, delivery| Box::pin(receipt(node, delivery)),
};

#[derive(laravel::db::FromRow)]
struct Admission {
    target_id: i64,
    node_id: i64,
    created_ms: i64,
}

#[derive(Clone, Deserialize, Serialize)]
struct Attempt {
    order: OrderPayload,
    earlier: Vec<Nonce>,
    wire: String,
    published: bool,
}

type Attempts = BTreeMap<String, Attempt>;

struct Dispatch {
    step: StepRow,
    attempt: Attempt,
}

fn mismatch() -> laravel::Error {
    engine::fail("engine.instance_fleet_plan_mismatch")
}

fn bound(row: &OpRow, state: &Value) -> Result<()> {
    if row.kind != KIND
        || row.lock_key.is_some()
        || state["engine"]["owner"] != "rust"
        || state["engine"]["plan"] != PLAN
        || (row.status == "queued"
            && (state["engine"]["start_pending"] != true || !state["swamp_run_id"].is_null()))
        || (row.status == "running"
            && (state["engine"]["start_pending"] != false
                || state["swamp_run_id"] != format!("engine-{}", row.id)))
    {
        return Err(mismatch());
    }
    Ok(())
}

async fn admission(tx: &mut AnyTransaction<'_>, id: i64) -> Result<Admission> {
    tx.query(
        "select o.target_id, o.node_id, cast(unixepoch(o.created_at,'subsec')*1000 as integer) as created_ms
        from operations o
        join operations c on c.id=json_extract(o.input,'$.create_operation_id')
        join instances i on i.id=o.target_id and i.node_id=o.node_id
        join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
        where o.id=? and o.operation_version=1 and o.parent_operation_id is null and o.target_type='instance'
        and c.kind='instance.create' and c.target_type='instance' and c.target_id=o.target_id and c.node_id=o.node_id
        and c.status='succeeded' and json_extract(c.result,'$.fleet_start')='background'
        and json_extract(c.input,'$.direct_provisioning.container.project')=json_extract(o.input,'$.project')
        and json_extract(c.input,'$.direct_provisioning.container.name')=json_extract(o.input,'$.name')
        and r.incus_project=json_extract(o.input,'$.project') and r.container_name=json_extract(o.input,'$.name')",
    )
    .bind(id)
    .select_one_as()
    .await?
    .ok_or_else(mismatch)
}

fn attempts(state: &Value) -> Result<Attempts> {
    match &state["engine"]["fleet_attempts"] {
        Value::Null => Ok(Attempts::new()),
        value => serde_json::from_value(value.clone()).map_err(engine::fail),
    }
}

fn started(state: &Value) -> Result<i64> {
    state["engine"]["started_ms"]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(mismatch)
}

async fn bind_graph(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    target: &Target<'_>,
    state: &mut Value,
    now: i64,
) -> Result<()> {
    let at = engine::now();
    for planned in target.graph().map_err(|_| mismatch())? {
        let step = planned.spec;
        tx.query("insert into operation_engine_steps (operation_id,name,node_id,action,target,after,status,sends,
            budget_ms,resend_ms,on_failure,optional,created_at,updated_at) values (?,?,?,?,?,?,'pending',0,?,?,0,?,?,?)")
            .bind(id).bind(step.name).bind(step.node_id).bind(step.action).bind(step.target).bind(json!(step.after).to_string())
            .bind(step.budget_ms).bind(step.resend_ms).bind(i64::from(planned.optional)).bind(&at).bind(&at)
            .statement().await?;
    }
    state["swamp_run_id"] = json!(format!("engine-{id}"));
    state["engine"]["started_ms"] = json!(now);
    state["engine"]["start_pending"] = json!(false);
    engine::change(
        tx,
        id,
        true,
        "status='running', started_at=?, dispatched_at=?, state=?",
        vec![json!(at), json!(at), state.clone()],
    )
    .await
}

fn dependency_done(steps: &[StepRow], name: &str) -> bool {
    steps
        .iter()
        .find(|step| step.name == name)
        .is_some_and(|step| {
            step.status == "done" || (step.status == "failed" && step.optional != 0)
        })
}

fn readiness(step: &StepRow, steps: &[StepRow], now: i64, deadline: bool) -> Result<bool> {
    match step.status.as_str() {
        "sent" => Ok(deadline && step.resend_at_ms.is_some_and(|at| now >= at)),
        "pending" => {
            let after: Vec<String> = serde_json::from_str(&step.after).map_err(engine::fail)?;
            Ok(after.iter().all(|name| dependency_done(steps, name)))
        }
        _ => Ok(false),
    }
}

fn terminal(cancel: bool, rows: &[StepRow]) -> bool {
    cancel
        || rows
            .iter()
            .any(|row| row.status == "failed" && row.optional == 0)
        || rows
            .iter()
            .all(|row| row.status == "done" || (row.status == "failed" && row.optional != 0))
}

async fn finish(tx: &mut AnyTransaction<'_>, id: i64, mut state: Value, now: i64) -> Result<()> {
    state["engine"]["finished_ms"] = json!(now);
    state["engine"]["fleet_attempts"] = Value::Null;
    engine::change(tx, id, true, "state=?, current_step=null", vec![state]).await
}

fn signed(
    id: i64,
    step: &StepRow,
    target: &Target<'_>,
    start: i64,
    now: i64,
    previous: Option<Attempt>,
) -> Result<Attempt> {
    let mut order = None;
    let (wire, _, _) = engine::sign_order_with(
        id,
        &step.name,
        step.node_id,
        &step.action,
        &step.target,
        Value::Null,
        |payload| {
            let from_plan = target
                .order(
                    id,
                    &step.name,
                    payload.nonce,
                    start as u64,
                    now as u64,
                    &plan::output(Some(step)),
                )
                .map_err(|_| mismatch())?;
            if from_plan.action != payload.action
                || from_plan.target != payload.target
                || from_plan.node != payload.node
            {
                return Err(mismatch());
            }
            payload.input = from_plan.input;
            order = Some(payload.clone());
            Ok(())
        },
    )?;
    let earlier = previous
        .map(|previous| {
            let mut earlier = previous.earlier;
            earlier.push(previous.order.nonce);
            earlier
        })
        .unwrap_or_default();
    Ok(Attempt {
        order: order.ok_or_else(mismatch)?,
        earlier,
        wire,
        published: false,
    })
}

async fn advance(id: i64, deadline: bool) -> Result<()> {
    let dispatches = {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let Some(row) = engine::operation(&mut tx, id).await? else {
            return Ok(());
        };
        let mut state = engine::state_of(&row);
        if !matches!(row.status.as_str(), "queued" | "running")
            || !state["engine"]["finished_ms"].is_null()
        {
            return Ok(());
        }
        bound(&row, &state)?;
        let now = engine::now_ms();
        let cancel = row.cancel_requested_at.is_some();
        if cancel {
            if row.status == "queued" {
                engine::change(
                    &mut tx,
                    id,
                    true,
                    "status='cancelled', error_code='operation.cancelled', finished_at=?",
                    vec![json!(engine::now())],
                )
                .await?;
            } else {
                finish(&mut tx, id, state, now).await?;
            }
            return tx.commit().await;
        }
        let admitted = admission(&mut tx, id).await?;
        if row.status == "queued" && now >= admitted.created_ms.saturating_add(ADMISSION_MS) {
            // The Fleet coordinator owns its admission timeout and the corresponding Start recovery.
            return Ok(());
        }
        let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
        let target = Target::from_admission(&input, admitted.target_id, admitted.node_id)
            .map_err(|_| mismatch())?;
        if row.status == "queued" {
            bind_graph(&mut tx, id, &target, &mut state, now).await?;
        }
        let mut rows = engine::steps(&mut tx, id).await?;
        if rows.len() != 14 {
            return Err(mismatch());
        }
        let start = started(&state)?;
        let ready_until = start.saturating_add(READY_MS as i64);
        let mut attempts = attempts(&state)?;
        let mut dispatches = Vec::new();
        let mut changed = false;
        for index in 0..rows.len() {
            if terminal(false, &rows) {
                break;
            }
            let step = rows[index].clone();
            if let Some(attempt) = attempts.get(&step.name)
                && step.status == "sent"
                && !attempt.published
                && now < attempt.order.expires_ms as i64
            {
                dispatches.push(Dispatch {
                    step,
                    attempt: attempt.clone(),
                });
                continue;
            }
            if !readiness(&step, &rows, now, deadline)? {
                continue;
            }
            let result = if step.node_id == 0 {
                plan::verdict(&rows, ready_until).map(|result| result.to_string())
            } else if step.status == "pending" && !plan::needed(&step.name, &rows) {
                Ok("not needed".to_owned())
            } else if ready_until.saturating_sub(now) < 1_000 {
                Err(FAILED.to_owned())
            } else {
                let attempt = signed(id, &step, &target, start, now, attempts.remove(&step.name))?;
                let row = &mut rows[index];
                row.status = "sent".to_owned();
                row.sends += 1;
                row.first_sent_ms.get_or_insert(now);
                row.resend_at_ms = Some(now + row.resend_ms);
                engine::step_update(&mut tx, row.id,
                    "status='sent', sends=?, first_sent_ms=?, resend_at_ms=?, first_order_expires_ms=coalesce(first_order_expires_ms,?)",
                    vec![json!(row.sends), json!(row.first_sent_ms), json!(row.resend_at_ms), json!(attempt.order.expires_ms)]).await?;
                attempts.insert(row.name.clone(), attempt.clone());
                dispatches.push(Dispatch {
                    step: row.clone(),
                    attempt,
                });
                changed = true;
                continue;
            };
            let (status, output, error) = match result {
                Ok(output) => ("done", Some(output), None),
                Err(error) => ("failed", None, Some(error)),
            };
            rows[index].status = status.to_owned();
            rows[index].output = output.clone();
            rows[index].error_code = error.clone();
            rows[index].done_ms = Some(now);
            engine::step_update(
                &mut tx,
                step.id,
                "status=?, output=?, error_code=?, done_ms=?, resend_at_ms=null",
                vec![json!(status), json!(output), json!(error), json!(now)],
            )
            .await?;
            attempts.remove(&step.name);
            changed = true;
        }
        if terminal(false, &rows) {
            finish(&mut tx, id, state, now).await?;
            dispatches.clear();
        } else if changed {
            state["engine"]["fleet_attempts"] = json!(attempts);
            engine::change(
                &mut tx,
                id,
                true,
                "state=?, current_step=?",
                vec![
                    state,
                    json!(
                        dispatches
                            .first()
                            .map(|dispatch| dispatch.step.name.as_str())
                    ),
                ],
            )
            .await?;
        }
        tx.commit().await?;
        dispatches
    };
    for dispatch in dispatches {
        publish(id, dispatch).await?;
    }
    Ok(())
}

async fn publish(id: i64, dispatch: Dispatch) -> Result<()> {
    let Dispatch { step, attempt } = dispatch;
    let expires = attempt.order.expires_ms as i64;
    let resend_at = step.resend_at_ms.ok_or_else(mismatch)?;
    // A scheduled retry exists before an order can be published.
    engine::schedule_deadline(id, &step.name, step.sends, resend_at).await?;
    engine::ensure_node(step.node_id).await?;
    let path = format!("$.engine.fleet_attempts.\"{}\".order.nonce", step.name);
    let nonce = attempt.order.nonce.to_string();
    let current = gateway_db()?.query(
        "select id from operations where id=? and status='running' and cancel_requested_at is null
         and json_extract(state,'$.engine.finished_ms') is null and json_extract(state,?)=?
         and cast(json_extract(state,'$.engine.started_ms') as integer)+? > ?")
        .bind(id).bind(&path).bind(&nonce).bind(READY_MS as i64).bind(engine::now_ms() + 999).select_one().await?;
    if current.is_none() || engine::now_ms() >= expires {
        return Ok(());
    }
    engine::publish(
        subjects::node_orders(&attempt.order.node),
        engine::headers(&[("Nats-Msg-Id", nonce.clone())]),
        attempt.wire.into_bytes(),
    )
    .await?;
    gateway_db()?.query("update operations set state=json_set(state,?,json('true')) where id=? and json_extract(state,?)=?")
        .bind(format!("$.engine.fleet_attempts.\"{}\".published",step.name)).bind(id).bind(path).bind(nonce).statement().await?;
    Ok(())
}

fn accepted<'a>(
    attempt: &Attempt,
    node: &orbit_nats::ids::NodeId,
    msg: &str,
    line: &'a Value,
) -> Option<&'a Value> {
    let mut order = attempt.order.clone();
    if let Some(result) = plan::matched(&order, node, msg, line) {
        return Some(result);
    }
    for nonce in &attempt.earlier {
        order.nonce = *nonce;
        if let Some(result) = plan::matched(&order, node, msg, line) {
            return Some(result);
        }
    }
    None
}

fn error_code(code: &str) -> String {
    let code = if code.is_empty() {
        "executor.failed"
    } else {
        code
    };
    code[..code.floor_char_boundary(128.min(code.len()))].to_owned()
}

fn outcome(answer: &Value) -> (&'static str, Option<String>, Option<String>) {
    if answer["status"] == "refused" {
        return (
            "failed",
            None,
            Some(error_code(answer["reason"].as_str().unwrap_or_default())),
        );
    }
    match serde_json::from_value::<Outcome>(answer.clone()) {
        Ok(Outcome::Output { stdout }) => ("done", Some(stdout), None),
        Ok(Outcome::Applied { changes }) => ("done", Some(changes.to_string()), None),
        Ok(Outcome::Done) => ("done", None, None),
        Ok(Outcome::Failed { code, .. } | Outcome::Partial { code }) => {
            ("failed", None, Some(error_code(&code)))
        }
        _ => ("failed", None, Some("engine.receipt_invalid".to_owned())),
    }
}

async fn receipt(node: i64, delivery: Value) -> Result<()> {
    let line = &delivery["line"];
    let Some((id, name)) = engine::receipt_step(line)? else {
        return Ok(());
    };
    let retry = {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let Some(row) = engine::operation(&mut tx, id).await? else {
            return Ok(());
        };
        let mut state = engine::state_of(&row);
        if row.status != "running" || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        bound(&row, &state)?;
        let steps = engine::steps(&mut tx, id).await?;
        let Some(step) = steps
            .iter()
            .find(|step| step.name == name && step.node_id == node && step.status == "sent")
        else {
            return Ok(());
        };
        let mut attempts = attempts(&state)?;
        let Some(attempt) = attempts.get(&name) else {
            return Ok(());
        };
        let message = delivery["message_id"]
            .as_str()
            .ok_or_else(|| engine::fail("engine.receipt_message_id_missing"))?;
        let Some(answer) = accepted(attempt, &engine::node_id(node)?, message, line) else {
            return Ok(());
        };
        let now = engine::now_ms();
        let deadline = started(&state)?.saturating_add(READY_MS as i64);
        let (status, output, error) = outcome(answer);
        let expired = error.as_deref() == Some("executor.order_expired")
            || (answer["status"] == "refused" && error.as_deref() == Some("expired"));
        let current_nonce = attempt.order.nonce.to_string();
        if expired && message.strip_prefix("refused-").unwrap_or(message) != current_nonce {
            return Ok(());
        }
        let retry = if expired && now < deadline {
            Some(now)
        } else {
            plan::again_at(step, answer, now, deadline)
        };
        let (status, done, error) = if retry.is_some() {
            ("sent", None, None)
        } else {
            (status, Some(now), error)
        };
        let output = if expired { step.output.clone() } else { output };
        engine::step_update(
            &mut tx,
            step.id,
            "status=?, output=?, error_code=?, done_ms=?, resend_at_ms=?",
            vec![
                json!(status),
                json!(output),
                json!(error),
                json!(done),
                json!(retry),
            ],
        )
        .await?;
        // An expired transport leaves the logical poll open. A completed poll retires all of its send identities.
        if expired && retry.is_some() {
            if let Some(attempt) = attempts.get_mut(&name) {
                attempt.published = true;
            }
        } else {
            attempts.remove(&name);
        }
        state["engine"]["fleet_attempts"] = json!(attempts);
        engine::change(&mut tx, id, true, "state=?", vec![state]).await?;
        tx.commit().await?;
        retry.map(|at| (at, step.sends))
    };
    if let Some((at, sends)) = retry {
        engine::schedule_deadline(id, &name, sends, at).await?;
        return advance(id, at <= engine::now_ms()).await;
    }
    advance(id, false).await
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::config::database::ConnectionConfig;

    fn fixture() -> (tempfile::NamedTempFile, laravel::Application) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config
                    .database
                    .add_connection("gateway", ConnectionConfig::new(uri));
            })
            .try_create()
            .unwrap();
        (file, application)
    }

    async fn seed() {
        let db = gateway_db().unwrap();
        for sql in [
            "create table operations (id integer primary key, kind text, target_type text, target_id integer,
             node_id integer, operation_version integer, parent_operation_id integer, created_at text, status text,
             lock_key text, input text, state text, result text, current_step text, cancel_requested_at text,
             started_at text, dispatched_at text, finished_at text, updated_at text, error_code text, sequence integer default 1)",
            "create table operation_engine_steps (id integer primary key, operation_id integer, name text, node_id integer,
             action text, target text, after text, status text, sends integer, budget_ms integer, resend_ms integer,
             on_failure integer, optional integer, success text, created_at text, updated_at text, first_sent_ms integer,
             first_order_expires_ms integer, resend_at_ms integer, done_ms integer, output text, error_code text)",
            "create table instances (id integer primary key, node_id integer)",
            "create table instance_runtimes (instance_id integer, node_id integer, incus_project text, container_name text)",
            "insert into instances values (41,5)",
            "insert into instance_runtimes values (41,5,'orbit-instances-nested','instance-41')",
            r#"insert into operations (id,kind,target_type,target_id,node_id,operation_version,status,input,result)
              values (1,'instance.create','instance',41,5,1,'succeeded',
                '{"direct_provisioning":{"container":{"project":"orbit-instances-nested","name":"instance-41"}}}',
                '{"fleet_start":"background"}')"#,
            r#"insert into operations (id,kind,target_type,target_id,node_id,operation_version,status,created_at,input,state)
              values (2,'instance.fleet','instance',41,5,1,'queued',datetime('now'),
                '{"instance_id":41,"create_operation_id":1,"plan":"composed","project":"orbit-instances-nested","name":"instance-41"}',
                '{"engine":{"owner":"rust","plan":"instance.fleet.composed","start_pending":true}}')"#,
        ] {
            db.query(sql).statement().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_committed_fleet_graph_has_the_stock_dependencies_and_never_takes_the_instance_hold()
    {
        let (_file, application) = fixture();
        application
            .scope(async || {
                seed().await;
                let db = gateway_db().unwrap();
                let mut tx = db.begin().await.unwrap();
                engine::claim(&mut tx, 2).await.unwrap();
                let row = engine::operation(&mut tx, 2).await.unwrap().unwrap();
                let mut state = engine::state_of(&row);
                bound(&row, &state).unwrap();
                let admitted = admission(&mut tx, 2).await.unwrap();
                let input: Value = serde_json::from_str(&row.input).unwrap();
                let target =
                    Target::from_admission(&input, admitted.target_id, admitted.node_id).unwrap();
                bind_graph(&mut tx, 2, &target, &mut state, engine::now_ms())
                    .await
                    .unwrap();
                tx.commit().await.unwrap();

                let mut tx = db.begin().await.unwrap();
                let graph = engine::steps(&mut tx, 2).await.unwrap();
                let wait = engine::operation(&mut tx, 2).await.unwrap().unwrap();
                assert_eq!(graph.len(), 14);
                assert_eq!(wait.lock_key, None);
                assert_eq!(wait.status, "running");
                assert_eq!(engine::state_of(&wait)["swamp_run_id"], "engine-2");
                assert_eq!(graph[0].target, "5:fleet-41-nested-gateway");
                assert_eq!(
                    graph[3].after,
                    r#"["ready-nested-gateway","ready-nested-app-dev","ready-nested-app-prod"]"#
                );
                assert!(graph[6].optional != 0 && graph[7].optional != 0);
                assert_eq!(graph[13].action, "instance.fleet_verdict");
                assert!(
                    graph
                        .iter()
                        .all(|step| step.status == "pending" && step.sends == 0)
                );
            })
            .await;
    }

    #[tokio::test]
    async fn a_cancelled_unclaimed_wait_never_builds_orders_and_replay_stays_cancelled() {
        let (_file, application) = fixture();
        application
            .scope(async || {
                seed().await;
                let db = gateway_db().unwrap();
                db.query("update operations set cancel_requested_at=datetime('now') where id=2")
                    .statement()
                    .await
                    .unwrap();
                advance(2, false).await.unwrap();
                advance(2, true).await.unwrap();

                let mut tx = db.begin().await.unwrap();
                let wait = engine::operation(&mut tx, 2).await.unwrap().unwrap();
                assert_eq!(wait.status, "cancelled");
                assert!(engine::state_of(&wait)["swamp_run_id"].is_null());
                assert!(engine::steps(&mut tx, 2).await.unwrap().is_empty());
            })
            .await;
    }

    #[tokio::test]
    async fn an_expired_unclaimed_wait_never_reserves_a_signed_order() {
        let (_file, application) = fixture();
        application
            .scope(async || {
                seed().await;
                let db = gateway_db().unwrap();
                db.query(
                    "update operations set created_at=datetime('now','-601 seconds') where id=2",
                )
                .statement()
                .await
                .unwrap();
                advance(2, false).await.unwrap();
                let mut tx = db.begin().await.unwrap();
                let wait = engine::operation(&mut tx, 2).await.unwrap().unwrap();
                assert_eq!(wait.status, "queued");
                assert!(engine::state_of(&wait)["swamp_run_id"].is_null());
                assert!(engine::steps(&mut tx, 2).await.unwrap().is_empty());
            })
            .await;
    }

    #[tokio::test]
    async fn signed_attempts_survive_an_unavailable_bus_and_keep_their_nonce_on_retry() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use orbit_nats::crypto::{PinnedKeys, verify_signature};

        const CHILD: &str = "ORBIT_FLEET_PERSISTENCE_TEST_PUBLIC_KEY";
        let Ok(public) = std::env::var(CHILD) else {
            // Give the worker its own process environment so concurrent tests cannot share its signer or broker.
            let mut seed = [0; 32];
            getrandom::fill(&mut seed).unwrap();
            let signer = ed25519_dalek::SigningKey::from_bytes(&seed);
            let module = module_path!().split_once("::").unwrap().1;
            let test = format!(
                "{module}::signed_attempts_survive_an_unavailable_bus_and_keep_their_nonce_on_retry"
            );
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--test-threads=2"])
                .env(CHILD, STANDARD.encode(signer.verifying_key().as_bytes()))
                .env(
                    "ORBIT_EXECUTOR_SIGNING_KEY",
                    STANDARD.encode(signer.to_keypair_bytes()),
                )
                .env_remove("SPIKE_NATS_URL")
                .output()
                .unwrap();
            assert!(result.status.success());
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed;"));
            return;
        };
        let pinned = PinnedKeys::parse(&public).unwrap();
        let (_file, application) = fixture();
        application
            .scope(async || {
                seed().await;
                let db = gateway_db().unwrap();
                let mut nonces = BTreeMap::new();
                for retry in [false, true] {
                    // The initial dispatch and its replay both fail after the database commit.
                    assert!(advance(2, false).await.is_err());
                    let mut tx = db.begin().await.unwrap();
                    let row = engine::operation(&mut tx, 2).await.unwrap().unwrap();
                    let reserved = attempts(&engine::state_of(&row)).unwrap();
                    let graph = engine::steps(&mut tx, 2).await.unwrap();
                    assert_eq!(reserved.len(), 3);
                    assert_eq!(row.status, "running");
                    assert_eq!(row.lock_key, None);
                    for (step, attempt) in reserved {
                        let persisted = graph.iter().find(|row| row.name == step).unwrap();
                        assert_eq!(persisted.status, "sent");
                        assert_eq!(persisted.sends, 1);
                        assert!(persisted.resend_at_ms.is_some());
                        assert!(!attempt.published);
                        let signed = verify_signature(attempt.wire.as_bytes(), &pinned).unwrap();
                        assert_eq!(signed.nonce, attempt.order.nonce);
                        assert_eq!(signed.node, engine::node_id(5).unwrap());
                        assert_eq!(signed.operation.to_string(), format!("2:{step}"));
                        assert_eq!(signed.target.to_string(), persisted.target);
                        assert_eq!(signed.action, persisted.action);
                        assert_eq!(signed.input, attempt.order.input);
                        if retry {
                            assert_eq!(nonces[&step], signed.nonce);
                        } else {
                            nonces.insert(step, signed.nonce);
                        }
                    }
                }
            })
            .await;
    }

    #[test]
    fn replies_to_an_uncertain_resend_match_only_the_current_generation() {
        let input = json!({"instance_id":41,"create_operation_id":1,"plan":"composed",
            "project":"orbit-instances-nested","name":"instance-41"});
        let target = Target::from_admission(&input, 41, 5).unwrap();
        let nonce = |tail: u8| {
            format!("00112233445566778899aabbccddee{tail:02x}")
                .parse::<Nonce>()
                .unwrap()
        };
        let attempt = Attempt {
            order: target
                .order(2, "tunnel", nonce(1), 1_000, 1_000, &Value::Null)
                .unwrap(),
            earlier: vec![nonce(2)],
            wire: "signed".to_owned(),
            published: false,
        };
        let node = engine::node_id(5).unwrap();
        let reply = json!({"operation":"2:tunnel","action":"systemd.unit.read","target":"5:fleet-41",
            "status":"output","stdout":"{\"active_state\":\"active\"}"});
        assert_eq!(
            accepted(&attempt, &node, &nonce(1).to_string(), &reply),
            Some(&reply)
        );
        assert_eq!(
            accepted(&attempt, &node, &nonce(2).to_string(), &reply),
            Some(&reply)
        );
        assert!(accepted(&attempt, &node, &nonce(3).to_string(), &reply).is_none());
    }
}

crate::families::engine_handler!(HANDLER);
