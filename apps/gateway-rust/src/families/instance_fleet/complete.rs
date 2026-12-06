//! Complete the admitted clone through R5 or the bounded signed service graph.
use serde_json::{Value, json};

use super::{claim, end, gateway_db, incompatible, load};
use crate::{
    engine::{self, StepRow},
    families::receipt_plan,
};

#[path = "instance_complete_runtime.rs"]
mod runtime;

pub(super) const KIND: &str = "instance.complete";
pub(crate) const PLAN: &str = "instance.complete.r5";
pub(crate) const SERVICES_PLAN: &str = "instance.complete.r1";

fn revision(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| fields.len() == 4)
        && value["device"].as_u64().is_some()
        && value["inode"].as_u64().is_some()
        && value["ctime_unix_seconds"].as_i64().is_some()
        && value["ctime_nanoseconds"]
            .as_u64()
            .is_some_and(|ns| ns < 1_000_000_000)
}

fn version(value: &Value) -> bool {
    value.as_str().is_some_and(|value| {
        let parts: Vec<_> = value.split('.').collect();
        parts.len() == 3
            && parts.iter().all(|part| {
                (1..=6).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
            })
    })
}

pub(in crate::families) fn captured(spec: &Value, stdout: &str) -> Option<String> {
    let value: Value = serde_json::from_str(stdout).ok()?;
    let captured = match (spec["capture"].as_str()?, spec["action"].as_str()?) {
        ("directory_revision", "file.stat")
            if value["status"] == "revision"
                && value["kind"] == "directory"
                && revision(&value["metadata"]["revision"]) =>
        {
            &value["metadata"]["revision"]
        }
        ("node_version", "vite.node.select") if version(&value["version"]) => &value["version"],
        _ => return None,
    };
    Some(captured.to_string())
}

pub(in crate::families) fn bind_capture(
    spec: &mut Value,
    steps: &[StepRow],
) -> laravel::Result<()> {
    let Some(source) = spec["from_step"].as_str() else {
        return Ok(());
    };
    let output = steps
        .iter()
        .find(|step| step.name == source && step.status == "done")
        .and_then(|step| step.output.as_deref())
        .and_then(|output| serde_json::from_str::<Value>(output).ok())
        .ok_or_else(incompatible)?;
    match (spec["action"].as_str(), spec["input"]["state"].as_str()) {
        (Some("file.ensure"), Some("publish_directory")) if revision(&output) => {
            spec["input"]["publication"]["from_revision"] = output;
        }
        (Some("vite.node.install"), None) if version(&output) => {
            spec["input"]["version"] = output;
        }
        _ => return Err(incompatible()),
    }
    Ok(())
}

async fn services_plan(id: i64) -> laravel::Result<bool> {
    let rows = gateway_db()?
        .query(
            "select count(*) from operations where id=? and kind=? and target_type='instance'
            and operation_version=1 and json_extract(state,'$.engine.receipt_plan.kind')=?",
        )
        .bind(id)
        .bind(KIND)
        .bind(KIND)
        .scalar::<i64>()
        .await?;
    Ok(rows == Some(1))
}

pub(super) async fn receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    if runtime::bound(id).await? {
        return runtime::on_receipt(id, node, line, &name).await;
    }
    if services_plan(id).await? {
        receipt_plan::on_receipt(node, line).await?;
    }
    Ok(())
}

fn create_id(input: &Value, target: i64) -> Option<i64> {
    let plan = &input["direct_provisioning"];
    let id = input["create_operation_id"].as_i64().filter(|id| *id > 0)?;
    (plan["instance_id"] == target
        && input.get("route_id").is_some_and(Value::is_null)
        && input["route_create"].is_null()
        && ["database", "server_database", "server_valkey"]
            .iter()
            .all(|key| plan.get(*key).is_some_and(Value::is_null))
        && plan["container"]["processes"]
            .as_array()
            .is_some_and(Vec::is_empty))
    .then_some(id)
}

pub(crate) async fn matches_prepared(
    tx: &mut laravel::db::AnyTransaction<'_>,
    input: &Value,
    instance: i64,
    node: i64,
    operation: i64,
) -> laravel::Result<bool> {
    let Some(create) = create_id(input, instance) else {
        return Ok(false);
    };
    let checked = tx.query("select count(*) from operations c where c.id = ?
        and c.kind = 'instance.create' and c.target_type = 'instance' and c.target_id = ?
        and c.node_id = ? and c.status in ('succeeded','failed','cancelled','interrupted')
        and json_extract(c.result, '$.services') = 'seed'
        and json_type(c.input, '$.direct_provisioning.container') = 'object'
        and not exists (select 1 from operations newer where newer.kind = c.kind
            and newer.target_type = c.target_type and newer.target_id = c.target_id and newer.id > c.id)
        and exists (select 1 from instances i join instance_runtimes r on r.instance_id = i.id
            where i.id = c.target_id and i.node_id = c.node_id and r.node_id = c.node_id
            and i.name <> 'default'
            and (i.status = 'source_resolved' or i.status = 'removing')
            and i.starting_commit is not null and r.clone_source_instance_id is not null
            and r.power_state = 'running' and r.incus_project = 'orbit-instances'
            and r.fleet_start_pending = 0)
        and not exists (select 1 from operations f where f.kind = 'instance.fleet'
            and f.target_type = 'instance' and f.target_id = c.target_id
            and f.status in ('queued','running'))
        and not exists (select 1 from route_targets where instance_id = c.target_id)
        and not exists (select 1 from operation_engine_steps where operation_id = ?)")
        .bind(create).bind(instance).bind(node).bind(operation).scalar::<i64>().await?;
    Ok(checked == Some(1))
}

pub(super) async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    if runtime::bound(id).await? {
        return runtime::advance(id, deadline).await;
    }
    if services_plan(id).await? {
        return receipt_plan::advance(id, deadline).await;
    }
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let Some((row, input, mut state)) = load(&mut tx, id, KIND, PLAN).await? else {
        return Ok(());
    };
    if !state["engine"]["finished_ms"].is_null() || (deadline && row.status == "queued") {
        return Ok(());
    }
    if row.triggered_by.as_deref() != Some(&format!("node:{}", row.node_id))
        || row.lock_key.as_deref() != Some(&format!("instance:{}", row.target_id))
    {
        return Err(incompatible());
    }
    if !matches_prepared(&mut tx, &input, row.target_id, row.node_id, id).await? {
        return Err(incompatible());
    }
    claim(&mut tx, id, &row, &mut state).await?;
    let started = state["engine"]["started_ms"]
        .as_i64()
        .ok_or_else(incompatible)?;
    let budget = state["engine"]["budget_seconds"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .ok_or_else(incompatible)?;
    state["engine"]["deadline_ms"] = json!(started + 1000 * budget);
    let cancelled = row.cancel_requested_at.is_some();
    end(
        &mut tx,
        id,
        state,
        json!({
            "status": if cancelled { "cancelled" } else { "succeeded" },
            "error_code": cancelled.then_some("operation.cancelled"),
            "result": {"instance_id": row.target_id, "ready": !cancelled}
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

crate::families::local_plan!(PLAN);
crate::families::local_plan!(SERVICES_PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_receipts_capture_only_a_directory_revision_or_exact_node_version() {
        let revision = json!({"device":1,"inode":2,"ctime_unix_seconds":3,"ctime_nanoseconds":4});
        let stat = json!({"action":"file.stat","capture":"directory_revision"});
        let reply =
            json!({"status":"revision","kind":"directory","metadata":{"revision":revision}});
        assert_eq!(
            captured(&stat, &reply.to_string()),
            Some(revision.to_string())
        );
        let mut bad = reply;
        bad["kind"] = json!("symlink");
        assert!(captured(&stat, &bad.to_string()).is_none());
        let vite = json!({"action":"vite.node.select","capture":"node_version"});
        assert_eq!(
            captured(&vite, r#"{"version":"24.22.1","source_path":"/tmp/path"}"#),
            Some(r#""24.22.1""#.into())
        );
        assert!(captured(&vite, r#"{"version":"--help"}"#).is_none());
        assert!(captured(&stat, r#"{"version":"24.22.1"}"#).is_none());
    }

    #[test]
    fn rejects_even_an_already_published_route_and_any_work() {
        let input = json!({"create_operation_id": 41, "route_id": null, "direct_provisioning": {
            "instance_id": 7, "database": null, "server_database": null, "server_valkey": null,
            "container": {"processes": []}
        }});
        assert_eq!(create_id(&input, 7), Some(41));
        for (path, value) in [
            ("/route_id", json!(5)),
            ("/direct_provisioning/server_valkey", json!({})),
            ("/direct_provisioning/container/processes", json!([{}])),
        ] {
            let mut changed = input.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert_eq!(create_id(&changed, 7), None);
        }
    }
}

crate::families::engine_handler!(crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt(node, line)),
});
