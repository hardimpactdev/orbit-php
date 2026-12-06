//! Record-only Task finish inside the transaction that applies its watch observation.

use laravel::db::AnyTransaction;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

#[derive(laravel::db::FromRow)]
struct FinishCandidate {
    taskable_id: Option<i64>,
    check_passed: bool,
    pr_published: bool,
    busy: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "The write binds the operation, group and exact reading"
)]
pub(in crate::families::conn_tasks) async fn apply(
    tx: &mut AnyTransaction<'_>,
    group_id: i64,
    project_id: i64,
    node_id: i64,
    observation_id: i64,
    url: &str,
    state: &str,
    maintenance: &Value,
    now: &str,
) -> laravel::Result<()> {
    let check_id = maintenance["check_operation_id"].as_i64();
    let publish_id = maintenance["publish_operation_id"].as_i64();
    let key = format!("maintenance-finish:{group_id}:{}", publish_id.unwrap_or(0));
    // The writer owns the watch and the finish. Repeat the PHP projector and TaskCancelIntent guards here.
    let candidate = tx.query("select taskable_id,
        exists(select 1 from operations where id = ? and kind = 'tasks.check' and target_type = 'task_group'
            and target_id = tasks.id and status = 'succeeded' and json_extract(result, '$.outcome') = 'passed') as check_passed,
        exists(select 1 from operations where id = ? and kind = 'tasks.publish' and target_type = 'task_group'
            and target_id = tasks.id and status = 'succeeded' and json_extract(result, '$.pull_request_url') = ?) as pr_published,
        exists(select 1 from operations where target_type = 'task_group' and target_id = tasks.id
            and (lock_key is not null or status in ('queued','running','waiting'))) as busy
        from tasks where id = ? and project_id = ? and parent_id is null and pr_url = ? and watched_pr_url = ?
            and (watched_pr_completion is null or watched_pr_completion not in ('merged','closed'))
            and not assistance_requested
            and not exists(select 1 from tasks as child where child.parent_id = tasks.id and child.status != 'completed')
            and not exists(select 1 from operations where kind = 'tasks.maintenance_finish' and idempotency_key = ?)")
        .bind(check_id).bind(publish_id).bind(url).bind(group_id).bind(project_id).bind(url).bind(url)
        .bind(&key).select_one_as::<FinishCandidate>().await?;
    let Some(candidate) = candidate else {
        return Ok(());
    };
    if candidate.busy {
        return Ok(());
    }
    let refusal = if !candidate.check_passed || !candidate.pr_published {
        Some("tasks.not_settling")
    } else if candidate.taskable_id.is_some() {
        Some("tasks.workspace_ownership_refused")
    } else {
        None
    };
    if let Some(code) = refusal {
        tx.query("update tasks set status = 'settling', watched_pr_completion = ?, assistance_requested = 1,
            assistance_kind = 'removal_failure', assistance_question = null, assistance_reason = ?,
            capacity_wait_reason = null, auto_queued_at = null, updated_at = ? where id = ?")
            .bind(state).bind(format!("Maintenance cleanup admission refused: {code}"))
            .bind(now).bind(group_id).statement().await?;
    } else {
        tx.query("update tasks set status = 'completed', taskable_id = null, taskable_type = null,
            watched_pr_completion = ?, settled_at = ?, ended_at = coalesce(ended_at, ?), reserved_at = null,
            capacity_wait_reason = null, auto_queued_at = null, updated_at = ?
            where id = ?")
            .bind(state).bind(now).bind(now).bind(now).bind(group_id).statement().await?;
        let fingerprint = hex::encode(Sha256::digest(key.as_bytes()));
        let input = json!({"group_id": group_id, "project_id": project_id, "instance_id": null});
        let result = json!({"group_id": group_id, "instance_id": null, "released": true});
        let provenance =
            json!({"engine": {"owner": "rust", "observe_operation_id": observation_id}});
        let (finish_id,) = tx.query("insert into operations (kind, operation_version, child_versions,
            target_type, target_id, node_id, idempotency_key, idempotency_fingerprint, input, result, state,
            status, sequence, triggered_by, started_at, finished_at, created_at, updated_at)
            values ('tasks.maintenance_finish', 1, '[]', 'task_group', ?, ?, ?, ?, ?, ?, ?, 'succeeded', 2, 'project-maintenance', ?, ?, ?, ?)
            returning id")
            .bind(group_id).bind(node_id).bind(key).bind(fingerprint)
            .bind(input.to_string()).bind(result.to_string()).bind(provenance.to_string())
            .bind(now).bind(now).bind(now).bind(now).select_one_as::<(i64,)>().await?
            .ok_or_else(|| crate::engine::fail("tasks.maintenance_finish_record_missing"))?;
        crate::firewall_notices::operation(tx, finish_id, true, true).await?;
    }
    if crate::broadcast_stage::enabled() {
        tx.query("insert into rust_broadcast_outbox (event, channel, snapshot)
            select 'task_group.updated', 'orbit', json_array(id, status, lines_added, lines_deleted, line_diff)
            from tasks where id = ?")
            .bind(group_id).statement().await?;
    }
    Ok(())
}
