//! Receipt-bound database operations. Admission and projection are supplied by the
//! operation that owns the resource fence and knows the executor evidence contract.

use laravel::db::AnyTransaction;
use orbit_executor_core::{
    action::{Action, TargetKind},
    journal::DONE_RETENTION_MS,
};
use orbit_nats::{machine::MAX_EXPIRY_AHEAD_MS, subjects};
use serde_json::{Value, json};

use crate::{activity_http::gateway_db, engine as bus};

mod receipt;

const PROJECTION_FAILED: &str = "engine.projection_failed";

pub(super) type Projection<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = laravel::Result<Value>> + Send + 'a>>;

pub(super) type FailureProjection<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = laravel::Result<&'static str>> + Send + 'a>>;
type FailureProjector = for<'a> fn(
    &'a mut AnyTransaction<'_>,
    &'a Value,
    &'a str,
    &'a str,
    &'a str,
) -> FailureProjection<'a>;

pub(super) struct Definition {
    pub kind: &'static str,
    pub fence: fn(&Value) -> Option<String>,
    pub steps: &'static [StepDefinition],
    pub project: for<'a> fn(&'a mut AnyTransaction<'_>, &'a Value, &'a Value) -> Projection<'a>,
    pub project_failure: Option<FailureProjector>,
}

/// What one kind adds to its step table: a step it polls, its own reading of receipts and the result fields of a
/// failure. `database.import` and `database.read` have one; every other kind runs unchanged.
pub(super) struct Extension {
    /// The step whose order is a read outside the journal, sent again until it answers a final state.
    pub poll_step: &'static str,
    /// How long after a `running` answer the poll is sent again.
    pub poll_ms: i64,
    /// Reads one receipt of a step; it replaces the step's evidence.
    pub verdict: fn(&str, &Value, Option<&Value>, orbit_nats::machine::Outcome) -> Verdict,
    /// What a step's row keeps of its proof. The final step's whole proof still goes to the projection.
    pub step_record: fn(&str, &Value) -> Value,
    /// The result fields of a failure without evidence (a timeout, an interrupted run), by step.
    pub failure_result: fn(&str) -> Value,
}

/// An extension's reading of one receipt.
pub(super) enum Verdict {
    /// The step's evidence; the run goes on.
    Proof(Value),
    /// The polled work still runs: send the poll again later.
    Running,
    /// The run fails with this code and these result fields.
    Failed { code: &'static str, result: Value },
}

/// The extension of a kind, if it has one.
fn extension(kind: &str) -> Option<&'static Extension> {
    match kind {
        super::import::KIND => Some(&super::import::EXTENSION),
        super::read::KIND => Some(&super::read::EXTENSION),
        _ => None,
    }
}

/// Choose the steps for the admitted target or database driver.
fn steps_for(def: &Definition, intent: &Value) -> &'static [StepDefinition] {
    match def.kind {
        super::read::KIND => super::read::steps(intent),
        super::write::KIND => super::write::steps(intent),
        super::server_create::KIND => super::server_create::steps(intent),
        _ => def.steps,
    }
}

/// Whether a step is a kind's read that runs outside the journal: `database.read`'s read, which keeps no answer on the Node.
fn unjournaled_read(kind: &str, step: &str) -> bool {
    kind == super::read::KIND && step == super::read::READ_STEP
}

/// Whether a step is a kind's polled read.
fn polled(kind: &str, step: &str) -> bool {
    (kind == super::write::KIND && step == super::write::DRAIN_STEP)
        || extension(kind).is_some_and(|extension| extension.poll_step == step)
}

#[derive(Clone, Copy)]
pub(super) struct StepDefinition {
    pub name: &'static str,
    pub action: Action,
    pub budget_ms: i64,
    pub resend_ms: i64,
    pub order_input: fn(&Value, Option<&Value>) -> laravel::Result<Value>,
    pub evidence: fn(&Value, Option<&Value>, orbit_nats::machine::Outcome) -> Option<Value>,
    pub failure_code: fn(Option<&str>) -> &'static str,
}

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    node_id: i64,
    status: String,
    lock_key: Option<String>,
    cancel_requested_at: Option<String>,
    state: Option<String>,
    input: String,
}

#[derive(laravel::db::FromRow)]
struct Step {
    id: i64,
    node_id: i64,
    action: String,
    target: String,
    status: String,
    sends: i64,
    first_order_expires_ms: Option<i64>,
    resend_at_ms: Option<i64>,
    done_ms: Option<i64>,
    output: Option<String>,
}

fn invalid(code: &'static str) -> laravel::Error {
    laravel::abort_with(500, code)
}

pub(super) fn decode(text: &str) -> laravel::Result<Value> {
    serde_json::from_str(text).map_err(|_| invalid("engine.intent_invalid"))
}

pub(super) fn seal_secret(
    order: &mut orbit_nats::machine::OrderPayload,
    recipient: &str,
    secret: &Value,
) -> laravel::Result<()> {
    let envelope = json!({"binding":{
        "action":order.action, "operation":order.operation.as_str(),
        "node":order.node.as_str(), "nonce":order.nonce.to_string(), "input":order.input,
    },"secret":secret});
    order.input["sealed"] = json!(
        orbit_executor_core::seal::seal(recipient, envelope.to_string().as_bytes())
            .map_err(|_| invalid("database.credentials_unavailable"))?
    );
    Ok(())
}

async fn operation(tx: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<Option<Operation>> {
    tx.query(
        "select kind, node_id, status, lock_key, cancel_requested_at, state, input
              from operations where id=?",
    )
    .bind(id)
    .select_one_as()
    .await
}

async fn step(tx: &mut AnyTransaction<'_>, id: i64, name: &str) -> laravel::Result<Step> {
    tx.query("select id, node_id, action, target, status, sends, first_order_expires_ms, resend_at_ms, done_ms, output
              from operation_engine_steps where operation_id=? and name=?")
        .bind(id).bind(name).select_one_as().await?
        .ok_or_else(|| invalid("engine.step_missing"))
}

fn order_input(
    kind: &str,
    def: &StepDefinition,
    intent: &Value,
    previous: Option<&Value>,
) -> laravel::Result<Value> {
    let input = (def.order_input)(intent, previous)?;
    // A polled read, or a kind's read step, may run outside the journal: each send is a fresh read and it changes nothing.
    if (def.action.outside_journal(&input)
        && !(def.action.read_only()
            && (polled(kind, def.name) || unjournaled_read(kind, def.name))))
        || (!def.action.read_only() && !def.action.receipt_fenced())
    {
        return Err(invalid("engine.order_not_journaled"));
    }
    Ok(input)
}

/// Bind a freshly admitted Operation inside its record and resource-hold transaction.
/// The caller publishes the start after commit. PHP's stalled-run nudge recovers a lost start.
pub(super) async fn record_start(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    def: &Definition,
) -> laravel::Result<()> {
    let op = operation(tx, id)
        .await?
        .ok_or_else(|| invalid("engine.operation_missing"))?;
    let intent = decode(&op.input)?;
    let mut state = decode(op.state.as_deref().unwrap_or("{}"))?;
    let fence = (def.fence)(&intent).ok_or_else(|| invalid("engine.fence_missing"))?;
    let node = bus::node_id(op.node_id)?;
    if op.kind != def.kind
        || op.status != "queued"
        || op.lock_key.as_deref() != Some(&fence)
        || state.get("engine").is_some()
        || state.get("swamp_run_id").is_some()
        || def.steps.is_empty()
        || def.steps.iter().any(|step| {
            step.action.target_kind() != TargetKind::Node
                || step.resend_ms < MAX_EXPIRY_AHEAD_MS as i64
                || step.budget_ms < step.resend_ms
        })
    {
        return Err(invalid("engine.admission_mismatch"));
    }
    let steps = steps_for(def, &intent);
    order_input(def.kind, &steps[0], &intent, None)?;
    if state.as_array().is_some_and(Vec::is_empty) {
        state = json!({});
    }
    if !state.is_object() {
        return Err(invalid("engine.intent_invalid"));
    }
    record_steps(tx, id, op.node_id, node.as_str(), None, steps).await?;
    state["swamp_run_id"] = json!(format!("engine-{id}"));
    state["engine"] = json!({"owner":"rust","admitted_ms":bus::now_ms()});
    tx.query("update operations set state=? where id=?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

async fn record_steps(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    target: &str,
    predecessor: Option<&str>,
    steps: &[StepDefinition],
) -> laravel::Result<()> {
    let at = bus::now();
    let mut after = predecessor.map_or_else(|| json!([]), |name| json!([name]));
    for step in steps {
        tx.query("insert into operation_engine_steps
            (operation_id,name,node_id,action,target,after,status,sends,budget_ms,resend_ms,created_at,updated_at)
            values (?,?,?,?,?,?,'pending',0,?,?,?,?)")
            .bind(id).bind(step.name).bind(node).bind(step.action.name()).bind(target)
            .bind(after.to_string()).bind(step.budget_ms).bind(step.resend_ms).bind(&at).bind(&at)
            .statement().await?;
        after = json!([step.name]);
    }
    Ok(())
}

struct Run {
    op: Operation,
    intent: Value,
    state: Value,
    fence: String,
    step: Step,
    spec: StepDefinition,
    final_step: bool,
    previous: Option<Value>,
    ready_ms: i64,
}

async fn load(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    def: &Definition,
) -> laravel::Result<Option<Run>> {
    bus::claim(tx, id).await?;
    let Some(op) = operation(tx, id).await? else {
        return Ok(None);
    };
    let state = decode(op.state.as_deref().unwrap_or("{}"))?;
    if op.kind != def.kind
        || state["engine"]["owner"] != "rust"
        || state["swamp_run_id"] != format!("engine-{id}")
    {
        return Err(invalid("engine.owner_mismatch"));
    }
    if !matches!(op.status.as_str(), "queued" | "running")
        || !state["engine"]["finished_ms"].is_null()
    {
        return Ok(None);
    }
    let intent = decode(&op.input)?;
    let fence = (def.fence)(&intent).ok_or_else(|| invalid("engine.fence_missing"))?;
    if op.lock_key.as_deref() != Some(&fence) {
        return Err(invalid("engine.binding_mismatch"));
    }
    let node = bus::node_id(op.node_id)?;
    let mut previous = None;
    let mut ready_ms = state["engine"]["admitted_ms"]
        .as_i64()
        .ok_or_else(|| invalid("engine.intent_invalid"))?;
    let mut plan = steps_for(def, &intent).to_vec();
    if def.kind == super::user_create::KIND {
        let inventory = step(tx, id, super::user_create::INVENTORY).await?;
        if inventory.status == "done" {
            let proof = decode(
                inventory
                    .output
                    .as_deref()
                    .ok_or_else(|| invalid("engine.evidence_missing"))?,
            )?;
            plan.extend(super::user_create::after_inventory(&proof)?);
        }
    }
    for (index, spec) in plan.iter().enumerate() {
        let original = step(tx, id, spec.name).await?;
        let (spec, step) =
            if original.status == "skipped" && spec.action == Action::DatabaseSqlWrite {
                ready_ms = original
                    .done_ms
                    .ok_or_else(|| invalid("engine.evidence_missing"))?;
                (
                    super::write::DRAIN,
                    step(tx, id, super::write::DRAIN_STEP).await?,
                )
            } else if original.status == "skipped" && recovers(def) {
                let recovery =
                    recovery_of(def, spec).ok_or_else(|| invalid("engine.step_state_invalid"))?;
                (recovery, step(tx, id, recovery.name).await?)
            } else {
                (*spec, original)
            };
        if step.node_id != op.node_id
            || step.action != spec.action.name()
            || step.target != node.as_str()
        {
            return Err(invalid("engine.binding_mismatch"));
        }
        if matches!(step.status.as_str(), "pending" | "sent") {
            return Ok(Some(Run {
                op,
                intent,
                state,
                fence,
                step,
                spec,
                final_step: index + 1 == plan.len()
                    && !(def.kind == super::user_create::KIND
                        && spec.name == super::user_create::INVENTORY),
                previous,
                ready_ms,
            }));
        }
        if step.status != "done" {
            return Err(invalid("engine.step_state_invalid"));
        }
        previous = Some(decode(
            step.output
                .as_deref()
                .ok_or_else(|| invalid("engine.evidence_missing"))?,
        )?);
        ready_ms = step
            .done_ms
            .ok_or_else(|| invalid("engine.evidence_missing"))?;
    }
    Err(invalid("engine.step_state_invalid"))
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    WriteUnknown,
    DrainWrite(i64),
    Send,
    Wait,
    Cancel,
    Timeout,
    Hold,
}

fn within_replay_window(first: i64, expiry: i64) -> bool {
    expiry < first - MAX_EXPIRY_AHEAD_MS as i64 + DONE_RETENTION_MS as i64
}

/// The kinds whose mutating step resumes under a recovery name when its outcome is unknown: database.create (same attempt)
/// and database.destroy (same identities).
fn recovers(def: &Definition) -> bool {
    def.kind == super::create::worker::KIND || def.kind == super::destroy::KIND
}

fn recovery_of(def: &Definition, spec: &StepDefinition) -> Option<StepDefinition> {
    if def.kind == super::create::worker::KIND {
        super::create::worker::recovery(spec)
    } else if def.kind == super::destroy::KIND {
        super::destroy::worker::recovery(spec)
    } else {
        None
    }
}

fn mutates(kind: &str, action: Action) -> bool {
    (kind == super::create::worker::KIND && super::create::worker::mutates(action))
        || (kind == super::destroy::KIND && super::destroy::worker::mutates(action))
        || (kind == super::write::KIND && action == Action::DatabaseSqlWrite)
}

/// Kinds whose updates PHP also broadcast on `private-orbit`, not only on their own channel.
fn fleet_broadcast(kind: &str) -> bool {
    kind == super::create::worker::KIND
        || kind == super::destroy::KIND
        || kind == super::import::KIND
        || kind == super::read::KIND
        || kind == super::server_create::KIND
        || kind == super::write::KIND
        || kind == super::server_destroy::KIND
}

fn is_recovery(run: &Run) -> bool {
    (run.op.kind == super::create::worker::KIND || run.op.kind == super::destroy::KIND)
        && run.spec.name.starts_with("resume-")
}

fn can_stop_before_send(run: &Run) -> bool {
    // Role cleanup and create recovery finish an effect already issued.
    !matches!(
        run.spec.action,
        Action::PostgresRoleDrop | Action::DatabaseSqlWriteDrain
    ) && !is_recovery(run)
}

fn write_drain_deadline(run: &Run) -> i64 {
    run.ready_ms
        .saturating_add(run.spec.budget_ms.saturating_mul(2))
}

fn next(run: &Run, now: i64, deadline: bool) -> Next {
    let published = run.step.first_order_expires_ms;
    if run.spec.action == Action::DatabaseSqlWriteDrain
        && now >= run.ready_ms.saturating_add(run.spec.budget_ms)
    {
        return Next::Timeout;
    }
    // A polled read changes nothing, so its budget ends the run even after it was sent.
    if published.is_some()
        && polled(&run.op.kind, run.spec.name)
        && now >= run.ready_ms.saturating_add(run.spec.budget_ms)
    {
        return Next::Timeout;
    }
    let stoppable_read = (run.op.kind == super::create::worker::KIND
        || run.op.kind == super::destroy::KIND
        || run.op.kind == super::write::KIND)
        && !mutates(&run.op.kind, run.spec.action);
    if (published.is_none() || stoppable_read) && can_stop_before_send(run) {
        if run.op.cancel_requested_at.is_some() {
            return Next::Cancel;
        }
        if now >= run.ready_ms.saturating_add(run.spec.budget_ms) {
            return Next::Timeout;
        }
    }
    if published.is_some() && run.spec.action == Action::DatabaseSqlWrite {
        // A fresh expiry is only signed during the first budget. An order admitted just before that cutoff
        // has time to reach the Node and complete before an unknown outcome releases the fence.
        let cutoff = run.ready_ms.saturating_add(run.spec.budget_ms);
        let drain = write_drain_deadline(run);
        if now >= drain {
            return Next::WriteUnknown;
        }
        if deadline
            && run.step.resend_at_ms.is_some_and(|at| now >= at)
            && (now >= cutoff || run.op.cancel_requested_at.is_some() || run.step.sends >= 2)
        {
            return Next::DrainWrite(drain);
        }
    }
    // A published order may have acted. Budget and cancellation cannot release its fence.
    // Once the journal could have pruned the result, stop publishing the step identity.
    if let Some(first) = published
        && !within_replay_window(first, now.saturating_add(MAX_EXPIRY_AHEAD_MS as i64))
    {
        return Next::Hold;
    }
    if run.step.status == "pending"
        || (deadline && run.step.resend_at_ms.is_some_and(|at| now >= at))
    {
        return Next::Send;
    }
    Next::Wait
}

pub(super) async fn advance(def: &Definition, id: i64, deadline: bool) -> laravel::Result<()> {
    let (run, sends, resend) = {
        let _writer = bus::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        let Some(mut run) = load(&mut tx, id, def).await? else {
            return Ok(());
        };
        let now = bus::now_ms();
        match next(&run, now, deadline) {
            Next::Wait => return Ok(()),
            Next::Hold => {
                if !begin_create_recovery(&mut tx, id, def, &run).await? {
                    return Ok(());
                }
                tx.commit().await?;
                drop(_writer);
                return Box::pin(advance(def, id, false)).await;
            }
            Next::WriteUnknown => {
                if run.intent["driver"] == "mysql" {
                    begin_write_drain(&mut tx, id, &run).await?;
                    tx.commit().await?;
                    drop(_writer);
                    return Box::pin(advance(def, id, false)).await;
                }
                fail_undrained_write(&mut tx, id, def, &mut run).await?;
                return tx.commit().await;
            }
            Next::DrainWrite(at) => {
                record_write_drain(&mut tx, &run, at).await?;
                tx.commit().await?;
                drop(_writer);
                return bus::schedule_deadline(id, run.spec.name, run.step.sends, at).await;
            }
            Next::Cancel | Next::Timeout => {
                if run.spec.action == Action::DatabaseSqlWriteDrain {
                    fail_undrained_write(&mut tx, id, def, &mut run).await?;
                    return tx.commit().await;
                }
                let cancelled = run.op.cancel_requested_at.is_some();
                let (status, code) = if cancelled {
                    ("cancelled", "operation.cancelled")
                } else {
                    ("failed", (run.spec.failure_code)(None))
                };
                fail_run(&mut tx, id, def, &mut run, status, code).await?;
                return tx.commit().await;
            }
            Next::Send => {}
        }
        let resend = now.saturating_add(run.spec.resend_ms);
        let sends = run.step.sends + 1;
        tx.query(
            "update operation_engine_steps set status='sent',sends=?,resend_at_ms=?,
                  first_sent_ms=coalesce(first_sent_ms,?),updated_at=? where id=?",
        )
        .bind(sends)
        .bind(resend)
        .bind(now)
        .bind(bus::now())
        .bind(run.step.id)
        .statement()
        .await?;
        if run.step.status == "pending" {
            if run.op.status == "queued" {
                run.state["engine"]["started_ms"] = json!(now);
            }
            bus::change(
                &mut tx,
                id,
                fleet_broadcast(&run.op.kind),
                "status='running',started_at=coalesce(started_at,?),current_step=?,state=?",
                vec![json!(bus::now()), json!(run.spec.name), run.state.clone()],
            )
            .await?;
        }
        tx.commit().await?;
        (run, sends, resend)
    };
    bus::schedule_deadline(id, run.spec.name, sends, resend).await?;
    bus::ensure_node(run.op.node_id).await?;
    let credential = match run.spec.action {
        Action::PostgresDatabaseGuard | Action::PostgresDatabaseDrop | Action::PostgresRoleDrop => {
            Some(super::credentials::admin(run.op.node_id, &run.intent).await?)
        }
        Action::PostgresPlainLoad => {
            Some(super::credentials::load(run.op.node_id, &run.intent).await?)
        }
        _ => None,
    };
    let secret = match run.spec.action {
        Action::DatabaseSqlWrite | Action::DatabaseSqlWriteDrain => {
            super::write::order_secret(run.spec.action, &run.intent).await?
        }
        _ if def.kind == super::import::KIND => {
            super::import::order_secret(run.spec.action, &run.intent).await?
        }
        _ if def.kind == super::create::worker::KIND => {
            super::create::worker::order_secret(run.spec.action, &run.intent).await?
        }
        _ if def.kind == super::destroy::KIND => {
            super::destroy::worker::order_secret(run.spec.action, &run.intent).await?
        }
        _ if def.kind == super::user_create::KIND => {
            super::user_create::order_secret(run.spec.action, &run.intent).await?
        }
        _ if def.kind == super::server_create::KIND => {
            super::server_create::order_secret(run.spec.name, &run.intent).await?
        }
        Action::ValkeyAclUserEnsure => {
            super::server_close::order_secret(run.spec.action, &run.intent).await?
        }
        _ if credential.is_none() => {
            super::read::order_secret(run.spec.action, &run.intent).await?
        }
        _ => None,
    };
    let input = if run.spec.action == Action::DatabaseSqlWriteDrain {
        super::write::drain_input(id, &run.intent, run.previous.as_ref(), None).await?
    } else {
        order_input(def.kind, &run.spec, &run.intent, run.previous.as_ref())?
    };
    let (wire, nonce, expires) = bus::sign_order_with(
        id,
        run.spec.name,
        run.op.node_id,
        run.spec.action.name(),
        &run.step.target,
        input,
        |payload| {
            if let Some(credential) = credential {
                return credential.seal(payload);
            }
            if let Some((recipient, secret)) = secret {
                seal_secret(payload, &recipient, &secret)?;
            }
            Ok(())
        },
    )?;
    {
        let _writer = bus::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        let Some(mut current) = load(&mut tx, id, def).await? else {
            return Ok(());
        };
        let expires = expires as i64;
        let now = bus::now_ms();
        if current.step.id != run.step.id
            || current.step.status != "sent"
            || current.step.sends != sends
            || current.fence != run.fence
            || current.intent != run.intent
            || current.previous != run.previous
            || expires <= now
            || current.step.first_order_expires_ms.map_or_else(
                || {
                    can_stop_before_send(&current)
                        && (current.op.cancel_requested_at.is_some()
                            || now >= current.ready_ms.saturating_add(current.spec.budget_ms))
                },
                |first| !within_replay_window(first, expires),
            )
        {
            return Ok(());
        }
        if current.spec.action == Action::DatabaseSqlWrite {
            if current.step.first_order_expires_ms.is_none() {
                if !super::write::live(&mut tx, &current.intent).await? {
                    let failure = if super::read::sqlite(&current.intent)
                        || super::read::external(&current.intent)
                    {
                        "database.query_failed"
                    } else {
                        "database.server_command_failed"
                    };
                    fail_run(&mut tx, id, def, &mut current, "failed", failure).await?;
                    return tx.commit().await;
                }
            } else if current.op.cancel_requested_at.is_some()
                || expires
                    >= current
                        .ready_ms
                        .saturating_add(current.spec.budget_ms)
                        .saturating_add(bus::EXPIRES_AFTER_MS as i64)
            {
                return Ok(());
            }
        }
        tx.query("update operation_engine_steps set first_order_expires_ms=coalesce(first_order_expires_ms,?),updated_at=? where id=?")
            .bind(expires).bind(bus::now()).bind(current.step.id).statement().await?;
        tx.commit().await?;
    }
    bus::publish(
        subjects::node_orders(&bus::node_id(run.op.node_id)?),
        bus::headers(&[("Nats-Msg-Id", nonce)]),
        wire.into_bytes(),
    )
    .await
}

async fn record_write_drain(
    tx: &mut AnyTransaction<'_>,
    run: &Run,
    at: i64,
) -> laravel::Result<()> {
    tx.query("update operation_engine_steps set resend_at_ms=?,updated_at=? where id=?")
        .bind(at)
        .bind(bus::now())
        .bind(run.step.id)
        .statement()
        .await?;
    Ok(())
}

async fn begin_write_drain(tx: &mut AnyTransaction<'_>, id: i64, run: &Run) -> laravel::Result<()> {
    tx.query("update operation_engine_steps set status='skipped',resend_at_ms=null,done_ms=?,error_code=?,updated_at=? where id=?")
        .bind(bus::now_ms())
        .bind(super::write::UNKNOWN)
        .bind(bus::now())
        .bind(run.step.id)
        .statement().await?;
    record_steps(
        tx,
        id,
        run.op.node_id,
        &run.step.target,
        Some(run.spec.name),
        &[super::write::DRAIN],
    )
    .await
}

async fn fail_undrained_write(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    def: &Definition,
    run: &mut Run,
) -> laravel::Result<()> {
    // MySQL's lock waits are individually bounded. A crashed executor cannot prove that the
    // whole statement or its rollback has stopped, so elapsed time alone cannot release its fence.
    if run.spec.action == Action::DatabaseSqlWriteDrain {
        run.state["engine"]["hold_resource"] = json!(true);
        if let Some(session) = write_session(run) {
            run.state["engine"]["write_session"] = session;
        }
    }
    fail_run(tx, id, def, run, "failed", super::write::UNKNOWN).await
}

fn write_session(run: &Run) -> Option<Value> {
    super::write::drain_session(&decode(run.step.output.as_deref()?).ok()?)
}

async fn finish(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    run: &mut Run,
    status: &str,
    code: Option<&str>,
    failed: Option<&str>,
    result: Value,
) -> laravel::Result<()> {
    run.state["engine"]["finished_ms"] = json!(bus::now_ms());
    run.state["native_failure"] = failed.map_or(
        Value::Null,
        |step| json!({"failed_step":step,"stderr_recorded":false}),
    );
    let lock = (run.state["engine"]["hold_resource"] == true).then_some(run.fence.as_str());
    // A database create, destroy or import broadcasts its status on private-orbit too, as PHP does for the endpoint.
    let fleet = fleet_broadcast(&run.op.kind);
    bus::change(tx, id, fleet,
        "status=?,finished_at=?,lock_key=?,current_step=null,failed_step=?,error_code=?,result=?,state=?",
        vec![json!(status),json!(bus::now()),json!(lock),json!(failed),json!(code),result,run.state.clone()]).await
}

async fn fail_run(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    def: &Definition,
    run: &mut Run,
    status: &str,
    code: &str,
) -> laravel::Result<()> {
    let detail = extension(def.kind).map(|extension| (extension.failure_result)(run.spec.name));
    fail_run_with(tx, id, def, run, status, code, detail).await
}

/// Fails the run; `detail` joins the Operation result next to the error code.
async fn fail_run_with(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    def: &Definition,
    run: &mut Run,
    status: &str,
    code: &str,
    detail: Option<Value>,
) -> laravel::Result<()> {
    settle_step(tx, run, None, Some(code)).await?;
    let public_step = failure_step(tx, def, run, status, code).await?;
    finish_failure(tx, id, run, status, code, public_step, detail).await
}

async fn failure_step(
    tx: &mut AnyTransaction<'_>,
    def: &Definition,
    run: &Run,
    status: &str,
    code: &str,
) -> laravel::Result<&'static str> {
    match def.project_failure {
        Some(project) => project(tx, &run.intent, status, run.spec.name, code).await,
        None => Ok(run.spec.name),
    }
}

async fn finish_failure(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    run: &mut Run,
    status: &str,
    code: &str,
    public_step: &str,
    detail: Option<Value>,
) -> laravel::Result<()> {
    if run.op.kind == super::user_create::KIND
        && run
            .previous
            .as_ref()
            .is_some_and(|proof| proof["role_oid"].is_u64())
    {
        run.state["engine"]["hold_resource"] = json!(true);
    }
    let failed = (status == "failed").then_some(public_step);
    let mut result = failed.map_or_else(|| json!([]), |_| json!({"error_code":code}));
    if let (Some(result), Some(Value::Object(detail))) = (result.as_object_mut(), detail) {
        result.extend(detail);
    }
    finish(tx, id, run, status, Some(code), failed, result).await
}

async fn finish_receipt(
    mut tx: AnyTransaction<'_>,
    id: i64,
    def: &Definition,
    run: &mut Run,
    proof: &Value,
) -> laravel::Result<()> {
    // Keep projector writes atomic with settlement, even when the projector fails midway.
    let mut projection = tx.begin().await?;
    let error = match (def.project)(&mut projection, &run.intent, proof).await {
        Ok(result) => {
            projection.commit().await?;
            finish(&mut tx, id, run, "succeeded", None, None, result).await?;
            return tx.commit().await;
        }
        Err(error) => {
            projection.rollback().await?;
            error
        }
    };

    settle_step(&mut tx, run, None, Some(PROJECTION_FAILED)).await?;
    let mut failure = tx.begin().await?;
    let (public_step, failure_error) =
        match failure_step(&mut failure, def, run, "failed", PROJECTION_FAILED).await {
            Ok(step) => {
                failure.commit().await?;
                (step, None)
            }
            Err(error) => {
                // A failed cleanup projection must leave the receipt settled too.
                failure.rollback().await?;
                (run.spec.name, Some(error))
            }
        };
    let detail = extension(def.kind).map(|extension| (extension.failure_result)(run.spec.name));
    finish_failure(
        &mut tx,
        id,
        run,
        "failed",
        PROJECTION_FAILED,
        public_step,
        detail,
    )
    .await?;
    tx.commit().await?;
    crate::engine_worker::report_projection_failure(
        id,
        run.spec.name,
        PROJECTION_FAILED,
        &error,
        failure_error.as_ref(),
    );
    Ok(())
}

async fn settle_step(
    tx: &mut AnyTransaction<'_>,
    run: &Run,
    output: Option<&Value>,
    code: Option<&str>,
) -> laravel::Result<()> {
    tx.query(
        "update operation_engine_steps set status=?,done_ms=?,output=?,error_code=?,
              resend_at_ms=null,updated_at=? where id=?",
    )
    .bind(if output.is_some() { "done" } else { "failed" })
    .bind(bus::now_ms())
    .bind(output.map(Value::to_string))
    .bind(code)
    .bind(bus::now())
    .bind(run.step.id)
    .statement()
    .await?;
    Ok(())
}

async fn begin_create_recovery(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    def: &Definition,
    run: &Run,
) -> laravel::Result<bool> {
    if !recovers(def)
        || (def.kind == super::create::worker::KIND && !run.intent["create_attempt"].is_string())
    {
        return Ok(false);
    }
    let Some(recovery) = recovery_of(def, &run.spec) else {
        return Ok(false);
    };
    tx.query(
        "update operation_engine_steps set status='skipped',resend_at_ms=null,done_ms=?,
         error_code='postgres.write_outcome_unknown',updated_at=? where id=?",
    )
    .bind(bus::now_ms())
    .bind(bus::now())
    .bind(run.step.id)
    .statement()
    .await?;
    record_steps(
        tx,
        id,
        run.op.node_id,
        &run.step.target,
        Some(run.spec.name),
        &[recovery],
    )
    .await?;
    Ok(true)
}

pub(super) async fn on_receipt(def: &Definition, node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = bus::receipt_step(&line)? else {
        return Ok(());
    };
    if line["operation"] != format!("{id}:{name}") {
        return Ok(());
    }
    {
        let _writer = bus::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        let Some(mut run) = load(&mut tx, id, def).await? else {
            return Ok(());
        };
        if run.op.node_id != node
            || run.spec.name != name
            || run.step.status != "sent"
            || run.step.first_order_expires_ms.is_none()
        {
            return Ok(());
        }
        let Some(outcome) = receipt::outcome(&line, &run) else {
            return Ok(());
        };
        if run.spec.action == Action::DatabaseSqlWriteDrain {
            let observation = super::read::output(outcome);
            if observation
                .as_ref()
                .is_some_and(|proof| proof["drained"] == true)
            {
                settle_step(&mut tx, &run, Some(&json!({"drained":true})), None).await?;
                let code = super::write::UNKNOWN;
                let failed = failure_step(&mut tx, def, &run, "failed", code).await?;
                finish_failure(&mut tx, id, &mut run, "failed", code, failed, None).await?;
                return tx.commit().await;
            }
            if let Some(session) = observation
                .as_ref()
                .and_then(|proof| super::write::drain_session(&proof["session"]))
            {
                tx.query("update operation_engine_steps set output=? where id=?")
                    .bind(session.to_string())
                    .bind(run.step.id)
                    .statement()
                    .await?;
            }
            let backoff = run.step.sends.saturating_sub(1).min(2);
            let retry = run.spec.resend_ms.saturating_mul(1 << backoff).min(30_000);
            let at = bus::now_ms()
                .saturating_add(retry)
                .min(run.ready_ms.saturating_add(run.spec.budget_ms));
            record_write_drain(&mut tx, &run, at).await?;
            tx.commit().await?;
            drop(_writer);
            return bus::schedule_deadline(id, run.spec.name, run.step.sends, at).await;
        }
        if let Some(extension) = extension(def.kind) {
            match (extension.verdict)(run.spec.name, &run.intent, run.previous.as_ref(), outcome) {
                Verdict::Proof(proof) => {
                    let record = (extension.step_record)(run.spec.name, &proof);
                    settle_step(&mut tx, &run, Some(&record), None).await?;
                    if run.final_step {
                        return finish_receipt(tx, id, def, &mut run, &proof).await;
                    }
                    tx.commit().await?;
                    drop(_writer);
                    return advance(def, id, false).await;
                }
                Verdict::Running => {
                    let at = bus::now_ms().saturating_add(extension.poll_ms);
                    tx.query(
                        "update operation_engine_steps set resend_at_ms=?,updated_at=? where id=?",
                    )
                    .bind(at)
                    .bind(bus::now())
                    .bind(run.step.id)
                    .statement()
                    .await?;
                    tx.commit().await?;
                    drop(_writer);
                    return bus::schedule_deadline(id, run.spec.name, run.step.sends, at).await;
                }
                Verdict::Failed { code, result } => {
                    fail_run_with(&mut tx, id, def, &mut run, "failed", code, Some(result)).await?;
                    return tx.commit().await;
                }
            }
        }
        let proof = match outcome {
            orbit_nats::machine::Outcome::Failed { code, .. } => {
                if run.spec.action == Action::DatabaseSqlWrite
                    && matches!(
                        code.as_str(),
                        orbit_executor_core::executor::RUN_INTERRUPTED
                            | super::write::DRAIN_UNCONFIRMED
                    )
                {
                    let at = write_drain_deadline(&run);
                    if bus::now_ms() >= at {
                        drop(tx);
                        drop(_writer);
                        return advance(def, id, true).await;
                    }
                    record_write_drain(&mut tx, &run, at).await?;
                    tx.commit().await?;
                    drop(_writer);
                    return bus::schedule_deadline(id, run.spec.name, run.step.sends, at).await;
                }
                let ambiguous = matches!(
                    code.as_str(),
                    "postgres.write_outcome_unknown" | "database.write_outcome_unknown"
                ) || code == orbit_executor_core::executor::RUN_INTERRUPTED;
                if ambiguous && begin_create_recovery(&mut tx, id, def, &run).await? {
                    tx.commit().await?;
                    drop(_writer);
                    return advance(def, id, false).await;
                }
                if (matches!(
                    def.kind,
                    super::user_create::KIND | super::create::worker::KIND | super::destroy::KIND
                ) && ambiguous)
                    || is_recovery(&run)
                {
                    run.state["engine"]["hold_resource"] = json!(true);
                }
                let code = (run.spec.failure_code)(Some(&code));
                fail_run(&mut tx, id, def, &mut run, "failed", code).await?;
                return tx.commit().await;
            }
            outcome => (run.spec.evidence)(&run.intent, run.previous.as_ref(), outcome),
        };
        let Some(proof) = proof else {
            if mutates(def.kind, run.spec.action) {
                if begin_create_recovery(&mut tx, id, def, &run).await? {
                    tx.commit().await?;
                    drop(_writer);
                    return advance(def, id, false).await;
                }
                // Retry the same journal identity when the attempt cannot establish fresh execution.
                return Ok(());
            }
            if (def.kind == super::user_create::KIND
                && run.spec.action == Action::PostgresRoleCreate)
                || (def.kind == super::create::worker::KIND
                    && run.spec.action == Action::DatabaseOwnerCreate)
            {
                run.state["engine"]["hold_resource"] = json!(true);
            }
            let code = (run.spec.failure_code)(None);
            fail_run(&mut tx, id, def, &mut run, "failed", code).await?;
            return tx.commit().await;
        };
        if proof["name_taken"] == true
            && def.kind == super::user_create::KIND
            && name == super::user_create::ROLE_ABSENCE
        {
            fail_run(
                &mut tx,
                id,
                def,
                &mut run,
                "failed",
                "database.name_conflict",
            )
            .await?;
            return tx.commit().await;
        }
        if def.kind == super::destroy::KIND
            && let Some((code, detail)) = super::destroy::worker::refusal(&proof)
        {
            fail_run_with(&mut tx, id, def, &mut run, "failed", code, Some(detail)).await?;
            return tx.commit().await;
        }
        if run.spec.action == Action::ValkeyConfigRead && proof["index_valid"] == false {
            fail_run(
                &mut tx,
                id,
                def,
                &mut run,
                "failed",
                "database.index_invalid",
            )
            .await?;
            return tx.commit().await;
        }
        if def.kind == super::server_create::KIND {
            super::server_create::pin_image(&mut tx, id, &name, &run.intent, &proof).await?;
        }
        settle_step(&mut tx, &run, Some(&proof), None).await?;
        if def.kind == super::user_create::KIND && name == super::user_create::INVENTORY {
            let suffix = super::user_create::after_inventory(&proof)?;
            record_steps(&mut tx, id, node, &run.step.target, Some(&name), &suffix).await?;
        }
        if run.final_step {
            return finish_receipt(tx, id, def, &mut run, &proof).await;
        }
        tx.commit().await?;
    }
    advance(def, id, false).await
}

#[cfg(test)]
mod tests;
