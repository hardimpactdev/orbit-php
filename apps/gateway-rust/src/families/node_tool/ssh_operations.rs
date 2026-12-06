use std::{path::Path, sync::LazyLock, time::Duration};

use orbit_executor_core::action::Action;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::Mutex, time::Instant};

use super::super::EngineHandler;
use super::{
    control_ssh::{Endpoint, HostKey, ReadError, SshIdentity},
    matches_step,
};
use crate::{
    activity_http::gateway_db,
    engine::{
        self, EXPIRES_AFTER_MS, OpRow, StepRow, TERMINAL, WRITER, change, claim, fail, now, now_ms,
        operation, progress, receipt_bound, receipt_step, state_of, step_update, steps,
    },
    route_engine::Step,
};

const ACCESS: &str = "node.ssh_access_converge";
// not declared with local_plan!: plans() serves it only while this Gateway controls SSH.
pub(crate) const ACCESS_PLAN: &str = "node.ssh_access_converge.linux.v1";
const APPEND: &str = "append-authorized-key";
pub(super) const IDENTITY: &str = "/etc/orbit/swamp-role-worker/ssh-identity";
static LOCAL_SSH: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == ACCESS,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(on_receipt(node, line)),
};

pub(crate) fn plans() -> impl Iterator<Item = &'static str> {
    [ACCESS_PLAN, super::add::PLAN]
        .into_iter()
        .filter(|_| control_node().is_some() && Path::new(IDENTITY).is_file())
}

pub(super) fn control_node() -> Option<i64> {
    std::env::var("ORBIT_RUST_NODE_SSH_CONTROL_NODE")
        .ok()?
        .parse()
        .ok()
        .filter(|id| *id > 0)
}

#[derive(Deserialize)]
struct Input {
    target: Target,
    fingerprint: String,
    public_key: String,
    control_node_id: i64,
    signer_sha256: Option<String>,
}

#[derive(Deserialize)]
struct Target {
    node_id: i64,
    host: String,
    user: String,
    port: u16,
    host_keys: [String; 1],
}

impl Input {
    fn hold(&self) -> String {
        format!("node_authorized_keys:{}", self.target.node_id)
    }

    fn transport(&self) -> Result<(SshIdentity<'static>, Endpoint<'_>, HostKey), ReadError> {
        if control_node() != Some(self.control_node_id)
            || self.target.user != "orbit"
            || self.target.port != 22
            || self.target.host.parse::<std::net::IpAddr>().is_err()
        {
            return Err(ReadError::Invalid);
        }
        Ok((
            SshIdentity::configured(Path::new(IDENTITY))?,
            Endpoint::new(&self.target.host, self.target.port, &self.target.user)?,
            HostKey::approved(&self.target.host_keys[0], &self.fingerprint)?,
        ))
    }
}

async fn checked(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    state: &Value,
) -> laravel::Result<(Value, Input, i64, Vec<StepRow>)> {
    let saved: Value = serde_json::from_str(&row.input).map_err(fail)?;
    let input: Input = serde_json::from_value(saved["rust_ssh"].clone()).map_err(fail)?;
    let access = row.kind == ACCESS;
    let deadline = state["engine"]["deadline_ms"]
        .as_i64()
        .ok_or_else(|| fail("engine.owner_mismatch"))?;
    let target: Option<(Option<i64>, i64, String)> = tx
        .query("select node_id, target_id, target_type from operations where id=?")
        .bind(row.id)
        .select_one_as()
        .await?;
    if state["engine"]["owner"] != "rust"
        || !access
        || state["engine"]["plan"] != ACCESS_PLAN
        || state["swamp_run_id"] != format!("engine-{}", row.id)
        || !target.is_some_and(|(node, id, kind)| {
            kind == "node" && node == Some(id) && id == input.target.node_id
        })
        || row.lock_key.as_deref() != Some(&input.hold())
        || saved["intent"]["keys"] != json!([input.public_key])
        || saved["intent"]["target"] != saved["rust_ssh"]["target"]
    {
        return Err(fail("engine.owner_mismatch"));
    }
    let graph = steps(tx, row.id).await?;
    let valid_graph = if access {
        let expected = Step::host(
            APPEND,
            input.target.node_id,
            Action::SshAuthorizedKeyEnsure,
            vec![],
            60_000,
            10_000,
        );
        if let [step] = graph.as_slice() {
            matches_step(&step.spec()?, &expected)
                && step.budget_ms == expected.budget_ms
                && step.resend_ms == expected.resend_ms
                && step.optional == 0
                && step.on_failure == 0
        } else {
            false
        }
    } else {
        graph.is_empty()
    };
    if !valid_graph {
        return Err(fail("engine.steps_invalid"));
    }
    Ok((saved, input, deadline, graph))
}

async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = receipt_step(&line)? else {
        return Ok(());
    };
    if name != APPEND {
        return Ok(());
    }
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        let state = state_of(&row);
        if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let (_, _, _, graph) = checked(&mut tx, &row, &state).await?;
        if let [step] = graph.as_slice()
            && step.node_id == node
            && let Some(receipt) =
                receipt_bound::result(step, &line, &format!("{id}:{name}"), "applied", |_| false)
        {
            let receipt = match receipt {
                receipt_bound::Receipt::Done(changes) if changes == "0" || changes == "1" => {
                    receipt_bound::Receipt::Done(changes)
                }
                _ => receipt_bound::Receipt::Failed {
                    code: "node.ssh_access_write_failed".into(),
                },
            };
            receipt_bound::record(&mut tx, step, receipt).await?;
        }
        tx.commit().await?;
    }
    advance(id, false).await
}

enum Work {
    Idle,
    Append(Box<StepRow>),
    Read,
}

async fn advance(id: i64, deadline_event: bool) -> laravel::Result<()> {
    // At most one local probe is active. The database writer is released during SSH.
    let _local = LOCAL_SSH.lock().await;
    let (input, deadline, work) = {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        let mut state = state_of(&row);
        if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let (saved, input, deadline, mut graph) = checked(&mut tx, &row, &state).await?;
        let time = now_ms();
        if state["engine"]["started_ms"].is_null() {
            state["engine"]["started_ms"] = json!(time);
        }

        let mut work = Work::Idle;
        let mut outcome = stopped(&row, time, deadline);
        if let Some(step) = graph.first_mut() {
            match step.status.as_str() {
                "failed" => outcome = Some(failed("node.ssh_access_write_failed")),
                "done" if outcome.is_none() => work = Work::Read,
                "done" => {}
                _ => {
                    let published = step.first_order_expires_ms.is_some();
                    if published {
                        // Until the original execution is known, retain the account hold and
                        // replay the same executor identity within the journal's retention.
                        outcome = None;
                    }
                    if outcome.is_none()
                        && (step.status == "pending"
                            || (deadline_event
                                && step.resend_at_ms.is_some_and(|resend| resend <= time)))
                        && receipt_bound::within_replay_window(
                            step.first_order_expires_ms,
                            time + EXPIRES_AFTER_MS as i64,
                        )
                    {
                        let resend = time + step.resend_ms;
                        step_update(&mut tx, step.id,
                            "status='sent', sends=sends+1, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
                            vec![json!(time), json!(resend)]).await?;
                        step.status = "sent".into();
                        step.sends += 1;
                        step.first_sent_ms.get_or_insert(time);
                        step.resend_at_ms = Some(resend);
                        work = Work::Append(Box::new(step.clone()));
                    }
                }
            }
        } else if outcome.is_none() {
            work = Work::Read;
        }

        state["engine"]["start_pending"] = json!(matches!(work, Work::Read));
        state["native_progress"] = progress(id, &graph);
        if let Some(outcome) = outcome {
            finish(&mut tx, id, state, saved, outcome).await?;
        } else {
            let active = match work {
                Work::Append(_) => Some(APPEND),
                Work::Read => Some("probe-ssh-login"),
                Work::Idle => row.current_step.as_deref(),
            };
            change(
                &mut tx,
                id,
                false,
                "status='running', started_at=coalesce(started_at,?), state=?, current_step=?",
                vec![json!(now()), state, json!(active)],
            )
            .await?;
        }
        tx.commit().await?;
        (input, deadline, work)
    };

    let end =
        Instant::now() + Duration::from_millis(deadline.saturating_sub(now_ms()).max(0) as u64);
    match work {
        Work::Idle => Ok(()),
        Work::Append(step) => {
            if step.first_order_expires_ms.is_none() && !identity_matches(&input, end).await {
                receipt_bound::fail_unpublished(&step).await?;
                drop(_local);
                return Box::pin(advance(id, false)).await;
            }
            engine::check_signer(
                input
                    .signer_sha256
                    .as_deref()
                    .ok_or_else(|| fail("engine.signer_mismatch"))?,
            )?;
            let order = json!({"path":"/home/orbit/.ssh/authorized_keys", "owner":{"user":"orbit","group":"orbit","mode":"0600"}, "key":input.public_key});
            if receipt_bound::publish_step_before(id, &step, order, &input.hold(), deadline).await?
            {
                drop(_local);
                Box::pin(advance(id, false)).await?;
            }
            Ok(())
        }
        Work::Read => {
            let result = read(&input, end).await;
            let _writer = WRITER.lock().await;
            let mut tx = gateway_db()?.begin().await?;
            claim(&mut tx, id).await?;
            let Some(row) = operation(&mut tx, id).await? else {
                return Ok(());
            };
            let state = state_of(&row);
            if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null()
            {
                return Ok(());
            }
            let (saved, _, _, _) = checked(&mut tx, &row, &state).await?;
            let outcome = stopped(&row, now_ms(), deadline).unwrap_or_else(|| match result {
                Ok(result) => json!({"status":"succeeded","result":result}),
                Err(_) => failed("node.ssh_access_login_failed"),
            });
            finish(&mut tx, id, state, saved, outcome).await?;
            tx.commit().await
        }
    }
}

fn failed(code: &str) -> Value {
    json!({"status":"failed","error_code":code})
}

pub(super) fn stopped(row: &OpRow, time: i64, deadline: i64) -> Option<Value> {
    if row.cancel_requested_at.is_some() {
        Some(json!({"status":"cancelled","error_code":"operation.cancelled"}))
    } else if time >= deadline {
        Some(failed("operation.timed_out"))
    } else {
        None
    }
}

async fn finish(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    mut state: Value,
    mut saved: Value,
    outcome: Value,
) -> laravel::Result<()> {
    saved["rust_ssh"]
        .as_object_mut()
        .ok_or_else(|| fail("engine.owner_mismatch"))?
        .remove("verifier");
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["finished_ms"] = json!(now_ms());
    state["engine"]["node_outcome"] = outcome;
    change(
        tx,
        id,
        false,
        "status='running', started_at=coalesce(started_at,?), input=?, state=?, current_step=null",
        vec![json!(now()), saved, state],
    )
    .await
}

async fn identity_matches(input: &Input, deadline: Instant) -> bool {
    if let Ok((identity, _, _)) = input.transport() {
        identity
            .matches_public_key(&input.public_key, deadline)
            .await
    } else {
        false
    }
}

async fn read(input: &Input, deadline: Instant) -> Result<Value, ReadError> {
    let (identity, endpoint, pin) = input.transport()?;
    if !identity
        .matches_public_key(&input.public_key, deadline)
        .await
    {
        return Err(ReadError::Invalid);
    }
    identity
        .read(
            &endpoint,
            &pin,
            "/usr/bin/true",
            &[],
            0,
            deadline,
            Duration::from_secs(30),
        )
        .await?;
    Ok(json!({"ssh_access_ready":true}))
}

crate::families::engine_handler!(HANDLER);
