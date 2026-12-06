//! Resolve a seed copy's fenced steps from matched observations of the admitted resources.
use std::collections::{BTreeMap, BTreeSet};

use orbit_nats::machine::NodeCapabilities;
use serde_json::{Value, json};

use crate::engine::{self, OpRow, StepRow, receipt_bound::Receipt};
use crate::families::{EngineHandler, receipt_plan};

pub(crate) const PLAN: &str = "instance.seed_copy.r1";
pub(crate) const KIND: &str = "instance.seed_copy";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

fn output(steps: &[StepRow], name: &str) -> Option<Value> {
    let step = steps
        .iter()
        .find(|step| step.name == name && step.status == "done")?;
    serde_json::from_str(step.output.as_deref()?).ok()
}

fn snapshots(resource: &Value) -> impl Iterator<Item = &Value> {
    resource["snapshots"].as_array().into_iter().flatten()
}

fn snapshot_named<'a>(resource: &'a Value, name: &str) -> Option<&'a Value> {
    snapshots(resource).find(|snapshot| snapshot["name"] == name)
}

fn base(resource: &Value) -> Option<&str> {
    snapshots(resource)
        .filter_map(|snapshot| snapshot["name"].as_str())
        .find(|name| name.starts_with("base-"))
}

fn seed_name(row: &OpRow) -> laravel::Result<String> {
    let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
    input["commit"]
        .as_str()
        .map(|commit| format!("seed-{commit}"))
        .ok_or_else(|| engine::fail("instance.seed_plan_invalid"))
}

fn targets(row: &OpRow) -> laravel::Result<Vec<i64>> {
    let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
    serde_json::from_value(input["targets"].clone()).map_err(engine::fail)
}

fn passed(steps: &[StepRow], target: i64) -> bool {
    let instance = format!("verify-instance-{target}");
    let volume = format!("verify-volume-{target}");
    steps
        .iter()
        .any(|step| step.name == instance && step.status == "done")
        && steps
            .iter()
            .all(|step| step.name != volume || step.status == "done")
}

pub(in crate::families) fn reports(row: &OpRow, steps: &[StepRow]) -> laravel::Result<Vec<Value>> {
    Ok(targets(row)?.into_iter().map(|target| {
        let detail = steps.iter().find(|step| step.status == "failed"
            && step.name.ends_with(&format!("-{target}")))
            .and_then(|step| step.error_code.as_deref());
        json!({"node_id": target, "status": if passed(steps, target) { "succeeded" } else { "failed" }, "detail": detail})
    }).collect())
}

pub(in crate::families) async fn expand_release(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    steps: &[StepRow],
    state: &mut Value,
) -> laravel::Result<bool> {
    let Some(instance) = output(steps, "release-read-instance") else {
        return Ok(false);
    };
    if snapshot_named(&instance, &seed_name(row)?).is_none() {
        return Ok(false);
    }
    let volume = output(steps, "release-read-volume");
    if volume.is_none() && steps.iter().any(|step| step.name == "release-read-volume") {
        return Ok(false);
    }
    let mut expanded = false;
    for (half, observed) in [("instance", Some(&instance)), ("volume", volume.as_ref())] {
        let Some(observed) = observed else { continue };
        let template = format!("release-{half}");
        let Some(step) = steps
            .iter()
            .find(|step| step.name == template && step.status == "pending")
        else {
            continue;
        };
        let specifications = &mut state["engine"]["receipt_plan"]["steps"];
        let spec = specifications[&template].clone();
        let mut after = template;
        for (index, snapshot) in snapshots(observed)
            .filter_map(|snapshot| snapshot["name"].as_str())
            .filter(|name| name.starts_with("base-"))
            .enumerate()
        {
            let name = format!("release-{half}-{}", index + 1);
            let mut input = spec.clone();
            input["input"]["name"] = json!(snapshot);
            input["seed"]["phase"] = json!("release-emit");
            let now = engine::now();
            tx.query("insert into operation_engine_steps (operation_id, name, node_id, action, target, after,
                budget_ms, resend_ms, success, created_at, updated_at) values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
                .bind(row.id).bind(&name).bind(step.node_id).bind(&step.action).bind(&step.target)
                .bind(json!([after]).to_string()).bind(step.budget_ms).bind(step.resend_ms)
                .bind("applied").bind(&now).bind(&now).statement().await?;
            specifications[&name] = input;
            after = name;
        }
        engine::step_update(
            tx,
            step.id,
            "status='skipped', done_ms=?",
            vec![json!(engine::now_ms())],
        )
        .await?;
        expanded = true;
    }
    Ok(expanded)
}

/// Determine what to send after previous steps have settled. A skipped target step never emits an order.
pub(in crate::families) fn resolve(
    row: &OpRow,
    steps: &[StepRow],
    step: &StepRow,
    spec: &mut Value,
) -> laravel::Result<bool> {
    let seed = spec["seed"].clone();
    let phase = seed["phase"]
        .as_str()
        .ok_or_else(|| engine::fail("instance.seed_plan_invalid"))?;
    if phase == "source" {
        let mut cohort = BTreeMap::<i64, BTreeSet<&str>>::new();
        for step in steps {
            cohort.entry(step.node_id).or_default().insert(&step.action);
        }
        spec["seed"]["cohort"] = json!(cohort);
        spec["seed"]["snapshot"] = json!(seed_name(row)?);
        return Ok(true);
    }
    let input = &mut spec["input"];
    if let Some(target) = seed["target"].as_i64() {
        if steps
            .iter()
            .take_while(|previous| previous.id != step.id)
            .any(|previous| {
                previous.status == "failed" && previous.name.ends_with(&format!("-{target}"))
            })
        {
            return Ok(false);
        }
        let source =
            output(steps, "source").ok_or_else(|| engine::fail("instance.seed_plan_invalid"))?;
        match phase {
            "inspect" => return Ok(base(&source).is_some()),
            "rename" => {
                let Some(base) = base(&source) else {
                    return Ok(false);
                };
                let half = seed["half"]
                    .as_str()
                    .ok_or_else(|| engine::fail("instance.seed_plan_invalid"))?;
                let resource = output(steps, &format!("inspect-{half}-{target}"))
                    .ok_or_else(|| engine::fail("instance.seed_plan_invalid"))?;
                if snapshot_named(&resource, base).is_some() {
                    return Ok(false);
                }
                let previous = base.replacen("base-", "seed-", 1);
                let Some(snapshot) = snapshot_named(&resource, &previous) else {
                    return Ok(false);
                };
                input["from"] = json!(previous);
                input["to"] = json!(base);
                input["created_at"] = snapshot["created_at"].clone();
            }
            "pin" | "push" => {
                let remote = output(steps, &format!("listener-{target}"))
                    .ok_or_else(|| engine::fail("instance.seed_plan_invalid"))?;
                let destination = if phase == "pin" {
                    input
                } else {
                    &mut input["destination"]
                };
                destination["address"] = remote["address"].clone();
                destination["certificate"] = remote["certificate"].clone();
            }
            "verify" => spec["seed"]["snapshot"] = json!(seed_name(row)?),
            _ => return Err(engine::fail("instance.seed_plan_invalid")),
        }
    } else if phase.starts_with("release") {
        if !targets(row)?
            .into_iter()
            .all(|target| passed(steps, target))
        {
            return Ok(false);
        }
        return Ok(phase != "release");
    }
    Ok(true)
}

pub(in crate::families) async fn qualify(spec: &Value) -> laravel::Result<bool> {
    let Some(cohort) = spec["seed"]["cohort"].as_object() else {
        return Ok(true);
    };
    for (node, actions) in cohort {
        let node = node.parse().map_err(engine::fail)?;
        let report = engine::node_report(node).await?;
        let Ok(report) = serde_json::from_value::<NodeCapabilities>(report) else {
            return Ok(false);
        };
        let actions =
            serde_json::from_value::<Vec<String>>(actions.clone()).map_err(engine::fail)?;
        if actions
            .iter()
            .any(|action| !report.actions.contains(action) || !report.node_targets.contains(action))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(in crate::families) fn read_receipt(step: &StepRow, spec: &Value, stdout: &str) -> Receipt {
    let evidence = serde_json::from_str::<Value>(stdout)
        .ok()
        .and_then(|value| safe_output(step.action.as_str(), spec, &value));
    match evidence {
        Some(output) => Receipt::Done(output.to_string()),
        None => Receipt::Failed {
            code: "instance.seed_evidence_mismatch".into(),
        },
    }
}

fn safe_output(action: &str, spec: &Value, value: &Value) -> Option<Value> {
    let phase = spec["seed"]["phase"].as_str()?;
    let present = value["state"] == "present";
    let has_seed = || {
        spec["seed"]["snapshot"]
            .as_str()
            .is_some_and(|name| snapshot_named(value, name).is_some())
    };
    match phase {
        "source" if present && has_seed() => {}
        "release-read" if present => {}
        "listener" if value["address"] == spec["input"]["address"] => {
            let certificate = value["certificate"].as_str()?;
            if !certificate.starts_with("-----BEGIN CERTIFICATE-----\n")
                || certificate.len() > 16_384
            {
                return None;
            }
            return Some(json!({"address": value["address"], "certificate": certificate}));
        }
        "pin" if value["address"] == spec["input"]["address"] && value["trusted"] == true => {
            return Some(json!({"address": value["address"], "trusted": true}));
        }
        "inspect" if matches!(value["state"].as_str()?, "absent" | "present") => {}
        "verify"
            if present
                && has_seed()
                && (action != "incus.instance.read" || value["status"] == "Stopped") => {}
        _ => return None,
    }
    // An Incus instance read also returns its configuration, which may contain secrets.
    let snapshots: Option<Vec<_>> = snapshots(value)
        .map(|snapshot| Some(json!({"name": snapshot["name"].as_str()?, "created_at": snapshot["created_at"].as_str()?})))
        .collect();
    Some(json!({"snapshots": snapshots?}))
}

crate::families::engine_handler!(HANDLER);
crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_only_snapshot_identity_from_an_instance_read() {
        let spec = json!({"seed": {"phase": "source", "snapshot": "seed-wanted"}});
        let value = json!({
            "state": "present",
            "config": {"environment.TOKEN": "example"},
            "snapshots": [{"name": "seed-wanted", "created_at": "2026-12-02T10:00:00Z", "other": "example"}]
        });
        assert_eq!(
            safe_output("incus.instance.read", &spec, &value),
            Some(
                json!({"snapshots": [{"name": "seed-wanted", "created_at": "2026-12-02T10:00:00Z"}]})
            )
        );
    }

    #[test]
    fn a_missing_admitted_seed_or_running_holder_is_unverified() {
        let source = json!({"seed": {"phase": "source", "snapshot": "seed-wanted"}});
        let mut value = json!({"state": "present", "status": "Running", "snapshots": []});
        assert!(safe_output("incus.instance.read", &source, &value).is_none());
        value["snapshots"] = json!([{"name": "seed-wanted", "created_at": "2026-12-02T10:00:00Z"}]);
        let verify = json!({"seed": {"phase": "verify", "snapshot": "seed-wanted"}});
        assert!(safe_output("incus.instance.read", &verify, &value).is_none());
        value["status"] = json!("Stopped");
        assert!(safe_output("incus.instance.read", &verify, &value).is_some());
    }
}
