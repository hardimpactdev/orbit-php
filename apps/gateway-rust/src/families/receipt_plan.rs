//! Runs signed single-resource steps under the PHP-admitted Operation fence.
use orbit_executor_core::action::Action;
use serde_json::{Value, json};

use super::core_ops::analytics_enable;
use super::core_ops::analytics_update;
use super::core_ops::schedule_run;
use super::fleet::{cli_converge, conn_server_rollout, rollout};
use super::gateway::release;
use super::instance::seed_copy;
use super::instance::transfer;
use super::instance::{clone, create, migrate, restore};
use super::instance_fleet::power as instance_power;

use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, StepRow, WRITER, receipt_bound},
    families::node_tool::{agent_rekey, remove},
};

use super::instance_fleet::instance_finalize as finalize;

pub(super) enum Next {
    Step { name: String, spec: Value },
    Finish(Value),
    Fail(&'static str),
    FailObserved { code: &'static str, result: Value },
}

pub(super) type Planner = fn(&Value, &[StepRow]) -> laravel::Result<Next>;

fn plan(row: &OpRow, state: &Value) -> laravel::Result<Value> {
    let plan = state["engine"]["receipt_plan"].clone();
    let fence_bound = match plan.get("fence") {
        Some(Value::String(fence)) => row.lock_key.as_ref() == Some(fence),
        Some(Value::Null) if row.kind == "instance.deploy" && plan["dynamic"] == true => {
            row.lock_key.is_none()
                && serde_json::from_str::<Value>(&row.input).is_ok_and(|input| {
                    input["deployment"]["variant"] == "development" && input.get("origin").is_none()
                })
        }
        _ => false,
    };
    let run_matches = if let Some(run) = plan["native_run"].as_str() {
        row.kind == "instance.register"
            && uuid::Uuid::parse_str(run).is_ok()
            && state["swamp_run_id"] == run
    } else {
        state["swamp_run_id"] == format!("engine-{}", row.id)
    };
    if state["engine"]["owner"] != "rust"
        || !run_matches
        || plan["kind"] != row.kind
        || !fence_bound
    {
        return Err(engine::fail("engine.fence_missing"));
    }
    Ok(plan)
}

fn bound_step(plan: &Value, step: &StepRow, local: bool) -> bool {
    let spec = &plan["steps"][&step.name];
    if spec["action"] != step.action || spec["node"] != step.node_id || !spec["input"].is_object() {
        return false;
    }
    if local {
        return step.target == "gateway";
    }
    let node = step.node_id.to_string();
    if let Some(participants) = plan["participants"].as_array() {
        return step.node_id > 0
            && participants.contains(&json!(step.node_id))
            && spec["target"] == step.target
            && (step.target == node
                || (matches!(
                    step.action.as_str(),
                    "nft.table.ensure" | "nft.counter.read"
                ) && step
                    .target
                    .split_once(':')
                    .is_some_and(|(owner, _)| owner == node)));
    }
    plan["participants"].is_null()
        && (step.target == node
            || (plan["kind"] == "instance.sleep"
                && instance_power::is_sleep_step(step)
                && plan["fence"] == format!("instance:{}", step.target)
                && spec["target"] == step.target))
}

fn evidence(spec: &Value, stdout: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(stdout) else {
        return false;
    };
    let alternatives = spec["expect_one_of"].as_object();
    let exact = (spec["expect"] == true && value.is_object())
        || spec["expect"].as_object().is_some_and(|fields| {
            fields.iter().all(|(key, expected)| {
                if matches!(key.as_str(), "execute" | "execute_owner") {
                    let mask = if key == "execute_owner" { 0o100 } else { 0o111 };
                    return expected == true
                        && value["mode"]
                            .as_str()
                            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
                            .is_some_and(|mode| mode & mask != 0);
                }
                value.get(key) == Some(expected)
            })
        })
        || (spec["expect"].as_array().is_some_and(Vec::is_empty)
            && (alternatives.is_some_and(|fields| !fields.is_empty())
                || spec["counter_required"].is_object()
                || spec["counter_floor"].is_object()));
    exact
        && spec["guest_uuid"]
            .as_str()
            .is_none_or(|uuid| value["config"]["volatile.uuid"] == uuid)
        && spec["counter_required"]
            .as_object()
            .is_none_or(|required| counter(&value, &required["chain"], &required["rule"]).is_some())
        && spec["counter_floor"].as_object().is_none_or(|floor| {
            let Some(minimum) = floor.get("packets").and_then(Value::as_u64) else {
                return false;
            };
            counter(&value, &floor["chain"], &floor["rule"])
                .is_some_and(|packets| packets > minimum)
        })
        && alternatives.is_none_or(|fields| {
            fields.iter().all(|(key, options)| {
                options.as_array().is_some_and(|options| {
                    value
                        .get(key)
                        .is_some_and(|current| options.contains(current))
                })
            })
        })
}

fn process_operation(kind: &str) -> bool {
    matches!(
        kind,
        "process.create"
            | "process.update"
            | "process.start"
            | "process.stop"
            | "process.restart"
            | "process.upgrade"
            | "process.destroy"
    )
}

fn runtime_state(action: &str, data: &Value) -> Option<&'static str> {
    let (field, allowed): (_, &[_]) = match action {
        "systemd.unit.read"
        | "systemd.unit.ensure"
        | "systemd.unit.restart"
        | "systemd.unit.file.converge" => (
            "active_state",
            &[
                "active",
                "inactive",
                "failed",
                "activating",
                "deactivating",
                "reloading",
                "maintenance",
                "refreshing",
                "unknown",
            ],
        ),
        "docker.container.read"
        | "docker.container.ensure"
        | "docker.container.restart"
        | "docker.container.process.create"
        | "docker.container.process.replace" => (
            "status",
            &[
                "created",
                "running",
                "paused",
                "restarting",
                "removing",
                "exited",
                "dead",
                "absent",
                "unknown",
            ],
        ),
        _ => return None,
    };
    let state = data["runtime_state"]
        .as_str()
        .or_else(|| data[field].as_str())?;
    allowed.iter().copied().find(|value| *value == state)
}

fn last_process_state(steps: &[StepRow]) -> &'static str {
    steps
        .iter()
        .rev()
        .filter(|step| !step.name.starts_with("retire-"))
        .find_map(|step| {
            let data = serde_json::from_str(step.output.as_deref()?).ok()?;
            runtime_state(&step.action, &data)
        })
        .unwrap_or("unknown")
}

fn counter(value: &Value, chain: &Value, rule: &Value) -> Option<u64> {
    let chain = chain.as_str()?;
    let rule = rule.as_u64()?;
    let mut matching = value["counters"]
        .as_array()?
        .iter()
        .filter(|row| row["chain"] == chain && row["rule"].as_u64() == Some(rule));
    let count = matching.next()?["packets"].as_u64()?;
    matching.next().is_none().then_some(count)
}

fn previous<'a>(steps: &'a [StepRow], step: &StepRow, name: &Value) -> laravel::Result<&'a str> {
    steps
        .iter()
        .find(|other| other.id < step.id && name == &other.name && other.status == "done")
        .and_then(|other| other.output.as_deref())
        .ok_or_else(|| engine::fail("engine.evidence_missing"))
}

fn input_references(input_from: &Value) -> &[Value] {
    match input_from {
        Value::Null => &[],
        Value::Array(sources) => sources,
        source => std::slice::from_ref(source),
    }
}

/// Why a step's `input_from` or `expect_from` can never resolve, or `None` while it still can.
///
/// `prepare` fails both when the referenced step has not finished yet and when it finished without the value. The first
/// must wait for a later advance. The second never changes, so the advance loop fails the step with this code instead
/// of returning the error to the bus, which redelivers the same advance until the run budget.
fn unresolved_reference(spec: &Value, step: &StepRow, steps: &[StepRow]) -> Option<&'static str> {
    let input = input_references(&spec["input_from"]);
    let expect = &spec["expect_from"];
    input
        .iter()
        .map(|source| (source, true))
        .chain((!expect.is_null()).then_some((expect, false)))
        .find_map(|(source, text)| reference_error(source, text, step, steps))
}

fn reference_error(
    source: &Value,
    text: bool,
    step: &StepRow,
    steps: &[StepRow],
) -> Option<&'static str> {
    let Some(field) = source["field"].as_str() else {
        return Some("engine.order_invalid");
    };
    let matching: Vec<&StepRow> = steps
        .iter()
        .filter(|other| other.id < step.id && source["step"] == other.name)
        .collect();
    let Some(done) = matching.iter().find(|other| other.status == "done") else {
        let ended = |other: &&StepRow| matches!(other.status.as_str(), "failed" | "skipped");
        if !matching.is_empty() && matching.iter().all(ended) {
            return Some("engine.evidence_missing");
        }
        return None;
    };
    let Some(output) = done.output.as_deref() else {
        return Some("engine.evidence_missing");
    };
    let valid = serde_json::from_str::<Value>(output).is_ok_and(|data| {
        data.get(field).is_some_and(|value| {
            if text {
                value.is_string()
            } else {
                !value.is_null()
            }
        })
    });
    (!valid).then_some("engine.evidence_invalid")
}

fn local_resource(
    steps: &[StepRow],
    step: &StepRow,
    source: &Value,
    action: &str,
) -> laravel::Result<Value> {
    let source = steps
        .iter()
        .find(|other| {
            other.id < step.id
                && source == &other.name
                && other.status == "done"
                && other.node_id == step.node_id
                && other.action == action
        })
        .and_then(|other| other.output.as_deref())
        .ok_or_else(|| engine::fail("engine.evidence_missing"))?;
    serde_json::from_str(source).map_err(|_| engine::fail("engine.evidence_invalid"))
}

fn published_resource(plan: &Value, spec: &Value, step: &StepRow, steps: &[StepRow]) -> bool {
    let Some(parent) = spec["cleanup_if_published"].as_str() else {
        return false;
    };
    if spec["cleanup_after"] != parent {
        return false;
    }
    let order = &plan["steps"][parent];
    let create = &order["input"];
    let remove = &spec["input"];
    let same_resource = match step.action.as_str() {
        "netns.ensure" => {
            spec["namespace_from"] == parent
                && remove["path"].is_string()
                && create["path"] == remove["path"]
        }
        "ipv4.route.ensure" => {
            remove["target"]["kind"] == "bridge"
                && create["target"] == remove["target"]
                && spec["bridge_from"].is_string()
                && order["bridge_from"] == spec["bridge_from"]
                && remove["destination"].is_string()
                && create["destination"] == remove["destination"]
        }
        _ => false,
    };
    same_resource
        && create["state"] == "present"
        && remove["state"] == "absent"
        && remove["owner"].is_string()
        && create["owner"] == remove["owner"]
        && steps.iter().any(|other| {
            other.id < step.id
                && other.name == parent
                && other.node_id == step.node_id
                && other.action == step.action
                && other.first_order_expires_ms.is_some()
                && matches!(other.status.as_str(), "done" | "failed")
        })
}

fn bind_network_resources(
    spec: &mut Value,
    step: &StepRow,
    steps: &[StepRow],
) -> laravel::Result<()> {
    if !spec["namespace_from"].is_null() {
        let observed = local_resource(steps, step, &spec["namespace_from"], "netns.ensure")?;
        let (Some(device), Some(inode)) = (observed["device"].as_u64(), observed["inode"].as_u64())
        else {
            return Err(engine::fail("engine.evidence_invalid"));
        };
        if observed["state"] != "present" || inode == 0 {
            return Err(engine::fail("engine.evidence_invalid"));
        }
        let input = &mut spec["input"];
        if step.action == "netns.ensure" && input["state"] == "absent" && input["from"].is_null() {
            input["from"] = json!({"device": device, "inode": inode});
        } else {
            let pin = match step.action.as_str() {
                "veth.pair.ensure" | "tcp.connect.read" | "http.probe" => &mut input["namespace"],
                "ipv4.address.ensure" => &mut input["target"]["namespace"],
                "ipv4.route.ensure" if input["target"]["kind"] == "namespace_veth" => {
                    &mut input["target"]["namespace"]
                }
                _ => return Err(engine::fail("engine.order_invalid")),
            };
            let pin = pin
                .as_object_mut()
                .ok_or_else(|| engine::fail("engine.order_invalid"))?;
            if !pin.get("path").is_some_and(Value::is_string)
                || !pin.get("owner").is_some_and(Value::is_string)
                || pin.contains_key("device")
                || pin.contains_key("inode")
            {
                return Err(engine::fail("engine.order_invalid"));
            }
            pin.insert("device".into(), json!(device));
            pin.insert("inode".into(), json!(inode));
        }
    }
    if !spec["bridge_from"].is_null() {
        let observed = local_resource(steps, step, &spec["bridge_from"], "bridge.link.read")?;
        let input = &mut spec["input"];
        let bridge = match step.action.as_str() {
            "veth.pair.ensure" => &mut input["bridge"],
            "ipv4.route.ensure" if input["target"]["kind"] == "bridge" => &mut input["target"],
            _ => return Err(engine::fail("engine.order_invalid")),
        };
        if !bridge.is_object()
            || !bridge["ifindex"].is_null()
            || !bridge["interface"].is_string()
            || !bridge["address"].is_string()
            || bridge["interface"] != observed["interface"]
            || bridge["address"] != observed["address"]
        {
            return Err(engine::fail("engine.order_invalid"));
        }
        let ifindex = observed["ifindex"]
            .as_u64()
            .filter(|value| (1..=u64::from(u32::MAX)).contains(value))
            .ok_or_else(|| engine::fail("engine.evidence_invalid"))?;
        bridge["ifindex"] = json!(ifindex);
    }
    if !spec["pair_from"].is_null() {
        let observed = local_resource(steps, step, &spec["pair_from"], "veth.pair.ensure")?;
        let (Some(host), Some(peer)) = (
            observed["host_ifindex"].as_u64(),
            observed["peer_ifindex"].as_u64(),
        ) else {
            return Err(engine::fail("engine.evidence_invalid"));
        };
        if observed["state"] != "present"
            || !(1..=u64::from(u32::MAX)).contains(&host)
            || !(1..=u64::from(u32::MAX)).contains(&peer)
        {
            return Err(engine::fail("engine.evidence_invalid"));
        }
        let input = &mut spec["input"];
        match step.action.as_str() {
            "veth.pair.ensure" if input["state"] == "absent" && input["from"].is_null() => {
                input["from"] = json!({"host_ifindex":host,"peer_ifindex":peer});
            }
            "ipv4.address.ensure"
                if input["target"].is_object() && input["target"]["ifindex"].is_null() =>
            {
                input["target"]["ifindex"] = json!(peer);
            }
            "ipv4.route.ensure"
                if input["target"]["kind"] == "namespace_veth"
                    && input["target"]["ifindex"].is_null() =>
            {
                input["target"]["ifindex"] = json!(peer);
            }
            _ => return Err(engine::fail("engine.order_invalid")),
        }
    }
    if !spec["counter_from"].is_null() {
        let request = &spec["counter_from"];
        if step.action != "nft.counter.read"
            || !steps
                .iter()
                .any(|other| other.name == request["step"] && other.target == step.target)
        {
            return Err(engine::fail("engine.order_invalid"));
        }
        let observed = local_resource(steps, step, &request["step"], "nft.counter.read")?;
        let packets = counter(&observed, &request["chain"], &request["rule"])
            .ok_or_else(|| engine::fail("engine.evidence_invalid"))?;
        spec["counter_floor"] =
            json!({"chain":request["chain"],"rule":request["rule"],"packets":packets});
    }
    if !spec["counter_required"].is_null() && step.action != "nft.counter.read" {
        return Err(engine::fail("engine.order_invalid"));
    }
    Ok(())
}

fn prepare(spec: &Value, step: &StepRow, steps: &[StepRow]) -> laravel::Result<Option<Value>> {
    if spec["require_done"].as_array().is_some_and(|names| {
        names.iter().any(|name| {
            !steps
                .iter()
                .any(|prior| prior.id < step.id && name == &prior.name && prior.status == "done")
        })
    }) {
        return Ok(None);
    }
    let mut spec = spec.clone();
    let when = &spec["when"];
    if !when.is_null() {
        let output = previous(steps, step, &when["step"])?;
        let matches = if when["changed"] == true {
            output
                .parse::<u32>()
                .map_err(|_| engine::fail("engine.evidence_invalid"))?
                != 0
        } else {
            evidence(when, output)
        };
        if !matches {
            return Ok(None);
        }
    }
    apply_input_from(&mut spec, step, steps)?;
    let source = &spec["expect_from"];
    if !source.is_null() {
        let output = previous(steps, step, &source["step"])?;
        let data = serde_json::from_str::<Value>(output)
            .map_err(|_| engine::fail("engine.evidence_invalid"))?;
        let key = source["field"]
            .as_str()
            .ok_or_else(|| engine::fail("engine.order_invalid"))?
            .to_owned();
        let expected = data
            .get(&key)
            .filter(|value| !value.is_null())
            .ok_or_else(|| engine::fail("engine.evidence_invalid"))?;
        spec["expect"][key] = expected.clone();
    }
    bind_network_resources(&mut spec, step, steps)?;
    Ok(Some(spec))
}

/// `input_from`: one `{step, field, target}`, or a list of them, each copying a string field of an earlier step's output into
/// the order's input. A `target` with a dot (`expect.id`) names a field of an object in the input.
fn apply_input_from(spec: &mut Value, step: &StepRow, steps: &[StepRow]) -> laravel::Result<()> {
    let sources = input_references(&spec["input_from"]).to_vec();
    for source in sources {
        let output = previous(steps, step, &source["step"])?;
        let data = serde_json::from_str::<Value>(output)
            .map_err(|_| engine::fail("engine.evidence_invalid"))?;
        let key = source["field"]
            .as_str()
            .ok_or_else(|| engine::fail("engine.order_invalid"))?;
        let target = source["target"]
            .as_str()
            .filter(|target| !target.is_empty() && target.split('.').all(|part| !part.is_empty()))
            .ok_or_else(|| engine::fail("engine.order_invalid"))?;
        let value = data[key]
            .as_str()
            .ok_or_else(|| engine::fail("engine.evidence_invalid"))?;
        let mut slot = &mut spec["input"];
        for part in target.split('.') {
            if !slot.is_object() {
                *slot = json!({});
            }
            slot = &mut slot[part];
        }
        *slot = json!(value);
    }
    Ok(())
}

fn delay_due(spec: &Value, step: &StepRow, steps: &[StepRow]) -> laravel::Result<Option<i64>> {
    let Some(prior) = spec["delay_after"].as_str() else {
        return Ok(None);
    };
    let done = steps
        .iter()
        .find(|other| other.id < step.id && other.name == prior && other.status == "done")
        .and_then(|other| other.done_ms)
        .ok_or_else(|| engine::fail("engine.evidence_missing"))?;
    let delay = spec["delay_ms"]
        .as_i64()
        .filter(|ms| (1..=300_000).contains(ms))
        .ok_or_else(|| engine::fail("engine.order_invalid"))?;
    Ok(Some(done.saturating_add(delay)))
}

fn cleanup_only(spec: &Value) -> bool {
    spec["cleanup_only"] == true || spec["only_before"].is_string()
}

fn skip_failed_conn_server_node(step: &StepRow, steps: &[StepRow], cleanup: bool) -> bool {
    step.status == "pending"
        && !cleanup
        && steps
            .iter()
            .any(|other| other.node_id == step.node_id && other.status == "failed")
}

fn reads_outside_journal(action: &str, spec: &Value) -> bool {
    action
        .parse::<Action>()
        .is_ok_and(|action| action.outside_journal(&spec["input"]))
}

fn journaled_publication(step: &StepRow, spec: &Value) -> bool {
    step.first_order_expires_ms.is_some() && !reads_outside_journal(&step.action, spec)
}

fn read_deadline(step: &StepRow, spec: &Value, operation_deadline: Option<i64>) -> Option<i64> {
    if step.node_id <= 0 || !reads_outside_journal(&step.action, spec) {
        return None;
    }
    let budget = step.first_sent_ms?.saturating_add(step.budget_ms);
    Some(budget.min(operation_deadline.unwrap_or(budget)))
}

fn read_timeout(spec: &Value) -> receipt_bound::Receipt {
    let code = if !spec["poll_while"].is_null() {
        "engine.poll_timed_out"
    } else if spec["migrate"] == "boot-systemd" {
        "instance.migrate_guest_boot_timeout"
    } else if spec["seed"].is_object() {
        "instance.seed_read_timed_out"
    } else {
        "engine.step_budget_exceeded"
    };
    receipt_bound::Receipt::Failed { code: code.into() }
}

pub(super) async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    advance_plan(id, deadline, None).await
}

pub(super) async fn advance_plan(
    id: i64,
    deadline: bool,
    planner: Option<Planner>,
) -> laravel::Result<()> {
    advance_with_transport(id, deadline, planner, read, engine::schedule_deadline).await
}

async fn advance_with_transport(
    id: i64,
    deadline: bool,
    planner: Option<Planner>,
    mut read: impl AsyncFnMut(i64, &StepRow, &Value, ReadContext) -> laravel::Result<bool>,
    mut schedule_deadline: impl AsyncFnMut(i64, &str, i64, i64) -> laravel::Result<()>,
) -> laravel::Result<()> {
    loop {
        let work = {
            let _writer = WRITER.lock().await;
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
            let plan = plan(&row, &state)?;
            if (plan["dynamic"] == true) != planner.is_some() {
                return Err(engine::fail("engine.plan_mismatch"));
            }
            let sleep_graph = row.kind == "instance.sleep"
                && serde_json::from_str::<Value>(&row.input)
                    .is_ok_and(|input| input["sleep_plan"].is_object());
            let analytics = row.kind == analytics_enable::KIND;
            if analytics {
                analytics_enable::assert_hold(&mut tx, &row).await?;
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
            } else if state["engine"]["start_pending"] == true {
                state["engine"]["start_pending"] = json!(false);
                engine::change(&mut tx, id, false, "state=?", vec![state.clone()]).await?;
            }
            let mut steps = engine::steps(&mut tx, id).await?;
            apply_journal(&mut tx, id, &state, &plan, &mut steps).await?;
            if steps.is_empty() && planner.is_none() {
                return Err(engine::fail("engine.steps_missing"));
            }
            let operation_deadline = state["engine"]["deadline_ms"].as_i64();
            let timed_out = operation_deadline.is_some_and(|at| now >= at);
            let conn_rollout = row.kind == conn_server_rollout::KIND;
            let stop = timed_out
                || row.cancel_requested_at.is_some()
                || (!conn_rollout
                    && steps
                        .iter()
                        .any(|step| step.status == "failed" && step.optional == 0));
            let seed = row.kind == seed_copy::KIND;
            let transferring = row.kind == transfer::KIND;
            let migrating = row.kind == migrate::KIND;
            let cloning = row.kind == clone::KIND;
            let creating = row.kind == create::KIND;
            if seed && !stop && seed_copy::expand_release(&mut tx, &row, &steps, &mut state).await?
            {
                engine::change(&mut tx, id, false, "state=?", vec![state]).await?;
                tx.commit().await?;
                continue;
            }
            let instance_finalize = row.kind == finalize::KIND;
            if instance_finalize
                && let Some(index) = steps
                    .iter()
                    .position(|step| finalize::skip_probe(&steps, step))
            {
                engine::step_update(
                    &mut tx,
                    steps[index].id,
                    "status='skipped', done_ms=?",
                    vec![json!(now)],
                )
                .await?;
                steps[index].status = "skipped".into();
            }
            let settled = instance_finalize
                .then(|| finalize::result(&steps))
                .flatten();
            let fleet_rollout = row.kind == rollout::KIND;
            let fleet_cli = row.kind == cli_converge::KIND;
            let spec = |step: &StepRow| &plan["steps"][&step.name];
            // A handoff check's planner also cleans up when the run stops: it stops a unit that may still run and clears the scratch.
            let rollback = (row.kind == "instance.rollback" && !plan["intent"].is_null())
                || (matches!(row.kind.as_str(), "tasks.check" | "instance.mail_update")
                    && plan["dynamic"] == true);
            let cleanup = |step: &StepRow| {
                if rollback && spec(step)["rollback_recovery"] == true {
                    return true;
                }
                if let Some(switch) = spec(step)["rollback_from"].as_str() {
                    return steps.iter().any(|other| {
                        other.name == switch && other.first_order_expires_ms.is_some()
                    }) && spec(step)["rollback_until"]
                        .as_str()
                        .is_some_and(|verified| {
                            steps
                                .iter()
                                .any(|other| other.name == verified && other.status != "done")
                        });
                }
                if sleep_graph
                    && steps.iter().any(|other| {
                        instance_power::is_sleep_step(other)
                            && (other.status == "done"
                                || other.error_code.as_deref()
                                    == Some("instance.container_sleep_incomplete"))
                    })
                {
                    return false;
                }
                (published_resource(&plan, spec(step), step, &steps)
                    || spec(step)["cleanup_after"].as_str().is_some_and(|parent| {
                        steps.iter().any(|other| {
                            other.name == parent
                                && (other.status == "done"
                                    || (spec(step)["cleanup_published"] == true
                                        && other.first_order_expires_ms.is_some())
                                    || (spec(step)["cleanup_after_failed_write"] == true
                                        && other.status == "failed"
                                        && other.first_order_expires_ms.is_some()))
                        })
                    }))
                    && spec(step)["only_before"].as_str().is_none_or(|guard| {
                        steps.iter().any(|other| {
                            other.name == guard && other.first_order_expires_ms.is_none()
                        })
                    })
                    && spec(step)["before_cutover"].as_str().is_none_or(|guard| {
                        steps.iter().any(|other| {
                            other.name == guard
                                && (transferring && other.status != "done"
                                    || migrating && other.first_order_expires_ms.is_none())
                        })
                    })
                    && (spec(step)["requires_route_restore"] != true
                        || transferring && transfer::route_restored(&steps)
                        || migrating && migrate::route_restored(&steps))
            };
            // Cleanup may start after the Operation deadline and still has its own budget.
            let read_due = |step: &StepRow| {
                read_deadline(
                    step,
                    spec(step),
                    operation_deadline.filter(|_| !cleanup(step)),
                )
            };
            if let Some(step) = steps
                .iter()
                .find(|step| step.status == "sent" && read_due(step).is_some_and(|due| now >= due))
            {
                receipt_bound::record(&mut tx, step, read_timeout(spec(step))).await?;
                tx.commit().await?;
                continue;
            }
            // A cleanup step outlives the Operation deadline and a journaled write has no read deadline, so its own budget is
            // the one bound left: past it the step fails, typed, and the run ends. Before, a cleanup order that was never
            // published (or never answered) resent forever and the Operation never ended.
            if let Some(step) = steps.iter().find(|step| {
                step.status == "sent"
                    && step.node_id > 0
                    && cleanup(step)
                    && !reads_outside_journal(&step.action, spec(step))
                    && !seed
                    && !(transferring && transfer::is_local(step))
                    && step
                        .first_sent_ms
                        .is_some_and(|first| now >= first.saturating_add(step.budget_ms))
            }) {
                let code = if step.first_order_expires_ms.is_none() {
                    "engine.order_unpublished"
                } else {
                    "engine.step_budget_exceeded"
                };
                receipt_bound::record(
                    &mut tx,
                    step,
                    receipt_bound::Receipt::Failed { code: code.into() },
                )
                .await?;
                tx.commit().await?;
                continue;
            }
            let waiting = steps.iter().find(|step| {
                step.status == "sent"
                    && (!stop
                        || journaled_publication(step, spec(step))
                        || cleanup(step)
                        || transferring && transfer::is_local(step)
                        || project_script(&row.kind, step))
            });
            if let Some(step) = waiting.filter(|step| transferring && transfer::is_local(step)) {
                if stop {
                    if !transfer::relay_active(id) {
                        receipt_bound::record(
                            &mut tx,
                            step,
                            receipt_bound::Receipt::Failed {
                                code: "instance.transfer_archive_stopped".into(),
                            },
                        )
                        .await?;
                        tx.commit().await?;
                        continue;
                    }
                    transfer::stop_relay(id);
                }
                if transfer::relay_active(id) {
                    tx.commit().await?;
                    drop(_writer);
                    schedule_deadline(id, &step.name, step.sends, now + 10_000).await?;
                    return Ok(());
                }
            }
            if let Some(step) = waiting.filter(|step| {
                sleep_graph
                    && deadline
                    && journaled_publication(step, spec(step))
                    && (stop || step.resend_at_ms.is_some_and(|at| now >= at))
            }) {
                // A sleep graph never repeats a published write. The next deadline reads the same
                // order, while a late receipt can still settle it immediately.
                let due = now + 10_000;
                engine::step_update(&mut tx, step.id, "resend_at_ms=?", vec![json!(due)]).await?;
                tx.commit().await?;
                drop(_writer);
                return engine::schedule_deadline(
                    id,
                    &format!("reconcile-{}", step.name),
                    now / 1000,
                    due,
                )
                .await;
            }
            if let Some(step) = waiting.filter(|step| {
                seed && journaled_publication(step, spec(step))
                    && (stop
                        || step
                            .first_sent_ms
                            .is_some_and(|first| now >= first + step.budget_ms))
            }) {
                // A delivered push may still be open. Keep the seed hold and ask PHP to
                // consult the actual Node's journal again without issuing another order.
                tx.commit().await?;
                drop(_writer);
                schedule_deadline(
                    id,
                    &format!("reconcile-{}", step.name),
                    step.sends,
                    now + 10_000,
                )
                .await?;
                return Ok(());
            }
            let next = match waiting {
                _ if settled.is_some() => None,
                Some(step)
                    if (!stop || cleanup(step) || project_script(&row.kind, step))
                        && deadline
                        && step.resend_at_ms.is_some_and(|at| now >= at) =>
                {
                    Some(step)
                }
                Some(_) => None,
                None => steps.iter().find(|step| {
                    step.status == "pending"
                        && if stop {
                            cleanup(step)
                        } else {
                            !cleanup_only(spec(step))
                                && spec(step)["rollback_from"].is_null()
                                && spec(step)["before_cutover"].is_null()
                                && (!creating || spec(step)["cleanup_after"].is_null())
                        }
                }),
            };
            if fleet_rollout || fleet_cli {
                let ending = waiting.is_none() && stop;
                let by = if ending && timed_out {
                    Some("operation.timed_out")
                } else if ending && row.cancel_requested_at.is_some() {
                    Some("operation.cancelled")
                } else {
                    None
                };
                if fleet_rollout {
                    rollout::checkpoint(&mut tx, &row, &mut state, &steps, by).await?;
                } else {
                    cli_converge::checkpoint(&mut tx, &row, &mut state, &steps, by).await?;
                }
            }
            let work = if let Some(step) = next {
                if conn_rollout && skip_failed_conn_server_node(step, &steps, cleanup(step)) {
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='skipped', done_ms=?",
                        vec![json!(now)],
                    )
                    .await?;
                    tx.commit().await?;
                    continue;
                }
                if fleet_rollout && !rollout::admit_node(&mut tx, &row, step).await? {
                    tx.commit().await?;
                    continue;
                }
                if sleep_graph
                    && step.first_order_expires_ms.is_none()
                    && !instance_power::runtime_matches(&mut tx, &row).await?
                {
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='failed', done_ms=?, error_code='instance.sleep_target_changed'",
                        vec![json!(now)],
                    )
                    .await?;
                    tx.commit().await?;
                    continue;
                }
                let spec = spec(step);
                let power =
                    super::core_ops::container_schedule_power_plan(&row.kind, &row.input, &state)
                        && step.name == "power-transition"
                        && row.kind.strip_prefix("instance.") == Some(step.action.as_str())
                        && row.lock_key.as_deref()
                            == Some(format!("instance:{}", step.target).as_str())
                        && spec["target"] == step.target;
                if fleet_cli && !cli_converge::admit_node(&mut tx, &row, step, spec).await? {
                    tx.commit().await?;
                    continue;
                }
                let restore = row.kind == restore::KIND;
                let local = analytics && step.node_id == 0;
                let gateway =
                    (analytics || restore || transferring || migrating || cloning || creating)
                        && step.node_id == 0;
                if step.status == "pending"
                    && let Some(at) = spec["not_before_ms"].as_i64().filter(|at| *at > now)
                {
                    let at = at.min(state["engine"]["deadline_ms"].as_i64().unwrap_or(at));
                    tx.commit().await?;
                    drop(_writer);
                    return schedule_deadline(id, &step.name, 0, at).await;
                }
                if !(bound_step(&plan, step, gateway)
                    || (planner.is_some()
                        && spec["action"] == step.action
                        && spec["node"] == step.node_id
                        && step.target == target(spec, step.node_id)
                        && spec["input"].is_object())
                    || (power
                        && spec["action"] == step.action
                        && spec["node"] == step.node_id
                        && spec["input"].is_object()))
                {
                    return Err(engine::fail("engine.order_invalid"));
                }
                if let Some(parent) = spec["requires"].as_str() {
                    let prerequisite = steps
                        .iter()
                        .find(|other| other.name == parent)
                        .ok_or_else(|| engine::fail("engine.steps_missing"))?;
                    if prerequisite.status != "done" {
                        engine::step_update(
                            &mut tx,
                            step.id,
                            "status='failed', done_ms=?, error_code='engine.prerequisite_failed'",
                            vec![json!(now)],
                        )
                        .await?;
                        tx.commit().await?;
                        continue;
                    }
                }
                let mut order = spec.clone();
                if !spec["cleanup_if_published"].is_null() {
                    if !published_resource(&plan, spec, step, &steps) {
                        return Err(engine::fail("engine.order_invalid"));
                    }
                    if steps.iter().any(|other| {
                        spec["namespace_from"] == other.name && other.status == "failed"
                    }) {
                        order["namespace_from"] = Value::Null;
                    }
                }
                let prepared = match prepare(&order, step, &steps) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let Some(code) = unresolved_reference(&order, step, &steps)
                            .filter(|_| step.first_order_expires_ms.is_none())
                        else {
                            return Err(error);
                        };
                        engine::step_update(
                            &mut tx,
                            step.id,
                            "status='failed', done_ms=?, error_code=?, resend_at_ms=null",
                            vec![json!(now), json!(code)],
                        )
                        .await?;
                        tx.commit().await?;
                        continue;
                    }
                };
                let prepared = if analytics && !local {
                    match analytics_enable::prepare_host(&row, step, &steps, prepared) {
                        Err(_) if step.first_order_expires_ms.is_none() => {
                            analytics_enable::fail_preparation(&mut tx, step.id, now).await?;
                            tx.commit().await?;
                            continue;
                        }
                        prepared => prepared?,
                    }
                } else {
                    prepared
                };
                let Some(mut spec) = prepared else {
                    if step.status != "pending" {
                        return Err(engine::fail("engine.order_invalid"));
                    }
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='skipped', done_ms=?",
                        vec![json!(now)],
                    )
                    .await?;
                    tx.commit().await?;
                    continue;
                };
                if transferring || migrating && spec["transfer"] == "caddy" {
                    transfer::resolve(step, &mut spec, &steps)?;
                }
                if migrating {
                    if let Err(error) = migrate::resolve(step, &mut spec, &steps) {
                        if step.first_order_expires_ms.is_some() {
                            return Err(error);
                        }
                        engine::step_update(
                            &mut tx,
                            step.id,
                            "status='failed', done_ms=?, error_code=?, resend_at_ms=null",
                            vec![
                                json!(now),
                                json!("instance.migrate_checkout_binding_invalid"),
                            ],
                        )
                        .await?;
                        tx.commit().await?;
                        continue;
                    }
                    if migrate::is_restoration(step) {
                        spec["restored"] = json!(migrate::recovery_ready(&steps));
                    }
                }
                if seed && !seed_copy::resolve(&row, &steps, step, &mut spec)? {
                    if step.first_order_expires_ms.is_some() {
                        return Err(engine::fail("instance.seed_plan_changed"));
                    }
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='skipped', done_ms=?",
                        vec![json!(now)],
                    )
                    .await?;
                    tx.commit().await?;
                    continue;
                }
                if let Some(due) = delay_due(&spec, step, &steps)?.filter(|due| now < *due) {
                    tx.commit().await?;
                    drop(_writer);
                    return schedule_deadline(id, &step.name, 0, due).await;
                }
                if spec["rollback_from"].is_string() {
                    // A normal read can still answer after cancellation. Once restoration starts, that
                    // old attempt cannot prove the switched link or the new run.
                    for abandoned in steps.iter().filter(|candidate| {
                        candidate.status == "sent"
                            && candidate.first_order_expires_ms.is_none()
                            && plan["steps"][&candidate.name]["rollback_from"].is_null()
                    }) {
                        engine::step_update(
                            &mut tx,
                            abandoned.id,
                            "status='skipped', done_ms=?",
                            vec![json!(now)],
                        )
                        .await?;
                    }
                }
                if row.kind == "node.remove" {
                    let Some(input) = remove::guard_input(id, step, &spec, &plan, &steps) else {
                        engine::step_update(
                            &mut tx,
                            step.id,
                            "status='failed', done_ms=?, error_code='engine.evidence_mismatch'",
                            vec![json!(now)],
                        )
                        .await?;
                        tx.commit().await?;
                        continue;
                    };
                    spec["input"] = input;
                }
                if row.kind == conn_server_rollout::KIND && step.action == "http.probe" {
                    spec["conn_server_health"] = json!(true);
                }
                if fleet_rollout || fleet_cli {
                    let prepared = if fleet_rollout {
                        rollout::prepare(&mut spec, step, &steps)
                    } else {
                        cli_converge::prepare(&mut spec, step, &steps)
                    };
                    match prepared {
                        Some(true) => {}
                        Some(false) => {
                            engine::step_update(
                                &mut tx,
                                step.id,
                                "status='skipped', done_ms=?",
                                vec![json!(now)],
                            )
                            .await?;
                            tx.commit().await?;
                            continue;
                        }
                        None => {
                            engine::step_update(
                                &mut tx,
                                step.id,
                                "status='failed', done_ms=?, error_code='engine.evidence_mismatch'",
                                vec![json!(now)],
                            )
                            .await?;
                            tx.commit().await?;
                            continue;
                        }
                    }
                }
                if journaled_publication(step, &spec)
                    && !receipt_bound::within_replay_window(
                        step.first_order_expires_ms,
                        now + engine::EXPIRES_AFTER_MS as i64,
                    )
                {
                    engine::step_update(&mut tx, step.id, "resend_at_ms=null", vec![]).await?;
                    None
                } else {
                    let cleanup = cleanup(step);
                    let mut step = step.clone();
                    step.sends += 1;
                    step.status = "sent".into();
                    step.first_sent_ms.get_or_insert(now);
                    let budget =
                        read_deadline(&step, &spec, operation_deadline.filter(|_| !cleanup));
                    let resend_at = now + step.resend_ms;
                    step.resend_at_ms = Some(resend_at.min(budget.unwrap_or(resend_at)));
                    engine::step_update(&mut tx, step.id,
                        "status='sent', sends=?, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
                        vec![json!(step.sends), json!(now), json!(step.resend_at_ms)]).await?;
                    crate::engine::change(
                        &mut tx,
                        id,
                        false,
                        "current_step=?",
                        vec![json!(step.name)],
                    )
                    .await?;
                    let schedule_probe = (row.kind == schedule_run::KIND
                        && step.action == "systemd.transient.exec.read")
                        .then_some((
                            stop,
                            state["engine"]["receipt_publication"]["expires_ms"]
                                .as_i64()
                                .is_some_and(|expiry| now >= expiry),
                        ));
                    let finalize_probe = instance_finalize
                        .then(|| finalize::probe_deadline(&steps, &step))
                        .flatten();
                    let external = project_script(&row.kind, &step);
                    let process_runtime =
                        process_operation(&row.kind) && !step.name.starts_with("retire-");
                    let context = (restore
                        || cloning
                        || creating
                        || spec["transfer_preparation"].is_object())
                    .then(|| {
                        let input: Value =
                            serde_json::from_str(&row.input).map_err(engine::fail)?;
                        Ok::<_, laravel::Error>((input, restore::outputs(&steps)))
                    })
                    .transpose()?;
                    Some((
                        step,
                        spec,
                        ReadContext {
                            budget,
                            schedule_probe,
                            retained_release: row.kind == release::KIND,
                            finalize_probe,
                            project_script: external,
                            process_runtime,
                        },
                        plan["fence"].as_str().map(str::to_owned),
                        local.then_some((row, steps)),
                        cloning,
                        creating,
                        context,
                    ))
                }
            } else {
                let completed = steps.iter().all(|step| {
                    matches!(step.status.as_str(), "done" | "failed" | "skipped")
                        || cleanup_only(spec(step))
                        || spec(step)["rollback_from"].is_string()
                        || spec(step)["before_cutover"].is_string()
                        || creating && spec(step)["cleanup_after"].is_string()
                });
                if waiting.is_none() && (stop || completed || settled.is_some()) {
                    let failed = steps.iter().find(|step| {
                        step.status == "failed"
                            && spec(step)["ignore_failure"] != true
                            && (!(fleet_rollout || instance_finalize || planner.is_some())
                                || step.optional == 0)
                    });
                    let mut planner_error = None;
                    if let Some(planner) = planner.filter(|_| !stop || rollback) {
                        let mut input: Value = serde_json::from_str(&row.input)
                            .map_err(|_| engine::fail("engine.plan_input_invalid"))?;
                        if let Some(fields) = plan["intent"].as_object() {
                            let input = input
                                .as_object_mut()
                                .ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
                            input.extend(fields.clone());
                        }
                        if rollback && stop {
                            input["rollback_stopping"] = json!(true);
                        }
                        match planner(&input, &steps)? {
                            Next::Step { name, mut spec } => {
                                if rollback && stop {
                                    spec["rollback_recovery"] = json!(true);
                                }
                                append_step(&mut tx, &row, &mut state, &name, spec).await?;
                                tx.commit().await?;
                                continue;
                            }
                            Next::Finish(result) => state["engine"]["receipt_result"] = result,
                            Next::Fail(code) => planner_error = Some(code),
                            Next::FailObserved { code, result } => {
                                state["engine"]["receipt_result"] = result;
                                planner_error = Some(code);
                            }
                        }
                    }
                    state["engine"]["receipt_plan"]["steps"] = Value::Null;
                    if planner.is_some() {
                        state["engine"]["receipt_plan"]["intent"] = Value::Null;
                    }
                    state["engine"]["receipt_publication"] = Value::Null;
                    state["engine"]["receipt_journal"] = Value::Null;
                    state["engine"]["finished_ms"] = json!(now);
                    if let Some(result) = &settled {
                        if instance_finalize {
                            state["engine"]["finalize_result"] = result.clone();
                        } else {
                            state["engine"]["restart_result"] = result.clone();
                        }
                        for step in steps.iter().filter(|step| step.status == "pending") {
                            engine::step_update(
                                &mut tx,
                                step.id,
                                "status='skipped', done_ms=?",
                                vec![json!(now)],
                            )
                            .await?;
                        }
                    }
                    let retained_refusal = row.kind == release::KIND
                        && !stop
                        && completed
                        && release::refusal(&row, &steps);
                    state["engine"]["receipt_outcome"] = json!({
                        "status": if timed_out { "failed" }
                            else if row.cancel_requested_at.is_some() { "cancelled" }
                            else if row.kind == release::KIND || (failed.is_some() && settled.is_none()) || planner_error.is_some() { "failed" }
                            else { "succeeded" },
                        "retained_refusal": retained_refusal,
                        "timed_out": timed_out,
                        "failed_step": failed.map(|step| step.name.as_str()),
                        "published": steps.iter().any(|step| journaled_publication(step, spec(step))),
                    });
                    if let Some(code) = planner_error {
                        state["engine"]["receipt_outcome"]["error_code"] = json!(code);
                    }
                    if process_operation(&row.kind)
                        && state["engine"]["receipt_outcome"]["status"] != "succeeded"
                    {
                        state["engine"]["receipt_outcome"]["state"] =
                            json!(last_process_state(&steps));
                    }
                    if cloning && state["engine"]["receipt_outcome"]["status"] == "succeeded" {
                        let input: Value =
                            serde_json::from_str(&row.input).map_err(engine::fail)?;
                        state["engine"]["receipt_outcome"]["result"] =
                            clone::report(&input, &restore::outputs(&steps))?;
                    }
                    if creating && state["engine"]["receipt_outcome"]["status"] == "succeeded" {
                        let input: Value =
                            serde_json::from_str(&row.input).map_err(engine::fail)?;
                        state["engine"]["receipt_outcome"]["result"] =
                            create::report(&input, &restore::outputs(&steps))?;
                    }
                    if migrating {
                        let input: Value =
                            serde_json::from_str(&row.input).map_err(engine::fail)?;
                        let success = state["engine"]["receipt_outcome"]["status"] == "succeeded";
                        let node = input["node_id"].as_i64().ok_or_else(|| {
                            engine::fail("instance.migrate_checkout_binding_invalid")
                        })?;
                        state["engine"]["receipt_outcome"]["result"] =
                            migrate::report(&input, &steps, success, node)?;
                    }
                    if seed {
                        state["engine"]["receipt_outcome"]["targets"] =
                            json!(seed_copy::reports(&row, &steps)?);
                    }
                    // A failed serving-release env:sync rolls nothing back: the result names the files it wrote and those it did not.
                    if row.kind == "instance.sync_environment"
                        && planner.is_some()
                        && state["engine"]["receipt_outcome"]["status"] == "failed"
                    {
                        let input: Value =
                            serde_json::from_str(&row.input).map_err(engine::fail)?;
                        state["engine"]["receipt_result"] =
                            super::instance_fleet::instance_sync_environment::written(
                                &input, &steps,
                            );
                    }
                    let projected = (row.kind == analytics_update::KIND).then(|| state.clone());
                    engine::change(
                        &mut tx,
                        id,
                        false,
                        "state=?, current_step=null",
                        vec![state],
                    )
                    .await?;
                    if let Some(state) = projected {
                        analytics_update::project(&mut tx, &row, &state, &steps, &plan["intent"])
                            .await?;
                    }
                }
                None
            };
            tx.commit().await?;
            work
        };
        let Some((step, spec, read_context, fence, local, cloning, creating, context)) = work
        else {
            return Ok(());
        };
        if let Some((row, steps)) = local {
            let result = analytics_enable::execute_local(id, &row, &step, &steps).await?;
            record_read(id, &step, Some(result), None, false).await?;
        } else if let Some((input, outputs)) = context {
            let fence = fence
                .as_deref()
                .ok_or_else(|| engine::fail("engine.fence_missing"))?;
            let executed = if creating {
                create::execute(id, &step, &spec, fence, &input, &outputs).await?
            } else if spec["transfer_preparation"].is_object() {
                transfer::prepare(id, &step, &spec, fence, &input, &outputs).await?
            } else if cloning {
                clone::execute(id, &step, &spec, fence, &input, &outputs).await?
            } else {
                restore::execute(id, &step, &spec, fence, &input, &outputs).await?
            };
            if !executed {
                return Ok(());
            }
        } else if migrate::is_restoration(&step) {
            let receipt = if spec["restored"] == true {
                receipt_bound::Receipt::Done(String::new())
            } else {
                receipt_bound::Receipt::Failed {
                    code: "instance.migrate_restoration_unverified".into(),
                }
            };
            if !restore::record(id, &step, receipt).await? {
                return Ok(());
            }
        } else if transfer::confirms_publication(&step) && spec["transfer"] == "confirm-publication"
        {
            if !restore::record(id, &step, receipt_bound::Receipt::Done(String::new())).await? {
                return Ok(());
            }
        } else if transfer::is_local(&step) && spec["transfer"] == "relay" {
            transfer::queue_relay(
                id,
                &step,
                fence
                    .as_deref()
                    .ok_or_else(|| engine::fail("engine.fence_missing"))?,
                spec["input"].clone(),
            )
            .await?;
            return Ok(());
        } else if !is_read(&spec)
            && spec["transfer"] != "layout"
            && !matches!(
                spec["migrate"].as_str(),
                Some(
                    "image"
                        | "checkout"
                        | "runtime-source"
                        | "retention-parent"
                        | "source-git"
                        | "guest-git"
                        | "seed-read"
                        | "seed-inventory"
                )
            )
        {
            let mut input = spec["input"].clone();
            if spec["action"] == "file.sealed.ensure" && step.name == agent_rekey::WRITE_STEP {
                input["sealed"] = json!(agent_rekey::sealed_transfer(id).await?);
            }
            if (step.name == "power-transition" && matches!(step.action.as_str(), "sleep" | "wake"))
                || instance_power::is_sleep_step(&step)
            {
                input = json!({"power_check": spec["power_check"], "input": input});
            }
            if step.action == Action::ConnAccessRevoke.name() {
                let signed = super::conn_tasks::access_revoke::sign(
                    id,
                    &step,
                    input,
                    &spec["conn_recipient"],
                )
                .await;
                let fence = fence
                    .as_deref()
                    .ok_or_else(|| engine::fail("engine.fence_missing"))?;
                if !receipt_bound::publish_signed_step(id, &step, signed, fence, i64::MAX).await? {
                    return Ok(());
                }
            } else if spec["seal_environment"] == true {
                // analytics.update and process.create: the Process environment travels only in the order's sealed box.
                let signed = analytics_update::sign_sealed(id, &step, input).await;
                let fence = fence
                    .as_deref()
                    .ok_or_else(|| engine::fail("engine.fence_missing"))?;
                if !receipt_bound::publish_signed_step(id, &step, signed, fence, i64::MAX).await? {
                    return Ok(());
                }
            } else {
                engine::put_content(step.node_id, &mut input).await?;
                if !receipt_bound::publish_plan_step(id, &step, input, fence.as_deref()).await? {
                    return Ok(());
                }
            }
        } else if !read(id, &step, &spec, read_context).await? {
            return Ok(());
        }
    }
}

fn is_read(spec: &Value) -> bool {
    spec["observe"] == true
        || !spec["expect"].is_null()
        || (spec["action"] == "http.probe" && spec["check_only"] == true)
}

fn target(spec: &Value, node: i64) -> String {
    spec["target"]
        .as_str()
        .map_or_else(|| node.to_string(), str::to_owned)
}

async fn append_step(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    state: &mut Value,
    name: &str,
    mut spec: Value,
) -> laravel::Result<()> {
    // Eloquent's array cast round-trips an empty plan object as an empty list.
    let plan_steps = &mut state["engine"]["receipt_plan"]["steps"];
    if plan_steps.as_array().is_some_and(Vec::is_empty) {
        *plan_steps = json!({});
    }
    let plan_steps = plan_steps
        .as_object_mut()
        .ok_or_else(|| engine::fail("engine.plan_invalid"))?;
    let identity = json!({"operation": format!("{}:{name}", row.id)});
    if engine::receipt_step(&identity)?.is_none()
        || plan_steps.contains_key(name)
        || !spec["input"].is_object()
        || name.len() > 100
    {
        return Err(engine::fail("engine.plan_step_invalid"));
    }
    let action = spec["action"]
        .as_str()
        .ok_or_else(|| engine::fail("engine.plan_step_invalid"))?;
    let node = tx
        .query("select node_id from operations where id = ?")
        .bind(row.id)
        .select_one_as::<(i64,)>()
        .await?
        .map(|(node,)| node)
        .filter(|node| *node > 0)
        .ok_or_else(|| engine::fail("engine.plan_step_invalid"))?;
    let target = target(&spec, node);
    if is_read(&spec) && target != node.to_string() {
        return Err(engine::fail("engine.plan_step_invalid"));
    }
    let success = if is_read(&spec) {
        "output"
    } else {
        mutation_success(&spec)
    };
    // A step that waits on long work names its own budget, as a bound step does.
    let budget = spec["budget_ms"]
        .as_i64()
        .filter(|budget| (1..=7_200_000).contains(budget))
        .unwrap_or(180_000);
    tx.query("insert into operation_engine_steps
        (operation_id, name, node_id, action, target, after, budget_ms, resend_ms, success, optional, created_at, updated_at)
        values (?, ?, ?, ?, ?, '[]', ?, 10000, ?, ?, ?, ?)")
        .bind(row.id).bind(name).bind(node).bind(action).bind(target).bind(budget).bind(success).bind(spec["optional"] == true)
        .bind(engine::now()).bind(engine::now()).statement().await?;
    spec["node"] = json!(node);
    plan_steps.insert(name.into(), spec);
    engine::change(tx, row.id, false, "state=?", vec![state.clone()]).await
}

fn project_script(kind: &str, step: &StepRow) -> bool {
    kind == "instance.deploy"
        && step.name == "project-script"
        && step.action == "instance.deploy.project_script"
}

struct ReadContext {
    budget: Option<i64>,
    schedule_probe: Option<(bool, bool)>,
    retained_release: bool,
    finalize_probe: Option<i64>,
    project_script: bool,
    process_runtime: bool,
}

async fn read(
    id: i64,
    step: &StepRow,
    spec: &Value,
    context: ReadContext,
) -> laravel::Result<bool> {
    let ReadContext {
        budget,
        schedule_probe,
        retained_release,
        finalize_probe,
        project_script,
        process_runtime,
    } = context;
    // A `poll_while` read observes again until its answer no longer matches, within the step's budget.
    let polling = !spec["poll_while"].is_null();
    let repeated = finalize_probe.is_some() || polling;
    let watchdog;
    let schedule = if repeated {
        watchdog = format!("{}-watchdog", step.name);
        &watchdog
    } else {
        &step.name
    };
    engine::schedule_deadline(
        id,
        schedule,
        step.sends,
        step.resend_at_ms.unwrap_or_default(),
    )
    .await?;
    let result = if budget.is_some_and(|due| engine::now_ms() >= due) {
        Some(read_timeout(spec))
    } else if !seed_copy::qualify(spec).await? {
        Some(receipt_bound::Receipt::Failed {
            code: "instance.seed_cohort_unsupported".into(),
        })
    } else if project_script {
        None
    } else if let Some(deadline) = finalize_probe {
        finalize::read(id, step, spec, deadline).await
    } else {
        let result = engine::request_read_at(
            id,
            step.node_id,
            &step.name,
            &step.action,
            &step.target,
            spec["input"].clone(),
        )
        .await;
        match result {
            Ok(Some(line))
                if polling
                    && line["status"] == "output"
                    && line["stdout"]
                        .as_str()
                        .is_some_and(|stdout| evidence(&spec["poll_while"], stdout)) =>
            {
                step.first_sent_ms
                    .is_some_and(|first| first + step.budget_ms <= engine::now_ms())
                    .then(|| receipt_bound::Receipt::Failed {
                        code: "engine.poll_timed_out".into(),
                    })
            }
            Ok(Some(line)) if schedule_probe.is_some() => {
                let (closing, expired) = schedule_probe.unwrap_or_default();
                schedule_run::observation(line, spec, closing, expired)
            }
            Ok(Some(line)) if spec["conn_server_health"] == true && line["status"] == "output" => {
                let version = line["stdout"]
                    .as_str()
                    .and_then(conn_server_rollout::observed_version);
                Some(match version {
                    Some(version) => receipt_bound::Receipt::Done(version),
                    None => receipt_bound::Receipt::Failed {
                        code: "conn_server.health_unreachable".into(),
                    },
                })
            }
            outcome if spec["migrate"] == "boot-systemd" => {
                if outcome.ok().flatten().is_some_and(|line| {
                    line["status"] == "output"
                        && line["stdout"]
                            .as_str()
                            .is_some_and(|stdout| evidence(spec, stdout))
                }) {
                    Some(receipt_bound::Receipt::Done(String::new()))
                } else if step
                    .first_sent_ms
                    .is_some_and(|first| first + step.budget_ms <= engine::now_ms())
                {
                    Some(receipt_bound::Receipt::Failed {
                        code: "instance.migrate_guest_boot_timeout".into(),
                    })
                } else {
                    None
                }
            }
            Ok(Some(line)) if spec["seed"].is_object() && line["status"] == "output" => {
                line["stdout"]
                    .as_str()
                    .map(|stdout| seed_copy::read_receipt(step, spec, stdout))
            }
            Ok(Some(line)) if spec["transfer"] == "layout" && line["status"] == "output" => {
                Some(match line["stdout"].as_str() {
                    Some(stdout) if transfer::output_evidence(stdout, "layout", &spec["input"]) => {
                        receipt_bound::Receipt::Done(stdout.to_owned())
                    }
                    _ => receipt_bound::Receipt::Failed {
                        code: "engine.evidence_mismatch".into(),
                    },
                })
            }
            Ok(Some(line))
                if matches!(
                    spec["migrate"].as_str(),
                    Some("image" | "checkout" | "runtime-source" | "retention-parent")
                ) =>
            {
                let phase = spec["migrate"].as_str().unwrap_or_default();
                Some(match line["stdout"].as_str() {
                    Some(stdout)
                        if line["status"] == "output"
                            && migrate::evidence(phase, &spec["input"], stdout) =>
                    {
                        receipt_bound::Receipt::Done(stdout.to_owned())
                    }
                    _ => receipt_bound::Receipt::Failed {
                        code: "engine.evidence_mismatch".into(),
                    },
                })
            }
            Ok(Some(line))
                if matches!(spec["migrate"].as_str(), Some("source-git" | "guest-git")) =>
            {
                let evidence = line["stdout"]
                    .as_str()
                    .filter(|_| line["status"] == "output")
                    .and_then(|stdout| migrate::git_evidence(step, spec, stdout).ok());
                Some(evidence.map_or_else(
                    || receipt_bound::Receipt::Failed {
                        code: "engine.evidence_mismatch".into(),
                    },
                    receipt_bound::Receipt::Done,
                ))
            }
            Ok(Some(line)) if spec["migrate"] == "seed-read" && line["status"] == "output" => Some(
                line["stdout"]
                    .as_str()
                    .and_then(|stdout| migrate::seed_evidence(spec, stdout))
                    .map_or_else(
                        || receipt_bound::Receipt::Failed {
                            code: "engine.evidence_mismatch".into(),
                        },
                        receipt_bound::Receipt::Done,
                    ),
            ),
            Ok(Some(line)) if spec["migrate"] == "seed-inventory" && line["status"] == "output" => {
                Some(
                    line["stdout"]
                        .as_str()
                        .and_then(migrate::seed_inventory)
                        .map_or_else(
                            || receipt_bound::Receipt::Failed {
                                code: "engine.evidence_mismatch".into(),
                            },
                            receipt_bound::Receipt::Done,
                        ),
                )
            }
            Ok(Some(line)) if spec["migrate"] == "seed-material" && line["status"] == "output" => {
                Some(match line["stdout"].as_str() {
                    Some(stdout) if evidence(spec, stdout) => {
                        receipt_bound::Receipt::Done(stdout.into())
                    }
                    _ => receipt_bound::Receipt::Failed {
                        code: "engine.evidence_mismatch".into(),
                    },
                })
            }
            Ok(Some(line)) if spec["migrate"] == "guest-owned" && line["status"] == "output" => {
                Some(
                    if line["stdout"]
                        .as_str()
                        .is_some_and(|stdout| migrate::guest_owned(spec, stdout))
                    {
                        receipt_bound::Receipt::Done(String::new())
                    } else {
                        receipt_bound::Receipt::Failed {
                            code: "engine.evidence_mismatch".into(),
                        }
                    },
                )
            }
            Ok(Some(line))
                if spec["transfer"] == "destination-probe"
                    && step.action == "http.probe"
                    && line["status"] == "applied"
                    && line["changes"] == 0 =>
            {
                Some(receipt_bound::Receipt::Done(String::new()))
            }
            Ok(None) | Err(_)
                if spec["seed"].is_object()
                    && step
                        .first_sent_ms
                        .is_some_and(|first| first + step.budget_ms <= engine::now_ms()) =>
            {
                Some(receipt_bound::Receipt::Failed {
                    code: "instance.seed_read_timed_out".into(),
                })
            }
            Ok(Some(line))
                if process_runtime
                    && matches!(
                        step.action.as_str(),
                        "systemd.unit.read" | "docker.container.read"
                    ) =>
            {
                Some(process_read_result(&step.action, spec, &line))
            }
            Ok(Some(line))
                if line["status"] == "output"
                    && line["stdout"].as_str().is_some_and(|s| {
                        if retained_release && spec["expect"].as_array().is_some_and(Vec::is_empty)
                        {
                            release::evidence(spec, s)
                        } else {
                            evidence(spec, s)
                        }
                    }) =>
            {
                let output = if spec["capture"] == true {
                    line["stdout"].as_str().unwrap_or_default().to_owned()
                } else {
                    String::new()
                };
                Some(receipt_bound::Receipt::Done(output))
            }
            Ok(Some(line))
                if project_script || spec["observe"] == true || spec["check_only"] == true =>
            {
                Some(read_result(spec, &line))
            }
            Ok(Some(line)) => Some(receipt_bound::Receipt::Failed {
                code: if step.action == "archive.member.read"
                    && line["code"] == "archive.hash_mismatch"
                {
                    "conn_server.hash_mismatch"
                } else {
                    "engine.evidence_mismatch"
                }
                .into(),
            }),
            _ => None,
        }
    };
    let now = engine::now_ms();
    let result = if budget.is_some_and(|due| now >= due) {
        Some(read_timeout(spec))
    } else {
        result
    };
    let poll = repeated && result.is_none();
    // A `poll_while` step waits on work that runs for minutes: one observation every 3 s, each one guest call.
    let poll_at = now + if polling { 3_000 } else { 1_000 };
    let poll_at = poll_at.min(budget.unwrap_or(poll_at));
    let result_recorded =
        record_read(id, step, result, poll.then_some(poll_at), project_script).await?;
    if poll {
        // Keep the 10-second watchdog separate from the next normal poll.
        engine::schedule_deadline(id, &step.name, step.sends, poll_at).await?;
    }
    Ok(result_recorded)
}

async fn record_read(
    id: i64,
    step: &StepRow,
    result: Option<receipt_bound::Receipt>,
    poll_at: Option<i64>,
    project_script: bool,
) -> laravel::Result<bool> {
    let mut result_recorded = false;
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let current = engine::steps(&mut tx, id)
            .await?
            .into_iter()
            .find(|current| {
                current.id == step.id && current.status == "sent" && current.sends == step.sends
            });
        if let Some(current) = current {
            let result = if project_script {
                let row = engine::operation(&mut tx, id)
                    .await?
                    .ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
                let state = engine::state_of(&row);
                let bound = &state["engine"]["project_script"];
                (bound["key"] == format!("operation:{id}:project-script")
                    && bound["step_id"] == step.id)
                    .then(|| bound["exit_code"].as_u64())
                    .flatten()
                    .filter(|code| *code <= 255)
                    .map(|code| {
                        receipt_bound::Receipt::Done(json!({"exit_code": code}).to_string())
                    })
            } else {
                result
            };
            result_recorded = result.is_some();
            if let Some(result) = result {
                receipt_bound::record(&mut tx, &current, result).await?;
            } else if let Some(poll_at) = poll_at {
                engine::step_update(&mut tx, current.id, "resend_at_ms=?", vec![json!(poll_at)])
                    .await?;
            }
        }
        tx.commit().await?;
    }
    Ok(result_recorded)
}

fn read_result(spec: &Value, line: &Value) -> receipt_bound::Receipt {
    if spec["action"] == "http.probe" && spec["check_only"] == true && line["status"] == "applied" {
        return receipt_bound::Receipt::Done(String::new());
    }
    if let Some(stdout) = line["stdout"].as_str().filter(|stdout| {
        line["status"] == "output" && (spec["expect"].is_null() || evidence(spec, stdout))
    }) {
        if spec["observe"] != true {
            return receipt_bound::Receipt::Done(String::new());
        }
        if let Ok(mut value) = serde_json::from_str::<Value>(stdout) {
            if let Some(fields) = spec["observe_keys"].as_object() {
                for (field, allowed) in fields {
                    if let Some(entries) = value.get_mut(field).and_then(Value::as_object_mut) {
                        for (key, entry) in entries {
                            if !allowed
                                .as_array()
                                .is_some_and(|keys| keys.iter().any(|name| name == key.as_str()))
                            {
                                *entry = Value::Null;
                            }
                        }
                    }
                }
                return receipt_bound::Receipt::Done(value.to_string());
            }
            return receipt_bound::Receipt::Done(stdout.to_owned());
        }
    }
    receipt_bound::Receipt::Failed {
        code: "engine.evidence_mismatch".into(),
    }
}

fn process_read_result(action: &str, spec: &Value, line: &Value) -> receipt_bound::Receipt {
    let stdout = line["stdout"]
        .as_str()
        .filter(|_| line["status"] == "output");
    let observed = stdout
        .and_then(|stdout| serde_json::from_str(stdout).ok())
        .and_then(|data| runtime_state(action, &data))
        .map(|state| json!({"runtime_state": state}).to_string());
    if let Some(stdout) = stdout.filter(|stdout| evidence(spec, stdout)) {
        return receipt_bound::Receipt::Done(if spec["capture"] == true {
            stdout.to_owned()
        } else {
            observed.unwrap_or_default()
        });
    }
    let code = "engine.evidence_mismatch".into();
    match observed {
        Some(output) => receipt_bound::Receipt::FailedObserved { code, output },
        None => receipt_bound::Receipt::Failed { code },
    }
}

pub(super) async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    on_receipt_plan(node, line, None).await
}

pub(super) async fn on_receipt_plan(
    node: i64,
    line: Value,
    planner: Option<Planner>,
) -> laravel::Result<()> {
    let (line, message_id) = if line["line"].is_object() {
        (
            line["line"].clone(),
            line["message_id"].as_str().map(str::to_owned),
        )
    } else {
        (line, None)
    };
    let Some((id, name)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    {
        let _writer = WRITER.lock().await;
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
        let Some(step) = steps
            .iter()
            .find(|step| step.name == name && step.node_id == node && step.status == "sent")
        else {
            return Ok(());
        };
        let spec = &plan["steps"][&name];
        let power = super::core_ops::container_schedule_power_plan(&row.kind, &row.input, &state)
            && step.name == "power-transition"
            && row.kind.strip_prefix("instance.") == Some(step.action.as_str())
            && row.lock_key.as_deref() == Some(format!("instance:{}", step.target).as_str())
            && spec["target"] == step.target
            && spec["action"] == step.action
            && spec["node"] == step.node_id
            && spec["input"].is_object();
        let dynamic = planner.is_some()
            && spec["action"] == step.action
            && spec["node"] == step.node_id
            && step.target == target(spec, step.node_id)
            && spec["input"].is_object();
        if (plan["dynamic"] == true) != planner.is_some()
            || !(bound_step(&plan, step, false) || power || dynamic)
            || is_read(spec)
        {
            return Ok(());
        }
        let sleep_graph =
            row.kind == "instance.sleep" && plan["steps"]["sleep"]["action"] == "sleep";
        if sleep_graph {
            let publication = &state["engine"]["receipt_publication"];
            let attempt = message_id.as_deref().and_then(|message| {
                if line["status"] == "refused" {
                    message.strip_prefix("refused-")
                } else {
                    Some(message)
                }
            });
            if publication["step"] != name
                || publication["nonce"].as_str() != attempt
                || attempt.is_none()
            {
                return Ok(());
            }
        }
        let Some(mut result) = mutation_result(step, &line, &format!("{id}:{name}"), spec, &steps)
        else {
            return Ok(());
        };
        if read_deadline(step, spec, None).is_some_and(|due| engine::now_ms() >= due) {
            result = read_timeout(spec);
        } else if sleep_graph && instance_power::is_sleep_step(step) {
            instance_power::record_sleep_receipt(&mut tx, id, &line, "nats").await?;
        }
        receipt_bound::record(&mut tx, step, result).await?;
        tx.commit().await?;
    }
    advance_plan(id, false, planner).await
}

fn mutation_result(
    step: &StepRow,
    line: &Value,
    identity: &str,
    spec: &Value,
    steps: &[StepRow],
) -> Option<receipt_bound::Receipt> {
    if spec["migrate"] == "recheck" {
        return receipt_bound::result(step, line, identity, "output", |stdout| {
            migrate::recheck(step, &spec["input"], stdout, steps)
        });
    }
    if let Some(
        phase
        @ ("pack" | "stage" | "retention-root" | "unpack" | "runtime-pack" | "runtime-unpack"),
    ) = spec["migrate"].as_str()
    {
        return receipt_bound::result(step, line, identity, "output", |stdout| {
            migrate::evidence(phase, &spec["input"], stdout)
        });
    }
    if let Some(phase @ ("pack" | "stage" | "unpack")) = spec["transfer"].as_str() {
        return receipt_bound::result(step, line, identity, "output", |stdout| {
            transfer::output_evidence(stdout, phase, &spec["input"])
        });
    }
    if let Some(mode @ ("output" | "applied")) = spec["restore"]
        .as_str()
        .or_else(|| spec["clone"].as_str())
        .or_else(|| spec["create"].as_str())
        .or_else(|| spec["transfer_preparation"]["mode"].as_str())
    {
        return receipt_bound::result(step, line, identity, mode, |stdout| {
            restore::output_evidence(&step.action, stdout)
        });
    }
    if (step.name == "power-transition" && matches!(step.action.as_str(), "sleep" | "wake"))
        || instance_power::is_sleep_step(step)
    {
        return receipt_bound::result(step, line, identity, "schedule-power", |_| false);
    }
    let result = receipt_bound::result(step, line, identity, mutation_success(spec), |stdout| {
        if spec["receipt_expect"]["certificate_request"] == true {
            analytics_enable::csr_receipt(&step.action, stdout)
        } else if spec["fleet_rollout"] == true {
            (step.action == "systemd.unit.restart"
                || evidence(&json!({"expect": spec["receipt_expect"]}), stdout))
                && rollout::mutation_evidence(step, steps, stdout)
        } else if step.action == "systemd.transient.exec.start" {
            schedule_run::start_evidence(stdout, &spec["input"])
        } else if step.action == "systemd.transient.exec.stop" {
            let invocation = previous(steps, step, &spec["input_from"]["step"])
                .ok()
                .and_then(|output| serde_json::from_str::<Value>(output).ok());
            schedule_run::stop_evidence(
                stdout,
                &spec["input"],
                invocation
                    .as_ref()
                    .and_then(|value| value["invocation_id"].as_str()),
            )
        } else {
            evidence(&json!({"expect": spec["receipt_expect"]}), stdout)
                && (spec["download_changes"] != true
                    || serde_json::from_str::<Value>(stdout)
                        .is_ok_and(|data| matches!(data["changes"].as_u64(), Some(0 | 1))))
        }
    });
    match (step.action.as_str(), result) {
        ("systemd.transient.exec.start", Some(receipt_bound::Receipt::Failed { code }))
            if code == "transient.launch_unconfirmed" =>
        {
            Some(receipt_bound::Receipt::Done(
                r#"{"state":"submission_unconfirmed"}"#.to_owned(),
            ))
        }
        ("systemd.transient.exec.stop", Some(receipt_bound::Receipt::Failed { code }))
            if code == "transient.stop_unconfirmed" =>
        {
            None
        }
        ("systemd.unit.ensure", Some(receipt_bound::Receipt::Failed { code }))
            if code == "unit.stop_unconfirmed" =>
        {
            None
        }
        (_, result) => result,
    }
}

fn mutation_success(spec: &Value) -> &str {
    if spec["receipt_expect"].is_object() {
        "output"
    } else if spec["success"] == "done" {
        "done"
    } else {
        "applied"
    }
}

async fn apply_journal(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    state: &Value,
    plan: &Value,
    steps: &mut [StepRow],
) -> laravel::Result<()> {
    let last = &state["engine"]["receipt_publication"];
    let journal = &state["engine"]["receipt_journal"];
    if last.is_null() || journal["publication"] != *last {
        return Ok(());
    }
    let Some(index) = steps.iter().position(|step| {
        last["step"] == step.name
            && step.status == "sent"
            && journaled_publication(step, &plan["steps"][&step.name])
    }) else {
        return Ok(());
    };
    let mut step = steps[index].clone();
    if !bound_step(plan, &step, false)
        || (plan["participants"].is_array()
            && (last["node"] != step.node_id || last["target"] != step.target))
    {
        return Ok(());
    }
    let spec = &plan["steps"][&step.name];
    let known_expired = plan["kind"] == "instance.sleep"
        && journal["result"]["status"] == "failed"
        && journal["result"]["code"] == "executor.order_expired";
    let receipt = match journal["result"].as_str() {
        Some("process_stop_settled")
            if plan["kind"] == "process.destroy"
                && step.name == "stop-unit"
                && step.action == "systemd.unit.ensure"
                && spec["input"]["guarded_stop"].is_object() =>
        {
            Some(receipt_bound::Receipt::Done(String::new()))
        }
        Some("absent") | None if journal["result"] == "absent" || known_expired => {
            engine::step_update(tx, step.id, "first_order_expires_ms=null", vec![]).await?;
            step.first_order_expires_ms = None;
            Some(receipt_bound::Receipt::Failed {
                code: "engine.order_not_run".into(),
            })
        }
        _ => mutation_result(
            &step,
            &journal["result"],
            &format!("{id}:{}", step.name),
            spec,
            steps,
        ),
    };
    if let Some(receipt) = receipt {
        if instance_power::is_sleep_step(&step) && step.first_order_expires_ms.is_some() {
            instance_power::record_sleep_receipt(tx, id, &journal["result"], "journal").await?;
        }
        steps[index].status = match &receipt {
            receipt_bound::Receipt::Done(output) => {
                steps[index].output = Some(output.clone());
                "done"
            }
            receipt_bound::Receipt::Failed { code } => {
                steps[index].error_code = Some(code.clone());
                "failed"
            }
            receipt_bound::Receipt::FailedObserved { code, output } => {
                steps[index].error_code = Some(code.clone());
                steps[index].output = Some(output.clone());
                "failed"
            }
        }
        .into();
        receipt_bound::record(tx, &step, receipt).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(file: &tempfile::NamedTempFile) -> laravel::Application {
        let uri = format!("sqlite://{}", file.path().display());
        laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .try_create()
            .unwrap()
    }

    async fn admit_test_plan(kind: &str, mut spec: Value) -> laravel::Result<()> {
        let db = gateway_db()?;
        db.query("create table operations (id integer primary key, kind text, input text, state text, status text,
            current_step text, cancel_requested_at text, lock_key text, sequence integer default 0,
            started_at text, dispatched_at text, updated_at text)").statement().await?;
        db.query("create table operation_engine_steps (id integer primary key, operation_id integer,
            name text, node_id integer, action text, target text, after text, status text, sends integer,
            budget_ms integer, resend_ms integer, first_sent_ms integer, resend_at_ms integer, done_ms integer,
            output text, error_code text, first_order_expires_ms integer, optional integer default 0,
            on_failure integer default 0, success text, updated_at text)").statement().await?;
        spec["node"] = json!(1);
        let action = spec["action"].as_str().unwrap();
        let state = json!({"swamp_run_id":"engine-1","engine":{
            "owner":"rust", "deadline_ms":engine::now_ms() + 120_000,
            "receipt_plan":{"kind":kind,"fence":"instance:1","steps":{"check":spec}}
        }});
        db.query(
            "insert into operations (id,kind,input,state,status,lock_key)
            values (1,?,'{\"targets\":[]}',?,'queued','instance:1')",
        )
        .bind(kind)
        .bind(state.to_string())
        .statement()
        .await?;
        db.query("insert into operation_engine_steps (id,operation_id,name,node_id,action,target,after,status,
            sends,budget_ms,resend_ms) values (1,1,'check',1,?,'1','[]','pending',0,20000,10000)")
            .bind(action).statement().await?;
        Ok(())
    }

    async fn current_plan() -> laravel::Result<(StepRow, Value)> {
        let mut tx = gateway_db()?.begin().await?;
        let row = engine::operation(&mut tx, 1).await?.unwrap();
        let step = engine::steps(&mut tx, 1).await?.remove(0);
        Ok((step, engine::state_of(&row)))
    }

    async fn unexpected_schedule(_: i64, _: &str, _: i64, _: i64) -> laravel::Result<()> {
        panic!("unexpected deadline")
    }

    #[tokio::test]
    async fn failed_process_activation_settles_with_its_readback_or_unknown() -> laravel::Result<()>
    {
        for observed in [Some("failed"), None] {
            let file = tempfile::NamedTempFile::new().unwrap();
            test_app(&file).scope(async || {
                let action = "systemd.unit.file.converge";
                admit_test_plan("process.update", json!({"action":action,"input":{},"receipt_expect":{}})).await?;
                let db = gateway_db()?;
                db.query("update operations set status='running'").statement().await?;
                db.query("update operation_engine_steps set status='sent',sends=1,first_order_expires_ms=?")
                    .bind(engine::now_ms() + 60_000).statement().await?;
                let mut receipt = json!({"operation":"1:check","action":action,"target":"1",
                    "status":"failed","code":"unit.apply_failed"});
                if let Some(observed) = observed {
                    receipt["runtime_state"] = json!(observed);
                }
                on_receipt(1, receipt).await?;
                let (step, state) = current_plan().await?;
                assert_eq!(step.error_code.as_deref(), Some("unit.apply_failed"));
                assert_eq!(state["engine"]["receipt_outcome"]["status"], "failed");
                assert_eq!(state["engine"]["receipt_outcome"]["state"], observed.unwrap_or("unknown"));
                Ok::<_, laravel::Error>(())
            }).await?;
        }
        Ok(())
    }

    #[test]
    fn a_failed_process_readback_keeps_its_state_without_accepting_the_evidence() {
        let action = "systemd.unit.read";
        let spec = json!({"expect":{"active_state":"active"}});
        let reply = json!({"status":"output","stdout":r#"{"active_state":"inactive"}"#});
        let receipt_bound::Receipt::FailedObserved { code, output } =
            process_read_result(action, &spec, &reply)
        else {
            panic!("the state check must fail with its observed state");
        };
        assert_eq!(code, "engine.evidence_mismatch");
        let mut read = step(2, "verify-unit", Some(&output));
        read.action = action.into();
        read.status = "failed".into();
        let mut previous = step(1, "apply-unit", Some(r#"{"active_state":"active"}"#));
        previous.action = "systemd.unit.file.converge".into();
        assert_eq!(last_process_state(&[previous, read]), "inactive");
    }

    /// A dynamic `tasks.check` run that stopped after `stage` failed: its planner appended the recovery `recover`, which is
    /// sent, first sent at `first_sent_ms`, with its order published (`published`) or not.
    async fn stopped_with_recovery(first_sent_ms: i64, published: bool) -> laravel::Result<()> {
        admit_test_plan(
            "tasks.check",
            json!({"action":"guest.dir.stage", "input":{}}),
        )
        .await?;
        let db = gateway_db()?;
        let state = json!({"swamp_run_id":"engine-1","engine":{
            "owner":"rust", "deadline_ms":engine::now_ms() + 120_000,
            "receipt_plan":{"kind":"tasks.check","fence":"instance:1","dynamic":true,"steps":{
                "check":{"action":"guest.dir.stage","input":{},"node":1},
                "recover":{"action":"guest.path.clear","input":{"path":"/tmp/s"},"receipt_expect":{},"rollback_recovery":true,"node":1}
            }}
        }});
        db.query("update operations set status='running', state=? where id=1")
            .bind(state.to_string())
            .statement()
            .await?;
        db.query("update operation_engine_steps set status='failed', error_code='guest.stage_failed', sends=1 where id=1")
            .statement().await?;
        db.query("insert into operation_engine_steps (id,operation_id,name,node_id,action,target,after,status,sends,
            budget_ms,resend_ms,first_sent_ms,resend_at_ms,first_order_expires_ms) values (2,1,'recover',1,'guest.path.clear','1','[]',
            'sent',1,180000,10000,?,?,?)")
            .bind(first_sent_ms).bind(first_sent_ms + 10_000).bind(published.then_some(first_sent_ms + 600_000))
            .statement().await?;
        Ok(())
    }

    fn stopping_planner(_: &Value, _: &[StepRow]) -> laravel::Result<Next> {
        Ok(Next::Fail("tasks.repository_execution_unknown"))
    }

    #[tokio::test]
    async fn a_recovery_order_after_a_failed_step_is_published() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new().unwrap();
        test_app(&file)
            .scope(async || {
                stopped_with_recovery(engine::now_ms(), false).await?;
                let mut tx = gateway_db()?.begin().await?;
                let steps = engine::steps(&mut tx, 1).await?;
                let recover = steps.iter().find(|step| step.name == "recover").unwrap();
                let expiry = engine::now_ms() + 600_000;
                // The recovery step may be sent although a step failed: before, the guard refused it, so the order never left.
                assert_eq!(receipt_bound::stamp_publication(&mut tx, 1, recover, Some("instance:1"), expiry).await?, 1);
                // A plain step after a failed step still may not start.
                let mut plain = recover.clone();
                tx.query("update operations set state=json_remove(state, '$.engine.receipt_plan.steps.recover.rollback_recovery') where id=1")
                    .statement().await?;
                tx.query("update operation_engine_steps set first_order_expires_ms=null where id=2").statement().await?;
                plain.first_order_expires_ms = None;
                assert_eq!(receipt_bound::stamp_publication(&mut tx, 1, &plain, Some("instance:1"), expiry).await?, 0);
                Ok(())
            })
            .await
    }

    #[tokio::test]
    async fn a_recovery_step_past_its_budget_fails_typed_and_the_run_ends() -> laravel::Result<()> {
        for (published, code) in [
            (false, "engine.order_unpublished"),
            (true, "engine.step_budget_exceeded"),
        ] {
            let file = tempfile::NamedTempFile::new().unwrap();
            test_app(&file)
                .scope(async || {
                    stopped_with_recovery(engine::now_ms() - 181_000, published).await?;
                    advance_with_transport(
                        1,
                        true,
                        Some(stopping_planner),
                        async |_, _, _, _| panic!("no read"),
                        async |_, _, _, _| Ok(()),
                    )
                    .await?;
                    let mut tx = gateway_db()?.begin().await?;
                    let steps = engine::steps(&mut tx, 1).await?;
                    let recover = steps.iter().find(|step| step.name == "recover").unwrap();
                    assert_eq!(
                        (recover.status.as_str(), recover.error_code.as_deref()),
                        ("failed", Some(code))
                    );
                    let row = engine::operation(&mut tx, 1).await?.unwrap();
                    assert!(
                        engine::state_of(&row)["engine"]["finished_ms"].is_i64(),
                        "the run ended ({code})"
                    );
                    Ok::<_, laravel::Error>(())
                })
                .await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_read_receipt_gets_a_fresh_nonce_and_the_plan_completes() -> laravel::Result<()>
    {
        let file = tempfile::NamedTempFile::new().unwrap();
        test_app(&file)
            .scope(async || {
                let spec = json!({
                    "action":"file.read", "input":{"path":"/tmp/test"}, "observe":true
                });
                admit_test_plan("instance.test", spec).await?;
                let mut orders = Vec::new();
                for sends in [1, 2] {
                    advance_with_transport(
                        1,
                        sends > 1,
                        None,
                        async |id, step, spec, context| {
                            assert_eq!(step.sends, sends);
                            assert_eq!(
                                context.budget,
                                step.first_sent_ms.map(|at| at + step.budget_ms)
                            );
                            orders.push(engine::order_payload(
                                id,
                                &step.name,
                                step.node_id,
                                &step.action,
                                &step.target,
                                spec["input"].clone(),
                            )?);
                            let reply = (sends == 2).then(|| {
                                read_result(spec, &json!({"status":"output","stdout":"{}"}))
                            });
                            record_read(id, step, reply, None, false).await
                        },
                        unexpected_schedule,
                    )
                    .await?;
                    if sends == 1 {
                        let (step, state) = current_plan().await?;
                        assert_eq!(step.status, "sent");
                        assert_eq!(state["engine"]["finished_ms"], Value::Null);
                        let db = gateway_db()?;
                        let publication = json!({"step":"check","expires_ms":1,"sends":1});
                        db.query(
                            "update operation_engine_steps set resend_at_ms=0,first_order_expires_ms=1",
                        )
                        .statement()
                        .await?;
                        db.query(
                            "update operations set state=json_set(state,
                            '$.engine.receipt_publication',json(?),'$.engine.receipt_journal',json(?))",
                        )
                        .bind(publication.to_string())
                        .bind(json!({"publication":publication,"result":"absent"}).to_string())
                        .statement()
                        .await?;
                    }
                }
                let (step, state) = current_plan().await?;
                assert_eq!(step.status, "done");
                assert_eq!(state["engine"]["receipt_outcome"]["status"], "succeeded");
                assert_eq!(orders[0].operation, orders[1].operation);
                assert_ne!(orders[0].nonce, orders[1].nonce);
                Ok::<_, laravel::Error>(())
            })
            .await
    }

    #[tokio::test]
    async fn a_bare_http_probe_accepts_an_applied_receipt_after_eight_seconds()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new().unwrap();
        test_app(&file)
            .scope(async || {
                let spec = json!({
                    "action":"http.probe",
                    "input":{"url":"http://127.0.0.1/health","budget_ms":90_000}
                });
                admit_test_plan("instance.test", spec).await?;
                let db = gateway_db()?;
                let now = engine::now_ms();
                db.query("update operations set status='running'")
                    .statement()
                    .await?;
                db.query(
                    "update operation_engine_steps set status='sent',sends=1,first_sent_ms=?,
                     first_order_expires_ms=?,budget_ms=90000",
                )
                .bind(now - 30_000)
                .bind(now - 22_000)
                .statement()
                .await?;

                on_receipt(
                    1,
                    json!({
                        "operation":"1:check","action":"http.probe","target":"1",
                        "status":"applied","changes":0
                    }),
                )
                .await?;

                let (step, state) = current_plan().await?;
                assert_eq!(step.status, "done");
                assert_eq!(step.output.as_deref(), Some("0"));
                assert_eq!(step.sends, 1);
                assert_eq!(state["engine"]["receipt_outcome"]["status"], "succeeded");
                Ok::<_, laravel::Error>(())
            })
            .await
    }

    async fn unexpected_read(
        _: i64,
        _: &StepRow,
        _: &Value,
        _: ReadContext,
    ) -> laravel::Result<bool> {
        panic!("unexpected read dispatch")
    }

    #[tokio::test]
    async fn a_lost_read_receipt_fails_at_either_budget() -> laravel::Result<()> {
        for step_expired in [true, false] {
            let file = tempfile::NamedTempFile::new().unwrap();
            test_app(&file).scope(async || {
                admit_test_plan("instance.test", json!({"action":"file.read","input":{}})).await?;
                let db = gateway_db()?;
                let now = engine::now_ms();
                db.query("update operation_engine_steps set status='sent',sends=1,first_sent_ms=?,resend_at_ms=0,
                    first_order_expires_ms=?")
                    .bind(now - if step_expired { 20_000 } else { 10_000 }).bind(now - 1).statement().await?;
                if !step_expired {
                    db.query("update operations set state=json_set(state,'$.engine.deadline_ms',?)")
                        .bind(now).statement().await?;
                }
                advance_with_transport(1, true, None, unexpected_read, unexpected_schedule).await?;
                let (step, state) = current_plan().await?;
                assert_eq!(step.status, "failed");
                assert_eq!(step.error_code.as_deref(), Some("engine.step_budget_exceeded"));
                assert_eq!(step.sends, 1);
                assert_eq!(state["engine"]["receipt_outcome"]["status"], "failed");
                assert_eq!(state["engine"]["receipt_outcome"]["published"], false);
                Ok::<_, laravel::Error>(())
            }).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_published_seed_write_at_its_budget_waits_for_the_journal_without_resending()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new().unwrap();
        test_app(&file).scope(async || {
            admit_test_plan(seed_copy::KIND, json!({"action":"file.ensure","input":{}})).await?;
            let db = gateway_db()?;
            let now = engine::now_ms();
            db.query("update operation_engine_steps set status='sent',sends=1,first_sent_ms=?,resend_at_ms=0,
                first_order_expires_ms=?").bind(now - 20_000).bind(now - 12_000).statement().await?;
            let mut scheduled = false;
            advance_with_transport(1, true, None, unexpected_read, async |id, step, sends, _| {
                assert_eq!((id, step, sends), (1, "reconcile-check", 1));
                scheduled = true;
                Ok(())
            }).await?;
            assert!(scheduled);
            let (step, state) = current_plan().await?;
            assert_eq!(step.status, "sent");
            assert_eq!(step.sends, 1);
            assert_eq!(state["engine"]["finished_ms"], Value::Null);
            Ok::<_, laravel::Error>(())
        }).await
    }

    #[test]
    fn a_read_that_journals_its_first_answer_keeps_the_publication_guard() {
        let mut step = step(1, "read", None);
        step.action = "systemd.unit.read".into();
        step.first_order_expires_ms = Some(8_000);
        let spec = json!({"action":step.action,"input":{"replay":"first"}});
        assert!(journaled_publication(&step, &spec));
        assert!(!is_read(&spec));
        assert_eq!(read_deadline(&step, &spec, Some(10_000)), None);
    }

    fn step(id: i64, name: &str, output: Option<&str>) -> StepRow {
        StepRow {
            id,
            name: name.into(),
            node_id: 1,
            action: String::new(),
            target: "1".into(),
            after: "[]".into(),
            status: if output.is_some() { "done" } else { "pending" }.into(),
            sends: 0,
            budget_ms: 20_000,
            resend_ms: 10_000,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: None,
            output: output.map(str::to_owned),
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    #[test]
    fn schedule_power_advances_only_on_a_matching_power_receipt() {
        let mut power = step(1, "power-transition", None);
        power.action = "sleep".into();
        power.target = "42".into();
        power.first_order_expires_ms = Some(1500);
        let mut line = json!({"status":"done", "operation":"1:power-transition", "action":"sleep",
            "target":"42", "receipt":{"sleep":"frozen"}});
        assert!(
            matches!(mutation_result(&power, &line, "1:power-transition", &json!({}), &[]),
            Some(receipt_bound::Receipt::Done(value)) if value == r#"{"sleep":"frozen"}"#)
        );
        line["target"] = json!("43");
        assert!(mutation_result(&power, &line, "1:power-transition", &json!({}), &[]).is_none());
        line["target"] = json!("42");
        line["receipt"] = Value::Null;
        assert!(
            matches!(mutation_result(&power, &line, "1:power-transition", &json!({}), &[]),
            Some(receipt_bound::Receipt::Failed { code }) if code == "executor.sleep_receipt_missing")
        );
        power.action = "wake".into();
        line["action"] = json!("wake");
        assert!(matches!(
            mutation_result(&power, &line, "1:power-transition", &json!({}), &[]),
            Some(receipt_bound::Receipt::Done(_))
        ));
    }

    #[test]
    fn stability_observation_waits_and_pins_the_previous_restart_count() {
        let next = step(3, "verify-stability", None);
        let mut first = step(2, "verify-active", Some(r#"{"n_restarts":2}"#));
        first.done_ms = Some(1500);
        let spec = json!({
            "delay_after": "verify-active", "delay_ms": 10000,
            "expect": {"active_state": "active"},
            "expect_from": {"step": "verify-active", "field": "n_restarts"}
        });
        assert_eq!(
            delay_due(&spec, &next, &[first.clone()]).unwrap(),
            Some(11500)
        );
        assert!(delay_due(&spec, &next, &[]).is_err());
        let prepared = prepare(&spec, &next, &[first]).unwrap().unwrap();
        assert!(evidence(
            &prepared,
            r#"{"active_state":"active","n_restarts":2}"#
        ));
        assert!(!evidence(
            &prepared,
            r#"{"active_state":"active","n_restarts":3}"#
        ));
    }

    /// #4682: a read whose `expect_from` names a create step that finished without output waited until the run
    /// budget. A finished reference without the value fails the dependent step; an unfinished one still waits.
    #[test]
    fn a_reference_to_a_finished_step_without_its_value_fails_at_once() {
        let read = step(3, "read", None);
        let expect = json!({"expect_from": {"step": "create", "field": "id"}});
        let input =
            json!({"input_from": {"step": "create", "field": "id", "target": "expected_id"}});
        let mut empty = step(2, "create", None);
        empty.status = "done".into();
        for spec in [&expect, &input] {
            assert_eq!(
                unresolved_reference(spec, &read, std::slice::from_ref(&empty)),
                Some("engine.evidence_missing")
            );
            assert!(prepare(spec, &read, std::slice::from_ref(&empty)).is_err());
            for status in ["failed", "skipped"] {
                let mut ended = step(2, "create", None);
                ended.status = status.into();
                assert_eq!(
                    unresolved_reference(spec, &read, &[ended]),
                    Some("engine.evidence_missing"),
                    "{status}"
                );
            }
            for output in [r#"{"other":"x"}"#, r#"{"id":null}"#, "not json"] {
                assert_eq!(
                    unresolved_reference(spec, &read, &[step(2, "create", Some(output))]),
                    Some("engine.evidence_invalid"),
                    "{output}"
                );
            }
            for status in ["pending", "sent"] {
                let mut running = step(2, "create", None);
                running.status = status.into();
                assert_eq!(
                    unresolved_reference(spec, &read, &[running]),
                    None,
                    "{status}"
                );
            }
            assert_eq!(unresolved_reference(spec, &read, &[]), None);
            let created = step(2, "create", Some(r#"{"id":"c1"}"#));
            assert_eq!(
                unresolved_reference(spec, &read, std::slice::from_ref(&created)),
                None
            );
            assert!(prepare(spec, &read, &[created]).unwrap().is_some());
        }
        assert_eq!(
            unresolved_reference(&input, &read, &[step(2, "create", Some(r#"{"id":7}"#))]),
            Some("engine.evidence_invalid")
        );
        assert_eq!(unresolved_reference(&json!({}), &read, &[empty]), None);
    }

    /// A unit with `ExecStart=/bin/false` and `Restart=always` reads `active/running` with `n_restarts` 0 right after
    /// `systemctl restart` (systemd 259). Only the pinned second read tells it from a running service.
    #[test]
    fn stability_pair_fails_a_crash_looping_service() {
        let spec = json!({
            "action": "systemd.unit.read", "expect": {"active_state": "active"},
            "delay_after": "verify-agent", "delay_ms": 10000,
            "expect_from": {"step": "verify-agent", "field": "n_restarts"}
        });
        let first = r#"{"active_state":"active","n_restarts":0}"#;
        assert!(evidence(
            &json!({"expect": {"active_state": "active"}}),
            first
        ));
        let mut captured = step(2, "verify-agent", Some(first));
        captured.done_ms = Some(1000);
        let prepared = prepare(&spec, &step(3, "verify-agent-stable", None), &[captured])
            .unwrap()
            .unwrap();
        for (second, stable) in [
            (r#"{"active_state":"active","n_restarts":0}"#, true),
            (r#"{"active_state":"activating","n_restarts":2}"#, false),
            (r#"{"active_state":"activating","n_restarts":0}"#, false),
            (r#"{"active_state":"active","n_restarts":1}"#, false),
            (r#"{"active_state":"failed","n_restarts":5}"#, false),
            (r#"{"active_state":"active"}"#, false),
        ] {
            assert_eq!(evidence(&prepared, second), stable, "{second}");
        }
    }

    #[test]
    fn conn_server_dry_run_keeps_cleanup_and_later_nodes_after_failure() {
        let mut failed = step(1, "1-download", None);
        failed.status = "failed".into();
        let same = step(2, "1-unit", None);
        let mut later = step(3, "2-current", None);
        later.node_id = 2;
        assert!(skip_failed_conn_server_node(
            &same,
            &[failed.clone()],
            false
        ));
        assert!(!skip_failed_conn_server_node(
            &same,
            &[failed.clone()],
            true
        ));
        assert!(!skip_failed_conn_server_node(&later, &[failed], false));
    }

    #[test]
    fn namespace_identity_comes_from_a_settled_create_on_the_same_node() {
        let mut namespace = step(
            1,
            "make-witness",
            Some(r#"{"state":"present","device":4,"inode":81}"#),
        );
        namespace.action = "netns.ensure".into();
        let mut witness = step(2, "witness-check", None);
        witness.action = "tcp.connect.read".into();
        let request = json!({"namespace_from":"make-witness","input":{"namespace":{"path":"/run/proof/witness/net","owner":"fixed"}}});
        let bound = prepare(&request, &witness, std::slice::from_ref(&namespace))
            .unwrap()
            .unwrap();
        assert_eq!(
            bound["input"]["namespace"],
            json!({"path":"/run/proof/witness/net","owner":"fixed","device":4,"inode":81})
        );
        namespace.node_id = 2;
        assert!(prepare(&request, &witness, &[namespace]).is_err());
    }

    #[test]
    fn failed_namespace_create_only_allows_cleanup_of_the_published_owner() {
        let mut create = step(1, "make-witness", None);
        create.action = "netns.ensure".into();
        create.status = "failed".into();
        let mut remove = step(2, "remove-witness", None);
        remove.action = create.action.clone();
        let plan = json!({"steps":{"make-witness":{"input":{
            "path":"/run/proof/witness/net","owner":"fixed","state":"present"
        }}}});
        let mut spec = json!({
            "namespace_from":"make-witness","cleanup_after":"make-witness","cleanup_if_published":"make-witness",
            "input":{"path":"/run/proof/witness/net","owner":"fixed","state":"absent"}
        });
        assert!(!published_resource(
            &plan,
            &spec,
            &remove,
            std::slice::from_ref(&create)
        ));
        create.first_order_expires_ms = Some(100);
        assert!(published_resource(
            &plan,
            &spec,
            &remove,
            std::slice::from_ref(&create)
        ));
        spec["input"]["owner"] = json!("foreign");
        assert!(!published_resource(&plan, &spec, &remove, &[create]));
    }

    #[test]
    fn failed_bridge_route_create_only_allows_cleanup_of_the_same_route() {
        let mut create = step(1, "add-return", None);
        create.action = "ipv4.route.ensure".into();
        create.status = "failed".into();
        create.first_order_expires_ms = Some(100);
        let mut remove = step(2, "remove-return", None);
        remove.action = create.action.clone();
        let spec = json!({
            "bridge_from":"bridge","cleanup_after":"add-return","cleanup_if_published":"add-return",
            "input":{
                "target":{"kind":"bridge","interface":"incusbr0","address":"10.12.0.1"},
                "destination":"10.13.0.2","owner":"fixed","state":"absent"
            }
        });
        let mut before = spec["input"].clone();
        before["state"] = json!("present");
        let mut plan = json!({"steps":{"add-return":{"bridge_from":"bridge","input":before}}});
        assert!(published_resource(
            &plan,
            &spec,
            &remove,
            std::slice::from_ref(&create)
        ));
        plan["steps"]["add-return"]["input"]["destination"] = json!("10.13.0.3");
        assert!(!published_resource(&plan, &spec, &remove, &[create]));
    }

    #[test]
    fn counter_evidence_requires_an_increase_in_the_exact_chain_and_rule() {
        let mut before = step(
            1,
            "before",
            Some(r#"{"counters":[{"chain":"forward","rule":0,"packets":8}]}"#),
        );
        before.action = "nft.counter.read".into();
        before.target = "1:ai-router-forwarder".into();
        let baseline = json!({"expect":[],"counter_required":{"chain":"forward","rule":0}});
        assert!(evidence(&baseline, before.output.as_deref().unwrap()));
        assert!(!evidence(
            &baseline,
            r#"{"counters":[{"chain":"forward","rule":1,"packets":8}]}"#
        ));
        let mut after = step(2, "after", None);
        after.action = before.action.clone();
        after.target = before.target.clone();
        let spec = json!({"expect":[],"counter_from":{"step":"before","chain":"forward","rule":0}});
        let bound = prepare(&spec, &after, &[before]).unwrap().unwrap();
        assert!(evidence(
            &bound,
            r#"{"counters":[{"chain":"forward","rule":0,"packets":9}]}"#
        ));
        assert!(!evidence(
            &bound,
            r#"{"counters":[{"chain":"forward","rule":0,"packets":8},{"chain":"output","rule":0,"packets":99}]}"#
        ));
    }

    #[test]
    fn multi_node_steps_require_the_admitted_node_and_target() {
        let mut witness = step(1, "witness", None);
        witness.node_id = 2;
        witness.action = "nft.counter.read".into();
        witness.target = "2:ai-router-forwarder".into();
        let mut admitted = json!({
            "participants": [1, 2],
            "steps": {"witness": {
                "node": 2, "target": "2:ai-router-forwarder", "action": "nft.counter.read", "input": {}
            }},
        });
        assert!(bound_step(&admitted, &witness, false));

        admitted["participants"] = json!([1]);
        assert!(!bound_step(&admitted, &witness, false));
        admitted["participants"] = json!([1, 2]);
        witness.target = "1:ai-router-forwarder".into();
        assert!(!bound_step(&admitted, &witness, false));
        admitted["steps"]["witness"]["target"] = json!(witness.target);
        assert!(!bound_step(&admitted, &witness, false));
    }

    #[test]
    fn conditional_orders_depend_on_a_settled_earlier_step() {
        let next = step(3, "reload", None);
        let changed =
            json!({"input": {"reloaded": true}, "when": {"step": "publish", "changed": true}});
        assert_eq!(
            prepare(&changed, &next, &[step(1, "publish", Some("1"))]).unwrap(),
            Some(changed.clone())
        );
        assert_eq!(
            prepare(&changed, &next, &[step(1, "publish", Some("0"))]).unwrap(),
            None
        );
        assert!(prepare(&changed, &next, &[step(1, "publish", None)]).is_err());
        assert!(prepare(&changed, &next, &[step(4, "publish", Some("1"))]).is_err());
        assert!(prepare(&changed, &next, &[step(1, "publish", Some("false"))]).is_err());

        let cached = json!({"input": {"reset_failed": true}, "when": {
            "step": "snapshot", "expect": {"active_state": "failed", "sub_state": "failed"},
        }});
        assert!(
            prepare(
                &cached,
                &next,
                &[step(
                    2,
                    "snapshot",
                    Some(r#"{"active_state":"failed","sub_state":"failed"}"#)
                )]
            )
            .unwrap()
            .is_some()
        );
        assert_eq!(
            prepare(
                &cached,
                &next,
                &[step(
                    2,
                    "snapshot",
                    Some(r#"{"active_state":"inactive","sub_state":"dead"}"#)
                )]
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn a_list_of_sources_fills_nested_fields_from_the_pinned_read() {
        let restart = step(3, "restart", None);
        let spec = json!({"input": {"parity": true, "name": "box"}, "input_from": [
            {"step": "read", "field": "id", "target": "expect.id"},
            {"step": "read", "field": "started_at", "target": "expect.started_at"},
        ]});
        for status in ["pending", "sent"] {
            let mut waiting = step(1, "read", None);
            waiting.status = status.into();
            let waiting = [waiting];
            assert!(prepare(&spec, &restart, &waiting).is_err());
            assert_eq!(unresolved_reference(&spec, &restart, &waiting), None);
        }
        let incomplete = [step(1, "read", Some(r#"{"id":"abc"}"#))];
        assert_eq!(
            unresolved_reference(&spec, &restart, &incomplete),
            Some("engine.evidence_invalid")
        );
        let read = [step(
            1,
            "read",
            Some(r#"{"id":"abc","started_at":"t1","status":"running"}"#),
        )];
        assert_eq!(unresolved_reference(&spec, &restart, &read), None);
        let prepared = prepare(&spec, &restart, &read).unwrap().unwrap();
        assert_eq!(
            prepared["input"],
            json!({"parity": true, "name": "box", "expect": {"id": "abc", "started_at": "t1"}})
        );
        let bad = json!({"input": {}, "input_from": [{"step": "read", "field": "id", "target": "expect..id"}]});
        assert!(prepare(&bad, &restart, &read).is_err());
    }

    #[test]
    fn a_restart_order_inherits_the_invocation_from_the_pinned_read() {
        let restart = step(3, "restart", None);
        let spec = json!({"input": {"try_restart": true, "unit": "app.service"}, "input_from": {
            "step": "pin", "field": "invocation_id", "target": "from_invocation",
        }});
        let pinned = [step(1, "pin", Some(r#"{"invocation_id":"before"}"#))];
        let prepared = prepare(&spec, &restart, &pinned).unwrap().unwrap();
        assert_eq!(
            prepared["input"],
            json!({"try_restart": true, "unit": "app.service", "from_invocation": "before"})
        );
        assert!(prepare(&spec, &restart, &[step(1, "pin", Some("{}"))]).is_err());
    }

    #[test]
    fn a_poll_while_rule_matches_only_a_running_service() {
        let rule = json!({"expect": {}, "expect_one_of": {"state": ["running"]}});
        assert!(evidence(
            &rule,
            r#"{"invocation":"a","state":"running","result":"success","exit_code":null}"#
        ));
        assert!(!evidence(
            &rule,
            r#"{"invocation":"a","state":"finished","result":"success","exit_code":0}"#
        ));
        assert!(!evidence(
            &rule,
            r#"{"invocation":"a","state":"failed","result":"timeout","exit_code":null}"#
        ));
    }

    #[test]
    fn state_alternatives_still_require_the_exact_fields() {
        let spec = json!({"expect": {"main_pid": 0}, "expect_one_of": {"active_state": ["inactive", "unknown"]}});
        assert!(evidence(
            &spec,
            r#"{"main_pid":0,"active_state":"unknown"}"#
        ));
        assert!(!evidence(
            &spec,
            r#"{"main_pid":1,"active_state":"unknown"}"#
        ));
        assert!(!evidence(
            &spec,
            r#"{"main_pid":0,"active_state":"failed"}"#
        ));
        assert!(!evidence(&spec, r#"{"main_pid":0}"#));
    }

    #[test]
    fn a_php_empty_array_can_bind_explicit_alternatives() {
        let spec = json!({"expect": [], "expect_one_of": {"state": ["timed_out", "refused"]}});
        assert!(evidence(&spec, r#"{"state":"refused"}"#));
        assert!(evidence(&spec, r#"{"state":"timed_out"}"#));
        assert!(!evidence(&spec, r#"{"state":"connected"}"#));
        assert!(!evidence(&spec, "{}"));
        assert!(!evidence(&json!({"expect": []}), "{}"));
        assert!(!evidence(&json!({"expect": [], "expect_one_of": {}}), "{}"));
    }

    #[test]
    fn observed_read_is_retained_only_after_matching_evidence() {
        let line = json!({"status": "output", "stdout": r#"{"state":"present"}"#});
        let spec = json!({"observe": true, "expect": {"state": "present"}});
        assert!(matches!(read_result(&spec, &line),
            receipt_bound::Receipt::Done(value) if value == line["stdout"]));
        let bad = json!({"observe": true, "expect": {"state": "absent"}});
        assert!(matches!(
            read_result(&bad, &line),
            receipt_bound::Receipt::Failed { .. }
        ));
        let static_spec = json!({"expect": {"state": "present"}});
        assert!(matches!(read_result(&static_spec, &line),
            receipt_bound::Receipt::Done(value) if value.is_empty()));
    }

    #[test]
    fn masks_unqualified_fields_without_losing_presence_checks() {
        let line = json!({"status": "output", "stdout": r#"{"config":{"admitted":"value","unexpected":"private"}}"#});
        let spec = json!({"observe": true, "observe_keys": {"config": ["admitted"]}});
        let receipt_bound::Receipt::Done(value) = read_result(&spec, &line) else {
            panic!("expected matching read evidence");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&value).unwrap(),
            json!({"config": {"admitted": "value", "unexpected": null}})
        );
    }

    #[test]
    fn read_evidence_requires_the_exact_managed_file_metadata() {
        let spec =
            json!({"expect": {"state": "present", "type": "file", "uid": 0, "execute": true}});
        assert!(evidence(
            &spec,
            r#"{"state":"present","type":"file","uid":0,"mode":"0755"}"#
        ));
        assert!(!evidence(
            &spec,
            r#"{"state":"present","type":"file","uid":0,"mode":"0644"}"#
        ));
        assert!(!evidence(
            &spec,
            r#"{"state":"present","type":"symlink","uid":0,"mode":"0777"}"#
        ));
    }

    #[test]
    fn only_a_manual_host_deploy_can_bind_a_null_database_fence() {
        let mut row = OpRow {
            id: 1,
            kind: "instance.deploy".into(),
            input: json!({"deployment": {"variant": "development"}}).to_string(),
            state: None,
            status: "running".into(),
            current_step: None,
            cancel_requested_at: None,
            lock_key: None,
        };
        let mut state = json!({"swamp_run_id": "engine-1", "engine": {"owner": "rust", "receipt_plan": {
            "kind": row.kind, "fence": null, "dynamic": true
        }}});
        assert!(plan(&row, &state).is_ok());
        row.input =
            json!({"deployment": {"variant": "development"}, "origin": "automatic"}).to_string();
        assert!(plan(&row, &state).is_err());
        row.input = json!({"deployment": {"variant": "container"}}).to_string();
        assert!(plan(&row, &state).is_err());
        row.kind = "instance.rollback".into();
        state["engine"]["receipt_plan"]["kind"] = json!(row.kind);
        assert!(plan(&row, &state).is_err());
    }

    #[test]
    fn a_receipt_plan_cannot_switch_its_operation_or_fence() {
        let row = OpRow {
            id: 1,
            kind: "tool.apt_repository_remove".into(),
            input: "{}".into(),
            state: None,
            status: "running".into(),
            current_step: None,
            cancel_requested_at: None,
            lock_key: Some("node_tools:1:apt".into()),
        };
        let mut state = json!({"swamp_run_id": "engine-1", "engine": {"owner": "rust", "receipt_plan": {
            "kind": row.kind, "fence": "node_tools:1:apt"
        }}});
        assert!(plan(&row, &state).is_ok());
        state["engine"]["receipt_plan"]["fence"] = json!("node_tools:2:apt");
        assert!(plan(&row, &state).is_err());
        state["engine"]["receipt_plan"]["fence"] = json!("node_tools:1:apt");
        state["swamp_run_id"] = json!("engine-2");
        assert!(plan(&row, &state).is_err());
    }

    #[test]
    fn a_native_member_plan_requires_the_registered_parent_and_swamp_run() {
        let mut row = OpRow {
            id: 1,
            kind: "instance.register".into(),
            input: "{}".into(),
            state: None,
            status: "running".into(),
            current_step: None,
            cancel_requested_at: None,
            lock_key: Some("process:7".into()),
        };
        let run = "39cbd56b-92ee-456d-a63a-98172afeee90";
        let mut state = json!({"swamp_run_id": run, "engine": {"owner": "rust", "receipt_plan": {
            "kind": row.kind, "fence": "process:7", "native_run": run,
        }}});
        assert!(plan(&row, &state).is_ok());
        state["swamp_run_id"] = json!("engine-1");
        assert!(plan(&row, &state).is_err());
        state["swamp_run_id"] = json!(run);
        row.kind = "instance.clone".into();
        state["engine"]["receipt_plan"]["kind"] = json!(row.kind);
        assert!(plan(&row, &state).is_err());
    }
}
