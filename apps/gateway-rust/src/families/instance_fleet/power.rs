//! A single signed order and journal fence for a routed Instance power Operation.
use laravel::{
    axum::{Extension, Json, http::StatusCode},
    db::{AnyTransaction, FromRow},
};
use orbit_nats::{ids::Nonce, machine::PowerCheck};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{activity_http::gateway_db, engine, firewall_notices};

use super::power_bus as bus;

const UNKNOWN: &str = "executor.result_unknown";
const INCOMPLETE: &str = "instance.container_sleep_incomplete";
const JOURNAL_RETRY_MS: i64 = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Power {
    Sleep,
    Wake,
}

impl Power {
    fn kind(self) -> &'static str {
        match self {
            Self::Sleep => "instance.sleep",
            Self::Wake => "instance.wake",
        }
    }

    fn step(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::Wake => "wake",
        }
    }

    fn expected_power(self) -> &'static str {
        match self {
            Self::Sleep => "running",
            Self::Wake => "stopped",
        }
    }

    fn nonce_key(self) -> &'static str {
        match self {
            Self::Sleep => "sleep_nonce",
            Self::Wake => "wake_nonce",
        }
    }

    fn journal_key(self) -> &'static str {
        match self {
            Self::Sleep => "sleep_journal",
            Self::Wake => "wake_journal",
        }
    }

    fn publish_failed_key(self) -> &'static str {
        match self {
            Self::Sleep => "sleep_publish_failed",
            Self::Wake => "wake_publish_failed",
        }
    }
}

pub(super) const ENGINE_HANDLER: super::super::EngineHandler = super::super::EngineHandler {
    supports: |kind| kind == Power::Sleep.kind(),
    advance: |id, deadline| Box::pin(advance_sleep(id, deadline)),
    on_receipt: |node, delivery| Box::pin(deliver_sleep(node, delivery)),
};

pub(crate) const SLEEP_PLAN: &str = "instance.sleep.r1";
crate::families::local_plan!(SLEEP_PLAN);
crate::firewall_notices::activity_command!("instance:sleep");

async fn graph_bound(id: i64) -> laravel::Result<bool> {
    Ok(gateway_db()?
        .query(
            "select id from operations where id=? and kind='instance.sleep'
                  and json_type(input, '$.sleep_plan')='object'",
        )
        .bind(id)
        .scalar::<i64>()
        .await?
        .is_some())
}

async fn advance_sleep(id: i64, deadline: bool) -> laravel::Result<()> {
    if graph_bound(id).await? {
        return super::super::receipt_plan::advance(id, deadline).await;
    }
    advance(Power::Sleep, id, deadline).await
}

async fn deliver_sleep(node: i64, delivery: Value) -> laravel::Result<()> {
    if let Some((id, _)) = engine::receipt_step(&delivery["line"])?
        && graph_bound(id).await?
    {
        return super::super::receipt_plan::on_receipt(node, delivery).await;
    }
    deliver(Power::Sleep, node, delivery).await
}

pub(in crate::families) fn is_sleep_step(step: &engine::StepRow) -> bool {
    step.name == "sleep" && step.action == "sleep"
}

pub(in crate::families) async fn runtime_matches(
    tx: &mut AnyTransaction<'_>,
    row: &engine::OpRow,
) -> laravel::Result<bool> {
    let input: Value = serde_json::from_str(&row.input).map_err(invalid)?;
    let binding = &input["sleep_plan"];
    Ok(tx.query("select r.id from instance_runtimes r join instances i on i.id=r.instance_id
                  join operations o on o.target_type='instance' and o.target_id=i.id and o.node_id=r.node_id
                  where o.id=? and r.id=? and i.node_id=r.node_id
                    and r.incus_project=? and r.container_name=? and r.power_state=?")
        .bind(row.id).bind(binding["runtime_id"].as_i64())
        .bind(binding["project"].as_str()).bind(binding["name"].as_str())
        .bind(binding["power_state"].as_str()).scalar::<i64>().await?.is_some())
}

pub(in crate::families) async fn record_sleep_receipt(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    line: &Value,
    delivery: &str,
) -> laravel::Result<()> {
    let mut receipt = if line["status"] == "refused" {
        line["first"].clone()
    } else {
        line.clone()
    };
    receipt["operation"] = json!(id.to_string());
    receipt["delivery"] = json!(delivery);
    tx.query("update operations set executor_result=?, executor_result_received_us=? where id=?")
        .bind(receipt.to_string())
        .bind(engine::now_ms() * 1000)
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

pub(super) async fn deliver(power: Power, node: i64, mut delivery: Value) -> laravel::Result<()> {
    // The authenticated message ID stays outside the Node's JSON line.
    let (message_id, line) = if delivery.get("operation").is_some() {
        (None, delivery)
    } else {
        let line = delivery["line"].take();
        (
            delivery["message_id"].take().as_str().map(str::to_owned),
            line,
        )
    };
    let Some(id) = line["operation"].as_str().and_then(|identity| {
        let id = match power {
            Power::Sleep => identity.strip_suffix(":sleep")?,
            Power::Wake => identity,
        };
        id.parse::<i64>().ok().filter(|id| *id > 0)
    }) else {
        return Ok(());
    };
    receive(power, id, node, message_id.as_deref(), line).await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    schema: u32,
    operation_version: i64,
    pub(super) node_id: i64,
    pub(super) instance_id: i64,
    pub(super) runtime_id: i64,
    pub(super) project: String,
    pub(super) container: String,
    marker: String,
    t3_server: bool,
}

impl Binding {
    fn valid(&self) -> bool {
        self.schema == 1
            && self.operation_version == 1
            && self.node_id > 0
            && self.instance_id > 0
            && self.runtime_id > 0
            && self.project == "orbit-instances"
            && self.container == format!("instance-{}", self.instance_id)
            && self.marker
                == format!(
                    "/data/caddy/orbit/hibernation/app-instance-{}.asleep",
                    self.instance_id
                )
    }
}

pub(crate) fn matches_power_intent(input: &Value, instance: i64, node: i64, wake: bool) -> bool {
    let key = if wake { "rust_wake" } else { "rust_sleep" };
    serde_json::from_value::<Binding>(input[key].clone()).is_ok_and(|binding| {
        binding.valid() && binding.instance_id == instance && binding.node_id == node
    }) && input["signed_power"] == true
        && input["route"] == true
        && (!wake || input["web"]["ready_seconds"] == 30)
}

/// The private worker checks the schema and the owning Node's NATS report while PHP holds the admission lock.
pub(super) async fn admit(
    ingress: Option<Extension<crate::firewall_ingress::PhpIngress>>,
    Json(binding): Json<Binding>,
) -> StatusCode {
    preflight(Power::Sleep, ingress, binding).await
}

pub(super) async fn preflight(
    power: Power,
    ingress: Option<Extension<crate::firewall_ingress::PhpIngress>>,
    binding: Binding,
) -> StatusCode {
    if ingress.is_none() {
        return StatusCode::FORBIDDEN;
    }
    if !binding.valid() {
        return StatusCode::UNPROCESSABLE_ENTITY;
    }
    match crate::families::instance::admission::signed_power_available(
        binding.node_id,
        power.step(),
    )
    .await
    {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::PRECONDITION_FAILED,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Deserialize)]
struct Observation {
    nonce: Nonce,
    due_ms: i64,
    #[serde(flatten)]
    outcome: Journal,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Journal {
    Open,
    Unknown,
    Absent,
    Receipt { line: Value },
}

#[derive(FromRow)]
struct Stored {
    operation_version: i64,
    target_id: i64,
    node_id: i64,
    status: String,
    error_code: Option<String>,
    cancel_requested_at: Option<String>,
    state: String,
    input: String,
    action: String,
    target: String,
    step_node: i64,
    step_status: String,
    sends: i64,
    budget_ms: i64,
    first_sent_ms: Option<i64>,
    first_order_expires_ms: Option<i64>,
    resend_at_ms: Option<i64>,
}

pub(super) struct PowerRun {
    power: Power,
    pub(super) id: i64,
    row: Stored,
    pub(super) binding: Binding,
    pub(super) state: Value,
}

impl PowerRun {
    async fn load(
        tx: &mut AnyTransaction<'_>,
        power: Power,
        id: i64,
    ) -> laravel::Result<Option<Self>> {
        let row = tx.query(
            "select o.operation_version, o.target_id, o.node_id, o.status, o.error_code, o.cancel_requested_at, o.state, o.input,
                    s.action, s.target, s.node_id as step_node, s.status as step_status, s.sends, s.budget_ms,
                    s.first_sent_ms, s.first_order_expires_ms, s.resend_at_ms
             from operations o join operation_engine_steps s on s.operation_id=o.id and s.name=?
             where o.id=? and o.kind=? and o.target_type='instance' and o.lock_key='instance:' || o.target_id
               and json_extract(o.state,'$.engine.owner')='rust' and json_extract(o.state,'$.swamp_run_id')='engine-' || o.id"
        ).bind(power.step()).bind(id).bind(power.kind()).select_one_as::<Stored>().await?;
        let Some(row) = row else { return Ok(None) };
        let input: Value = serde_json::from_str(&row.input).map_err(invalid)?;
        let binding: Binding = serde_json::from_value(
            input[match power {
                Power::Sleep => "rust_sleep",
                Power::Wake => "rust_wake",
            }]
            .clone(),
        )
        .map_err(invalid)?;
        if !binding.valid()
            || binding.operation_version != row.operation_version
            || binding.instance_id != row.target_id
            || binding.node_id != row.node_id
            || binding.node_id != row.step_node
            || row.action != power.step()
            || row.target != binding.instance_id.to_string()
            || input["signed_power"] != true
            || input["route"] != true
            || (power == Power::Wake && input["web"]["ready_seconds"] != 30)
        {
            return Err(invalid("binding"));
        }
        let state = serde_json::from_str(&row.state).map_err(invalid)?;
        Ok(Some(Self {
            power,
            id,
            row,
            binding,
            state,
        }))
    }

    fn issued(&self) -> bool {
        self.row.sends == 1
            && self.row.step_status == "sent"
            && self.row.first_sent_ms.is_some()
            && self.row.first_order_expires_ms.is_some()
            && self.state["executor_order_issued"] == true
            && (self.row.status == "running"
                || (self.row.status == "interrupted"
                    && self.row.error_code.as_deref() == Some(UNKNOWN)))
    }

    fn nonce(&self) -> Option<&str> {
        self.state["engine"][self.power.nonce_key()].as_str()
    }

    fn identity(&self) -> String {
        match self.power {
            Power::Sleep => format!("{}:sleep", self.id),
            Power::Wake => self.id.to_string(),
        }
    }

    async fn runtime_matches(&self, tx: &mut AnyTransaction<'_>) -> laravel::Result<bool> {
        Ok(tx.query("select id from instance_runtimes where id=? and instance_id=? and node_id=? and incus_project=?
                     and container_name=? and power_state=?")
            .bind(self.binding.runtime_id).bind(self.binding.instance_id).bind(self.binding.node_id)
            .bind(&self.binding.project).bind(&self.binding.container).bind(self.power.expected_power()).scalar::<i64>().await?.is_some())
    }
}

fn invalid(error: impl std::fmt::Display) -> laravel::Error {
    laravel::abort_with(500, format!("instance.power_binding_invalid: {error}"))
}

struct Order {
    node: i64,
    wire: String,
    nonce: Nonce,
}

pub(super) async fn advance(power: Power, id: i64, deadline: bool) -> laravel::Result<()> {
    let (schedule, order) = {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        tx.query("update operations set id=id where id=?")
            .bind(id)
            .statement()
            .await?;
        let Some(mut sleep) = PowerRun::load(&mut tx, power, id).await? else {
            return Ok(());
        };
        let next = if sleep.issued() {
            let due = reconcile(&mut tx, &mut sleep, deadline).await?;
            (due.zip(sleep.row.first_sent_ms), None)
        } else if sleep.row.status == "queued"
            && sleep.row.sends == 0
            && sleep.row.step_status == "pending"
        {
            if sleep.row.cancel_requested_at.is_some() {
                finish(&mut tx, &mut sleep, "cancelled", None, None).await?;
                (None, None)
            } else if !sleep.runtime_matches(&mut tx).await? {
                finish(
                    &mut tx,
                    &mut sleep,
                    "failed",
                    Some(match power {
                        Power::Sleep => "instance.sleep_target_changed",
                        Power::Wake => "instance.wake_target_changed",
                    }),
                    None,
                )
                .await?;
                (None, None)
            } else {
                match bus::sign_order(
                    power.step(),
                    sleep.row.node_id,
                    &sleep.row.target,
                    &sleep.identity(),
                    match power {
                        Power::Sleep => PowerCheck::Route,
                        Power::Wake => PowerCheck::Default,
                    },
                    match power {
                        Power::Sleep => Value::Null,
                        Power::Wake => json!({"web": {"ready_seconds": 30}}),
                    },
                ) {
                    Ok((wire, nonce, expires)) => {
                        let schedule = issue(&mut tx, &mut sleep, &nonce, expires as i64).await?;
                        (
                            Some(schedule),
                            Some(Order {
                                node: sleep.row.node_id,
                                wire,
                                nonce,
                            }),
                        )
                    }
                    Err(error) => {
                        tracing::warn!(operation = id, %error, "Instance power signing failed");
                        finish(
                            &mut tx,
                            &mut sleep,
                            "failed",
                            Some("executor.sign_failed"),
                            None,
                        )
                        .await?;
                        (None, None)
                    }
                }
            }
        } else {
            return Ok(());
        };
        tx.commit().await?;
        next
    };
    if let Some((due, first_sent)) = schedule {
        // Keep this delivery pending until its next observation is durable. A retry of an issued
        // start schedules reconciliation, with no second order.
        bus::schedule_deadline(id, power.step(), first_sent, due).await?;
    }
    if let Some(order) = order {
        let result = bus::publish_order(order.node, &order.nonce, order.wire).await;
        if let Err(error) = result {
            tracing::warn!(operation = id, %error, "Instance power publish was not confirmed");
            gateway_db()?
                .query(
                    "update operations set state=json_set(state,?,json('true'))
                    where id=? and lock_key is not null and json_extract(state,?)=?",
                )
                .bind(format!("$.engine.{}", power.publish_failed_key()))
                .bind(id)
                .bind(format!("$.engine.{}", power.nonce_key()))
                .bind(order.nonce.to_string())
                .statement()
                .await?;
        }
    }
    Ok(())
}

async fn issue(
    tx: &mut AnyTransaction<'_>,
    sleep: &mut PowerRun,
    nonce: &Nonce,
    expires: i64,
) -> laravel::Result<(i64, i64)> {
    let now = engine::now_ms();
    let due = now + sleep.row.budget_ms;
    let at = timestamp();
    sleep.state["executor_order_issued"] = true.into();
    sleep.state["executor_orders_signed"][sleep.power.step()] = json!({
        "signed_ms": expires - bus::EXPIRES_AFTER_MS as i64,
        "expires_ms": expires,
    });
    sleep.state["engine"][sleep.power.nonce_key()] = nonce.to_string().into();
    sleep.state["engine"]["started_ms"] = now.into();
    sleep.state["engine"]["start_pending"] = false.into();
    tx.query("update operation_engine_steps set status='sent', sends=1, first_sent_ms=?, first_order_expires_ms=?, resend_at_ms=?, updated_at=?
              where operation_id=? and name=?")
        .bind(now).bind(expires).bind(due).bind(&at).bind(sleep.id).bind(sleep.power.step()).statement().await?;
    tx.query("update operations set status='running', attempts=1, started_at=?, current_step=?, sequence=sequence+1, updated_at=?, state=? where id=?")
        .bind(&at).bind(sleep.power.step()).bind(&at).bind(sleep.state.to_string()).bind(sleep.id).statement().await?;
    firewall_notices::operation(tx, sleep.id, false, true).await?;
    Ok((due, now))
}

async fn reconcile(
    tx: &mut AnyTransaction<'_>,
    sleep: &mut PowerRun,
    deadline: bool,
) -> laravel::Result<Option<i64>> {
    let due = sleep
        .row
        .resend_at_ms
        .ok_or_else(|| invalid("missing deadline"))?;
    let now = engine::now_ms();
    if !deadline || now < due {
        return Ok(Some(due.max(now + 1_000)));
    }
    // PHP's checked journal lookup records this observation before forwarding the deadline.
    // Its attempt and due time must still match the issued step when the worker takes the writer.
    let outcome = serde_json::from_value::<Observation>(
        sleep.state["engine"][sleep.power.journal_key()].clone(),
    )
    .ok()
    .filter(|record| {
        Some(record.nonce) == sleep.nonce().and_then(|nonce| nonce.parse().ok())
            && record.due_ms == due
    })
    .map_or(Journal::Unknown, |record| record.outcome);
    let next = match outcome {
        Journal::Absent => {
            sleep.state["executor_order_absent"] = true.into();
            let code = if sleep.state["engine"][sleep.power.publish_failed_key()] == true {
                "executor.publish_failed"
            } else {
                "executor.not_accepted"
            };
            finish(
                tx,
                sleep,
                "failed",
                Some(code),
                Some(json!({"executor": null})),
            )
            .await?;
            return Ok(None);
        }
        Journal::Receipt { line } => {
            if let Some(ran) = correlated(
                sleep.power.step(),
                &sleep.identity(),
                &sleep.row.target,
                &line,
            ) {
                project(tx, sleep, ran, "journal").await?;
                return Ok(None);
            }
            mark_unknown(tx, sleep).await?;
            now + JOURNAL_RETRY_MS
        }
        Journal::Unknown => {
            mark_unknown(tx, sleep).await?;
            now + JOURNAL_RETRY_MS
        }
        Journal::Open => {
            let since_issue = now - sleep.row.first_sent_ms.unwrap_or(now);
            now + if since_issue < 30_000 {
                1_000
            } else {
                JOURNAL_RETRY_MS
            }
        }
    };
    tx.query("update operation_engine_steps set resend_at_ms=?, updated_at=? where operation_id=? and name=?")
        .bind(next).bind(timestamp()).bind(sleep.id).bind(sleep.power.step()).statement().await?;
    Ok(Some(next))
}

async fn mark_unknown(tx: &mut AnyTransaction<'_>, sleep: &PowerRun) -> laravel::Result<()> {
    if sleep.row.status == "running" {
        let at = timestamp();
        tx.query("update operations set status='interrupted', error_code=?, finished_at=?, sequence=sequence+1, updated_at=? where id=?")
            .bind(UNKNOWN).bind(&at).bind(&at).bind(sleep.id).statement().await?;
        firewall_notices::operation(tx, sleep.id, false, true).await?;
    }
    Ok(())
}

async fn receive(
    power: Power,
    id: i64,
    node: i64,
    message_id: Option<&str>,
    line: Value,
) -> laravel::Result<()> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set id=id where id=?")
        .bind(id)
        .statement()
        .await?;
    let Some(mut sleep) = PowerRun::load(&mut tx, power, id).await? else {
        return Ok(());
    };
    let Some(nonce) = sleep.nonce() else {
        return Ok(());
    };
    if !sleep.issued()
        || sleep.row.node_id != node
        || correlated(
            sleep.power.step(),
            &sleep.identity(),
            &sleep.row.target,
            &line,
        )
        .is_none()
    {
        return Ok(());
    }
    if message_id.is_none() {
        return Err(laravel::abort_with(
            503,
            "engine.receipt_message_id_missing",
        ));
    }
    if let Some(ran) = matching_attempt(
        power.step(),
        nonce,
        message_id,
        &sleep.identity(),
        &sleep.row.target,
        &line,
    ) {
        project(&mut tx, &mut sleep, ran, "nats").await?;
        tx.commit().await?;
    }
    Ok(())
}

fn matching_attempt<'a>(
    action: &str,
    nonce: &str,
    message: Option<&str>,
    identity: &str,
    target: &str,
    line: &'a Value,
) -> Option<&'a Value> {
    let message = message?;
    let expected = if line["status"] == "refused" {
        message.strip_prefix("refused-")?
    } else {
        message
    };
    (expected == nonce).then_some(())?;
    correlated(action, identity, target, line)
}

fn correlated<'a>(
    action: &str,
    identity: &str,
    target: &str,
    line: &'a Value,
) -> Option<&'a Value> {
    if line["operation"] != identity {
        return None;
    }
    let ran = if line["status"] == "refused" && line["reason"] == "replayed_nonce" {
        &line["first"]
    } else {
        line
    };
    (ran["operation"] == identity
        && ran["action"] == action
        && ran["target"] == target
        && ran["repeat"].is_boolean()
        && matches!(ran["status"].as_str(), Some("done" | "partial" | "failed")))
    .then_some(ran)
}

crate::families::engine_handler!(ENGINE_HANDLER);

#[cfg(test)]
#[expect(
    clippy::items_after_test_module,
    reason = "Keep the migration module layout until the formatting follow-up"
)]
mod tests {
    use super::*;

    #[test]
    fn only_a_correlated_attempt_can_settle_the_fence() {
        let line = json!({"status":"done","operation":"42:sleep","action":"sleep","target":"11",
            "receipt":{"sleep":"frozen","plan":"ready","residual_anon_bytes":1024},"repeat":false});
        let ran = line.clone();
        let replay = json!({"status":"refused","reason":"replayed_nonce",
            "operation":"42:sleep","node_clock_ms":99,"first":line});
        for (msg, reply) in [("our-order", &ran), ("refused-our-order", &replay)] {
            assert!(
                matching_attempt("sleep", "our-order", Some(msg), "42:sleep", "11", reply)
                    .is_some()
            );
            assert!(
                matching_attempt("sleep", "another-order", Some(msg), "42:sleep", "11", reply)
                    .is_none()
            );
            assert!(
                matching_attempt("sleep", "our-order", Some(msg), "43:sleep", "11", reply)
                    .is_none()
            );
            assert!(
                matching_attempt("sleep", "our-order", Some(msg), "42:sleep", "12", reply)
                    .is_none()
            );
            assert!(
                matching_attempt("sleep", "our-order", None, "42:sleep", "11", reply).is_none()
            );
        }
        let mut wrong = line;
        wrong["action"] = "wake".into();
        assert!(
            matching_attempt(
                "sleep",
                "our-order",
                Some("our-order"),
                "42:sleep",
                "11",
                &wrong
            )
            .is_none()
        );
    }

    #[test]
    fn projects_measured_sleep_and_preserves_a_zero_swap_subtree() {
        let receipt = json!({"receipt":{"sleep":"frozen","plan":"ready","processes":5,
            "mapping_bytes":8192,"residual_anon_bytes":1024,"residual_file_bytes":0,"swap_subtree":0}});
        assert_eq!(
            result(&receipt, true),
            json!({"sleep":"frozen","power_state":"stopped","t3_turn":"not_checked",
            "swap_subtree":0,"executor":receipt,"prepared_restore":{"version":1,"status":"ready","processes":5,
                "resident_mapping_bytes":8192,"residual_anon_bytes":1024,"residual_file_bytes":0}})
        );
    }
}

async fn project(
    tx: &mut AnyTransaction<'_>,
    sleep: &mut PowerRun,
    raw: &Value,
    delivery: &str,
) -> laravel::Result<()> {
    let mut receipt = raw.clone();
    receipt["operation"] = sleep.id.to_string().into();
    receipt["delivery"] = delivery.into();
    if sleep.power == Power::Wake {
        return super::wake::project(tx, sleep, raw, receipt, delivery).await;
    }
    let measured = &receipt["receipt"];
    let succeeded = matches!(receipt["status"].as_str(), Some("done" | "partial"))
        && matches!(measured["sleep"].as_str(), Some("frozen" | "stopped"));
    let incomplete = receipt["status"] == "failed" && receipt["code"] == INCOMPLETE;
    let code = if succeeded {
        None
    } else {
        Some(receipt["code"].as_str().unwrap_or(
            if matches!(receipt["status"].as_str(), Some("done" | "partial")) {
                "executor.sleep_receipt_missing"
            } else {
                "executor.power_failed"
            },
        ))
    };
    let result = if succeeded {
        result(&receipt, sleep.binding.t3_server)
    } else if incomplete {
        json!({"executor": receipt, "sleep": "incomplete", "power_state": "stopped"})
    } else {
        json!({"executor": receipt})
    };
    if succeeded || incomplete {
        tx.query(
            "update instance_runtimes set power_state='stopped', updated_at=?
            where id=? and instance_id=? and node_id=? and incus_project=? and container_name=?",
        )
        .bind(timestamp())
        .bind(sleep.binding.runtime_id)
        .bind(sleep.binding.instance_id)
        .bind(sleep.binding.node_id)
        .bind(&sleep.binding.project)
        .bind(&sleep.binding.container)
        .statement()
        .await?;
    }
    record_receipt(tx, sleep, raw, &receipt, delivery).await?;
    finish(
        tx,
        sleep,
        if succeeded { "succeeded" } else { "failed" },
        code,
        Some(result),
    )
    .await
}

pub(super) async fn record_receipt(
    tx: &mut AnyTransaction<'_>,
    sleep: &mut PowerRun,
    raw: &Value,
    receipt: &Value,
    delivery: &str,
) -> laravel::Result<()> {
    if sleep.row.status == "interrupted" {
        sleep.state["executor_fence_settled"] =
            json!({"by":delivery,"status":receipt["status"],"at":timestamp()});
    }
    let at = engine::now_ms();
    tx.query("update operations set executor_result=?, executor_result_received_us=? where id=?")
        .bind(receipt.to_string())
        .bind(at * 1000)
        .bind(sleep.id)
        .statement()
        .await?;
    tx.query("update operation_engine_steps set output=? where operation_id=? and name=?")
        .bind(raw.to_string())
        .bind(sleep.id)
        .bind(sleep.power.step())
        .statement()
        .await?;
    Ok(())
}

fn result(receipt: &Value, t3_server: bool) -> Value {
    let measured = &receipt["receipt"];
    let mut prepared =
        json!({"version": 1, "status": measured["plan"].as_str().unwrap_or("not_applicable")});
    if let Some(reason) = measured["reason"].as_str() {
        prepared["reason"] = reason.into();
    }
    for (field, key) in [
        ("processes", "processes"),
        ("mapping_bytes", "resident_mapping_bytes"),
        ("residual_anon_bytes", "residual_anon_bytes"),
        ("residual_file_bytes", "residual_file_bytes"),
    ] {
        if let Some(count) = measured[field].as_u64() {
            prepared[key] = count.into();
        }
    }
    let mut result = json!({"power_state":"stopped", "t3_turn":if t3_server { "not_checked" } else { "no_server" },
        "sleep":measured["sleep"], "executor":receipt, "prepared_restore":prepared});
    if let Some(count) = measured["swap_subtree"].as_u64() {
        result["swap_subtree"] = count.into();
    }
    result
}

pub(super) async fn finish(
    tx: &mut AnyTransaction<'_>,
    sleep: &mut PowerRun,
    status: &str,
    code: Option<&str>,
    result: Option<Value>,
) -> laravel::Result<()> {
    let now = engine::now_ms();
    let at = timestamp();
    sleep.state["engine"]["finished_ms"] = now.into();
    tx.query("update operation_engine_steps set status=?, done_ms=?, error_code=?, resend_at_ms=null, updated_at=? where operation_id=? and name=?")
        .bind(match status { "succeeded" => "done", "cancelled" => "skipped", _ => "failed" })
        .bind(now).bind(code).bind(&at).bind(sleep.id).bind(sleep.power.step()).statement().await?;
    tx.query("update operations set status=?, error_code=?, current_step=null, finished_at=?, lock_key=null,
              state=?, result=?, sequence=sequence+1, updated_at=? where id=?")
        .bind(status).bind(code).bind(&at).bind(sleep.state.to_string()).bind(result.map(|v| v.to_string()))
        .bind(&at).bind(sleep.id).statement().await?;
    firewall_notices::operation(tx, sleep.id, false, true).await
}

fn timestamp() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}
