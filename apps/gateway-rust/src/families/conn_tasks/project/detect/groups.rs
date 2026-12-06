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
const EXTENSION_OFF: &str = "tasks_extension_disabled";
const GITHUB_APP: &str = "github_app_required";
const BACKLOG_REFUSAL: &str = "Maintenance task refused in backlog: ";
const SHAPE_REFUSAL: &str = "Maintenance task refused in backlog: project.maintenance_shape_changed. Restore Orbit's maintenance task or cancel it.";

/// What admission does with the request, decided before the inspection is written.
#[derive(Debug, PartialEq)]
pub(crate) enum Plan {
    /// Nothing is admitted: another unreleased group, or a new group the Gateway cannot create (the tasks extension is off,
    /// or the Project reads its repository without the GitHub App). The inspection is still stored.
    Blocked(&'static str),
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

fn settled(
    requested: bool,
    kind: &Option<String>,
    reason: &Option<String>,
    question: &Option<String>,
) -> bool {
    !requested
        && kind.is_none()
        && reason.as_deref().is_none_or(str::is_empty)
        && question.is_none()
}

/// `released()`: an ended group that holds nothing and asks for nothing.
fn released(group: &Group, children: &[&Child]) -> bool {
    matches!(group.status.as_str(), "completed" | "cancelled")
        && group.taskable_id.is_none()
        && settled(
            group.assistance_requested,
            &group.assistance_kind,
            &group.assistance_reason,
            &group.assistance_question,
        )
        && (group.status == "cancelled"
            || (group.pr_url.as_deref().is_none_or(str::is_empty)
                && group.watched_pr_url.as_deref().is_none_or(str::is_empty))
            || group.watched_pr_state.as_deref() == Some("merged"))
        && children.iter().all(|child| {
            matches!(child.status.as_str(), "completed" | "failed" | "cancelled")
                && settled(
                    child.assistance_requested,
                    &child.assistance_kind,
                    &child.assistance_reason,
                    &child.assistance_question,
                )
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
        && group
            .assistance_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with(BACKLOG_REFUSAL))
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
    let of = |id: i64| {
        children
            .iter()
            .filter(|child| child.parent_id == id)
            .collect::<Vec<_>>()
    };
    let key = request["key"].as_str().unwrap_or_default();
    let brief = request["input"]["brief"].as_str().unwrap_or_default();
    let matched: Vec<&Group> = groups
        .iter()
        .filter(|group| {
            group.orchestration.as_deref() == Some("external")
                && matches_schedule_brief(&group.brief, key, brief)
        })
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
        return Ok(Ok(Plan::Blocked(BLOCKED)));
    }
    let Some(group) = matched else {
        // `CreateTaskGroupAction`'s own refusals, in its order. PHP failed the run here; the hourly open inspection must
        // not lose every inspection on such a Gateway, so admission is blocked instead.
        if !tasks_extension(tx).await? {
            return Ok(Ok(Plan::Blocked(EXTENSION_OFF)));
        }
        let access = tx
            .query("select source_access from projects where id = ?")
            .bind(project)
            .select_one_as::<(Option<String>,)>()
            .await?
            .and_then(|(access,)| access);
        if access.as_deref() == Some("gh_cli") {
            return Ok(Ok(Plan::Blocked(GITHUB_APP)));
        }
        return Ok(Ok(Plan::Create));
    };
    if group.maintenance.is_some() || group.status != "backlog" || group.taskable_id.is_some() {
        return Ok(Ok(Plan::Report { id: group.id }));
    }
    Ok(Ok(if fixed_shape(group, &of(group.id), request) {
        Plan::AdmitExisting {
            id: group.id,
            clear_refusal: backlog_refused(group),
        }
    } else {
        Plan::Refuse { id: group.id }
    }))
}

/// `TaskAgent::resolveProject` for the model of each role: the Project's own default (any string), then the Gateway's
/// non-empty env value, then the built-in default (config/orbit.php `tasks.copy_agents`).
pub(crate) async fn models(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    (implementer, reviewer): &(Option<String>, Option<String>),
) -> laravel::Result<(String, String)> {
    let (own_implementer, own_reviewer) = tx
        .query("select task_implementer_model, task_reviewer_model from projects where id = ?")
        .bind(project)
        .select_one_as::<(Option<String>, Option<String>)>()
        .await?
        .unwrap_or((None, None));
    let resolve = |own: Option<String>, gateway: &Option<String>| {
        own.or_else(|| gateway.clone())
            .unwrap_or_else(|| "claude-opus-5-5".to_owned())
    };
    Ok((
        resolve(own_implementer, implementer),
        resolve(own_reviewer, reviewer),
    ))
}

/// `ExtensionStore::enabled('tasks')`: the gateway-scope setting is the text `1`.
async fn tasks_extension(tx: &mut AnyTransaction<'_>) -> laravel::Result<bool> {
    let row = tx
        .query(
            "select value from settings where scope_type = 'gateway' and scope_id = 0 and key = 'extension.tasks.enabled'
             and is_secret = 0",
        )
        .select_as::<(Option<String>,)>()
        .await?;
    Ok(row.first().and_then(|(value,)| value.as_deref()) == Some("1"))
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
        Plan::Blocked(reason) => {
            return Ok(Admitted {
                group_ids: Vec::new(),
                blocked: Some(reason),
            });
        }
        Plan::Refuse { id } => {
            refuse(tx, id, now).await?;
            return Ok(Admitted {
                group_ids: Vec::new(),
                blocked: None,
            });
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
    Ok(Admitted {
        group_ids: vec![id],
        blocked: None,
    })
}

/// `now` with microseconds, as the saving hook writes `auto_queued_at`.
fn micro(now: &str) -> String {
    if now.contains('.') {
        now.to_owned()
    } else {
        format!("{now}.000000")
    }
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

/// The group's Reverb event with PHP's `TaskBroadcasts` payload: staged in the broadcast outbox where the Rust ingress
/// projects broadcasts, otherwise a record notice that PHP relays after commit (as the database family does).
async fn broadcast(tx: &mut AnyTransaction<'_>, id: i64, event: &str) -> laravel::Result<()> {
    let created = event == "task_group.created";
    let sql = if crate::broadcast_stage::enabled() {
        if created {
            "insert into rust_broadcast_outbox (event, channel, snapshot)
             select ?, 'orbit', json_array(id, status) from tasks where id = ?"
        } else {
            "insert into rust_broadcast_outbox (event, channel, snapshot)
             select ?, 'orbit', json_array(id, status, lines_added, lines_deleted, line_diff) from tasks where id = ?"
        }
    } else if crate::firewall_notices::shared_worker() {
        if created {
            "insert into rust_firewall_notices (type, fleet, notice)
             select ?, 1, json_object('id', id, 'status', status) from tasks where id = ?"
        } else {
            "insert into rust_firewall_notices (type, fleet, notice)
             select ?, 1, json_object('id', id, 'status', status, 'lines_added', lines_added, 'lines_deleted', lines_deleted,
                 'line_diff', line_diff) from tasks where id = ?"
        }
    } else {
        return Ok(());
    };
    tx.query(sql).bind(event).bind(id).statement().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::{DatabaseManager, sqlx::AssertSqlSafe},
    };

    use super::*;

    const PROJECT: i64 = 900_001;
    const NOW: &str = "2026-12-06 12:00:00";

    fn request() -> Value {
        serde_json::from_str(include_str!(
            "../../../../../../gateway/tests/Fixtures/project-maintenance/package-request.json"
        ))
        .unwrap()
    }

    fn pair() -> Value {
        serde_json::from_str(include_str!(
            "../../../../../swamp/project/admission/php-pair.json"
        ))
        .unwrap()
    }

    async fn tables(
        tx: &mut AnyTransaction<'_>,
        extension: Option<&str>,
        access: &str,
    ) -> laravel::Result<()> {
        tx.query(AssertSqlSafe(
            include_str!("../../../../../swamp/project/admission/tasks.sql").to_owned(),
        ))
        .statement()
        .await?;
        for statement in [
            "create table projects (id integer primary key, source_access text, task_implementer_model text, task_reviewer_model text)",
            // The tables the tasks schema refers to.
            "create table agent_threads (id integer primary key)",
            "create table task_comments (id integer primary key)",
            "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
            "create table activity_log (id integer primary key, log_name text, description text, subject_type text, subject_id integer,
             properties text, request_id text, command text, status text, created_at text, updated_at text)",
        ] {
            tx.query(statement).statement().await?;
        }
        tx.query("insert into projects (id, source_access) values (?, ?)")
            .bind(PROJECT)
            .bind(access)
            .statement()
            .await?;
        if let Some(value) = extension {
            tx.query("insert into settings values ('gateway', 0, 'extension.tasks.enabled', ?, 0)")
                .bind(value)
                .statement()
                .await?;
        }
        Ok(())
    }

    /// A planted top-level group of the Project with one work row; returns its id.
    async fn plant(
        tx: &mut AnyTransaction<'_>,
        brief: &str,
        status: &str,
        deliverables: &Value,
        maintenance: Option<&str>,
    ) -> laravel::Result<i64> {
        let id = tx
            .query(
                "insert into tasks (project_id, title, brief, status, orchestration, mode, maintenance, assistance_requested, created_at,
                    updated_at) values (?, 'Planted', ?, ?, 'external', 'automatic', ?, 0, ?, ?) returning id",
            )
            .bind(PROJECT)
            .bind(brief)
            .bind(status)
            .bind(maintenance)
            .bind(NOW)
            .bind(NOW)
            .insert_returning_id()
            .await?
            .unwrap();
        let work = if status == "completed" {
            "completed"
        } else {
            "todo"
        };
        tx.query(
            "insert into tasks (parent_id, type, position, title, brief, deliverables, status, assistance_requested, created_at, updated_at)
             values (?, 'work', 1, 'Planted', ?, ?, ?, 0, ?, ?)",
        )
        .bind(id)
        .bind(brief)
        .bind(crate::php_json::encode_assoc(deliverables))
        .bind(work)
        .bind(NOW)
        .bind(NOW)
        .statement()
        .await?;
        Ok(id)
    }

    async fn row(tx: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<Value> {
        let columns: Vec<(String,)> = tx
            .query("select name from pragma_table_info('tasks')")
            .select_as()
            .await?;
        let pairs = columns
            .iter()
            .map(|(name,)| format!("'{name}', \"{name}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let (text,): (String,) = tx
            .query(AssertSqlSafe(format!(
                "select json_object({pairs}) from tasks where id = ?"
            )))
            .bind(id)
            .select_one_as()
            .await?
            .unwrap();
        Ok(serde_json::from_str(&text).unwrap())
    }

    async fn admit(
        tx: &mut AnyTransaction<'_>,
    ) -> laravel::Result<(Result<Plan, &'static str>, Option<Admitted>)> {
        let request = request();
        let planned = plan(tx, PROJECT, &request).await?;
        let models = ("claude-opus-5-5".to_owned(), "claude-opus-5-5".to_owned());
        let admitted = match &planned {
            Ok(_) => {
                let plan = plan(tx, PROJECT, &request).await?.unwrap();
                Some(apply(tx, PROJECT, &request, plan, &models, NOW).await?)
            }
            Err(_) => None,
        };
        Ok((planned, admitted))
    }

    fn database() -> laravel::Result<laravel::db::AnyConnection> {
        DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))
    }

    #[test]
    fn the_request_rust_builds_is_the_php_fixture() {
        let request = request();
        let entry = super::super::policy::policy_entry(PROJECT).unwrap();
        let project: super::super::policy::DependencyProject =
            serde_json::from_value(entry.clone()).unwrap();
        let targets: Vec<super::super::updates::UpdateTarget> =
            serde_json::from_value(request["maintenance"]["targets"].clone()).unwrap();
        let commit = request["maintenance"]["source_commit"].as_str().unwrap();
        assert_eq!(
            super::super::request::package_request(&project, &entry, commit, &targets),
            Some(request)
        );
    }

    #[tokio::test]
    async fn a_created_group_and_work_row_equal_the_php_pair_column_by_column()
    -> laravel::Result<()> {
        let db = database()?;
        let mut tx = db.begin().await?;
        tables(&mut tx, Some("1"), "github_app").await?;
        let (planned, admitted) = admit(&mut tx).await?;
        assert_eq!(planned, Ok(Plan::Create));
        let admitted = admitted.unwrap();
        assert_eq!(admitted.blocked, None);
        let group = admitted.group_ids[0];
        let (work,): (i64,) = tx
            .query("select id from tasks where parent_id = ?")
            .bind(group)
            .select_one_as()
            .await?
            .unwrap();
        let pair = pair();
        for (label, id) in [("group", group), ("work", work)] {
            let rust = row(&mut tx, id).await?;
            let php = pair[label].as_object().unwrap();
            assert_eq!(
                rust.as_object().unwrap().len(),
                php.len(),
                "{label}: the column count differs"
            );
            for (column, expected) in php {
                let actual = &rust[column];
                if expected.as_str().is_some_and(|text| text.starts_with('<')) {
                    // An id or a time: PHP's pair names it, Rust must have set one (parent_id names the group).
                    if column == "parent_id" {
                        assert_eq!(actual, &json!(group), "{label}.{column}");
                    } else {
                        assert!(!actual.is_null(), "{label}.{column} is null");
                    }
                    continue;
                }
                assert_eq!(actual, expected, "{label}.{column}");
            }
        }
        Ok(())
    }

    /// A branch case: its label, the tasks extension setting, the Project's source access, the planted groups (brief, status,
    /// deliverables, maintenance) and the plan expected.
    type Branch<'a> = (
        &'a str,
        Option<&'a str>,
        &'a str,
        Vec<(String, &'a str, Value, Option<&'a str>)>,
        Result<Plan, &'a str>,
    );

    #[tokio::test]
    async fn each_admission_branch_plans_as_php_admit_did() -> laravel::Result<()> {
        let request = request();
        let brief = request["input"]["brief"].as_str().unwrap().to_owned();
        let deliverables = request["input"]["deliverables"].clone();
        let key = request["key"].as_str().unwrap().to_owned();
        let edited = brief.replacen("**Problem:**", "**Problem (edited):**", 1);
        let cases: [Branch; 9] = [
            ("create", Some("1"), "github_app", vec![], Ok(Plan::Create)),
            (
                "extension off",
                Some("0"),
                "github_app",
                vec![],
                Ok(Plan::Blocked(EXTENSION_OFF)),
            ),
            (
                "extension unset",
                None,
                "github_app",
                vec![],
                Ok(Plan::Blocked(EXTENSION_OFF)),
            ),
            (
                "no GitHub App",
                Some("1"),
                "gh_cli",
                vec![],
                Ok(Plan::Blocked(GITHUB_APP)),
            ),
            (
                "unfinished work",
                Some("1"),
                "github_app",
                vec![("Other work".into(), "todo", json!([]), None)],
                Ok(Plan::Blocked(BLOCKED)),
            ),
            (
                "ambiguous",
                Some("1"),
                "github_app",
                vec![
                    (brief.clone(), "backlog", deliverables.clone(), None),
                    (edited.clone(), "backlog", deliverables.clone(), None),
                ],
                Err(AMBIGUOUS),
            ),
            (
                "ended reported",
                Some("0"),
                "gh_cli",
                vec![(brief.clone(), "completed", deliverables.clone(), None)],
                Ok(Plan::Report { id: 1 }),
            ),
            (
                "admitted reported",
                Some("1"),
                "github_app",
                vec![(
                    brief.clone(),
                    "todo",
                    deliverables.clone(),
                    Some("{\"mode\":\"package\"}"),
                )],
                Ok(Plan::Report { id: 1 }),
            ),
            (
                "changed shape",
                Some("1"),
                "github_app",
                vec![(edited.clone(), "backlog", deliverables.clone(), None)],
                Ok(Plan::Refuse { id: 1 }),
            ),
        ];
        for (label, extension, access, groups, expected) in cases {
            let db = database()?;
            let mut tx = db.begin().await?;
            tables(&mut tx, extension, access).await?;
            for (text, status, delivered, maintenance) in &groups {
                plant(&mut tx, text, status, delivered, *maintenance).await?;
            }
            assert_eq!(plan(&mut tx, PROJECT, &request).await?, expected, "{label}");
            assert!(edited.contains(&format!("Swamp schedule: {key}")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_fixed_group_is_admitted_and_its_refusal_cleared_and_a_changed_one_asks()
    -> laravel::Result<()> {
        let request = request();
        let brief = request["input"]["brief"].as_str().unwrap().to_owned();
        let deliverables = request["input"]["deliverables"].clone();
        let db = database()?;
        let mut tx = db.begin().await?;
        tables(&mut tx, Some("1"), "github_app").await?;
        let fixed = plant(&mut tx, &brief, "backlog", &deliverables, None).await?;
        tx.query("update tasks set assistance_requested = 1, assistance_kind = 'failure', assistance_reason = ? where id = ?")
            .bind("Maintenance task refused in backlog: tasks.subtask_deliverables_missing. Fix it.")
            .bind(fixed)
            .statement()
            .await?;
        let (planned, admitted) = admit(&mut tx).await?;
        assert_eq!(
            planned,
            Ok(Plan::AdmitExisting {
                id: fixed,
                clear_refusal: true
            })
        );
        assert_eq!(admitted.unwrap().group_ids, vec![fixed]);
        let group = row(&mut tx, fixed).await?;
        assert_eq!(
            (
                group["status"].clone(),
                group["assistance_requested"].clone(),
                group["assistance_reason"].clone()
            ),
            (json!("todo"), json!(0), Value::Null)
        );
        assert!(!group["ready_at"].is_null() && !group["auto_queued_at"].is_null());
        let maintenance: Value =
            serde_json::from_str(group["maintenance"].as_str().unwrap()).unwrap();
        assert_eq!(
            (
                maintenance["stage"].clone(),
                maintenance["admission_pending"].clone()
            ),
            (json!("provision"), json!(true))
        );
        let (cleared,): (String,) = tx
            .query("select description from activity_log where subject_id = ?")
            .bind(fixed)
            .select_one_as()
            .await?
            .unwrap();
        assert_eq!(cleared, "assistance cleared");
        // The same batch again reports the admitted group and changes nothing: a retry never opens a second one.
        assert_eq!(
            plan(&mut tx, PROJECT, &request).await?,
            Ok(Plan::Report { id: fixed })
        );

        let db = database()?;
        let mut tx = db.begin().await?;
        tables(&mut tx, Some("1"), "github_app").await?;
        let edited = brief.replacen("Gateway owns", "The Gateway owns", 1);
        let changed = plant(&mut tx, &edited, "backlog", &deliverables, None).await?;
        let (_, admitted) = admit(&mut tx).await?;
        let admitted = admitted.unwrap();
        assert!(admitted.group_ids.is_empty() && admitted.blocked.is_none());
        let group = row(&mut tx, changed).await?;
        assert_eq!(
            (
                group["status"].clone(),
                group["assistance_kind"].clone(),
                group["assistance_reason"].clone()
            ),
            (json!("backlog"), json!("failure"), json!(SHAPE_REFUSAL))
        );
        // A direction request on the group stays: only an earlier backlog refusal or an observation is replaced.
        tx.query("update tasks set assistance_kind = 'direction', assistance_reason = 'Ask the owner.' where id = ?")
            .bind(changed)
            .statement()
            .await?;
        let _ = admit(&mut tx).await?;
        assert_eq!(
            row(&mut tx, changed).await?["assistance_kind"],
            json!("direction")
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_model_of_each_role_resolves_like_task_agent() -> laravel::Result<()> {
        let db = database()?;
        let mut tx = db.begin().await?;
        tables(&mut tx, Some("1"), "github_app").await?;
        let none = (None, None);
        let gateway = (Some("gpt-gateway".to_owned()), None);
        assert_eq!(
            models(&mut tx, PROJECT, &none).await?,
            ("claude-opus-5-5".into(), "claude-opus-5-5".into())
        );
        assert_eq!(
            models(&mut tx, PROJECT, &gateway).await?,
            ("gpt-gateway".into(), "claude-opus-5-5".into())
        );
        // The Project's own default wins, even an empty one, as `is_string` does.
        tx.query("update projects set task_implementer_model = 'own-model', task_reviewer_model = '' where id = ?")
            .bind(PROJECT)
            .statement()
            .await?;
        assert_eq!(
            models(&mut tx, PROJECT, &gateway).await?,
            ("own-model".into(), String::new())
        );
        Ok(())
    }
}
