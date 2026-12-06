//! Public HTTP and worker admission for `POST /api/v1/conn/environments/{environment}/renew`.
//!
//! The renewal runs only on the executor of the Instance's Node, as one receipt-plan step `conn.guest_session.issue`
//! (docs/reference/conn.md#instance-servers). A Node that does not report that action gets `409 conn.executor_unavailable`
//! and nothing is recorded; there is no Swamp path. The server program is found in the current machine recipe here,
//! without starting PHP.
use std::time::Duration;

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, NodeRow, active_peer, allows_serving, error, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine,
    public_http::{
        accepted_operation, idempotency_key, operation_fingerprint_preserving_fractions,
        replay_operation_answer,
    },
};

const KIND: &str = "conn.environment_renew";
pub(super) const COMMAND: &str = "conn:environment:renew";
const STEP_NAME: &str = "issue-session";
const STEP_ACTION: &str = "conn.guest_session.issue";
const AGENT_UID: i64 = 2750;
const BUDGET_SECONDS: i64 = 1800;

const RENEWAL_SCOPES: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];

#[derive(laravel::db::FromRow)]
struct EnvLookup {
    id: i64,
    node_id: Option<i64>,
    node_name: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct EnvFull {
    id: i64,
    environment_id: String,
    node_id: Option<i64>,
    node_name: Option<String>,
    label: String,
    url: String,
    instance_id: Option<i64>,
    cleanup_version: i64,
}

#[derive(laravel::db::FromRow)]
struct InstanceRow {
    id: i64,
    status: String,
}

#[derive(laravel::db::FromRow)]
struct RuntimeRow {
    node_id: i64,
    incus_project: String,
    container_name: String,
    t3_port: Option<i64>,
    agent_version: Option<String>,
    container_server: Option<String>,
}

struct PreparedReceiptStep {
    node_id: i64,
    binary: String,
    step_spec: Value,
}

/// The folder every container mounts the shared agent folder at (docs/reference/development-containers.md#shared-folders).
const AGENT_FOLDER: &str = "/opt/orbit-agent";

pub(super) async fn admit_http(
    request: &super::relay::Request<'_>,
    subject: &mut Option<super::relay::Subject>,
) -> laravel::Result<Answer> {
    let peer = request.peer;
    let selector = request.selector;
    let headers = request.headers;
    let request_id = request.id;
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if !super::enabled().await? {
        return Ok(conflict(
            "extension.disabled",
            "The conn extension is disabled.",
        ));
    }
    let gateway = super::active_gateway().await?;
    if !super::collection_access(caller.id, gateway).await? {
        return Ok(super::denied(&caller, None));
    }
    let db = gateway_db()?;
    let Some(env) = db
        .query(
            "select e.id, e.node_id, n.name as node_name
             from conn_environments e
             left join nodes n on n.id = e.node_id
             where e.environment_id = ?",
        )
        .bind(selector)
        .select_one_as::<EnvLookup>()
        .await?
    else {
        return Ok(super::missing());
    };
    *subject = Some((
        r"Orbit\Extensions\Conn\Models\ConnEnvironment",
        env.id,
        env.node_id,
    ));
    let body = &request.body[..];
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let replay = key.map(|key| Replay {
        key: key.to_owned(),
        fingerprint: operation_fingerprint_preserving_fractions(
            Some((caller.id, COMMAND)),
            &format!(r#"{{"environment":{}}}"#, env.id),
            body,
        ),
    });
    if let Some(answer) =
        check_server_access(&caller, env.node_id, env.node_name.as_deref(), gateway).await?
    {
        return Ok(answer);
    }
    if let Some(replay) = &replay {
        let mut tx = db.begin().await?;
        if let Some(answer) =
            replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, request_id)
                .await?
        {
            return Ok(answer);
        }
    }
    if headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|media| media.contains("/json") || media.contains("+json"))
        && !valid_json_body(body)
    {
        return Ok(crate::public_http::validation_error(
            "body",
            "The request body must be a valid JSON object.",
        ));
    }
    Ok(credential_admission::send(&Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::ConnEnvironmentRenew {
            deadline: request.deadline,
            environment_id: selector.to_owned(),
        },
    })
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "conn.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    }))
}

pub(crate) async fn commit(
    deadline: super::relay::Deadline,
    request_id: &str,
    caller_id: i64,
    replay: Option<Replay>,
    environment_id: &str,
) -> laravel::Result<Answer> {
    deadline.check()?;
    let db = gateway_db()?;
    let Some(actor) = db
        .query("select id, name from nodes where id = ? and status = 'active'")
        .bind(caller_id)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Peer identity could not be verified.",
            json!({}),
        ));
    };
    if !super::enabled().await? {
        return Ok(conflict(
            "extension.disabled",
            "The conn extension is disabled.",
        ));
    }
    let gateway = super::active_gateway().await?;
    if !super::collection_access(actor.id, gateway).await? {
        return Ok(super::denied(&actor, None));
    }

    // Fast-path replay before taking write lock or reading NATS/recipe state.
    if let Some(replay) = &replay {
        let mut tx = db.begin().await?;
        if let Some(answer) =
            replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, request_id)
                .await?
        {
            return Ok(answer);
        }
    }

    let Some(gateway_id) = gateway else {
        return Ok(conflict(
            "conn.gateway_missing",
            "Renewal needs one active Gateway Node.",
        ));
    };

    // Snapshot environment/runtime outside write lock to prepare receipt-plan step if enabled.
    let (env_snap, snap_pair) = {
        let mut read_tx = db.begin().await?;
        let Some(env_snap) = load_env(&mut read_tx, environment_id).await? else {
            return Ok(super::missing());
        };
        if let Some(answer) = check_server_access(
            &actor,
            env_snap.node_id,
            env_snap.node_name.as_deref(),
            Some(gateway_id),
        )
        .await?
        {
            return Ok(answer);
        }
        let pair = match load_instance_and_runtime(&mut read_tx, &env_snap).await? {
            Ok(pair) => pair,
            Err(answer) => return Ok(answer),
        };
        (env_snap, pair)
    };

    let prepared_step = {
        let (inst, rt) = snap_pair;
        if inst.status != "active" {
            return Ok(conflict(
                "instance.lifecycle_not_active",
                &format!("Instance {} is not active.", inst.id),
            ));
        }
        match prepare_receipt_step(&env_snap, &rt).await? {
            Ok(step) => step,
            Err(answer) => return Ok(answer),
        }
    };

    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;

    if let Some(replay) = &replay
        && let Some(answer) =
            replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, request_id)
                .await?
    {
        return Ok(answer);
    }

    let Some(env) = tx
        .query(
            "select e.id, e.environment_id, e.node_id, n.name as node_name, e.label, e.url,
                    e.instance_id, e.cleanup_version
             from conn_environments e
             left join nodes n on n.id = e.node_id
             where e.environment_id = ?",
        )
        .bind(environment_id)
        .select_one_as::<EnvFull>()
        .await?
    else {
        return Ok(super::missing());
    };
    let (instance, runtime) = match load_instance_and_runtime(&mut tx, &env).await? {
        Ok(pair) => pair,
        Err(answer) => return Ok(answer),
    };
    if instance.status != "active" {
        return Ok(conflict(
            "instance.lifecycle_not_active",
            &format!("Instance {} is not active.", instance.id),
        ));
    }

    let (op_node_id, input, step_spec) = {
        let mut step = prepared_step;
        if step.node_id != runtime.node_id {
            // The Instance moved to another Node after the snapshot: that Node's executor was not checked.
            return Ok(executor_unavailable());
        }
        // Keep subject in sync with committed cleanup_version.
        step.step_spec["input"]["session"]["subject"] =
            json!(format!("orbit-renew:{}:{}", env.id, env.cleanup_version));
        let input = json!({
            "conn_environment_id": env.id,
            "instance_id": instance.id,
            "caller_node_id": actor.id,
            "cleanup_version": env.cleanup_version,
            "intent": {
                "instance_id": instance.id,
                "environment_id": env.environment_id,
                "url": env.url,
                "t3": step.binary,
                "container": {
                    "project": runtime.incus_project,
                    "name": runtime.container_name,
                },
            },
        });
        (runtime.node_id, input, step.step_spec)
    };

    let lock_key = format!("conn_environment:{}", env.id);
    let now = engine::now();
    let inserted = tx
        .query(
            "insert into operations
                (operation_version, kind, target_type, target_id, node_id, input, state,
                 status, sequence, attempts, triggered_by, request_id, idempotency_key,
                 idempotency_fingerprint, lock_key, created_at, updated_at)
             values (1, ?, 'conn_environment', ?, ?, ?, '[]', 'queued', 1, 0, 'operator', null, ?, ?, ?, ?, ?)
             returning id",
        )
        .bind(KIND)
        .bind(env.id)
        .bind(op_node_id)
        .bind(input.to_string())
        .bind(replay.as_ref().map(|r| r.key.as_str()))
        .bind(replay.as_ref().map(|r| r.fingerprint.as_str()))
        .bind(&lock_key)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await;

    let op_id = match inserted {
        Ok(Some(id)) => id,
        Err(reason) if reason.to_string().contains("operations.lock_key") => {
            return Ok(conflict(
                "operation.target_busy",
                "Another Operation owns this target.",
            ));
        }
        Err(reason) if reason.to_string().contains("operation.version_deprecated") => {
            return Ok(conflict(
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
            ));
        }
        Err(reason) => return Err(reason),
        Ok(None) => return Err(engine::fail("conn.renewal_operation_missing")),
    };

    bind_receipt_plan(&mut tx, op_id, runtime.node_id, &lock_key, step_spec).await?;

    crate::firewall_notices::operation(&mut tx, op_id, true, true).await?;
    let answer = accepted_operation(&mut tx, op_id, false, request_id).await?;
    deadline.commit(tx).await?;
    drop(writer);

    if engine::publish_start(op_id).await.is_err() {
        tracing::warn!(
            operation = op_id,
            "Conn environment renewal start remains pending"
        );
    }

    Ok(answer)
}

async fn check_server_access(
    caller: &NodeRow,
    env_node_id: Option<i64>,
    env_node_name: Option<&str>,
    gateway: Option<i64>,
) -> laravel::Result<Option<Answer>> {
    if env_node_id == Some(caller.id) {
        // `collection_access` already verified `hasAnyAccess(caller)`.
        return Ok(None);
    }
    if let Some(node_id) = env_node_id {
        if allows_serving(caller.id, node_id).await? {
            return Ok(None);
        }
        let serving = env_node_name.map(|name| NodeRow {
            id: node_id,
            name: name.to_owned(),
        });
        return Ok(Some(super::denied(caller, serving.as_ref())));
    }
    if super::gateway_authority(caller.id, gateway).await? {
        return Ok(None);
    }
    Ok(Some(super::denied(caller, None)))
}

async fn load_env(
    tx: &mut AnyTransaction<'_>,
    environment_id: &str,
) -> laravel::Result<Option<EnvFull>> {
    tx.query(
        "select e.id, e.environment_id, e.node_id, n.name as node_name, e.label, e.url,
                e.instance_id, e.cleanup_version
         from conn_environments e
         left join nodes n on n.id = e.node_id
         where e.environment_id = ?",
    )
    .bind(environment_id)
    .select_one_as::<EnvFull>()
    .await
}

async fn load_instance_and_runtime(
    tx: &mut AnyTransaction<'_>,
    env: &EnvFull,
) -> laravel::Result<Result<(InstanceRow, RuntimeRow), Answer>> {
    let Some(instance_id) = env.instance_id else {
        return Ok(Err(not_instance(&env.label)));
    };
    let Some(instance) = tx
        .query("select id, status from instances where id = ?")
        .bind(instance_id)
        .select_one_as::<InstanceRow>()
        .await?
    else {
        return Ok(Err(not_instance(&env.label)));
    };
    let Some(runtime) = tx
        .query(
            "select node_id, incus_project, container_name, t3_port, agent_version, container_server
             from instance_runtimes where instance_id = ?",
        )
        .bind(instance.id)
        .select_one_as::<RuntimeRow>()
        .await?
    else {
        return Ok(Err(not_instance(&env.label)));
    };
    if runtime.t3_port.is_none() {
        return Ok(Err(not_instance(&env.label)));
    }
    Ok(Ok((instance, runtime)))
}

/// PHP accepts empty input and validates JSON syntax with a maximum nesting
/// depth of 511. Numbers need no machine representation for this command.
fn valid_json_body(body: &[u8]) -> bool {
    if body
        .iter()
        .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0 | 0x0b))
    {
        return true;
    }
    let Ok(raw) = serde_json::from_slice::<&serde_json::value::RawValue>(body) else {
        return false;
    };
    let mut bytes = raw.get().as_bytes();
    let mut depth = 0;
    while let Some((&byte, rest)) = bytes.split_first() {
        match byte {
            b'"' => {
                // RawValue checks string syntax. Decoding also checks UTF-16 surrogate pairs.
                let mut string = serde_json::Deserializer::from_slice(bytes).into_iter::<String>();
                if !matches!(string.next(), Some(Ok(_))) {
                    return false;
                }
                bytes = &bytes[string.byte_offset()..];
                continue;
            }
            b'[' | b'{' => {
                depth += 1;
                if depth == 512 {
                    return false;
                }
            }
            b']' | b'}' => depth -= 1,
            _ => {}
        }
        bytes = rest;
    }
    true
}

fn server_bin(server: &str) -> laravel::Result<&'static str> {
    match server {
        "t3" => Ok("t3"),
        "conn" => Ok("conn-server"),
        _ => Err(engine::fail("conn.renewal_server_invalid")),
    }
}

async fn prepare_receipt_step(
    env: &EnvFull,
    runtime: &RuntimeRow,
) -> laravel::Result<Result<PreparedReceiptStep, Answer>> {
    let report = tokio::time::timeout(Duration::from_secs(3), engine::node_report(runtime.node_id))
        .await
        .ok()
        .and_then(Result::ok);
    let node_ready = report.as_ref().is_some_and(|report| {
        ["actions", "node_targets"].iter().all(|field| {
            report[field]
                .as_array()
                .is_some_and(|entries| entries.iter().any(|e| e.as_str() == Some(STEP_ACTION)))
        })
    });
    if !node_ready {
        return Ok(Err(executor_unavailable()));
    }

    let server = runtime
        .container_server
        .as_deref()
        .ok_or_else(|| engine::fail("conn.renewal_server_missing"))?;
    let bin = server_bin(server)?;
    let agent_version = runtime.agent_version.as_deref().unwrap_or_default();
    let recipe = super::readiness::instance_recipe()?;
    let Some(binary) = renewal_binary(&recipe, &current_agent_versions(), agent_version, bin)
    else {
        return Ok(Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "conn.renewal_unavailable",
            "The recorded Instance server program is outside the current machine recipe.",
            json!({}),
        )));
    };
    let seal_to = engine::seal_recipient()?;
    let ttl = if server == "conn" { "3650d" } else { "30d" };
    let step_spec = json!({
        "node": runtime.node_id,
        "action": STEP_ACTION,
        "input": {
            "at": {
                "instance": {
                    "project": runtime.incus_project,
                    "name": runtime.container_name,
                },
            },
            "binary": binary,
            "home": "/home/agent/.t3",
            "uid": AGENT_UID,
            "gid": AGENT_UID,
            "environment_id": env.environment_id,
            "session": {
                "label": "Orbit Gateway",
                "subject": format!("orbit-renew:{}:{}", env.id, env.cleanup_version),
                "scopes": RENEWAL_SCOPES,
                "ttl": ttl,
                "seal_to": seal_to,
            },
        },
        "receipt_expect": {
            "scopes": RENEWAL_SCOPES,
        },
    });
    Ok(Ok(PreparedReceiptStep {
        node_id: runtime.node_id,
        binary,
        step_spec,
    }))
}

/// The current agent folder versions of the recipe, for shifted and unshifted containers, as the Gateway's start publishes
/// them (`ORBIT_INSTANCE_AGENT_VERSION_*`); none when the recipe has no Instance folders.
fn current_agent_versions() -> Vec<String> {
    [
        "ORBIT_INSTANCE_AGENT_VERSION_SHIFTED",
        "ORBIT_INSTANCE_AGENT_VERSION_UNSHIFTED",
    ]
    .into_iter()
    .filter_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|version| !version.is_empty())
    })
    .collect()
}

/// The server program of a container whose agent folder is `agent_version`, as `ConnRenewalPlan` and the agent folder plan
/// place it: `<agent folder>/<version>/agent/<part>/<path>`, for the first agent part that is not node-only and names
/// `server_bin`. `None` when the recorded version is not a current one: a folder version is a digest that already differs
/// by the Node's shift, so it matches exactly one of the current versions.
fn renewal_binary(
    recipe: &Value,
    current: &[String],
    agent_version: &str,
    server_bin: &str,
) -> Option<String> {
    if agent_version.is_empty() || !current.iter().any(|version| version == agent_version) {
        return None;
    }
    let plain = |text: &str| {
        !text.is_empty()
            && !text
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
    };
    recipe["agent"].as_object()?.iter().find_map(|(part, pin)| {
        let path = pin["bin"][server_bin].as_str()?;
        (pin["node_only"] != true && plain(part) && plain(path))
            .then(|| format!("{AGENT_FOLDER}/{agent_version}/agent/{part}/{path}"))
    })
}

fn executor_unavailable() -> Answer {
    conflict(
        "conn.executor_unavailable",
        "The Instance's Node cannot run the session renewal on its executor.",
    )
}

async fn bind_receipt_plan(
    tx: &mut AnyTransaction<'_>,
    op_id: i64,
    node_id: i64,
    lock_key: &str,
    step_spec: Value,
) -> laravel::Result<()> {
    tx.query(
        "insert into operation_engine_steps
            (operation_id, name, node_id, action, target, \"after\", status, sends,
             budget_ms, resend_ms, optional, success, created_at, updated_at)
         values (?, ?, ?, ?, ?, '[]', 'pending', 0, 180000, 10000, 0, 'output', datetime('now'), datetime('now'))",
    )
    .bind(op_id)
    .bind(STEP_NAME)
    .bind(node_id)
    .bind(STEP_ACTION)
    .bind(node_id.to_string())
    .statement()
    .await?;

    let now = engine::now_ms();
    let deadline = now + BUDGET_SECONDS * 1000;
    let state = json!({
        "swamp_run_id": format!("engine-{op_id}"),
        "engine": {
            "owner": "rust",
            "start_pending": true,
            "admitted_ms": now,
            "budget_seconds": BUDGET_SECONDS,
            "deadline_ms": deadline,
            "receipt_plan": {
                "kind": KIND,
                "fence": lock_key,
                "steps": {
                    STEP_NAME: step_spec,
                },
            },
        },
    });
    tx.query("update operations set state = ?, sequence = sequence + 1, updated_at = datetime('now') where id = ?")
        .bind(state.to_string())
        .bind(op_id)
        .statement()
        .await?;
    Ok(())
}

fn not_instance(label: &str) -> Answer {
    conflict(
        "conn.environment_not_instance",
        &format!(
            "{label} is not the T3 server of a container Instance; its host renews its session."
        ),
    )
}

fn conflict(code: &'static str, detail: &str) -> Answer {
    error(StatusCode::CONFLICT, code, detail, json!({}))
}

pub(super) fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "http.500",
        "An unexpected error occurred.",
        json!({}),
    )
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("conn:environment:renew");

#[cfg(test)]
mod json_tests {
    use super::valid_json_body;

    #[test]
    fn validates_syntax_without_narrowing_phps_number_and_depth_limits() {
        let nested = |n| format!("{}1e9999{}", "[".repeat(n), "]".repeat(n));
        assert!(valid_json_body(nested(511).as_bytes()));
        assert!(!valid_json_body(nested(512).as_bytes()));
        assert!(valid_json_body(br#"{"escaped":"[\"\ud83d\ude00"}"#));
        assert!(!valid_json_body(br#"{"unpaired":"\ud800"}"#));
    }
}

#[cfg(test)]
mod binary_tests {
    use serde_json::json;

    use super::renewal_binary;

    fn recipe() -> serde_json::Value {
        json!({"agent": {
            "t3": {"bin": {"t3": "t3-0.1.7-linux-x64/t3"}},
            "grok": {"node_only": true, "bin": {"conn-server": "package/conn-server"}},
            "conn-server": {"bin": {"conn-server": "conn-server-0.7.1-linux-x64/conn-server"}},
            "odd": {"bin": {"evil": "../../etc/passwd"}},
        }})
    }

    #[test]
    fn places_the_server_program_of_a_current_agent_folder_only() {
        let current = ["aaa111".to_owned(), "bbb222".to_owned()];
        assert_eq!(
            renewal_binary(&recipe(), &current, "bbb222", "conn-server").as_deref(),
            Some(
                "/opt/orbit-agent/bbb222/agent/conn-server/conn-server-0.7.1-linux-x64/conn-server"
            ),
            "the node-only part is skipped"
        );
        assert_eq!(
            renewal_binary(&recipe(), &current, "aaa111", "t3").as_deref(),
            Some("/opt/orbit-agent/aaa111/agent/t3/t3-0.1.7-linux-x64/t3")
        );
        assert_eq!(
            renewal_binary(&recipe(), &current, "old999", "t3"),
            None,
            "a stale folder version"
        );
        assert_eq!(renewal_binary(&recipe(), &current, "", "t3"), None);
        assert_eq!(
            renewal_binary(&recipe(), &[], "aaa111", "t3"),
            None,
            "a recipe without Instance folders"
        );
        assert_eq!(
            renewal_binary(&recipe(), &current, "aaa111", "evil"),
            None,
            "a path that leaves its part"
        );
        assert_eq!(renewal_binary(&json!({}), &current, "aaa111", "t3"), None);
    }
}
