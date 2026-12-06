//! Receipt-driven removal of a Gateway-admitted development clone.
use laravel::db::AnyTransaction;
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, StepRow, WRITER, receipt_bound},
};

pub(crate) const PLAN: &str = "instance.destroy.development-clone";
const KIND: &str = "instance.destroy";

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt(node, line)),
};

const INCOMPLETE: &str = "instance.removal_incomplete";
const RULE_SLOTS: usize = 16;

#[derive(Debug, PartialEq)]
pub(super) enum Work {
    Send(Value),
    Done(&'static str),
    Skip,
}

#[derive(Debug)]
pub(super) struct Refusal(pub(super) &'static str);

pub(super) struct Container<'a> {
    instance_id: i64,
    name: &'a str,
    project: &'a str,
    pool: &'a str,
    acl: &'a str,
    firewall_prefix: &'a str,
}

pub(crate) fn matches_admitted_clone(input: &Value, instance: i64, node: i64) -> bool {
    Container::from(input, instance, node).is_ok()
}

impl<'a> Container<'a> {
    pub(super) fn from(input: &'a Value, instance_id: i64, node_id: i64) -> Result<Self, Refusal> {
        let c = &input["container_destroy"];
        let source = c["clone_source_instance_id"].as_i64();
        let name = format!("instance-{instance_id}");
        let rule_prefix = format!("orbit:{name}-");
        if instance_id < 1
            || node_id < 1
            || input["instance_id"] != instance_id
            || input["node_id"] != node_id
            || input["environment"] != "development"
            || input["force"] != true
            || !input["name"]
                .as_str()
                .is_some_and(|name| !name.is_empty() && name != "default")
            || c["instance_id"] != instance_id
            || c["name"] != name
            || c["acl"] != name
            || c["firewall_prefix"] != rule_prefix
            || !matches!(
                c["project"].as_str(),
                Some("orbit-instances" | "orbit-instances-nested")
            )
            || c["pool"] != "orbit-instances"
            || source.is_none_or(|id| id < 1 || id == instance_id)
            || !c["inner_volume"].is_null()
            || !c["ci_hold"].is_null()
        {
            return Err(Refusal(
                "the admitted clone identity is outside the removal plan",
            ));
        }

        Ok(Self {
            instance_id,
            name: c["name"].as_str().unwrap_or_default(),
            project: c["project"].as_str().unwrap_or_default(),
            pool: c["pool"].as_str().unwrap_or_default(),
            acl: c["acl"].as_str().unwrap_or_default(),
            firewall_prefix: c["firewall_prefix"].as_str().unwrap_or_default(),
        })
    }

    pub(super) fn work(
        &self,
        step: &str,
        output: impl Fn(&str) -> Option<String>,
    ) -> Result<Work, Refusal> {
        let read = || checked_read(answer(&output, "read")?, self.pool);
        let rules = || inventory(answer(&output, "rules")?, "rules");
        let ensure = |state: &str| {
            Work::Send(json!({
                "project": self.project, "name": self.name, "state": state,
                "force": true, "timeout_seconds": 300,
            }))
        };
        let work = match step {
            "read" => Work::Send(json!({
                "project": self.project, "name": self.name, "timeout_seconds": 30, "expanded": true,
            })),
            "check" => Work::Done(if read()?.is_some() {
                "checked"
            } else {
                "absent"
            }),
            "rules" => Work::Send(json!({"comment_prefix": self.firewall_prefix})),
            "ruleplan" => {
                let rows = rules()?;
                if rows.len() > RULE_SLOTS || rows.iter().any(|rule| !self.owned_rule(rule)) {
                    return Err(Refusal(
                        "an owned firewall rule cannot be deleted by its tuple",
                    ));
                }
                Work::Done("planned")
            }
            "stop" => match read()? {
                Some(read) if read["status"] != "Stopped" && read["ephemeral"] != true => {
                    ensure("stopped")
                }
                _ => Work::Skip,
            },
            "guard" => {
                if read()?.is_some_and(|read| {
                    read["config"]["security.protection.delete"]
                        .as_str()
                        .is_some_and(|value| {
                            matches!(
                                value.to_ascii_lowercase().as_str(),
                                "true" | "1" | "yes" | "on"
                            )
                        })
                }) {
                    return Err(Refusal("the container is protected from deletion"));
                }
                Work::Done("unprotected")
            }
            "delete" => {
                if read()?.is_some() {
                    ensure("absent")
                } else {
                    Work::Skip
                }
            }
            "acl" => Work::Send(json!({
                "project": "default", "name": self.acl, "state": "absent", "timeout_ms": 60_000,
            })),
            "relist" => Work::Send(json!({
                "project": self.project, "pool": self.pool, "name_prefix": self.name,
                "timeout_ms": 30_000,
            })),
            "verify" => {
                let volumes = inventory(answer(&output, "relist")?, "volumes")?;
                if volumes
                    .iter()
                    .any(|volume| !volume["type"].is_string() || !volume["name"].is_string())
                {
                    return Err(Refusal("the relist answer holds no typed volumes"));
                }
                if volumes
                    .iter()
                    .any(|volume| volume["type"] == "container" && volume["name"] == self.name)
                {
                    return Err(Refusal("an owned Incus resource still exists"));
                }
                Work::Done("verified")
            }
            "discard" => Work::Send(json!({"legacy": true})),
            step if step.starts_with("detach-") => Work::Skip,
            step if step.starts_with("rule-") => {
                let slot = step["rule-".len()..]
                    .parse::<usize>()
                    .ok()
                    .filter(|slot| *slot < RULE_SLOTS)
                    .ok_or(Refusal("the firewall slot is outside the removal plan"))?;
                match rules()?.get(slot) {
                    Some(rule) if self.owned_rule(rule) => {
                        let mut rule = rule.clone();
                        rule["ensure"] = json!("absent");
                        Work::Send(rule)
                    }
                    Some(_) => {
                        return Err(Refusal("the firewall rule no longer matches the clone"));
                    }
                    None => Work::Skip,
                }
            }
            step => {
                let id = self.instance_id;
                let path = match step {
                    "file-mail" => format!("/var/lib/orbit/instance-mail/instance-{id}"),
                    "file-mirror" => format!("/var/lib/orbit/instance-repositories/{id}.git"),
                    "file-seeding" => {
                        format!("/var/lib/orbit/instance-repositories/{id}.git.seeding")
                    }
                    "file-base" => format!("/var/tmp/orbit-task-base-{id}"),
                    "file-asleep" => {
                        format!("/data/caddy/orbit/hibernation/app-instance-{id}.asleep")
                    }
                    "file-cold" => format!("/data/caddy/orbit/hibernation/app-instance-{id}.cold"),
                    "file-log" => format!("/data/caddy/orbit/hibernation/app-instance-{id}.log"),
                    "file-awake" => format!("/dev/shm/orbit/hibernation/app-instance-{id}.awake"),
                    "file-power" => format!("/var/lib/orbit/executor/power/{id}"),
                    _ => return Err(Refusal("the step is outside the clone removal plan")),
                };
                Work::Send(json!({"state": "absent", "path": path, "recursive": true}))
            }
        };
        Ok(work)
    }

    fn owned_rule(&self, rule: &Value) -> bool {
        rule["unaddressable"].is_null()
            && rule["comment"]
                .as_str()
                .is_some_and(|comment| comment.starts_with(self.firewall_prefix))
    }
}

fn answer(output: &impl Fn(&str) -> Option<String>, step: &str) -> Result<Value, Refusal> {
    output(step)
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .filter(Value::is_object)
        .ok_or(Refusal("the receipt output is not a JSON object"))
}

fn inventory(mut answer: Value, field: &str) -> Result<Vec<Value>, Refusal> {
    answer[field]
        .take()
        .as_array_mut()
        .filter(|rows| rows.iter().all(Value::is_object))
        .map(std::mem::take)
        .ok_or(Refusal("the answer holds no typed inventory"))
}

fn checked_read(read: Value, pool: &str) -> Result<Option<Value>, Refusal> {
    if read["state"] == "absent" {
        return Ok(None);
    }
    let disks = read["disks"]
        .as_array()
        .ok_or(Refusal("the instance read holds no disks"))?;
    if read["state"] != "present"
        || !read["status"].is_string()
        || !read["ephemeral"].is_boolean()
        || !read["config"].is_object()
        || disks.iter().any(|disk| {
            !disk["key"].is_string()
                || !matches!(disk["origin"].as_str(), Some("instance" | "profile"))
                || disk.get("pool").is_none()
                || disk.get("source").is_none()
        })
    {
        return Err(Refusal("the instance read is not the typed answer"));
    }
    if read["type"] != "container"
        || !disks
            .iter()
            .any(|disk| disk["key"] == "root" && disk["pool"] == pool)
    {
        return Err(Refusal(
            "the admitted name is not a container on the admitted pool",
        ));
    }
    if disks
        .iter()
        .any(|disk| !disk["pool"].is_null() && !disk["source"].is_null())
    {
        return Err(Refusal(
            "a custom volume is outside the admitted clone removal plan",
        ));
    }
    Ok(Some(read))
}

#[derive(laravel::db::FromRow)]
struct Target {
    target_id: i64,
    node_id: i64,
}

async fn target(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    state: &Value,
) -> laravel::Result<Target> {
    if row.kind != KIND
        || state["engine"]["owner"] != "rust"
        || state["engine"]["plan"] != PLAN
        || state["swamp_run_id"] != format!("engine-{}", row.id)
    {
        return Err(engine::fail("engine.instance_plan_mismatch"));
    }
    tx.query(
        "select target_id, node_id from operations where id=? and target_type='instance'
            and operation_version=1 and parent_operation_id is null
            and lock_key='instance:' || target_id",
    )
    .bind(row.id)
    .select_one_as()
    .await?
    .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))
}

fn step_action(name: &str) -> Option<&'static str> {
    Some(match name {
        "read" => "incus.instance.read",
        "rules" => "ufw.rule.list",
        "relist" => "incus.volume.list",
        "stop" | "delete" => "incus.instance.ensure",
        "acl" => "incus.acl.ensure",
        "discard" => "discard",
        "check" | "ruleplan" | "guard" | "verify" => "instance.destroy_check",
        name if name.starts_with("detach-") => "incus.device.ensure",
        name if name.starts_with("rule-") => "ufw.ensure_rule",
        name if name.starts_with("file-") => "file.ensure",
        _ => return None,
    })
}

fn route_action(name: &str) -> Option<&'static str> {
    if name == "release" {
        return Some("route.release");
    }
    let (kind, _) = name.split_once('-')?;
    Some(match kind {
        "account" => "account.read",
        "identity" | "guard" => "route.guard",
        "dnsread" | "caddyread" => "file.read",
        "dnsunlink" | "caddyunlink" | "leaf" | "leafhome" => "file.ensure",
        "dns" | "withdraw" => "config.apply",
        "poll" => "http.probe",
        "sibling" => "route.probe",
        _ => return None,
    })
}

fn step_matches(step: &StepRow, target: &Target) -> bool {
    if step.on_failure != 0 || step.optional != 0 {
        return false;
    }
    if route_action(&step.name) == Some(step.action.as_str()) {
        return match step.action.as_str() {
            "route.guard" | "route.release" | "route.probe" => {
                step.node_id == 0 && step.target == "gateway"
            }
            _ => step.node_id > 0 && step.target == step.node_id.to_string(),
        };
    }
    if step_action(&step.name) != Some(step.action.as_str()) {
        return false;
    }
    if step.action == "instance.destroy_check" {
        return step.node_id == 0 && step.target == "gateway";
    }
    let id = if step.action == "discard" {
        target.target_id
    } else {
        target.node_id
    };
    step.node_id == target.node_id && step.target == id.to_string()
}

enum Transition {
    Send(Value),
    Done(String),
    Failed { code: String, detail: String },
    RequestWithdrawal,
}

fn withdrawal(step: &StepRow, state: &Value) -> laravel::Result<Transition> {
    let work = &state["engine"]["withdrawal_work"];
    if work["name"] != step.name {
        return Ok(Transition::RequestWithdrawal);
    }
    if let Some(code) = work["code"].as_str() {
        return Ok(Transition::Failed {
            code: code.to_owned(),
            detail: work["detail"].as_str().unwrap_or_default().to_owned(),
        });
    }
    if let Some(output) = work["output"].as_str() {
        return Ok(Transition::Done(output.to_owned()));
    }
    if step.node_id > 0 && work["input"].is_object() {
        return Ok(Transition::Send(work["input"].clone()));
    }
    Err(engine::fail("engine.instance_plan_mismatch"))
}

async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    loop {
        let work = {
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

            let target = target(&mut tx, &row, &state).await?;
            let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
            let container = Container::from(&input, target.target_id, target.node_id)
                .map_err(|refusal| engine::fail(refusal.0))?;
            let steps = engine::steps(&mut tx, id).await?;
            if steps.is_empty() || steps.iter().any(|step| !step_matches(step, &target)) {
                return Err(engine::fail("engine.instance_plan_mismatch"));
            }
            let now = engine::now_ms();
            let failed = steps.iter().any(|step| step.status == "failed");
            let cancelled = row.cancel_requested_at.is_some();
            let sent = steps.iter().find(|step| {
                step.status == "sent"
                    && (!failed && !cancelled || step.first_order_expires_ms.is_some())
            });
            let next = match sent {
                Some(step) if deadline && step.resend_at_ms.is_some_and(|at| now >= at) => {
                    Some(step)
                }
                Some(_) => None,
                None if failed || cancelled => None,
                None => steps.iter().find(|step| step.status == "pending"),
            };
            let Some(step) = next else {
                if sent.is_none() {
                    state["engine"]["finished_ms"] = json!(now);
                    state["engine"]["withdrawal_requested"] = Value::Null;
                    state["engine"]["withdrawal_work"] = Value::Null;
                    engine::change(
                        &mut tx,
                        id,
                        false,
                        "state=?, current_step=null",
                        vec![state],
                    )
                    .await?;
                    tx.commit().await?;
                }
                return Ok(());
            };
            let work = if route_action(&step.name).is_some() {
                withdrawal(step, &state)?
            } else {
                match container.work(&step.name, |name| {
                    steps
                        .iter()
                        .find(|row| row.name == name && row.status == "done")
                        .and_then(|row| row.output.clone())
                }) {
                    Ok(Work::Send(input)) => Transition::Send(input),
                    Ok(Work::Done(output)) => Transition::Done(output.to_owned()),
                    Ok(Work::Skip) => Transition::Done("not needed".to_owned()),
                    Err(refusal) => Transition::Failed {
                        code: INCOMPLETE.to_owned(),
                        detail: refusal.0.to_owned(),
                    },
                }
            };
            let work = match work {
                Transition::RequestWithdrawal => {
                    state["engine"]["withdrawal_requested"] = json!(step.name);
                    state["engine"]["withdrawal_work"] = Value::Null;
                    engine::change(
                        &mut tx,
                        id,
                        false,
                        "state=?, current_step=?",
                        vec![state, json!(step.name)],
                    )
                    .await?;
                    tx.commit().await?;
                    return Ok(());
                }
                Transition::Send(input) => {
                    if !receipt_bound::within_replay_window(
                        step.first_order_expires_ms,
                        now + engine::EXPIRES_AFTER_MS as i64,
                    ) {
                        engine::step_update(&mut tx, step.id, "resend_at_ms=null", vec![]).await?;
                        tx.commit().await?;
                        return Ok(());
                    }
                    let mut step = step.clone();
                    step.sends += 1;
                    step.resend_at_ms = Some(now + step.resend_ms);
                    engine::step_update(&mut tx, step.id,
                        "status='sent', sends=?, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
                        vec![json!(step.sends), json!(now), json!(step.resend_at_ms)]).await?;
                    engine::change(&mut tx, id, false, "current_step=?", vec![json!(step.name)])
                        .await?;
                    Some((step, input, format!("instance:{}", target.target_id)))
                }
                Transition::Done(output) => {
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='done', done_ms=?, output=?",
                        vec![json!(now), json!(output)],
                    )
                    .await?;
                    None
                }
                Transition::Failed { code, detail } => {
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='failed', done_ms=?, error_code=?, error_detail=?",
                        vec![json!(now), json!(code), json!(detail)],
                    )
                    .await?;
                    None
                }
            };
            tx.commit().await?;
            work
        };
        if let Some((step, mut input, fence)) = work {
            if step.action == "config.apply" {
                engine::put_content(step.node_id, &mut input).await?;
            }
            if !receipt_bound::publish_step(id, &step, input, &fence).await? {
                return Ok(());
            }
        }
    }
}

async fn receipt(node: i64, line: Value) -> laravel::Result<()> {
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
        let target = target(&mut tx, &row, &state).await?;
        let steps = engine::steps(&mut tx, id).await?;
        let Some(step) = steps
            .iter()
            .find(|step| step.name == name && step.node_id == node)
        else {
            return Ok(());
        };
        if !step_matches(step, &target) {
            return Err(engine::fail("engine.instance_plan_mismatch"));
        }
        let identity = format!("{id}:{name}");
        let mut reply = &line;
        while reply["status"] == "refused" && reply["reason"] == "replayed_nonce" {
            reply = &reply["first"];
        }
        let receipt = if name == "discard"
            && step.first_order_expires_ms.is_some()
            && line["operation"] == identity
            && reply["operation"] == identity
            && reply["action"] == step.action
            && reply["target"] == step.target
            && matches!(
                serde_json::from_value::<Outcome>(reply.clone()),
                Ok(Outcome::Done)
            ) {
            Some(receipt_bound::Receipt::Done(String::new()))
        } else {
            let success = match step.action.as_str() {
                "incus.instance.read"
                | "ufw.rule.list"
                | "incus.volume.list"
                | "file.read"
                | "account.read" => "output",
                "discard" => "done",
                _ => "applied",
            };
            receipt_bound::result(step, &line, &identity, success, |_| true)
        };
        let Some(receipt) = receipt else {
            return Ok(());
        };
        receipt_bound::record(&mut tx, step, receipt).await?;
        tx.commit().await?;
    }
    advance(id, false).await
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    fn admitted() -> Value {
        json!({
            "instance_id": 41, "node_id": 3, "environment": "development", "force": true,
            "name": "proof-copy",
            "container_destroy": {
                "instance_id": 41, "project": "orbit-instances", "name": "instance-41",
                "pool": "orbit-instances", "acl": "instance-41", "clone_source_instance_id": 40,
                "firewall_prefix": "orbit:instance-41-",
            },
        })
    }

    fn running_container() -> Value {
        json!({
            "state": "present", "status": "Running", "type": "container", "ephemeral": false,
            "config": {},
            "disks": [{
                "key": "root", "origin": "instance", "pool": "orbit-instances", "source": null
            }],
        })
    }

    #[test]
    fn only_a_distinct_forced_development_clone_has_a_plan() {
        let mut input = admitted();
        assert!(Container::from(&input, 41, 3).is_ok());
        assert!(Container::from(&input, 40, 3).is_err());
        assert!(Container::from(&input, 41, 2).is_err());
        input["container_destroy"]["clone_source_instance_id"] = json!(41);
        assert!(Container::from(&input, 41, 3).is_err());
    }

    #[test]
    fn read_receipt_controls_stop_and_delete_and_checks_the_pool() {
        let input = admitted();
        let container = Container::from(&input, 41, 3).unwrap();
        let mut read = running_container();
        let stopped = container.work("stop", |_| Some(read.to_string())).unwrap();
        assert!(matches!(stopped, Work::Send(input) if input["state"] == "stopped"));
        read["ephemeral"] = json!(true);
        assert_eq!(
            container.work("stop", |_| Some(read.to_string())).unwrap(),
            Work::Skip
        );
        assert!(
            matches!(container.work("delete", |_| Some(read.to_string())), Ok(Work::Send(input)) if input["state"] == "absent")
        );
        read["disks"][0]["pool"] = json!("foreign");
        assert!(container.work("check", |_| Some(read.to_string())).is_err());
        assert!(container.work("check", |_| None).is_err());
    }

    #[test]
    fn malformed_inventories_do_not_authorize_mutations() {
        let input = admitted();
        let container = Container::from(&input, 41, 3).unwrap();
        let rules = json!({"rules": [{"unaddressable": true, "comment": "orbit:instance-41-web"}]});
        assert!(
            container
                .work("ruleplan", |_| Some(rules.to_string()))
                .is_err()
        );
        assert!(
            container
                .work("rule-0", |_| Some(rules.to_string()))
                .is_err()
        );
        assert!(
            container
                .work("verify", |_| Some(json!({"volumes": [null]}).to_string()))
                .is_err()
        );
        let present = json!({"volumes": [{"type": "container", "name": "instance-41"}]});
        assert!(
            container
                .work("verify", |_| Some(present.to_string()))
                .is_err()
        );
    }
}

crate::families::engine_handler!(HANDLER);
