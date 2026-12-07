//! The Gateway engine for `firewall.allow` (PHP: Engine, EngineBus, FirewallEngineFlow, FirewallIntentProjection), on the
//! machine bus: NATS JetStream with the PHP Gateway's streams and consumers.
//!
//! - Admission (crate::firewall) records the bound run and its step with the Operation (`record_start`) and publishes the
//!   start event before the 202 (`publish_start`): the approved chart's durable start. The first transition sets it running.
//! - `engine:consume` (EngineConsumeCommand): the streams, then the `gateway-engine` and `gateway-receipts` push consumers.
//!   A start or deadline event advances the run: a ready step is signed and published to `ORDERS` with its deadline on
//!   `ENGINE` (a JetStream message schedule), and a step past its resend time is sent again with a new nonce. A receipt is
//!   recorded on its step as Engine::record does, then the run advances; at its end FirewallEngineFlow::finish projects the
//!   terminal Operation and rule. Its reconciler (`reconcile_runs`) restarts a stalled run from the persisted intent.
//!
//! The order, its rule input and the receipt are the executor's own types from `orbit-executor-core`:
//! [`OrderPayload`], the firewall input and
//! [`Receipt`].
//!
//! In shared-worker mode PHP subscribes to both durable consumers and runs the Node auth callout. It forwards only
//! Rust-owned firewall Operations to the private worker. Rust uses the Gateway NKey to publish to the same bus.
//! This spike implements the firewall flows' single executor step and SQLite transaction semantics.

#[path = "engine_receipt_bound.rs"]
pub(crate) mod receipt_bound;

use std::sync::LazyLock;
use std::time::Duration;

use async_nats::jetstream::{self, consumer, stream};
use futures_util::StreamExt as _;
use orbit_nats::crypto::OrderSigner;
use orbit_nats::ids::NodeId;
use orbit_nats::machine::{OrderPayload, PowerCheck, Receipt};
use orbit_nats::subjects;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::families::core_ops::{analytics_disable, host_control, schedule_enable};
use crate::families::core_ops::{route_caddy, route_target_set};
use crate::route_engine::{self, Outputs, Step, StepOutput};

use crate::activity_http::gateway_db;

/// One writer at a time: PHP's `lockForUpdate` under SQLite's single writer.
pub static WRITER: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

const STEP: &str = "ensure-0";
pub(crate) const ACTION: &str = "ufw.ensure_rule";
/// The step action of a firewall change on a Node whose backend is `nft` (crate::firewall_policy).
pub(crate) const POLICY_ACTION: &str = "firewall.policy.apply";
const BUDGET_MS: i64 = 120_000;
const RESEND_MS: i64 = 10_000;
/// ExecutorOrderSigner::StepExpiresAfterMs; the executor refuses more than MAX_EXPIRY_AHEAD_MS.
pub(crate) const EXPIRES_AFTER_MS: u64 = 8_000;
const RECEIPTS_DELIVER: &str = "orbit.gw.receipts";
const EVENTS_DELIVER: &str = "orbit.gw.events";
static STEP_LINE: LazyLock<pcre2::bytes::Regex> = LazyLock::new(|| {
    pcre2::bytes::Regex::new(r"\A(\d+):([A-Za-z0-9._-]{1,100})\z").expect("pattern")
});

pub(crate) fn fail(e: impl std::fmt::Display) -> laravel::Error {
    laravel::abort_with(500, e.to_string())
}

pub fn now_ms() -> i64 {
    laravel::time::Timestamp::now().as_millisecond()
}

pub(crate) fn now() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn now_text() -> String {
    now()
}

pub(crate) fn zulu(ms: i64) -> String {
    laravel::time::Timestamp::from_millisecond(ms).map_or_else(
        |_| String::new(),
        |t| t.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    )
}

static BUS: tokio::sync::OnceCell<(async_nats::Client, jetstream::Context)> =
    tokio::sync::OnceCell::const_new();

async fn bus() -> laravel::Result<&'static (async_nats::Client, jetstream::Context)> {
    BUS.get_or_try_init(|| async {
        let url = std::env::var("SPIKE_NATS_URL").map_err(|_| fail("engine.bus_unconfigured"))?;
        let options = match std::env::var_os("SPIKE_NATS_SEED_FILE") {
            Some(path) => {
                let seed =
                    std::fs::read_to_string(path).map_err(|_| fail("engine.bus_key_unreadable"))?;
                async_nats::ConnectOptions::with_nkey(seed.trim().to_owned())
            }
            None => async_nats::ConnectOptions::new(),
        };
        let client = options.connect(url).await.map_err(fail)?;
        let context = jetstream::new(client.clone());
        Ok::<_, laravel::Error>((client, context))
    })
    .await
}

/// Open the existing Gateway store and connect as the worker before accepting deliveries.
pub(crate) async fn check_worker_dependencies() -> laravel::Result<()> {
    gateway_db()?
        .query("select o.id from operations o join operation_engine_steps s on s.operation_id = o.id where 0")
        .select()
        .await?;
    tokio::time::timeout(Duration::from_secs(5), bus())
        .await
        .map_err(|_| fail("engine.bus_connect_timeout"))?
        .map_err(|_| fail("engine.bus_connect_failed"))?;
    Ok(())
}

/// EngineBus::setup: the streams, idempotent.
pub async fn setup() -> laravel::Result<()> {
    let (_, js) = bus().await?;
    let limits = |name: &str, subjects: &[&str]| stream::Config {
        name: name.to_owned(),
        subjects: subjects.iter().map(|s| (*s).to_owned()).collect(),
        storage: stream::StorageType::File,
        num_replicas: 1,
        duplicate_window: Duration::from_secs(120),
        max_bytes: 256 * 1024 * 1024,
        ..Default::default()
    };
    let hour = Duration::from_secs(3600);
    let configs = [
        stream::Config {
            retention: stream::RetentionPolicy::WorkQueue,
            max_age: hour,
            ..limits(subjects::ORDERS, &[subjects::ORDERS_FILTER])
        },
        stream::Config {
            retention: stream::RetentionPolicy::WorkQueue,
            max_age: hour,
            ..limits(subjects::RECEIPTS, &[subjects::RECEIPTS_FILTER])
        },
        stream::Config {
            max_age: Duration::from_secs(86_400),
            allow_message_schedules: true,
            ..limits(subjects::ENGINE, &[subjects::ENGINE_FILTER])
        },
        stream::Config {
            max_age: hour,
            max_messages_per_subject: 1,
            max_message_size: 1024 * 1024,
            discard: stream::DiscardPolicy::Old,
            allow_direct: true,
            allow_rollup: true,
            ..limits("KV_CONTENT", &["$KV.CONTENT.>"])
        },
        stream::Config {
            max_age: Duration::from_secs(300),
            max_messages_per_subject: 1,
            discard: stream::DiscardPolicy::Old,
            allow_direct: true,
            ..limits("KV_NODES", &["$KV.NODES.>"])
        },
    ];
    for config in configs {
        js.get_or_create_stream(config).await.map_err(fail)?;
    }
    Ok(())
}

/// EngineBus::ensureNode: the Node's durable order consumer.
pub(crate) async fn ensure_node(node: i64) -> laravel::Result<()> {
    let (_, js) = bus().await?;
    let orders = js.get_stream(subjects::ORDERS).await.map_err(fail)?;
    let node = node_id(node)?;
    orders
        .get_or_create_consumer(
            &subjects::node_consumer(&node),
            consumer::pull::Config {
                durable_name: Some(subjects::node_consumer(&node)),
                filter_subject: subjects::node_orders(&node),
                ack_policy: consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(5),
                max_deliver: -1,
                deliver_policy: consumer::DeliverPolicy::All,
                ..Default::default()
            },
        )
        .await
        .map_err(fail)?;
    Ok(())
}

/// Qualify a fresh executor report with an order consumer that is pulling or already handling work.
pub(crate) async fn node_consumer_live(id: i64) -> bool {
    tokio::time::timeout(Duration::from_secs(6), async {
        ensure_node(id).await?;
        let (_, js) = bus().await?;
        let name = subjects::node_consumer(&node_id(id)?);
        let mut consumer: jetstream::consumer::PullConsumer = js
            .get_consumer_from_stream(&name, subjects::ORDERS)
            .await
            .map_err(fail)?;
        loop {
            let info = consumer.info().await.map_err(fail)?;
            if info.num_waiting > 0 || info.num_ack_pending > 0 {
                return Ok::<(), laravel::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .is_ok_and(|ready| ready.is_ok())
}

pub(crate) async fn publish(
    subject: String,
    headers: async_nats::HeaderMap,
    body: Vec<u8>,
) -> laravel::Result<()> {
    let (_, js) = bus().await?;
    js.publish_with_headers(subject, headers, body.into())
        .await
        .map_err(fail)?
        .await
        .map_err(fail)?;
    Ok(())
}

pub(crate) fn headers(pairs: &[(&'static str, String)]) -> async_nats::HeaderMap {
    let mut map = async_nats::HeaderMap::new();
    for (name, value) in pairs {
        map.insert(*name, value.as_str());
    }
    map
}

/// EngineBus::scheduleDeadline: delivered to `orbit.engine.deadline` at the second after `at_ms`.
pub(crate) async fn schedule_deadline(
    operation: i64,
    step: &str,
    sends: i64,
    at_ms: i64,
) -> laravel::Result<()> {
    let at = laravel::time::Timestamp::from_second((at_ms + 999).div_euclid(1000))
        .map_err(fail)?
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    publish(
        subjects::engine_schedule(
            &operation.to_string().parse().map_err(fail)?,
            step,
            u32::try_from(sends).map_err(fail)?,
        ),
        headers(&[
            ("Nats-Schedule", format!("@at {at}")),
            ("Nats-Schedule-Target", subjects::ENGINE_DEADLINE.to_owned()),
        ]),
        json!({"operation": operation, "step": step})
            .to_string()
            .into_bytes(),
    )
    .await
}

/// The Node's last report in KV `NODES`, or none.
pub(crate) async fn node_report(node: i64) -> laravel::Result<Value> {
    crate::worker_rpc::BusRequest::NodeReport { node }
        .execute()
        .await
}

pub(crate) async fn read_node_report(node: i64) -> laravel::Result<Value> {
    let (client, _) = bus().await?;
    let reply = client
        .request(
            format!(
                "$JS.API.DIRECT.GET.KV_{}.{}",
                subjects::NODES,
                subjects::capabilities_subject(&node_id(node)?)
            ),
            "".into(),
        )
        .await
        .map_err(fail)?;
    if reply
        .status
        .is_some_and(|s| s != async_nats::StatusCode::OK)
    {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice::<Value>(&reply.payload).unwrap_or(Value::Null))
}

/// ExecutorOrderSigner's key: ORBIT_EXECUTOR_SIGNING_KEY, a base64 libsodium Ed25519 secret key (seed and public key).
fn signing_key() -> laravel::Result<ed25519_dalek::SigningKey> {
    use base64::Engine as _;
    let text = std::env::var("ORBIT_EXECUTOR_SIGNING_KEY")
        .map_err(|_| fail("executor.signing_key_missing"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(fail)?;
    let (seed, public) = bytes
        .split_at_checked(32)
        .filter(|(_, p)| p.len() == 32)
        .ok_or_else(|| fail("executor.signing_key_invalid"))?;
    let key = ed25519_dalek::SigningKey::from_bytes(seed.try_into().map_err(fail)?);
    if key.verifying_key().as_bytes() != public {
        return Err(fail("executor.signing_key_invalid"));
    }
    Ok(key)
}

pub(crate) fn check_signer(expected: &str) -> laravel::Result<()> {
    let key = signing_key()?;
    if hex::encode(Sha256::digest(key.verifying_key().as_bytes())) != expected {
        return Err(fail("engine.signer_mismatch"));
    }
    Ok(())
}

pub(crate) fn seal_recipient() -> laravel::Result<String> {
    use base64::Engine as _;
    let key = signing_key()?;
    let x25519 = key.verifying_key().to_montgomery();
    Ok(base64::engine::general_purpose::STANDARD.encode(x25519.as_bytes()))
}

pub(crate) fn node_id(node: i64) -> laravel::Result<NodeId> {
    node.to_string().parse().map_err(fail)
}

#[derive(laravel::db::FromRow)]
pub(crate) struct OpRow {
    pub(crate) id: i64,
    pub(crate) kind: String,
    pub(crate) input: String,
    pub(crate) state: Option<String>,
    pub(crate) status: String,
    pub(crate) current_step: Option<String>,
    pub(crate) cancel_requested_at: Option<String>,
    pub(crate) lock_key: Option<String>,
}

#[derive(laravel::db::FromRow, Clone)]
pub(crate) struct StepRow {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) node_id: i64,
    pub(crate) action: String,
    pub(crate) target: String,
    pub(crate) after: String,
    pub(crate) status: String,
    pub(crate) sends: i64,
    pub(crate) budget_ms: i64,
    pub(crate) resend_ms: i64,
    pub(crate) first_sent_ms: Option<i64>,
    pub(crate) resend_at_ms: Option<i64>,
    pub(crate) done_ms: Option<i64>,
    pub(crate) output: Option<String>,
    pub(crate) error_code: Option<String>,
    pub(crate) first_order_expires_ms: Option<i64>,
    pub(crate) optional: i64,
    pub(crate) on_failure: i64,
    pub(crate) success: Option<String>,
}

pub(crate) const TERMINAL: &[&str] = &["succeeded", "failed", "cancelled", "interrupted"];

const LOAD_OPERATION: &str = "select id, kind, input, state, status, current_step, cancel_requested_at, lock_key from operations where id = ?";

pub(crate) async fn operation(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<Option<OpRow>> {
    tx.query(LOAD_OPERATION)
        .bind(id)
        .select_one_as::<OpRow>()
        .await
}

pub(crate) async fn steps(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<Vec<StepRow>> {
    tx.query("select id, name, node_id, action, target, after, status, sends, budget_ms, resend_ms, first_sent_ms, resend_at_ms, done_ms, output,
              error_code, first_order_expires_ms, optional, on_failure, success from operation_engine_steps where operation_id = ? order by id")
        .bind(id)
        .select_as::<StepRow>()
        .await
}

pub(crate) fn state_of(row: &OpRow) -> Value {
    row.state
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Engine::owns: the run this engine bound.
fn owns(row: &OpRow) -> bool {
    let state = state_of(row);
    (matches!(
        row.kind.as_str(),
        "firewall.allow" | "firewall.deny" | "firewall.remove" | "firewall.migrate"
    ) || route_engine::for_kind(&row.kind)
        || host_control(&row.kind))
        && state["engine"]["owner"] == "rust"
        && state["swamp_run_id"] == format!("engine-{}", row.id)
}

/// OperationStore::change: the fields, and the next sequence.
pub(crate) async fn change(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    fleet: bool,
    sets: &str,
    binds: Vec<Value>,
) -> laravel::Result<()> {
    let sql = format!(
        "update operations set {sets}, sequence = sequence + 1, updated_at = ? where id = ?"
    );
    let mut query = tx.query(laravel::db::sqlx::AssertSqlSafe(sql));
    for value in binds {
        query = match value {
            Value::Null => query.bind(None::<String>),
            Value::Number(n) => query.bind(n.as_i64()),
            Value::String(s) => query.bind(s),
            other => query.bind(other.to_string()),
        };
    }
    query.bind(now()).bind(id).statement().await?;
    crate::firewall_notices::operation(tx, id, false, fleet).await
}

/// A probe's fault point: SPIKE_FAULT lists the points this process fails at (crash tests only).
pub fn fault(point: &str) -> bool {
    std::env::var("SPIKE_FAULT").is_ok_and(|v| v.split(',').any(|p| p == point))
}

/// Aborts the process, with no unwinding and no cleanup, at a listed fault point.
pub fn crash(point: &str) {
    if fault(point) {
        eprintln!("fault: abort at {point}");
        std::process::abort();
    }
}

/// Engine::start inside the admission transaction (chart step "Record step, start event"): the bound run and its one step
/// commit with the Operation, so the persisted intent alone can start the run again.
pub async fn record_start(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    node: i64,
) -> laravel::Result<()> {
    record_start_with(tx, id, node, &[(STEP, ACTION)], None).await
}

/// A firewall run of named steps, each after the one before it. `inputs` names each step's order input
/// (`state.firewall_steps`), which every send of that step signs again unchanged: a policy is computed once, in the
/// admitting transaction, from committed state.
pub async fn record_start_with(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    node: i64,
    steps: &[(&str, &str)],
    inputs: Option<Value>,
) -> laravel::Result<()> {
    let at = now();
    let mut after: Vec<&str> = Vec::new();
    for (name, action) in steps {
        tx.query("insert into operation_engine_steps (operation_id, name, node_id, action, target, after, status, sends, budget_ms, resend_ms,
                  on_failure, optional, created_at, updated_at) values (?, ?, ?, ?, ?, ?, 'pending', 0, ?, ?, 0, 0, ?, ?)")
            .bind(id).bind((*name).to_owned()).bind(node).bind((*action).to_owned()).bind(node.to_string()).bind(json!(after).to_string())
            .bind(BUDGET_MS).bind(RESEND_MS).bind(at.clone()).bind(at.clone())
            .statement()
            .await?;
        after = vec![*name];
    }
    let mut state = json!({"swamp_run_id": format!("engine-{id}"), "engine": {"owner": "rust", "admitted_ms": now_ms(), "finished_ms": null}});
    if let Some(inputs) = inputs {
        state["firewall_steps"] = inputs;
    }
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// EngineBus::publishStart: the start event, `Nats-Msg-Id: start-<id>`, so a republish within the stream's 120 s duplicate
/// window is stored once; after it, a second event finds the run started and changes nothing.
pub async fn publish_start(id: i64) -> laravel::Result<()> {
    if fault("start-publish-lost") {
        return Err(fail("fault: start event not published"));
    }
    crate::worker_rpc::BusRequest::Start { operation: id }
        .execute()
        .await?;
    if fault("start-ack-lost") {
        // Published and stored, but the caller cannot know it.
        return Err(fail("fault: start event acknowledgment lost"));
    }
    Ok(())
}

/// The first write of a transaction: the Operation's row, as PHP's `lockForUpdate`. SQLite has one writer, so taking it before
/// any read serializes this transaction against every other process's writes and gives its reads a current snapshot.
pub(crate) async fn claim(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<()> {
    tx.query("update operations set id = id where id = ?")
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// Engine::progress: the steps in a Swamp run's progress shape, keyed by name.
pub(crate) fn progress(id: i64, steps: &[StepRow]) -> Value {
    let mut rows = serde_json::Map::new();
    let mut active = serde_json::Map::new();
    for step in steps {
        let Some(first) = step.first_sent_ms else {
            continue;
        };
        let status = match step.status.as_str() {
            "done" => "succeeded",
            "failed" => "failed",
            _ => "running",
        };
        let finished = if status == "running" {
            Value::Null
        } else {
            step.done_ms.map_or(Value::Null, |ms| json!(zulu(ms)))
        };
        rows.insert(step.name.clone(), json!({"name": step.name, "job": "engine", "status": status, "started_at": zulu(first), "finished_at": finished}));
        if status == "running" {
            active.insert(
                step.name.clone(),
                json!({"step": step.name, "started_at": zulu(first)}),
            );
        }
    }
    json!({"run": format!("engine-{id}"), "seq": steps.iter().map(|s| s.sends).sum::<i64>(), "active": active, "steps": rows})
}

pub(crate) async fn step_update(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    sets: &str,
    binds: Vec<Value>,
) -> laravel::Result<()> {
    let sql = format!("update operation_engine_steps set {sets}, updated_at = ? where id = ?");
    let mut query = tx.query(laravel::db::sqlx::AssertSqlSafe(sql));
    for value in binds {
        query = match value {
            Value::Null => query.bind(None::<String>),
            Value::Number(n) => query.bind(n.as_i64()),
            Value::String(s) => query.bind(s),
            other => query.bind(other.to_string()),
        };
    }
    query.bind(now()).bind(id).statement().await?;
    Ok(())
}

impl StepRow {
    pub(crate) fn spec(&self) -> laravel::Result<Step> {
        Ok(Step {
            name: self.name.clone(),
            node_id: self.node_id,
            action: self.action.clone(),
            target: self.target.clone(),
            after: serde_json::from_str(&self.after).map_err(fail)?,
            budget_ms: self.budget_ms,
            resend_ms: self.resend_ms,
        })
    }
}

struct Dispatch {
    step: StepRow,
    route_input: Option<laravel::Result<Value>>,
}

/// Merges fields into an Operation's state in the admitting transaction.
pub(crate) async fn merge_state(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    fields: Value,
) -> laravel::Result<()> {
    let current: Option<String> = tx
        .query("select state from operations where id = ?")
        .bind(id)
        .scalar::<String>()
        .await?;
    let mut state = current
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if let (Some(state), Value::Object(fields)) = (state.as_object_mut(), fields) {
        state.extend(fields);
    }
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// The outputs of an Operation's finished steps, by step name.
pub(crate) async fn outputs_of(id: i64) -> laravel::Result<Outputs> {
    let mut tx = gateway_db()?.begin().await?;
    let all = steps(&mut tx, id).await?;
    tx.commit().await?;
    Ok(completed_outputs(&all))
}

pub(crate) fn completed_outputs(steps: &[StepRow]) -> Outputs {
    steps
        .iter()
        .filter(|step| step.status == "done")
        .map(|step| {
            (
                step.name.clone(),
                StepOutput {
                    output: step.output.clone(),
                    done_ms: step.done_ms,
                },
            )
        })
        .collect()
}

async fn reserve_ready_steps(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    deadline: bool,
    now: i64,
) -> laravel::Result<Vec<Dispatch>> {
    let mut previous = steps(tx, row.id).await?;
    let input = route_engine::for_kind(&row.kind)
        .then(|| serde_json::from_str::<Value>(&row.input))
        .transpose()
        .map_err(fail)?;
    let plan = input
        .as_ref()
        .and_then(|input| route_engine::plan(&row.kind, input));
    let mut outputs = plan
        .map(|_| completed_outputs(&previous))
        .unwrap_or_default();
    let mut sends = Vec::new();
    // A firewall migration's soak: a step that waits this long after the step before it finished.
    let delays = state_of(row)["firewall_delays"].clone();
    for index in 0..previous.len() {
        let step = &previous[index];
        let spec = step.spec()?;
        let mut ready = step.status == "pending"
            && spec.after.iter().all(|dependency| {
                previous
                    .iter()
                    .any(|row| row.name == *dependency && row.status == "done")
            });
        if ready && let Some(delay) = delays.get(&step.name).and_then(Value::as_i64) {
            let after = spec
                .after
                .iter()
                .filter_map(|dependency| {
                    previous
                        .iter()
                        .find(|row| row.name == *dependency)
                        .and_then(|row| row.done_ms)
                })
                .max()
                .unwrap_or(now);
            let due = after.saturating_add(delay);
            if now < due {
                schedule_deadline(row.id, &step.name, step.sends, due).await?;
                ready = false;
            }
        }
        let overdue =
            deadline && step.status == "sent" && now >= step.resend_at_ms.unwrap_or(i64::MAX);
        if (!ready && !overdue)
            || (row.kind == analytics_disable::KIND
                && row.cancel_requested_at.is_some()
                && !overdue)
        {
            continue;
        }
        if host_control(&row.kind)
            && ((row.cancel_requested_at.is_some() && step.first_order_expires_ms.is_none())
                || !receipt_bound::within_replay_window(
                    step.first_order_expires_ms,
                    now + EXPIRES_AFTER_MS as i64,
                ))
        {
            continue;
        }
        if row.kind == analytics_disable::KIND
            && ready
            && analytics_disable::mutating(step)
            && let Some(plan) = plan
            && !analytics_disable::current(tx, row, plan).await?
        {
            step_update(
                tx,
                step.id,
                "status='failed', done_ms=?, error_code='analytics.tracking_changed'",
                vec![json!(now)],
            )
            .await?;
            return Ok(Vec::new());
        }
        let route_input = if let Some(plan) = plan.filter(|_| step.node_id > 0) {
            match route_engine::host_input(&row.kind, plan, &spec, &outputs) {
                Ok(None) => {
                    // Like PHP EngineSkip, settle the step before reserving an order. The graph is
                    // bound in dependency order, so its dependents can proceed in this pass.
                    step_update(
                        tx,
                        step.id,
                        "status = 'done', done_ms = ?, output = 'not needed'",
                        vec![json!(now)],
                    )
                    .await?;
                    outputs.insert(
                        step.name.clone(),
                        StepOutput {
                            output: Some("not needed".into()),
                            done_ms: Some(now),
                        },
                    );
                    previous[index].status = "done".into();
                    continue;
                }
                Ok(Some(input)) => Some(Ok(input)),
                Err(error) => Some(Err(error)),
            }
        } else {
            None
        };
        let first = step.first_sent_ms.unwrap_or(now);
        let resend_at = now + step.resend_ms;
        // Compare and set on the state this transaction read: a concurrent advance that moved the step first wins.
        let moved = tx
            .query("update operation_engine_steps set status = 'sent', sends = sends + 1, first_sent_ms = ?, resend_at_ms = ?, updated_at = ?
                    where id = ? and status = ? and sends = ?")
            .bind(first).bind(resend_at).bind(now_text()).bind(step.id).bind(&step.status).bind(step.sends)
            .statement().await?.rows_affected();
        if moved == 1 {
            sends.push(Dispatch {
                step: StepRow {
                    status: "sent".into(),
                    sends: step.sends + 1,
                    first_sent_ms: Some(first),
                    resend_at_ms: Some(resend_at),
                    ..step.clone()
                },
                route_input,
            });
        }
    }
    Ok(sends)
}

async fn rust_kind(id: i64, allow_php: bool) -> laravel::Result<Option<String>> {
    let row = gateway_db()?
        .query(LOAD_OPERATION)
        .bind(id)
        .select_one_as::<OpRow>()
        .await?;
    let Some(row) = row else { return Ok(None) };
    let state = state_of(&row);
    if state["engine"]["owner"] != "rust" {
        return if allow_php {
            Ok(None)
        } else {
            Err(fail("engine.owner_mismatch"))
        };
    }
    if row.kind == "instance.register" && state["engine"]["receipt_plan"]["native_run"].is_string()
    {
        return Ok(Some("process.install_instance_definitions".into()));
    }
    if crate::families::core_ops::container_schedule_power_plan(&row.kind, &row.input, &state) {
        return Ok(Some("schedule.container".into()));
    }
    if crate::families::core_ops::container_schedule_rearm_plan(&row.kind, &state) {
        return Ok(Some("schedule.container".into()));
    }
    if crate::families::core_ops::container_schedule_plan(&row.kind, &row.input, &state) {
        return Ok(Some("schedule.container".into()));
    }
    Ok(Some(row.kind))
}

pub async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    if let Some(kind) = rust_kind(id, false).await? {
        crate::families::advance(&kind, id, deadline).await?;
    }
    Ok(())
}

pub(crate) fn receipt_step(line: &Value) -> laravel::Result<Option<(i64, String)>> {
    let Some(operation_step) = line["operation"].as_str() else {
        return Ok(None);
    };
    let Some(captures) = STEP_LINE
        .captures(operation_step.as_bytes())
        .map_err(fail)?
    else {
        return Ok(None);
    };
    let id = std::str::from_utf8(&captures[1])
        .map_err(fail)?
        .parse()
        .map_err(fail)?;
    let name = std::str::from_utf8(&captures[2]).map_err(fail)?.to_owned();
    Ok(Some((id, name)))
}

pub async fn on_receipt(node: i64, line: Value, message_id: Option<String>) -> laravel::Result<()> {
    let step = receipt_step(&line)?;
    let id = step.as_ref().map(|(id, _)| *id).or_else(|| {
        let identity = line["operation"].as_str()?;
        let id = identity.parse::<i64>().ok().filter(|id| *id > 0)?;
        (identity == id.to_string()).then_some(id)
    });
    let Some(id) = id else { return Ok(()) };
    if let Some(kind) = rust_kind(id, step.is_none()).await? {
        if step.is_none() && kind != "instance.wake" {
            return Ok(());
        }
        let delivery = if matches!(
            kind.as_str(),
            "instance.fleet" | "instance.sleep" | "instance.wake"
        ) {
            json!({"line": line, "message_id": message_id})
        } else {
            line
        };
        crate::families::on_receipt(&kind, node, delivery).await?;
    }
    Ok(())
}

/// Engine::advance: persist ready steps together before performing any external work.
pub(crate) async fn advance_core(id: i64, deadline: bool) -> laravel::Result<()> {
    let mut sends = Vec::new();
    let end;
    {
        let _writer = WRITER.lock().await;
        let db = gateway_db()?;
        let mut tx = db.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        if !owns(&row) {
            return Err(fail("engine.owner_mismatch"));
        }
        if TERMINAL.contains(&row.status.as_str())
            || (row.kind == route_target_set::KIND && row.status == "waiting")
        {
            return Ok(());
        }
        let mut state = state_of(&row);
        if !state["engine"]["finished_ms"].is_null() {
            tx.commit().await?;
            drop(_writer);
            return finish(id).await;
        }
        let now = now_ms();
        if row.status == "queued" {
            // The durable plan and run ID already exist. Record when the worker actually begins,
            // takes responsibility for dispatch, and starts the bound engine plan, as PHP does.
            change(
                &mut tx,
                id,
                true,
                "status = 'running', started_at = ?",
                vec![json!(now_text())],
            )
            .await?;
            change(
                &mut tx,
                id,
                false,
                "dispatched_at = ?",
                vec![json!(now_text())],
            )
            .await?;
            state["engine"]["started_ms"] = json!(now);
            change(&mut tx, id, false, "state = ?", vec![state.clone()]).await?;
        }
        for step in steps(&mut tx, id).await? {
            if !host_control(&row.kind)
                && !(row.kind == analytics_disable::KIND && analytics_disable::mutating(&step))
                && step.status == "sent"
                && step
                    .first_sent_ms
                    .is_some_and(|first| now - first > step.budget_ms)
            {
                step_update(
                    &mut tx,
                    step.id,
                    "status = 'failed', done_ms = ?, error_code = 'engine.step_budget_exceeded'",
                    vec![json!(now)],
                )
                .await?;
            }
        }
        let failed = steps(&mut tx, id)
            .await?
            .iter()
            .any(|s| s.status == "failed");
        let withdraw_in_flight = row.kind == analytics_disable::KIND
            && !analytics_disable::steps_safe_to_end(&steps(&mut tx, id).await?);
        if !failed
            && (row.cancel_requested_at.is_none() || host_control(&row.kind) || withdraw_in_flight)
        {
            sends = reserve_ready_steps(&mut tx, &row, deadline, now).await?;
        }
        let all = steps(&mut tx, id).await?;
        end = if all.iter().any(|s| s.status == "failed") {
            Some("failed")
        } else if all.iter().all(|s| s.status == "done") {
            Some("succeeded")
        } else if row.cancel_requested_at.is_some()
            && !withdraw_in_flight
            && !(host_control(&row.kind)
                && all
                    .iter()
                    .any(|s| s.status == "sent" && s.first_order_expires_ms.is_some()))
        {
            Some("cancelled")
        } else {
            None
        };
        if end.is_some() {
            state["engine"]["finished_ms"] = json!(now);
            sends.clear();
        }
        state["native_progress"] = progress(id, &all);
        let current = if end.is_some() {
            Value::Null
        } else {
            sends.last().map_or_else(
                || json!(row.current_step),
                |dispatch| json!(dispatch.step.name),
            )
        };
        change(
            &mut tx,
            id,
            false,
            "state = ?, current_step = ?",
            vec![state, current],
        )
        .await?;
        tx.commit().await?;
    }
    if !sends.is_empty() {
        crash("crash-after-send-commit");
    }
    if !sends.is_empty() && send(id, sends).await? {
        return Box::pin(advance(id, false)).await;
    }
    if end.is_some() {
        return finish(id).await;
    }
    Ok(())
}

/// Engine::send: the deadline first, then the signed order. An order that cannot be made fails its step; a publish that
/// fails returns it to pending and fails the event, which comes back.
async fn send(id: i64, sends: Vec<Dispatch>) -> laravel::Result<bool> {
    let (input, outputs, kind, fence, firewall_steps) = {
        let mut tx = gateway_db()?.begin().await?;
        let row = operation(&mut tx, id)
            .await?
            .ok_or_else(|| fail("engine.operation_missing"))?;
        let firewall_steps = state_of(&row)["firewall_steps"].clone();
        let outputs = if route_engine::for_kind(&row.kind) {
            completed_outputs(&steps(&mut tx, id).await?)
        } else {
            Default::default()
        };
        tx.commit().await?;
        (
            serde_json::from_str::<Value>(&row.input).map_err(fail)?,
            outputs,
            row.kind,
            row.lock_key,
            firewall_steps,
        )
    };
    let mut invalid = false;
    for Dispatch { step, route_input } in sends {
        let step = &step;
        if host_control(&kind) {
            let order = match kind.as_str() {
                schedule_enable::KIND
                    if schedule_enable::future_at(&input, now_ms() + EXPIRES_AFTER_MS as i64) =>
                {
                    schedule_enable::order_input(&step.spec()?, &input)
                }
                schedule_enable::KIND => Err(fail("schedule.calendar_elapsed")),
                // Process controls run as receipt plans (process_lifecycle); no other kind is a host control.
                _ => Err(fail("engine.plan_step_invalid")),
            };
            invalid |= match order {
                Ok(order) => {
                    receipt_bound::publish_step(
                        id,
                        step,
                        order,
                        fence
                            .as_deref()
                            .ok_or_else(|| fail("engine.fence_missing"))?,
                    )
                    .await?
                }
                Err(_) if step.first_order_expires_ms.is_none() => {
                    receipt_bound::fail_unpublished(step).await?
                }
                Err(_) => {
                    schedule_deadline(
                        id,
                        &step.name,
                        step.sends,
                        step.resend_at_ms.unwrap_or_default(),
                    )
                    .await?;
                    false
                }
            };
            continue;
        }
        if let Some(plan) = route_engine::plan(&kind, &input).filter(|_| step.node_id == 0) {
            let spec = step.spec()?;
            if kind == "route.update" && step.action == "route.cutover" {
                route_cutover(id, step, &plan["route_update"]).await?;
                invalid = true;
                continue;
            }
            if kind == "route.destroy"
                && let Some(at) = crate::route_destroy::wait_until(&spec, &outputs)?
                && now_ms() < at
            {
                gateway_db()?.query("update operation_engine_steps set resend_at_ms = ? where id = ? and sends = ? and status = 'sent'")
                    .bind(at).bind(step.id).bind(step.sends).statement().await?;
                schedule_deadline(id, &step.name, step.sends, at).await?;
                continue;
            }
            schedule_deadline(
                id,
                &step.name,
                step.sends,
                step.resend_at_ms.unwrap_or_default(),
            )
            .await?;
            let output = route_engine::local_step(&kind, plan, &spec, &outputs).await;
            settle_route_step(step, output).await?;
            invalid = true;
            continue;
        }
        let order = if let Some(route_input) = route_input {
            match route_input {
                Ok(mut input) => {
                    put_content(step.node_id, &mut input).await?;
                    sign(id, step, input).await
                }
                Err(error) => Err(error),
            }
        } else if let Some(order) = firewall_steps
            .get(&step.name)
            .filter(|order| order.is_object())
        {
            match crate::firewall_migrate::order_input(id, step, order, &outputs_of(id).await?)
                .await?
            {
                Ok(order) => sign(id, step, order).await,
                Err(code) => {
                    tracing::warn!(operation = id, step = %step.name, code, "firewall step refused before its order");
                    let _writer = WRITER.lock().await;
                    gateway_db()?.query("update operation_engine_steps set status = 'failed', done_ms = ?, error_code = ? where id = ? and status = 'sent'")
                        .bind(now_ms()).bind(code).bind(step.id).statement().await?;
                    invalid = true;
                    continue;
                }
            }
        } else {
            match rule_input(&input) {
                Ok(rule) => sign(id, step, rule).await,
                Err(error) => Err(error),
            }
        };
        let (wire, nonce, expires) = match order {
            Ok(order) => order,
            Err(e) => {
                tracing::error!(operation = id, error = %e, "order not made");
                let _writer = WRITER.lock().await;
                gateway_db()?.query("update operation_engine_steps set status = 'failed', done_ms = ?, error_code = 'engine.order_invalid' where id = ? and status = 'sent'")
                    .bind(now_ms()).bind(step.id).statement().await?;
                invalid = true;
                continue;
            }
        };
        let published = async {
            schedule_deadline(
                id,
                &step.name,
                step.sends,
                step.resend_at_ms.unwrap_or_default(),
            )
            .await?;
            ensure_node(step.node_id).await?;
            publish(
                subjects::node_orders(&node_id(step.node_id)?),
                headers(&[("Nats-Msg-Id", nonce.clone())]),
                wire.into_bytes(),
            )
            .await
        }
        .await;
        match published {
            Ok(()) => {
                tracing::info!(operation = id, step = %step.name, nonce, expires_ms = expires, sends = step.sends, "order published")
            }
            Err(e) => {
                let _writer = WRITER.lock().await;
                gateway_db()?.query("update operation_engine_steps set status = 'pending' where id = ? and status = 'sent'").bind(step.id).statement().await?;
                return Err(fail(format!("engine.publish_failed: {} ({e})", step.name)));
            }
        }
    }
    Ok(invalid)
}

async fn route_cutover(id: i64, step: &StepRow, intent: &Value) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    claim(&mut tx, id).await?;
    let Some(row) = operation(&mut tx, id).await? else {
        return Ok(());
    };
    let current = steps(&mut tx, id)
        .await?
        .into_iter()
        .any(|row| row.id == step.id && row.sends == step.sends && row.status == "sent");
    if !owns(&row) || TERMINAL.contains(&row.status.as_str()) || !current {
        return Ok(());
    }
    if row.cancel_requested_at.is_some() {
        step_update(
            &mut tx,
            step.id,
            "status = 'failed', done_ms = ?, error_code = 'operation.cancelled'",
            vec![json!(now_ms())],
        )
        .await?;
    } else {
        let output = crate::route_update::cutover(&mut tx, intent).await?;
        step_update(
            &mut tx,
            step.id,
            "status = 'done', done_ms = ?, output = ?",
            vec![json!(now_ms()), json!(output)],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn settle_route_step(
    step: &StepRow,
    result: laravel::Result<Option<String>>,
) -> laravel::Result<()> {
    let (status, output, error) = match result {
        Ok(output) => ("done", output, None),
        Err(error) => {
            tracing::warn!(step = %step.name, %error, "Route Gateway step refused");
            let code = if step.action == "analytics.verify_preimages" {
                "owned_revision_conflict"
            } else if error
                .chain()
                .any(|cause| cause.is::<analytics_disable::ResolverUnavailable>())
            {
                analytics_disable::RESOLVER_UNAVAILABLE
            } else {
                "route.gateway_step_failed"
            };
            ("failed", None, Some(code))
        }
    };
    let _writer = WRITER.lock().await;
    gateway_db()?
        .query(
            "update operation_engine_steps set status = ?, output = ?, error_code = ?,
                        done_ms = ?, updated_at = ? where id = ? and sends = ? and status = 'sent'",
        )
        .bind(status)
        .bind(output)
        .bind(error)
        .bind(now_ms())
        .bind(now())
        .bind(step.id)
        .bind(step.sends)
        .statement()
        .await?;
    Ok(())
}

pub(crate) async fn put_content(node: i64, input: &mut Value) -> laravel::Result<()> {
    use base64::Engine as _;
    let mut pending = vec![input];
    while let Some(value) = pending.pop() {
        let bytes = if let Some(content) = value["blob"]["content"].as_str() {
            Some(content.as_bytes().to_vec())
        } else if let Some(content) = value["blob"]["base64"].as_str() {
            Some(
                base64::engine::general_purpose::STANDARD
                    .decode(content)
                    .map_err(fail)?,
            )
        } else {
            None
        };
        if let Some(bytes) = bytes {
            let digest = hex::encode(Sha256::digest(&bytes));
            publish(
                format!(
                    "$KV.{}.{}",
                    subjects::CONTENT,
                    subjects::node_content_key(&node_id(node)?, &digest)
                ),
                Default::default(),
                bytes,
            )
            .await?;
            value["blob"] = json!({"sha256":digest});
        } else {
            match value {
                Value::Object(object) => pending.extend(object.values_mut()),
                Value::Array(list) => pending.extend(list.iter_mut()),
                _ => {}
            }
        }
    }
    Ok(())
}

/// FirewallEngineFlow::input: the typed rule the executor's firewall family reads.
pub(super) fn rule_input(input: &Value) -> laravel::Result<Value> {
    let rule = &input["firewall"]["rule"];
    let mut fields = serde_json::Map::new();
    for field in ["action", "port", "protocol", "source", "comment"] {
        let value = rule[field]
            .as_str()
            .ok_or_else(|| fail("firewall intent incomplete"))?;
        fields.insert(field.into(), json!(value));
    }
    let ensure = input["firewall"]["ensure"]
        .as_str()
        .ok_or_else(|| fail("firewall intent incomplete"))?;
    fields.insert("ensure".into(), json!(ensure));
    let retain = &rule["retain"];
    let retain = if retain.is_object() {
        let tcp = retain["tcp"].as_bool().unwrap_or(false);
        let udp = retain["udp"].as_bool().unwrap_or(false);
        // The executor's existing order can target just the unowned protocol.
        match (rule["protocol"].as_str(), tcp, udp) {
            (Some("any"), true, false) => {
                fields.insert("protocol".into(), json!("udp"));
                false
            }
            (Some("any"), false, true) => {
                fields.insert("protocol".into(), json!("tcp"));
                false
            }
            (Some("tcp"), _, _) => tcp,
            (Some("udp"), _, _) => udp,
            _ => tcp && udp,
        }
    } else {
        retain.as_bool().unwrap_or(false)
    };
    fields.insert("retain".into(), json!(retain));
    Ok(Value::Object(fields))
}

fn required_input_feature(action: &str, input: &Value) -> Option<&'static str> {
    match action {
        "http.probe" if input["status"].is_string() => Some("http.probe.status_mode"),
        "apt.apply" if input["desired"]["archive"].is_object() => Some("apt.apply_local_archive"),
        "ufw.ensure_rule" if input["port"] == "any" && input["protocol"] == "any" => {
            Some("ufw.ensure_rule_interface_ipv4_any")
        }
        _ => None,
    }
}

fn reports_input_feature(report: &Value, action: &str, feature: &str) -> bool {
    [("actions", action), ("features", feature)]
        .into_iter()
        .all(|(key, name)| {
            report[key]
                .as_array()
                .is_some_and(|items| items.iter().any(|entry| entry == name))
        })
}

/// ExecutorOrderSigner::signStep with the executor's own payload type: `<id>:<step>`, a fresh nonce, an 8 s expiry.
async fn sign(id: i64, step: &StepRow, input: Value) -> laravel::Result<(String, String, u64)> {
    if let Some(feature) = required_input_feature(&step.action, &input)
        && !reports_input_feature(&node_report(step.node_id).await?, &step.action, feature)
    {
        return Err(fail("engine.capability_missing"));
    }
    sign_order(
        id,
        &step.name,
        step.node_id,
        &step.action,
        &step.target,
        input,
    )
}

pub(crate) fn sign_order(
    id: i64,
    step: &str,
    node: i64,
    action: &str,
    target: &str,
    input: Value,
) -> laravel::Result<(String, String, u64)> {
    sign_order_with(id, step, node, action, target, input, |_| Ok(()))
}

pub(crate) fn sign_order_with(
    id: i64,
    step: &str,
    node: i64,
    action: &str,
    target: &str,
    input: Value,
    prepare: impl FnOnce(&mut OrderPayload) -> laravel::Result<()>,
) -> laravel::Result<(String, String, u64)> {
    let mut payload = order_payload(id, step, node, action, target, input)?;
    let expires_ms = payload.expires_ms;
    prepare(&mut payload)?;
    let wire = OrderSigner::from_seed(signing_key()?.as_bytes())
        .sign(&payload)
        .map_err(fail)?
        .0;
    Ok((wire, payload.nonce.to_string(), expires_ms))
}

pub(crate) fn order_payload(
    id: i64,
    step: &str,
    node: i64,
    action: &str,
    target: &str,
    input: Value,
) -> laravel::Result<OrderPayload> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(fail)?;
    Ok(OrderPayload {
        action: action.to_owned(),
        node: node_id(node)?,
        target: target.parse().map_err(fail)?,
        operation: format!("{id}:{step}").parse().map_err(fail)?,
        nonce: hex::encode(nonce).parse().map_err(fail)?,
        expires_ms: u64::try_from(now_ms()).map_err(fail)? + EXPIRES_AFTER_MS,
        power_check: PowerCheck::Default,
        input,
    })
}

/// Signed point read on the Node's authenticated core NATS read subject, separate from ORDERS.
pub(crate) async fn request_file(
    operation: i64,
    node: i64,
    input: Value,
) -> laravel::Result<Option<Value>> {
    request_read(operation, node, "guard-read", "file.read", input).await
}

pub(crate) async fn request_read(
    operation: i64,
    node: i64,
    name: &str,
    action: &str,
    input: Value,
) -> laravel::Result<Option<Value>> {
    request_read_at(operation, node, name, action, &node.to_string(), input).await
}

pub(crate) async fn request_read_at(
    operation: i64,
    node: i64,
    name: &str,
    action: &str,
    target: &str,
    input: Value,
) -> laravel::Result<Option<Value>> {
    let step = StepRow {
        id: 0,
        name: name.into(),
        node_id: node,
        action: action.into(),
        target: target.into(),
        after: "[]".into(),
        status: "sent".into(),
        sends: 1,
        budget_ms: 4_000,
        resend_ms: 4_000,
        first_sent_ms: None,
        resend_at_ms: None,
        done_ms: None,
        output: None,
        error_code: None,
        first_order_expires_ms: None,
        optional: 0,
        on_failure: 0,
        success: None,
    };
    let (wire, _, _) = sign(operation, &step, input).await?;
    request_signed_read(operation, node, name, action, target, wire).await
}

pub(crate) async fn request_signed_read(
    operation: i64,
    node: i64,
    name: &str,
    action: &str,
    target: &str,
    wire: String,
) -> laravel::Result<Option<Value>> {
    let (client, _) = bus().await?;
    let reply = client
        .request(subjects::node_reads(&node_id(node)?), wire.into())
        .await
        .map_err(fail)?;
    let line: Value = serde_json::from_slice(&reply.payload).map_err(fail)?;
    if line["status"] == "refused" || !line.is_object() {
        return Ok(None);
    }
    if line["operation"] != format!("{operation}:{name}")
        || line["action"] != action
        || line["target"] != target
    {
        return Err(fail("engine.receipt_mismatch"));
    }
    Ok(Some(line))
}

/// Engine::onReceipt: the receipt's Node comes from its subject; its line names `<id>:<step>`.
pub(crate) async fn on_receipt_core(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = receipt_step(&line)? else {
        return Ok(());
    };
    {
        let _writer = WRITER.lock().await;
        let db = gateway_db()?;
        let mut tx = db.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        if !owns(&row) {
            return Err(fail("engine.owner_mismatch"));
        }
        // PHP can end a run when its global budget expires. A late line must not settle an
        // open step on that run. Preserve the existing late counter for already settled steps.
        let all = steps(&mut tx, id).await?;
        let Some(step) = all.iter().find(|s| s.name == name) else {
            return Ok(());
        };
        if TERMINAL.contains(&row.status.as_str())
            && !matches!(step.status.as_str(), "done" | "failed")
        {
            return Ok(());
        }
        if step.node_id != node {
            return Ok(());
        }
        if route_engine::for_kind(&row.kind) {
            let verified = if line["status"] == "refused" {
                &line["first"]
            } else {
                &line
            };
            if (verified.get("action").is_some()
                && (verified["action"] != step.action || verified["target"] != step.target))
                || step.first_sent_ms.is_none()
            {
                return Ok(());
            }
        }
        let reply = if line["status"] == "refused" && line["reason"] == "replayed_nonce" {
            &line["first"]
        } else {
            &line
        };
        if host_control(&row.kind) {
            let success = "output";
            let evidence = |output: &str| schedule_enable::evidence(output);
            let Some(receipt) =
                receipt_bound::result(step, &line, &format!("{id}:{name}"), success, evidence)
            else {
                return Ok(());
            };
            receipt_bound::record(&mut tx, step, receipt).await?;
        } else if row.kind == analytics_disable::KIND && step.status == "sent" {
            if !analytics_disable::confirm_write(&mut tx, &row, step, reply).await? {
                step_update(
                    &mut tx,
                    step.id,
                    "status='failed', done_ms=?, error_code='config.verify_failed'",
                    vec![json!(now_ms())],
                )
                .await?;
            } else {
                record(&mut tx, step, &line).await?;
            }
        } else if row.kind == route_caddy::KIND
            && name == route_caddy::POST_CHECK
            && step.status == "sent"
            && matches!(
                reply["status"].as_str(),
                Some("applied" | "output" | "done" | "slept")
            )
        {
            let outputs = completed_outputs(&steps(&mut tx, id).await?);
            let verified = reply["stdout"]
                .as_str()
                .and_then(|stdout| serde_json::from_str(stdout).ok())
                .is_some_and(|observed| route_caddy::verify(&outputs, &observed).is_ok());
            if !verified {
                step_update(
                    &mut tx,
                    step.id,
                    "status = 'failed', done_ms = ?, error_code = 'config.verify_failed'",
                    vec![json!(now_ms())],
                )
                .await?;
            } else {
                record(&mut tx, step, &line).await?;
            }
        } else {
            record(&mut tx, step, &line).await?;
        }
        tx.commit().await?;
    }
    crash("crash-after-receipt-commit");
    advance_core(id, false).await
}

/// Engine::record for a run that is not receipt-bound, on the executor's own result line.
async fn record(
    tx: &mut laravel::db::AnyTransaction<'_>,
    step: &StepRow,
    line: &Value,
) -> laravel::Result<()> {
    if step.status == "done" || step.status == "failed" {
        return step_update(tx, step.id, "late = late + 1", vec![]).await;
    }
    let now = json!(now_ms());
    let expired = orbit_executor_core::executor::ORDER_EXPIRED;
    let failed = |code: &str| {
        let code = if code.is_empty() {
            "executor.failed"
        } else {
            code
        };
        // mb_strcut($code, 0, 128)
        let code: String = code
            .chars()
            .scan(0, |bytes, c| {
                *bytes += c.len_utf8();
                (*bytes <= 128).then_some(c)
            })
            .collect();
        (
            "status = 'failed', done_ms = ?, error_code = ?",
            vec![now.clone(), json!(code)],
        )
    };
    let mut reply = line;
    while reply["status"] == "refused" && reply["reason"] == "replayed_nonce" {
        let Some(first) = reply.get("first").filter(|first| first.is_object()) else {
            return Ok(());
        };
        reply = first;
    }
    let (sets, binds) = match reply["status"].as_str() {
        Some("refused") if reply["reason"] == "expired" => ("status = 'pending'", vec![]),
        Some("failed") if reply["code"] == expired => ("status = 'pending'", vec![]),
        Some("failed" | "partial") => failed(reply["code"].as_str().unwrap_or_default()),
        Some("refused") => failed(reply["reason"].as_str().unwrap_or_default()),
        Some("applied") => (
            "status = 'done', done_ms = ?, output = ?",
            vec![
                now,
                json!(reply["changes"].as_u64().unwrap_or_default().to_string()),
            ],
        ),
        Some("output") => (
            "status = 'done', done_ms = ?, output = ?",
            vec![now, json!(reply["stdout"].as_str())],
        ),
        Some("done" | "slept") => (
            "status = 'done', done_ms = ?, output = ?",
            vec![now, Value::Null],
        ),
        _ => return Ok(()),
    };
    step_update(tx, step.id, sets, binds).await
}

/// FirewallEngineFlow::finish, then FirewallIntentProjection::apply: the terminal Operation and its rule, once.
async fn finish(id: i64) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    claim(&mut tx, id).await?;
    let Some(row) = operation(&mut tx, id).await? else {
        return Ok(());
    };
    if !owns(&row) {
        return Err(fail("engine.owner_mismatch"));
    }
    if TERMINAL.contains(&row.status.as_str()) || host_control(&row.kind) {
        return Ok(());
    }
    let all = steps(&mut tx, id).await?;
    let state = state_of(&row);
    let started = state["engine"]["started_ms"]
        .as_i64()
        .unwrap_or_else(now_ms);
    let finished = state["engine"]["finished_ms"].as_i64().unwrap_or(started);
    let times = (zulu(started), zulu(finished));
    if let Some(failed) = all.iter().find(|s| s.status == "failed") {
        let mapped;
        let (step, code) = if row.kind == "route.update" {
            let input: Value = serde_json::from_str(&row.input).map_err(fail)?;
            mapped = crate::route_update::failure(
                &mut tx,
                &input["route_update"],
                &failed.name,
                failed.error_code.as_deref().unwrap_or_default(),
            )
            .await?;
            (
                mapped["failed_step"]
                    .as_str()
                    .ok_or_else(|| fail("route.failure_missing"))?,
                mapped["error_code"]
                    .as_str()
                    .ok_or_else(|| fail("route.failure_missing"))?,
            )
        } else if row.kind == analytics_disable::KIND {
            analytics_disable::failure(failed)
        } else if row.kind == "route.destroy" {
            crate::route_destroy::failure(&failed.spec()?)
        } else if row.kind == route_target_set::KIND {
            route_target_set::failure(&failed.spec()?)
        } else {
            (
                failed.name.as_str(),
                failed.error_code.as_deref().unwrap_or_default(),
            )
        };
        terminal(
            &mut tx,
            &row,
            "failed",
            Some(code),
            Some(step),
            &if row.kind == analytics_disable::KIND {
                json!({"ready":false,"error_code":code,"failed_step":step})
            } else {
                json!({"error_code":code,"failed_step":step})
            },
            Some(times),
        )
        .await?;
    } else if row.cancel_requested_at.is_some() && all.iter().any(|step| step.status != "done") {
        terminal(
            &mut tx,
            &row,
            "cancelled",
            Some("operation.cancelled"),
            None,
            &json!([]),
            Some(times),
        )
        .await?;
    } else if row.kind == analytics_disable::KIND {
        let input: Value = serde_json::from_str(&row.input).map_err(fail)?;
        let plan = &input["analytics_disable"];
        if analytics_disable::current(&mut tx, &row, plan).await?
            && let Some(result) = analytics_disable::project_success(&mut tx, plan).await?
        {
            terminal(&mut tx, &row, "succeeded", None, None, &result, Some(times)).await?;
        } else {
            let code = "analytics.tracking_changed";
            let step = "Check the hosts are gone";
            terminal(
                &mut tx,
                &row,
                "failed",
                Some(code),
                Some(step),
                &json!({"ready":false,"error_code":code,"failed_step":step}),
                Some(times),
            )
            .await?;
        }
    } else if route_engine::for_kind(&row.kind) {
        let input: Value = serde_json::from_str(&row.input).map_err(fail)?;
        let result = match row.kind.as_str() {
            route_caddy::KIND => route_caddy::success(&completed_outputs(&all))?,
            route_target_set::KIND => route_target_set::project_success(&mut tx, &input).await?,
            "route.destroy" => crate::route_destroy::project_success(&mut tx, &input).await?,
            "route.update" => crate::route_update::settle(&mut tx, &input["route_update"]).await?,
            _ => {
                json!({"ready":true, "route_id":input["route_id"].as_i64().ok_or_else(|| fail("route.target_missing"))?})
            }
        };
        terminal(&mut tx, &row, "succeeded", None, None, &result, Some(times)).await?;
    } else if row.kind == crate::firewall_migrate::KIND {
        let node = serde_json::from_str::<Value>(&row.input)
            .ok()
            .and_then(|input| input["node_id"].as_i64())
            .ok_or_else(|| fail("firewall.migration_node_missing"))?;
        let result = crate::firewall_migrate::succeeded(&mut tx, node, &state).await?;
        terminal(&mut tx, &row, "succeeded", None, None, &result, Some(times)).await?;
    } else {
        // FirewallEngineFlow::finish: an absent intent (remove) ends `absent`, any other `active`; zero changes is a skip.
        let absent = serde_json::from_str::<Value>(&row.input)
            .ok()
            .is_some_and(|input| input["firewall"]["ensure"] == "absent");
        let changes: i64 = all
            .iter()
            .filter_map(|s| s.output.as_deref().and_then(|o| o.parse::<i64>().ok()))
            .sum();
        let mut result = json!({"backend": if absent { "absent" } else { "active" }});
        if changes == 0 {
            result["skipped"] = json!(if absent {
                "firewall.rule_absent"
            } else {
                "firewall.rule_exists"
            });
        }
        terminal(&mut tx, &row, "succeeded", None, None, &result, Some(times)).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// DirectOperation::record's terminal write and the rule's status (FirewallIntentProjection::apply).
async fn terminal(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    status: &str,
    code: Option<&str>,
    failed_step: Option<&str>,
    result: &Value,
    times: Option<(String, String)>,
) -> laravel::Result<()> {
    let mut state = state_of(row);
    state["native_failure"] = failed_step.map_or(
        Value::Null,
        |step| json!({"failed_step": step, "stderr_recorded": false}),
    );
    let finished_at = times.as_ref().map_or_else(now, |(_, f)| {
        f.replacen('T', " ", 1).chars().take(19).collect()
    });
    change(tx, row.id, true, "status = ?, finished_at = ?, lock_key = null, current_step = null, failed_step = ?, error_code = ?, result = ?, state = ?",
        vec![json!(status), json!(finished_at), json!(failed_step), json!(code), result.clone(), state.clone()]).await?;
    if row.kind == route_caddy::KIND {
        return Ok(());
    }
    let input: Value = serde_json::from_str(&row.input).unwrap_or(Value::Null);
    if row.kind == analytics_disable::KIND {
        tx.query("delete from route_publication_holds where operation_id=?")
            .bind(row.id)
            .statement()
            .await?;
        return Ok(());
    }
    if route_engine::for_kind(&row.kind) {
        let route = input["route_id"]
            .as_i64()
            .ok_or_else(|| fail("route.target_missing"))?;
        if status == "succeeded" && row.kind == "route.create" {
            tx.query("update routes set status = 'active', sites_published = 1, failed_step = null, error_code = null, updated_at = ? where id = ?")
                .bind(now()).bind(route).statement().await?;
        } else if status == "failed" && row.kind != "route.update" {
            tx.query(
                "update routes set failed_step = ?, error_code = ?, updated_at = ? where id = ?",
            )
            .bind(failed_step)
            .bind(code)
            .bind(now())
            .bind(route)
            .statement()
            .await?;
        }
        if row.kind != route_target_set::KIND
            || !route_target_set::retain_publication_hold(status, code, &state)
        {
            tx.query("delete from route_publication_holds where operation_id = ?")
                .bind(row.id)
                .statement()
                .await?;
        }
        return Ok(());
    }
    // FirewallIntentProjection::apply: a removal that succeeded deletes its record; any other end updates it.
    if let Some(rule) = input["rule_id"]
        .as_i64()
        .filter(|_| row.kind == crate::firewall::Kind::Remove.name() && status == "succeeded")
    {
        crate::firewall_notices::deleted(tx, rule).await?;
        tx.query("delete from firewall_rules where id = ?")
            .bind(rule)
            .statement()
            .await?;
    } else if let Some(rule) = input["rule_id"].as_i64() {
        tx.query("update firewall_rules set status = ?, failed_step = ?, error_code = ?, updated_at = ? where id = ?")
            .bind(if status == "succeeded" { "active" } else { "failed" })
            .bind(failed_step.map(str::to_owned))
            .bind(code.map(str::to_owned))
            .bind(now())
            .bind(rule)
            .statement()
            .await?;
        if status == "succeeded" {
            crate::firewall_notices::created(tx, rule).await?;
        }
    }
    tracing::info!(operation = row.id, kind = %row.kind, status, code, "operation projected");
    Ok(())
}

/// `engine:consume`: EngineConsumeCommand. Each message is settled as EngineBus::settle does: acknowledged when handled,
/// redelivered after a second when the handler fails, terminated when it cannot be read.
pub async fn consume() -> laravel::Result<()> {
    // The standalone fixture owns its own JetStream. The shared-worker topology gives both
    // durables and the Node auth callout to PHP.
    if std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some()
        || std::env::var_os("SPIKE_NATS_SEED_FILE").is_some()
    {
        return Err(fail("engine.php_owns_consumers"));
    }
    setup().await?;
    let (_, js) = bus().await?;
    let receipts = js
        .get_stream(subjects::RECEIPTS)
        .await
        .map_err(fail)?
        .get_or_create_consumer(
            "gateway-receipts",
            consumer::push::Config {
                durable_name: Some("gateway-receipts".into()),
                deliver_subject: RECEIPTS_DELIVER.into(),
                filter_subject: subjects::RECEIPTS_FILTER.into(),
                ack_policy: consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(30),
                max_deliver: -1,
                ..Default::default()
            },
        )
        .await
        .map_err(fail)?;
    let events = js
        .get_stream(subjects::ENGINE)
        .await
        .map_err(fail)?
        .get_or_create_consumer(
            "gateway-engine",
            consumer::push::Config {
                durable_name: Some("gateway-engine".into()),
                deliver_subject: EVENTS_DELIVER.into(),
                filter_subjects: vec![
                    subjects::ENGINE_START.into(),
                    subjects::ENGINE_DEADLINE.into(),
                ],
                ack_policy: consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(30),
                max_deliver: -1,
                deliver_policy: consumer::DeliverPolicy::New,
                ..Default::default()
            },
        )
        .await
        .map_err(fail)?;
    let mut receipts = receipts.messages().await.map_err(fail)?;
    let mut events = events.messages().await.map_err(fail)?;
    let every = std::env::var("SPIKE_RECONCILE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000);
    let mut reconcile = tokio::time::interval(Duration::from_millis(every));
    tracing::info!("engine:consume ready");
    loop {
        tokio::select! {
            _ = reconcile.tick() => {
                if let Err(e) = reconcile_runs().await {
                    tracing::error!(error = %e, "reconcile failed");
                }
            }
            Some(message) = receipts.next() => {
                let message = message.map_err(fail)?;
                let handled = handle_receipt(&message).await;
                settle(&message, handled).await;
            }
            Some(message) = events.next() => {
                let message = message.map_err(fail)?;
                let handled = handle_event(&message).await;
                settle(&message, handled).await;
            }
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

/// The shared worker publishes wakeups through the PHP subscriber. Its socket lock and
/// the recorded Operation owner keep recovery independent of the family admission switch.
pub(crate) async fn recover_worker_runs() {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if let Err(error) = reconcile_runs().await {
            tracing::error!(%error, "Rust engine recovery failed");
        }
    }
}

/// The reconciler, from the persisted intent alone. A run that is stalled longer than
/// SPIKE_STALL_MS (default 3 s) gets the event that moves it on: a queued run whose start event was lost or never sent gets
/// its start event again (`start-<id>`); a running run gets a deadline (`nudge-<id>-<step state>-<sends>`), which resends an
/// overdue or pending step, or projects an ended run. Message ids make concurrent reconcilers publish each event once within
/// the duplicate window; past it, the transition's compare-and-set makes a second event change nothing.
pub async fn reconcile_runs() -> laravel::Result<()> {
    route_target_set::promote_waiters().await?;
    reconcile_graph_runs().await?;
    #[derive(laravel::db::FromRow)]
    struct Open {
        id: i64,
        status: String,
        state: Option<String>,
        step_status: Option<String>,
        sends: Option<i64>,
        resend_at_ms: Option<i64>,
    }
    let stall: i64 = std::env::var("SPIKE_STALL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3_000);
    let open = gateway_db()?
        .query("select o.id, o.status, o.state, s.status as step_status, s.sends, s.resend_at_ms from operations o
                left join operation_engine_steps s on s.operation_id = o.id and s.name = ?
                where o.kind in (?, ?, ?) and o.status in ('queued', 'running') and json_extract(o.state, '$.engine.owner') = 'rust'
                  and json_extract(o.state, '$.swamp_run_id') = 'engine-' || o.id")
        .bind(STEP)
        .bind(crate::firewall::Kind::Allow.name())
        .bind(crate::firewall::Kind::Deny.name())
        .bind(crate::firewall::Kind::Remove.name())
        .select_as::<Open>()
        .await?;
    let now = now_ms();
    let mut events = Vec::new();
    for run in open {
        let state: Value = run
            .state
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let started = state["engine"]["started_ms"]
            .as_i64()
            .or_else(|| state["engine"]["admitted_ms"].as_i64())
            .unwrap_or(now);
        let stalled = Stalled {
            id: run.id,
            status: &run.status,
            step: run.step_status.as_deref(),
            sends: run.sends.unwrap_or_default(),
            resend_at_ms: run.resend_at_ms,
            started_ms: started,
            ended: !state["engine"]["finished_ms"].is_null(),
        };
        if let Some((subject, msg_id)) = stalled.event(now, stall) {
            events.push((run.id, subject, msg_id));
        }
    }
    barrier();
    for (id, subject, msg_id) in events {
        tracing::warn!(operation = id, subject, msg_id, "reconcile: stalled run");
        publish(
            subject.into(),
            headers(&[("Nats-Msg-Id", msg_id)]),
            json!({"operation": id}).to_string().into_bytes(),
        )
        .await?;
    }
    Ok(())
}

/// Nudge these multi-step graphs through the same durable event consumer after an interrupted send.
async fn reconcile_graph_runs() -> laravel::Result<()> {
    #[derive(laravel::db::FromRow)]
    struct Run {
        id: i64,
        status: String,
        updated_at: String,
        kind: String,
    }

    let runs = gateway_db()?.query(
        "select id,status,updated_at,kind from operations where status in ('queued','running')
         and json_extract(state,'$.engine.owner')='rust' and json_extract(state,'$.swamp_run_id')='engine-'||id
         and (kind in ('route.create','route.update','route.destroy','firewall.migrate',?,?,?)
              or json_extract(state,'$.engine.plan') in ('schedule.first-timer-enable')
              or (kind in ('analytics.update','conn.gateway_sessions_revoke') and json_extract(state,'$.engine.receipt_plan.kind') = kind)
              or (kind in ('metrics.credentials_reset','project.detect','project.observe') and json_extract(state,'$.engine.local_plan') = kind))
         and updated_at <= datetime('now','-5 seconds')",
    ).bind(route_caddy::KIND).bind(route_target_set::KIND).bind(analytics_disable::KIND).select_as::<Run>().await?;
    for run in runs {
        if matches!(
            run.kind.as_str(),
            "metrics.credentials_reset" | "project.detect" | "project.observe"
        ) {
            // A local plan's start again: a worker restart lost its run, or a run still going ignores it.
            let id = run.id;
            let tick = now_ms().div_euclid(5_000);
            let plan = match run.kind.as_str() {
                "project.detect" => "project-detect",
                "project.observe" => "project-observe",
                _ => "metrics-reset",
            };
            publish(
                subjects::ENGINE_START.into(),
                headers(&[("Nats-Msg-Id", format!("nudge-{plan}-{id}-{tick}"))]),
                json!({"operation":id}).to_string().into_bytes(),
            )
            .await?;
        } else if run.status == "queued" {
            publish_start(run.id).await?;
        } else {
            let id = run.id;
            let tick = now_ms().div_euclid(5_000);
            publish(
                subjects::ENGINE_DEADLINE.into(),
                headers(&[(
                    "Nats-Msg-Id",
                    format!("nudge-graph-{id}-{}-{tick}", run.updated_at),
                )]),
                json!({"operation":id}).to_string().into_bytes(),
            )
            .await?;
        }
    }
    Ok(())
}

/// A probe's rendezvous (SPIKE_RECONCILE_BARRIER=<dir>): after reading the runs, mark this pass ready and wait, at most 20 s,
/// for the harness's `go`, so concurrent passes all read before any publishes.
fn barrier() {
    let Ok(dir) = std::env::var("SPIKE_RECONCILE_BARRIER") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    let _ = std::fs::write(dir.join(format!("ready-{}", std::process::id())), b"");
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while !dir.join("go").exists() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One open run as the reconciler reads it.
struct Stalled<'a> {
    id: i64,
    status: &'a str,
    step: Option<&'a str>,
    sends: i64,
    resend_at_ms: Option<i64>,
    started_ms: i64,
    ended: bool,
}

impl Stalled<'_> {
    /// The event that moves a run stalled past `stall` ms on, with the message id that makes concurrent reconcilers publish it
    /// once, or none while it is moving.
    fn event(&self, now: i64, stall: i64) -> Option<(&'static str, String)> {
        let (id, sends) = (self.id, self.sends);
        let late = now - self.started_ms > stall;
        match (self.status, self.step) {
            _ if self.ended => Some((subjects::ENGINE_DEADLINE, format!("nudge-{id}-end"))),
            ("queued", Some("pending")) if late => {
                Some((subjects::ENGINE_START, format!("start-{id}")))
            }
            ("running", Some("pending")) if late => Some((
                subjects::ENGINE_DEADLINE,
                format!("nudge-{id}-pending-{sends}"),
            )),
            ("running", Some("sent"))
                if now > self.resend_at_ms.unwrap_or(i64::MAX).saturating_add(stall) =>
            {
                Some((
                    subjects::ENGINE_DEADLINE,
                    format!("nudge-{id}-sent-{sends}"),
                ))
            }
            ("running", Some("done" | "failed")) if late => Some((
                subjects::ENGINE_DEADLINE,
                format!("nudge-{id}-ended-{sends}"),
            )),
            _ => None,
        }
    }
}

/// `bus:publish`: a probe that publishes stdin to a subject on JetStream with a message id, as a duplicate receipt or event.
pub async fn publish_raw(subject: String, msg_id: String, body: Vec<u8>) -> laravel::Result<()> {
    publish(subject, headers(&[("Nats-Msg-Id", msg_id)]), body).await
}

enum Handled {
    Done,
    Malformed(String),
    Failed(String),
}

async fn settle(message: &jetstream::Message, handled: Handled) {
    let kind = match handled {
        Handled::Done => jetstream::AckKind::Ack,
        Handled::Malformed(why) => {
            tracing::error!(subject = %message.subject, why, "message terminated");
            jetstream::AckKind::Term
        }
        Handled::Failed(why) => {
            tracing::error!(subject = %message.subject, why, "message redelivered");
            jetstream::AckKind::Nak(Some(Duration::from_secs(1)))
        }
    };
    if let Err(e) = message.ack_with(kind).await {
        tracing::error!(error = %e, "settle failed");
    }
}

/// EngineBus::receipt: the Node from `orbit.receipts.<node>`, the body as the executor's [`Receipt`].
async fn handle_receipt(message: &jetstream::Message) -> Handled {
    let subject = message.subject.as_str();
    let Some(node) = subject.strip_prefix("orbit.receipts.").filter(|n| {
        (1..=10).contains(&n.len())
            && n.as_bytes()[0] != b'0'
            && n.bytes().all(|b| b.is_ascii_digit())
    }) else {
        return Handled::Malformed("engine.receipt_subject_invalid".into());
    };
    let Ok(receipt) = serde_json::from_slice::<Receipt>(&message.payload) else {
        return Handled::Malformed("engine.receipt_invalid".into());
    };
    if receipt.node.as_str() != node {
        return Handled::Malformed("engine.receipt_subject_invalid".into());
    }
    if !receipt.line.is_object() {
        return Handled::Malformed("engine.receipt_invalid".into());
    };
    let message_id = message
        .headers
        .as_ref()
        .and_then(|headers| headers.get("Nats-Msg-Id"))
        .map(|value| value.as_str().to_owned());
    match on_receipt(node.parse().unwrap_or_default(), receipt.line, message_id).await {
        Ok(()) => Handled::Done,
        Err(e) => Handled::Failed(e.to_string()),
    }
}

async fn handle_event(message: &jetstream::Message) -> Handled {
    let Ok(event) = serde_json::from_slice::<Value>(&message.payload) else {
        return Handled::Malformed("engine.message_invalid".into());
    };
    let Some(id) = event["operation"].as_i64().filter(|id| *id > 0) else {
        return Handled::Done;
    };
    let deadline = message.subject.as_str() == subjects::ENGINE_DEADLINE;
    tracing::info!(subject = %message.subject, operation = id, "engine event");
    match advance(id, deadline).await {
        Ok(()) => Handled::Done,
        Err(e) => Handled::Failed(e.to_string()),
    }
}

/// `bus:tap`: a probe that prints every order, receipt and engine event published on the bus as one JSON line, with an order's
/// signed payload decoded. A plain subscriber: it takes nothing from the streams.
pub async fn tap() -> laravel::Result<()> {
    use base64::Engine as _;
    let (client, js) = bus().await?;
    let mut all = futures_util::stream::select_all([
        client
            .subscribe(subjects::ORDERS_FILTER)
            .await
            .map_err(fail)?,
        client
            .subscribe(subjects::RECEIPTS_FILTER)
            .await
            .map_err(fail)?,
        client
            .subscribe(subjects::ENGINE_FILTER)
            .await
            .map_err(fail)?,
    ]);
    // What the ENGINE stream stored: a message schedule's deadline is appended by the server, which a plain subscriber does not
    // see, and a deduplicated republish is not stored twice. A read-only ordered consumer reads the stored messages.
    let deadlines = loop {
        match js.get_stream(subjects::ENGINE).await {
            Ok(stream) => break stream,
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };
    let mut deadlines = deadlines
        .create_consumer(consumer::push::OrderedConfig {
            deliver_subject: client.new_inbox(),
            filter_subjects: vec![
                subjects::ENGINE_START.into(),
                subjects::ENGINE_DEADLINE.into(),
            ],
            deliver_policy: consumer::DeliverPolicy::All,
            ..Default::default()
        })
        .await
        .map_err(fail)?
        .messages()
        .await
        .map_err(fail)?;
    loop {
        tokio::select! {
            Some(message) = all.next() => {
                let id = message.headers.as_ref().and_then(|h| h.get("Nats-Msg-Id")).map(|v| v.as_str().to_owned());
                let body = String::from_utf8_lossy(&message.payload).into_owned();
                let decoded = if message.subject.ends_with(".orders") {
                    body.split('.').next().and_then(|p| base64::engine::general_purpose::STANDARD.decode(p).ok())
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).map_or(Value::Null, |payload| json!({"payload": payload}))
                } else {
                    serde_json::from_str::<Value>(&body).unwrap_or(Value::Null)
                };
                println!("{}", json!({"at_ms": now_ms(), "via": "core", "subject": message.subject.as_str(), "msg_id": id, "body": decoded}));
            }
            Some(message) = deadlines.next() => {
                let message = message.map_err(fail)?;
                let sequence = message.info().map(|info| info.stream_sequence).ok();
                let body = serde_json::from_slice::<Value>(&message.payload).unwrap_or(Value::Null);
                println!("{}", json!({"at_ms": now_ms(), "via": "jetstream", "subject": message.subject.as_str(), "stream_seq": sequence, "body": body}));
            }
            else => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{OpRow, Stalled, owns, reserve_ready_steps, steps, subjects};
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::DatabaseManager;
    use serde_json::json;

    #[test]
    fn firewall_remove_orders_target_the_unowned_protocols() {
        for (tcp, udp, protocol, retain) in [
            (true, false, "udp", false),
            (false, true, "tcp", false),
            (true, true, "any", true),
            (false, false, "any", false),
        ] {
            let input = json!({"firewall": {"ensure": "absent", "rule": {
                "action": "allow", "port": "443", "protocol": "any", "source": "any",
                "comment": "orbit", "retain": {"tcp": tcp, "udp": udp}
            }}});
            let order = super::rule_input(&input).expect("valid firewall input");
            assert_eq!(
                order,
                json!({"action": "allow", "port": "443", "protocol": protocol,
                "source": "any", "comment": "orbit", "ensure": "absent", "retain": retain})
            );
        }
    }

    #[tokio::test]
    async fn firewall_remove_projects_the_original_record_after_a_narrowed_order()
    -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query("create table operations (id integer primary key, kind text, target_type text,
            target_id integer, status text, sequence integer, lock_key text, current_step text,
            failed_step text, error_code text, result text, state text, finished_at text, updated_at text)")
            .statement().await?;
        tx.query("create table firewall_rules (id integer primary key, protocol text, port text, source text, status text)")
            .statement().await?;
        tx.query("create table rust_firewall_notices (type text, fleet integer, notice text)")
            .statement()
            .await?;
        tx.query("create table rust_broadcast_outbox (event text, channel text, snapshot text)")
            .statement()
            .await?;
        tx.query("insert into operations (id, kind, status, sequence, lock_key) values (8, 'firewall.remove', 'running', 1, 'node_firewall:2')")
            .statement().await?;
        tx.query("insert into firewall_rules values (4, 'any', '443', 'any', 'removing'), (5, 'tcp', '443', 'any', 'active')")
            .statement().await?;
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/firewall-remove-rollback.json"
        ))
        .unwrap();
        let row = OpRow {
            id: 8,
            kind: "firewall.remove".into(),
            input: json!({"rule_id": 4, "protocol": "any", "firewall": fixture["tcp"]["intent"]})
                .to_string(),
            state: None,
            status: "running".into(),
            current_step: Some("ensure-0".into()),
            cancel_requested_at: None,
            lock_key: Some("node_firewall:2".into()),
        };
        super::terminal(
            &mut tx,
            &row,
            "succeeded",
            None,
            None,
            &json!({"backend":"absent"}),
            None,
        )
        .await?;
        assert_eq!(
            tx.query("select count(*) from firewall_rules where id = 4")
                .scalar::<i64>()
                .await?,
            Some(0)
        );
        assert_eq!(
            tx.query("select status from firewall_rules where id = 5")
                .scalar::<String>()
                .await?
                .as_deref(),
            Some("active")
        );
        assert_eq!(
            tx.query("select status from operations where id = 8 and lock_key is null")
                .scalar::<String>()
                .await?
                .as_deref(),
            Some("succeeded")
        );
        Ok(())
    }

    #[test]
    fn only_a_marked_core_operation_bound_to_its_own_run_can_advance() {
        let mut row = OpRow {
            id: 8,
            kind: "firewall.allow".into(),
            input: "{}".into(),
            state: None,
            status: "running".into(),
            current_step: None,
            cancel_requested_at: None,
            lock_key: None,
        };
        assert!(!owns(&row));
        row.state =
            Some(json!({"swamp_run_id": "engine-8", "engine":{"started_ms":1}}).to_string());
        assert!(!owns(&row), "legacy PHP run");
        row.state = Some(json!({"swamp_run_id":"engine-18","engine":{"owner":"rust"}}).to_string());
        assert!(!owns(&row), "another run");
        row.state = Some(json!({"swamp_run_id":"engine-8","engine":{"owner":"rust"}}).to_string());
        for kind in ["firewall.allow", "firewall.deny", "firewall.remove"] {
            row.kind = kind.into();
            assert!(owns(&row));
        }
        row.kind = "process.create".into();
        assert!(!owns(&row), "unported kind");
    }

    #[tokio::test]
    async fn route_unlink_reserves_an_order_only_for_a_symlink() -> laravel::Result<()> {
        // A regular Caddyfile skips the unlink. A symlink still requires a host order.
        for (file_type, needed) in [("file", false), ("symlink", true)] {
            let db = DatabaseManager::new(&Database::default(), ".")
                .connect(ConnectionConfig::new("sqlite::memory:"))?;
            let mut tx = db.begin().await?;
            tx.query("create table operation_engine_steps (id integer primary key, operation_id integer,
                name text, node_id integer, action text, target text, after text, status text, sends integer,
                budget_ms integer, resend_ms integer, first_sent_ms integer, resend_at_ms integer,
                done_ms integer, output text, error_code text, updated_at text, first_order_expires_ms integer, optional integer default 0, on_failure integer default 0, success text)").statement().await?;
            for (name, action, after, status, sends, output) in [
                (
                    "site-2-read-caddy",
                    "file.read",
                    json!([]),
                    "done",
                    1,
                    Some(json!({"state":"present", "type":file_type}).to_string()),
                ),
                (
                    "site-2-unlink-caddy",
                    "file.ensure",
                    json!(["site-2-read-caddy"]),
                    "pending",
                    0,
                    None,
                ),
                (
                    "final-2-read-caddy",
                    "file.read",
                    json!(["site-2-unlink-caddy"]),
                    "pending",
                    0,
                    None,
                ),
            ] {
                tx.query("insert into operation_engine_steps (operation_id, name, node_id, action, target, after, status,
                    sends, budget_ms, resend_ms, output) values (8, ?, 2, ?, '2', ?, ?, ?, 30000, 10000, ?)")
                    .bind(name).bind(action).bind(after.to_string()).bind(status).bind(sends).bind(output).statement().await?;
            }
            let op = OpRow {
                id: 8,
                kind: "route.update".into(),
                input: json!({"route_update":{"plan":{"retire_nodes":[2]}}}).to_string(),
                state: None,
                status: "running".into(),
                current_step: None,
                cancel_requested_at: None,
                lock_key: None,
            };
            let dispatches = reserve_ready_steps(&mut tx, &op, false, 1_000).await?;
            let rows = steps(&mut tx, op.id).await?;
            assert_eq!(dispatches.len(), 1);
            if needed {
                assert_eq!(dispatches[0].step.name, "site-2-unlink-caddy");
                assert_eq!(
                    dispatches[0]
                        .route_input
                        .as_ref()
                        .unwrap()
                        .as_ref()
                        .unwrap()["state"],
                    "absent"
                );
                assert_eq!(
                    (
                        rows[1].status.as_str(),
                        rows[1].sends,
                        rows[1].first_sent_ms
                    ),
                    ("sent", 1, Some(1_000))
                );
                assert_eq!(rows[2].status, "pending");
            } else {
                assert_eq!(dispatches[0].step.name, "final-2-read-caddy");
                assert_eq!(
                    (
                        rows[1].status.as_str(),
                        rows[1].sends,
                        rows[1].first_sent_ms
                    ),
                    ("done", 0, None)
                );
                assert_eq!(rows[1].output.as_deref(), Some("not needed"));
            }
        }
        Ok(())
    }

    fn run(
        status: &'static str,
        step: &'static str,
        sends: i64,
        resend_at_ms: Option<i64>,
        ended: bool,
    ) -> Stalled<'static> {
        Stalled {
            id: 9,
            status,
            step: Some(step),
            sends,
            resend_at_ms,
            started_ms: 1_000,
            ended,
        }
    }

    #[test]
    fn a_stalled_run_gets_the_event_that_moves_it_and_a_moving_run_none() {
        // A queued run whose start event was lost: its start event again, under the admission's own message id.
        assert_eq!(
            run("queued", "pending", 0, None, false).event(5_000, 3_000),
            Some((subjects::ENGINE_START, "start-9".into()))
        );
        assert_eq!(
            run("queued", "pending", 0, None, false).event(3_000, 3_000),
            None,
            "not stalled yet"
        );
        // A sent step past its resend time and the grace: a deadline, once per send.
        assert_eq!(
            run("running", "sent", 1, Some(11_000), false).event(14_001, 3_000),
            Some((subjects::ENGINE_DEADLINE, "nudge-9-sent-1".into()))
        );
        assert_eq!(
            run("running", "sent", 1, Some(11_000), false).event(13_000, 3_000),
            None,
            "its own deadline may still come"
        );
        // A recorded result whose run did not end, and an ended run whose projection did not land.
        assert_eq!(
            run("running", "done", 1, Some(11_000), false).event(5_000, 3_000),
            Some((subjects::ENGINE_DEADLINE, "nudge-9-ended-1".into()))
        );
        assert_eq!(
            run("running", "done", 1, Some(11_000), true).event(5_000, 3_000),
            Some((subjects::ENGINE_DEADLINE, "nudge-9-end".into()))
        );
        assert_eq!(
            run("running", "pending", 2, None, false).event(5_000, 3_000),
            Some((subjects::ENGINE_DEADLINE, "nudge-9-pending-2".into()))
        );
    }
}

#[cfg(test)]
mod input_capability_tests {
    use super::*;

    #[test]
    fn signs_extended_inputs_only_for_reports_with_the_action_and_feature() {
        for (action, input, feature) in [
            (
                "http.probe",
                json!({"status":"any"}),
                "http.probe.status_mode",
            ),
            (
                "http.probe",
                json!({"status":"non5xx"}),
                "http.probe.status_mode",
            ),
            (
                "ufw.ensure_rule",
                json!({"port":"any","protocol":"any"}),
                "ufw.ensure_rule_interface_ipv4_any",
            ),
        ] {
            assert_eq!(required_input_feature(action, &input), Some(feature));
            assert!(!reports_input_feature(&Value::Null, action, feature));
            assert!(!reports_input_feature(
                &json!({"actions":[action]}),
                action,
                feature
            ));
            assert!(!reports_input_feature(
                &json!({"features":[feature]}),
                action,
                feature
            ));
            assert!(reports_input_feature(
                &json!({"actions":[action],"features":[feature]}),
                action,
                feature
            ));
        }
        assert_eq!(
            required_input_feature("http.probe", &json!({"status":403})),
            None
        );
        assert_eq!(
            required_input_feature("ufw.ensure_rule", &json!({"port":"443","protocol":"any"})),
            None
        );
    }
}
