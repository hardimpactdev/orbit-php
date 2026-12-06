//! Maintenance group admission of an open inspection (slice B), the Rust port of PHP `ProjectMaintenanceProjection::admit()`.
//! Settlement plans it inside its short `WRITER` transaction BEFORE it writes the inspection, so an ambiguous match fails the
//! Operation with nothing written, then applies the plan after the write in the same transaction.
//!
//! Rust admits a group with `maintenance.admission_pending`; the PHP sweep `project:maintenance:admit-pending` starts its
//! provision. A reused backlog group is admitted only in Orbit's exact shape; anything else stays in backlog and asks for
//! assistance (`project.maintenance_shape_changed`).

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use super::request::matches_schedule_brief;

pub(crate) const AMBIGUOUS: &str = "project.maintenance_ambiguous";
const BLOCKED: &str = "project_has_unfinished_work";
const BACKLOG_REFUSAL: &str = "Maintenance task refused in backlog: ";
const SHAPE_REFUSAL: &str = "Maintenance task refused in backlog: project.maintenance_shape_changed. Restore Orbit's maintenance task or cancel it.";

/// What admission does with the request, decided before the inspection is written.
#[derive(Debug, PartialEq)]
pub(crate) enum Plan {
    /// Another unreleased group of the Project: nothing is admitted.
    Blocked,
    /// No group for this batch: create and admit one.
    Create,
    /// A backlog group in Orbit's exact shape: admit it, clearing an earlier backlog refusal.
    AdmitExisting { id: i64, clear_refusal: bool },
    /// A backlog group whose shape changed: it stays in backlog and asks for assistance.
    Refuse { id: i64 },
    /// A group already admitted, running or ended: report it, change nothing.
    Report { id: i64 },
}

#[derive(laravel::db::FromRow)]
struct Group {
    id: i64,
    brief: String,
    status: String,
    orchestration: Option<String>,
    maintenance: Option<String>,
    taskable_id: Option<i64>,
    pr_url: Option<String>,
    watched_pr_url: Option<String>,
    watched_pr_state: Option<String>,
    assistance_requested: bool,
    assistance_kind: Option<String>,
    assistance_reason: Option<String>,
    assistance_question: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Child {
    parent_id: i64,
    status: String,
    kind: Option<String>,
    deliverables: Option<String>,
    assistance_requested: bool,
    assistance_kind: Option<String>,
    assistance_reason: Option<String>,
    assistance_question: Option<String>,
}

fn settled(requested: bool, kind: &Option<String>, reason: &Option<String>, question: &Option<String>) -> bool {
    !requested && kind.is_none() && reason.as_deref().is_none_or(str::is_empty) && question.is_none()
}

/// `released()`: an ended group that holds nothing and asks for nothing.
fn released(group: &Group, children: &[&Child]) -> bool {
    matches!(group.status.as_str(), "completed" | "cancelled")
        && group.taskable_id.is_none()
        && settled(group.assistance_requested, &group.assistance_kind, &group.assistance_reason, &group.assistance_question)
        && (group.status == "cancelled"
            || (group.pr_url.as_deref().is_none_or(str::is_empty) && group.watched_pr_url.as_deref().is_none_or(str::is_empty))
            || group.watched_pr_state.as_deref() == Some("merged"))
        && children.iter().all(|child| {
            matches!(child.status.as_str(), "completed" | "failed" | "cancelled")
                && settled(child.assistance_requested, &child.assistance_kind, &child.assistance_reason, &child.assistance_question)
        })
}

/// Whether a backlog group is exactly Orbit's request: the same brief, no subtask, one work row with the same deliverables.
fn fixed_shape(group: &Group, children: &[&Child], request: &Value) -> bool {
    let [work] = children else {
        return false;
    };
    group.brief == request["input"]["brief"].as_str().unwrap_or_default()
        && work.kind.as_deref() == Some("work")
        && work
            .deliverables
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .is_some_and(|deliverables| deliverables == request["input"]["deliverables"])
}

fn backlog_refused(group: &Group) -> bool {
    group.assistance_requested
        && group.assistance_kind.as_deref() == Some("failure")
        && group.assistance_reason.as_deref().is_some_and(|reason| reason.starts_with(BACKLOG_REFUSAL))
}

/// Plan the admission of `request` for Project `project`, reading inside the caller's write transaction. `Err` is the code the
/// Operation fails with, before anything is written.
pub(crate) async fn plan(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    request: &Value,
) -> laravel::Result<Result<Plan, &'static str>> {
    let groups = tx
        .query(
            "select id, brief, status, orchestration, maintenance, taskable_id, pr_url, watched_pr_url, watched_pr_state,
                assistance_requested, assistance_kind, assistance_reason, assistance_question
             from tasks where parent_id is null and project_id = ? order by id",
        )
        .bind(project)
        .select_as::<Group>()
        .await?;
    let children = tx
        .query(
            "select parent_id, status, type as kind, deliverables, assistance_requested, assistance_kind, assistance_reason,
                assistance_question
             from tasks where parent_id in (select id from tasks where parent_id is null and project_id = ?) order by position, id",
        )
        .bind(project)
        .select_as::<Child>()
        .await?;
    let of = |id: i64| children.iter().filter(|child| child.parent_id == id).collect::<Vec<_>>();
    let key = request["key"].as_str().unwrap_or_default();
    let brief = request["input"]["brief"].as_str().unwrap_or_default();
    let matched: Vec<&Group> = groups
        .iter()
        .filter(|group| group.orchestration.as_deref() == Some("external") && matches_schedule_brief(&group.brief, key, brief))
        .collect();
    if matched.len() > 1 {
        return Ok(Err(AMBIGUOUS));
    }
    let matched = matched.first().copied();
    if groups
        .iter()
        .filter(|group| matched.is_none_or(|own| own.id != group.id))
        .any(|group| !released(group, &of(group.id)))
    {
        return Ok(Ok(Plan::Blocked));
    }
    let Some(group) = matched else {
        return Ok(Ok(Plan::Create));
    };
    if group.maintenance.is_some() || group.status != "backlog" || group.taskable_id.is_some() {
        return Ok(Ok(Plan::Report { id: group.id }));
    }
    Ok(Ok(if fixed_shape(group, &of(group.id), request) {
        Plan::AdmitExisting { id: group.id, clear_refusal: backlog_refused(group) }
    } else {
        Plan::Refuse { id: group.id }
    }))
}

/// The admitted group ids and the blocked reason, after applying `plan` in the caller's transaction.
pub(crate) struct Admitted {
    pub(crate) group_ids: Vec<i64>,
    pub(crate) blocked: Option<&'static str>,
}

/// Apply `plan` after the inspection write, in the same transaction. Settlement records the admitted group in the
/// Operation's state (`maintenance_group_id`).
pub(crate) async fn apply(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    request: &Value,
    plan: Plan,
    models: &(String, String),
    now: &str,
) -> laravel::Result<Admitted> {
    let maintenance = {
        let mut maintenance = request["maintenance"].clone();
        maintenance["stage"] = json!("provision");
        maintenance["admission_pending"] = json!(true);
        crate::php_json::encode_assoc(&maintenance)
    };
    let id = match plan {
        Plan::Blocked => return Ok(Admitted { group_ids: Vec::new(), blocked: Some(BLOCKED) }),
        Plan::Refuse { id } => {
            refuse(tx, id, now).await?;
            return Ok(Admitted { group_ids: Vec::new(), blocked: None });
        }
        Plan::Report { id } => id,
        Plan::Create => create(tx, project, request, &maintenance, models, now).await?,
        Plan::AdmitExisting { id, clear_refusal } => {
            if clear_refusal {
                assistance(tx, id, None, now).await?;
            }
            // The move to todo stamps ready_at once and queues an eligible group, as the Task model's saving hook does.
            tx.query(
                "update tasks set maintenance = ?, status = 'todo', ready_at = coalesce(ready_at, ?),
                    auto_queued_at = case when mode = 'automatic' and taskable_id is null and assistance_requested = 0
                        and assistance_kind is null then ? else null end,
                    updated_at = ?
                 where id = ? and parent_id is null and status = 'backlog' and maintenance is null",
            )
            .bind(&maintenance)
            .bind(now)
            .bind(micro(now))
            .bind(now)
            .bind(id)
            .statement()
            .await?;
            broadcast(tx, id, "task_group.updated").await?;
            id
        }
    };
    Ok(Admitted { group_ids: vec![id], blocked: None })
}

/// `now` with microseconds, as the saving hook writes `auto_queued_at`.
fn micro(now: &str) -> String {
    if now.contains('.') { now.to_owned() } else { format!("{now}.000000") }
}

/// `CreateTaskGroupAction` for Orbit's fixed maintenance shape, then its admission to todo, with every default the Task
/// model's saving hook sets.
async fn create(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    request: &Value,
    maintenance: &str,
    (implementer, reviewer): &(String, String),
    now: &str,
) -> laravel::Result<i64> {
    let input = &request["input"];
    let title = input["title"].as_str().unwrap_or_default();
    let brief = input["brief"].as_str().unwrap_or_default();
    let id = tx
        .query(
            "insert into tasks (project_id, parent_id, title, brief, status, orchestration, mode, review_mode,
                implementer_agent_driver, reviewer_agent_driver, implementer_model, reviewer_model, preview, current_recipe,
                assistance_requested, handoffs_gated, maintenance, ready_at, auto_queued_at, created_at, updated_at)
             values (?, null, ?, ?, 'todo', 'external', 'automatic', 'manual', 'pi', 'pi', ?, ?, 0, 0, 0, 0, ?, ?, ?, ?, ?)
             returning id",
        )
        .bind(project)
        .bind(title)
        .bind(brief)
        .bind(implementer)
        .bind(reviewer)
        .bind(maintenance)
        .bind(now)
        .bind(micro(now))
        .bind(now)
        .bind(now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("maintenance group insert returned no id"))?;
    // A task with no subtask holds its work in one row that repeats the task's title and brief.
    tx.query(
        "insert into tasks (project_id, parent_id, type, position, title, brief, deliverables, status, assistance_requested,
            pi_restart_resumes, completion_attempt, review_attempt, communication_failures, created_at, updated_at)
         values (null, ?, 'work', 1, ?, ?, ?, 'todo', 0, 0, 1, 1, 0, ?, ?)",
    )
    .bind(id)
    .bind(title)
    .bind(brief)
    .bind(crate::php_json::encode_assoc(&input["deliverables"]))
    .bind(now)
    .bind(now)
    .statement()
    .await?;
    broadcast(tx, id, "task_group.created").await?;
    Ok(id)
}

/// The changed-shape refusal: `TaskAssistance::apply(Failure, replaceFailure: only an earlier backlog refusal)`.
async fn refuse(tx: &mut AnyTransaction<'_>, id: i64, now: &str) -> laravel::Result<()> {
    let current = tx
        .query(
            "select id, brief, status, orchestration, maintenance, taskable_id, pr_url, watched_pr_url, watched_pr_state,
                assistance_requested, assistance_kind, assistance_reason, assistance_question
             from tasks where id = ?",
        )
        .bind(id)
        .select_one_as::<Group>()
        .await?
        .ok_or_else(|| std::io::Error::other("maintenance group vanished under the write lock"))?;
    // A direction request, or another failure than a backlog refusal, stays; an observation is replaced.
    if current.assistance_requested
        && current.assistance_kind.as_deref() != Some("observation")
        && !backlog_refused(&current)
    {
        return Ok(());
    }
    assistance(tx, id, Some(SHAPE_REFUSAL), now).await
}

/// Set (`Some(reason)`, kind failure) or clear (`None`) a group's assistance with its activity row and broadcast, as
/// `TaskAssistance::apply` does for a group that has not ended. A request equal to the current one changes nothing.
async fn assistance(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    reason: Option<&str>,
    now: &str,
) -> laravel::Result<()> {
    let (requested,): (bool,) = tx
        .query("select assistance_requested from tasks where id = ?")
        .bind(id)
        .select_one_as::<(bool,)>()
        .await?
        .ok_or_else(|| std::io::Error::other("maintenance group vanished under the write lock"))?;
    let change = match reason {
        Some(reason) => tx
            .query(
                "update tasks set assistance_requested = 1, assistance_kind = 'failure', assistance_question = null,
                    assistance_reason = ?, capacity_wait_reason = null, auto_queued_at = null, updated_at = ?
                 where id = ? and (assistance_requested is not 1 or assistance_kind is not 'failure'
                    or assistance_question is not null or assistance_reason is not ?)",
            )
            .bind(reason)
            .bind(now)
            .bind(id)
            .bind(reason)
            .statement()
            .await?,
        None => tx
            .query(
                "update tasks set assistance_requested = 0, assistance_kind = null, assistance_question = null,
                    assistance_reason = null, updated_at = ?
                 where id = ? and (assistance_requested is not 0 or assistance_kind is not null
                    or assistance_question is not null or assistance_reason is not null)",
            )
            .bind(now)
            .bind(id)
            .statement()
            .await?,
    };
    if change.rows_affected() == 0 || (!requested && reason.is_none()) {
        return Ok(());
    }
    let description = match (requested, reason.is_some()) {
        (false, _) => "assistance requested",
        (true, true) => "assistance changed",
        (true, false) => "assistance cleared",
    };
    let properties = json!({
        "task_group_id": id, "kind": reason.map(|_| "failure"), "question": null,
        "reason": reason.map(crate::sanitizer::redact_text),
    });
    tx.query(
        r"insert into activity_log
            (log_name,description,subject_type,subject_id,properties,request_id,command,status,created_at,updated_at)
          values ('tasks',?,'App\Models\Task',?,?,?,'task:assistance','completed',?,?)",
    )
    .bind(description)
    .bind(id)
    .bind(crate::php_json::encode(&properties))
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(now)
    .bind(now)
    .statement()
    .await?;
    broadcast(tx, id, "task_group.updated").await
}

/// The group's Reverb event, staged in the outbox that the Rust ingress drains after commit.
async fn broadcast(tx: &mut AnyTransaction<'_>, id: i64, event: &str) -> laravel::Result<()> {
    if !crate::broadcast_stage::enabled() {
        return Ok(());
    }
    let sql = if event == "task_group.created" {
        "insert into rust_broadcast_outbox (event, channel, snapshot)
         select ?, 'orbit', json_array(id, status) from tasks where id = ?"
    } else {
        "insert into rust_broadcast_outbox (event, channel, snapshot)
         select ?, 'orbit', json_array(id, status, lines_added, lines_deleted, line_diff) from tasks where id = ?"
    };
    tx.query(sql)
    .bind(event)
    .bind(id)
    .statement()
    .await?;
    Ok(())
}
