use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    RoutineIntent, Snapshot, configured,
    detect::{
        groups,
        run::{Admitted, Prepared, run},
        write::write,
    },
    forge::{MergeEvidence, MergeIntent},
    observation::{ObserveEvidence, ObserveIntent},
    routine_capture,
};

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    operation_version: i64,
    target_type: String,
    target_id: i64,
    lock_key: Option<String>,
    input: String,
    state: String,
    status: String,
    sequence: i64,
    cancel_ms: Option<i64>,
    started_at: Option<String>,
}

#[derive(Deserialize)]
struct DetectIntent {
    project: Snapshot,
    open: bool,
}

fn mismatch() -> laravel::Error {
    laravel::abort_with(503, "project.plan_mismatch")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoundEvidence<T> {
    operation_id: i64,
    outcome: T,
}

fn evidence<T: serde::de::DeserializeOwned>(
    state: &Value,
    key: &str,
    id: i64,
) -> laravel::Result<T> {
    let bound: BoundEvidence<T> =
        serde_json::from_value(state["engine"][key].clone()).map_err(|_| mismatch())?;
    if bound.operation_id != id {
        return Err(mismatch());
    }
    Ok(bound.outcome)
}

async fn settings_match(tx: &mut AnyTransaction<'_>, snapshot: &Snapshot) -> laravel::Result<bool> {
    let (matches,) = tx
        .query("select coalesce(maintenance = 1 and repository_url = ? and default_branch = ? and task_check = ?, 0) from projects where id = ?")
        .bind(&snapshot.repository)
        .bind(&snapshot.default_branch)
        .bind(&snapshot.check)
        .bind(snapshot.id)
        .select_one_as::<(i64,)>().await?.ok_or_else(mismatch)?;
    Ok(matches != 0)
}

async fn observe(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    row: &Operation,
    state: &Value,
    now: &str,
) -> laravel::Result<(Snapshot, Value)> {
    let intent: ObserveIntent = serde_json::from_str(&row.input).map_err(|_| mismatch())?;
    if intent.project.id != row.target_id || configured(&intent.project).is_none() {
        return Err(mismatch());
    }
    let evidence: ObserveEvidence = evidence(state, "project_observe", id)?;
    let observations = evidence.observations(&intent).ok_or_else(mismatch)?;
    if settings_match(tx, &intent.project).await? {
        for entry in &observations {
            let Some((number, state, maintenance)) = tx
                .query(
                    "select watched_pr_number, watched_pr_state, maintenance from tasks
                    where id = ? and project_id = ? and parent_id is null and watched_pr_url = ?",
                )
                .bind(entry.group_id)
                .bind(row.target_id)
                .bind(entry.url)
                .select_one_as::<(Option<i64>, Option<String>, Option<String>)>()
                .await?
            else {
                continue;
            };
            if state != entry.group.watched_pr_state {
                continue;
            }
            let maintenance: Option<Value> = maintenance
                .map(|value| serde_json::from_str(&value).map_err(|_| mismatch()))
                .transpose()?;
            if maintenance != entry.group.maintenance {
                continue;
            }
            let state = serde_json::to_value(entry.state).expect("serializable pull state");
            let state = state.as_str().expect("pull state is a string");
            if number != Some(entry.number)
                || Some(state) != entry.group.watched_pr_state.as_deref()
            {
                tx.query("update tasks set watched_pr_number = ?, watched_pr_state = ?, updated_at = ? where id = ?")
                    .bind(entry.number).bind(state).bind(now).bind(entry.group_id)
                    .statement().await?;
            }
            if let Some(plan) = evidence
                .maintenance_finishes
                .iter()
                .find(|plan| plan.group_id == entry.group_id)
            {
                plan.apply(
                    tx,
                    row.target_id,
                    id,
                    entry.url,
                    state,
                    maintenance.as_ref().ok_or_else(mismatch)?,
                    now,
                )
                .await?;
            }
        }
    }
    let result = json!({
        "project_id": row.target_id, "observations": observations, "resume_group_ids": [], "requests": []
    });
    drop(observations);
    Ok((intent.project, result))
}

async fn project(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    row: &Operation,
    state: &Value,
    now: &str,
    detect: Option<Result<Prepared, &'static str>>,
) -> laravel::Result<Result<Value, &'static str>> {
    let mut admitted: Option<groups::Admitted> = None;
    let (snapshot, mut result) = match row.kind.as_str() {
        "project.routine" => {
            let intent: RoutineIntent = serde_json::from_str(&row.input).map_err(|_| mismatch())?;
            if intent.project.id != row.target_id {
                return Err(mismatch());
            }
            let snapshot = intent.project.clone();
            let capture = routine_capture(intent).ok_or_else(mismatch)?;
            (snapshot, capture["maintenance"].clone())
        }
        "project.detect" => {
            let intent: DetectIntent = serde_json::from_str(&row.input).map_err(|_| mismatch())?;
            // The policy check is part of the run: a Project it does not configure fails with its own code.
            if intent.project.id != row.target_id {
                return Err(mismatch());
            }
            let prepared = match detect.ok_or_else(mismatch)? {
                Err(code) => return Ok(Err(code)),
                Ok(prepared) => prepared,
            };
            // Admission is planned before the inspection is written: an ambiguous match fails the run with nothing written.
            let request = prepared.request.clone().filter(|_| intent.open);
            let plan = match &request {
                Some(request) if settings_match(tx, &intent.project).await? => {
                    match groups::plan(tx, row.target_id, request).await? {
                        Err(code) => return Ok(Err(code)),
                        Ok(plan) => Some(plan),
                    }
                }
                _ => None,
            };
            let mut result = write(tx, row.target_id, &prepared, now).await?;
            if let Some(request) = &request {
                result["requests"] = json!([request]);
            }
            if let (Some(request), Some(plan)) = (&request, plan) {
                let models = groups::models(tx, row.target_id, &prepared.gateway_models).await?;
                admitted =
                    Some(groups::apply(tx, row.target_id, request, plan, &models, now).await?);
            }
            (intent.project, result)
        }
        "project.observe" => observe(tx, id, row, state, now).await?,
        _ => return Err(mismatch()),
    };

    result["admitted_group_ids"] = json!(
        admitted
            .as_ref()
            .map(|admitted| admitted.group_ids.clone())
            .unwrap_or_default()
    );
    if !settings_match(tx, &snapshot).await? {
        result["admission_blocked"] = json!("project_settings_changed");
    } else if let Some(blocked) = admitted.and_then(|admitted| admitted.blocked) {
        result["admission_blocked"] = json!(blocked);
    }
    Ok(Ok(result))
}

pub(super) async fn advance(id: i64, deadline_event: bool) -> laravel::Result<()> {
    // A detect run reads GitHub and the registries for longer than one bus delivery may wait: it runs in the worker, once per
    // Operation, and settles when it ends. The delivery answers at once. The engine sweep starts it again after a worker
    // restart (engine::reconcile_graph_runs); past its deadline the next start or deadline event settles it as timed out.
    if !deadline_event && let Some(deadline_ms) = detect_open(id).await? {
        if crate::engine::now_ms() >= deadline_ms {
            return settle_now(id, false, None).await;
        }
        spawn_once(id, async move {
            let outcome = guarded(prepare_detect(id)).await?;
            settle_now(id, false, outcome).await
        });
        return Ok(());
    }
    settle_now(id, deadline_event, None).await
}

/// A detect run that panics fails its Operation with `project.scan_failed` instead of leaving it open.
async fn guarded<F>(run: F) -> laravel::Result<Option<Result<Prepared, &'static str>>>
where
    F: std::future::Future<Output = laravel::Result<Option<Result<Prepared, &'static str>>>>,
{
    use futures_util::FutureExt as _;
    match std::panic::AssertUnwindSafe(run).catch_unwind().await {
        Ok(outcome) => outcome,
        Err(_) => {
            tracing::error!("project.detect run panicked; the Operation fails");
            Ok(Some(Err(super::detect::run::SCAN_FAILED)))
        }
    }
}

async fn settle_now(
    id: i64,
    deadline_event: bool,
    detect: Option<Result<Prepared, &'static str>>,
) -> laravel::Result<()> {
    let _writer = crate::engine::WRITER.lock().await;
    let db = crate::activity_http::gateway_db()?;
    let mut tx = db.begin().await?;
    settle(&mut tx, id, deadline_event, detect).await?;
    tx.commit().await?;
    Ok(())
}

/// The detect Operations this worker runs now.
static RUNNING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<i64>>> =
    std::sync::LazyLock::new(Default::default);

/// Run `work` for Operation `id` in the background unless this worker already runs it; true when it started. A redelivered start
/// event finds the run going and changes nothing.
fn spawn_once<F>(id: i64, work: F) -> bool
where
    F: std::future::Future<Output = laravel::Result<()>> + Send + 'static,
{
    spawn_once_on(id, work, |task| {
        laravel::task::spawn(task);
    })
}

/// `spawn_once` with the spawner given: the application's (`laravel::task::spawn`, which keeps its scope) or a test's.
fn spawn_once_on<F>(
    id: i64,
    work: F,
    spawn: impl FnOnce(std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>),
) -> bool
where
    F: std::future::Future<Output = laravel::Result<()>> + Send + 'static,
{
    if !RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id)
    {
        return false;
    }
    spawn(Box::pin(async move {
        // Leaves the set however the run ends, a panic included, so a later start runs it again.
        let _running = Running(id);
        if let Err(error) = work.await {
            tracing::error!(operation = id, %error, "project.detect run ended without settling; the sweep or its deadline settles it");
        }
    }));
    true
}

/// Holds Operation `id` in `RUNNING` until dropped.
struct Running(i64);

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// The deadline of `id` when it is a `project.detect` Operation still to run: queued or running, and not cancelled.
async fn detect_open(id: i64) -> laravel::Result<Option<i64>> {
    let open = crate::activity_http::gateway_db()?
        .query(
            "select coalesce(json_extract(state, '$.engine.deadline_ms'), 0) from operations where id = ?
             and kind = 'project.detect' and status in ('queued', 'running') and cancel_requested_at is null",
        )
        .bind(id)
        .select_as::<(i64,)>()
        .await?;
    Ok(open.first().map(|(deadline,)| *deadline))
}

/// The outcome of a `project.detect` run, read without any lock; None for another kind, an ended or cancelled Operation, or a
/// run past its deadline, which settlement then ends as before.
async fn prepare_detect(id: i64) -> laravel::Result<Option<Result<Prepared, &'static str>>> {
    let Some((kind, input, status, state, cancelled)) = crate::activity_http::gateway_db()?
        .query("select kind, input, status, state, cancel_requested_at is not null from operations where id = ?")
        .bind(id)
        .select_as::<(String, String, String, String, bool)>()
        .await?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    if kind != "project.detect" || !matches!(status.as_str(), "queued" | "running") || cancelled {
        return Ok(None);
    }
    let intent: DetectIntent = serde_json::from_str(&input).map_err(|_| mismatch())?;
    let state: Value = serde_json::from_str(&state).map_err(|_| mismatch())?;
    let Some(deadline_ms) = state["engine"]["deadline_ms"].as_i64() else {
        return Ok(None);
    };
    let now_ms = laravel::time::Timestamp::now().as_millisecond();
    let Ok(remaining) = u64::try_from(deadline_ms - now_ms) else {
        return Ok(None);
    };
    let project = intent.project;
    let admitted = Admitted {
        id: project.id,
        repository: project.repository,
        default_branch: project.default_branch,
        check: project.check,
    };
    match tokio::time::timeout(
        std::time::Duration::from_millis(remaining),
        run(&admitted, intent.open, now_ms),
    )
    .await
    {
        Ok(outcome) => Ok(Some(outcome?)),
        Err(_) => Ok(None),
    }
}

async fn settle(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    deadline_event: bool,
    detect: Option<Result<Prepared, &'static str>>,
) -> laravel::Result<()> {
    // Take the SQLite write lock before reading either the Operation or its projection rows.
    tx.query("update operations set id = id where id = ?")
        .bind(id)
        .statement()
        .await?;
    let row = tx.query("select kind, operation_version, target_type, target_id, lock_key, input, state, status, sequence, started_at,
        cast(round(unixepoch(cancel_requested_at, 'subsec') * 1000) as integer) as cancel_ms from operations where id = ?")
        .bind(id).select_one_as::<Operation>().await?.ok_or_else(mismatch)?;
    if matches!(
        row.status.as_str(),
        "succeeded" | "failed" | "cancelled" | "interrupted"
    ) {
        return Ok(());
    }

    let mut state: Value = serde_json::from_str(&row.state).map_err(|_| mismatch())?;
    let engine = &state["engine"];
    if row.operation_version != 1
        || row.target_type != "project"
        || !matches!(row.status.as_str(), "queued" | "running")
        || engine["owner"] != "rust"
        || engine["local_plan"] != row.kind
        || engine["start_pending"] != true
        || state["swamp_run_id"] != format!("engine-{id}")
    {
        return Err(mismatch());
    }
    let deadline_ms = engine["deadline_ms"]
        .as_i64()
        .filter(|ms| *ms > 0)
        .ok_or_else(mismatch)?;
    let budget = engine["budget_seconds"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .ok_or_else(mismatch)?;
    let now = laravel::time::Timestamp::now();
    let now_ms = now.as_millisecond();
    let now = now.strftime("%Y-%m-%d %H:%M:%S").to_string();
    let provider = engine.get("provider_terminal");
    let provider_start = provider.and_then(|terminal| terminal["started_ms"].as_i64());
    let provider_finish = provider.and_then(|terminal| terminal["finished_ms"].as_i64());
    if provider.is_some()
        && (row.kind == "project.routine"
            || !state["project_native_run_id"]
                .as_str()
                .is_some_and(|run| !run.is_empty())
            || !matches!((provider_start, provider_finish), (Some(start), Some(finish))
                if start > 0 && start <= finish && finish <= deadline_ms))
    {
        return Err(mismatch());
    }
    let finished_ms = provider_finish.unwrap_or(now_ms);
    let provider_time = |ms| {
        laravel::time::Timestamp::from_millisecond(ms)
            .map(|instant| instant.strftime("%Y-%m-%d %H:%M:%S").to_string())
            .map_err(|_| mismatch())
    };
    let finished_at = provider_time(finished_ms)?;
    let (status, error, result, start, cancel) = if provider.is_none()
        && row.cancel_ms.is_some_and(|cancel| cancel < deadline_ms)
    {
        ("cancelled", None, None, row.started_at, None)
    } else if provider.is_none() && now_ms >= deadline_ms {
        let code = "operation.timed_out";
        state["native_failure"] =
            json!({"detail": format!("The Operation exceeded its {budget}-second run budget.")});
        (
            "failed",
            Some(code),
            Some(json!({"error_code": code})),
            row.started_at,
            Some(&now),
        )
    } else if provider.is_none() && deadline_event {
        return Ok(());
    } else {
        let outcome = if row.kind == "project.pr_merge" {
            let intent: MergeIntent = serde_json::from_str(&row.input).map_err(|_| mismatch())?;
            if intent.project_id != row.target_id
                || row.lock_key.as_deref() != Some(&format!("project:{}", row.target_id))
            {
                return Err(mismatch());
            }
            let receipt: MergeEvidence = evidence(&state, "project_pr_merge", id)?;
            receipt.project(&intent).ok_or_else(mismatch)?
        } else {
            project(tx, id, &row, &state, &now, detect).await?
        };
        let start = match provider_start {
            Some(ms) => Some(provider_time(ms)?),
            None => row.started_at.or_else(|| Some(now.clone())),
        };
        match outcome {
            Ok(result) => {
                // As admit() does: the Operation names the maintenance group it admitted last.
                if let Some(group) = result["admitted_group_ids"]
                    .as_array()
                    .and_then(|ids| ids.last())
                {
                    state["maintenance_group_id"] = group.clone();
                }
                ("succeeded", None, Some(result), start, None)
            }
            Err(code) => (
                "failed",
                Some(code),
                Some(json!({"error_code": code})),
                start,
                None,
            ),
        }
    };
    if status == "succeeded" {
        state["native_failure"] = Value::Null;
    }
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["finished_ms"] = json!(finished_ms);
    let updated = tx.query("update operations set status = ?, error_code = ?, result = ?, state = ?,
        started_at = ?, finished_at = ?, cancel_requested_at = coalesce(cancel_requested_at, ?),
        current_step = null, failed_step = null, lock_key = null, sequence = sequence + 1, updated_at = ?
        where id = ? and sequence = ?")
        .bind(status).bind(error).bind(result.map(|result| result.to_string())).bind(state.to_string())
        .bind(start).bind(&finished_at).bind(cancel.map(String::as_str)).bind(&now)
        .bind(id).bind(row.sequence).statement().await?;
    if updated.rows_affected() != 1 {
        return Err(mismatch());
    }
    crate::firewall_notices::operation(tx, id, false, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_test<F>(id: i64, work: F) -> bool
    where
        F: std::future::Future<Output = laravel::Result<()>> + Send + 'static,
    {
        spawn_once_on(id, work, |task| {
            tokio::spawn(task);
        })
    }

    async fn until_free(id: i64) {
        for _ in 0..250 {
            if !RUNNING.lock().unwrap().contains(&id) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("Operation {id} still runs");
    }

    #[tokio::test]
    async fn a_panicking_run_frees_its_operation_and_settles_failed() -> laravel::Result<()> {
        // The panic leaves RUNNING, so the sweep's next start runs the Operation again.
        assert!(spawn_test(9_201, async { panic!("fixture panic") }));
        until_free(9_201).await;
        assert!(spawn_test(9_201, async { Ok(()) }));
        until_free(9_201).await;
        // The run's outcome is a failed scan, which settles the Operation failed.
        let outcome = guarded(async { panic!("fixture panic") }).await?;
        assert!(matches!(
            outcome,
            Some(Err(super::super::detect::run::SCAN_FAILED))
        ));
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        detect_tables(&mut tx).await?;
        detect_operation(&mut tx, 9_202, crate::engine::now_ms() + 60_000).await?;
        settle(&mut tx, 9_202, false, outcome).await?;
        assert_eq!(
            status(&mut tx, 9_202).await?,
            ("failed".into(), Some("project.scan_failed".into()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_run_lost_with_its_worker_resumes_or_times_out() -> laravel::Result<()> {
        // A restarted worker holds no run: the sweep's start runs the Operation again.
        assert!(spawn_test(9_301, async { Ok(()) }));
        until_free(9_301).await;
        // Past its deadline the next start or deadline event settles it as timed out instead.
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        detect_tables(&mut tx).await?;
        detect_operation(&mut tx, 9_302, crate::engine::now_ms() - 1_000).await?;
        settle(&mut tx, 9_302, true, None).await?;
        assert_eq!(
            status(&mut tx, 9_302).await?,
            ("failed".into(), Some("operation.timed_out".into()))
        );
        Ok(())
    }

    async fn detect_tables(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
        for statement in [
            "create table operations (id integer primary key, kind text, operation_version integer,
             target_type text, target_id integer, input text, state text, status text, sequence integer,
             cancel_requested_at text, started_at text, finished_at text, error_code text, result text,
             current_step text, failed_step text, lock_key text, updated_at text)",
            "create table rust_firewall_notices (type text, fleet integer, notice text)",
        ] {
            tx.query(statement).statement().await?;
        }
        Ok(())
    }

    async fn detect_operation(
        tx: &mut AnyTransaction<'_>,
        id: i64,
        deadline_ms: i64,
    ) -> laravel::Result<()> {
        let routine: Value = serde_json::from_str(include_str!(
            "../../../../swamp/project/routine/fulfilled-slot.json"
        ))
        .unwrap();
        let state = json!({"swamp_run_id": format!("engine-{id}"), "engine": {"owner": "rust",
            "local_plan": "project.detect", "start_pending": true, "budget_seconds": 900, "deadline_ms": deadline_ms}});
        tx.query("insert into operations (id, kind, operation_version, target_type, target_id, input, state, status, sequence)
            values (?, 'project.detect', 1, 'project', 32, ?, ?, 'queued', 0)")
            .bind(id)
            .bind(json!({"project": routine["project"], "open": false}).to_string())
            .bind(state.to_string())
            .statement()
            .await?;
        Ok(())
    }

    async fn status(
        tx: &mut AnyTransaction<'_>,
        id: i64,
    ) -> laravel::Result<(String, Option<String>)> {
        Ok(tx
            .query("select status, error_code from operations where id = ?")
            .bind(id)
            .select_one_as::<(String, Option<String>)>()
            .await?
            .unwrap())
    }

    #[tokio::test]
    async fn a_slow_detect_run_neither_repeats_nor_blocks_another_operation() {
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        // A run that waits until the test releases it, as a long inspection does.
        assert!(spawn_test(9_101, async move {
            let _ = held.await;
            Ok(())
        }));
        // A redelivered start event for the same Operation starts nothing.
        assert!(!spawn_test(9_101, async { Ok(()) }));
        // Another Operation's run starts and ends while the first still runs.
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        assert!(spawn_test(9_102, async move {
            let _ = done.send(());
            Ok(())
        }));
        tokio::time::timeout(std::time::Duration::from_secs(5), finished)
            .await
            .unwrap()
            .unwrap();
        assert!(RUNNING.lock().unwrap().contains(&9_101));
        let _ = release.send(());
        for _ in 0..50 {
            if !RUNNING.lock().unwrap().contains(&9_101) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!RUNNING.lock().unwrap().contains(&9_101));
        assert!(spawn_test(9_101, async { Ok(()) }));
    }
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::DatabaseManager,
    };

    /// An open inspection of the proof fixture Project 900001 settled with `groups` planted (brief, status) and the Project's
    /// check `check`: the Operation row, the inspection's commit and the number of top-level groups after settle.
    async fn open_settle(
        groups: &[&str],
        check: &str,
    ) -> laravel::Result<(Value, Option<String>, i64)> {
        let request: Value = serde_json::from_str(include_str!(
            "../../../../../gateway/tests/Fixtures/project-maintenance/package-request.json"
        ))
        .unwrap();
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query(laravel::db::sqlx::AssertSqlSafe(
            include_str!("../../../../swamp/project/admission/tasks.sql").to_owned(),
        ))
        .statement()
        .await?;
        for statement in [
            "create table operations (id integer primary key, kind text, operation_version integer,
             target_type text, target_id integer, input text, state text, status text, sequence integer,
             cancel_requested_at text, started_at text, finished_at text, error_code text, result text,
             current_step text, failed_step text, lock_key text, updated_at text)",
            "create table projects (id integer primary key, maintenance integer, repository_url text, default_branch text,
             task_check text, source_access text, task_implementer_model text, task_reviewer_model text)",
            "create table project_inspections (project_id integer primary key, source_commit text,
             manifests text, sources text, targets text, blocked text, registry_checked_at text,
             inspected_at text, created_at text, updated_at text)",
            "create table project_registry_facts (id integer primary key, ecosystem text, name text, facts text,
             fetched_at text, created_at text, updated_at text, unique (ecosystem, name))",
            "create table rust_firewall_notices (type text, fleet integer, notice text)",
            "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
            "create table activity_log (id integer primary key, log_name text, description text, subject_type text,
             subject_id integer, properties text, request_id text, command text, status text, created_at text, updated_at text)",
            "create table agent_threads (id integer primary key)",
            "create table task_comments (id integer primary key)",
            "insert into settings values ('gateway', 0, 'extension.tasks.enabled', '1', 0)",
        ] {
            tx.query(statement).statement().await?;
        }
        let repository = "https://github.com/orbit--proof/detect-fixture.git";
        tx.query("insert into projects values (900001, 1, ?, 'main', ?, 'github_app', null, null)")
            .bind(repository)
            .bind(check)
            .statement()
            .await?;
        let brief = request["input"]["brief"].as_str().unwrap();
        for status in groups {
            tx.query("insert into tasks (project_id, title, brief, status, orchestration, mode, assistance_requested)
                values (900001, 'Planted', ?, ?, 'external', 'automatic', 0)")
                .bind(brief)
                .bind(*status)
                .statement()
                .await?;
        }
        let state = json!({"swamp_run_id": "engine-7", "engine": {"owner": "rust", "local_plan": "project.detect",
            "start_pending": true, "budget_seconds": 900, "deadline_ms": crate::engine::now_ms() + 60_000}});
        let input = json!({"project": {"id": 900001, "repository": repository, "default_branch": "main",
            "check": "composer check"}, "open": true});
        tx.query("insert into operations (id, kind, operation_version, target_type, target_id, input, state, status, sequence)
            values (7, 'project.detect', 1, 'project', 900001, ?, ?, 'queued', 0)")
            .bind(input.to_string())
            .bind(state.to_string())
            .statement()
            .await?;
        let prepared = Prepared {
            commit: "b".repeat(40),
            manifests: serde_json::Map::new(),
            changed: 0,
            sources: None,
            registries_checked_at: None,
            updates: None,
            fetched: Vec::new(),
            request: Some(request),
            gateway_models: (None, None),
        };
        settle(&mut tx, 7, false, Some(Ok(prepared))).await?;
        let (status, error, result, state) = tx
            .query("select status, error_code, result, state from operations where id = 7")
            .select_one_as::<(String, Option<String>, Option<String>, String)>()
            .await?
            .unwrap();
        let inspected = tx
            .query("select source_commit from project_inspections where project_id = 900001")
            .select_as::<(String,)>()
            .await?
            .into_iter()
            .next()
            .map(|(commit,)| commit);
        let (count,) = tx
            .query("select count(*) from tasks where parent_id is null")
            .select_one_as::<(i64,)>()
            .await?
            .unwrap();
        let state: Value = serde_json::from_str(&state).unwrap();
        let row = json!({"status": status, "error_code": error, "maintenance_group_id": state["maintenance_group_id"],
            "result": result.map(|text| serde_json::from_str::<Value>(&text).unwrap())});
        Ok((row, inspected, count))
    }

    /// The settlement transaction is deferred, but its first statement writes (`update operations set id = id`), so a PHP
    /// writer holding the lock when settle starts makes it wait (busy timeout) rather than fail on a stale snapshot: no read
    /// precedes the write lock, which is what `BEGIN IMMEDIATE` would add.
    #[tokio::test]
    async fn a_concurrent_writer_delays_settlement_without_failing_it() -> laravel::Result<()> {
        use laravel::db::sqlx::{
            self, Connection as _,
            sqlite::{SqliteConnectOptions, SqliteConnection},
        };
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("gateway.sqlite");
        let db = DatabaseManager::new(&Database::default(), directory.path()).connect(
            ConnectionConfig::sqlite(
                SqliteConnectOptions::new()
                    .filename(&file)
                    .create_if_missing(true),
            ),
        )?;
        let mut setup = db.begin().await?;
        setup
            .query(
                "create table operations (id integer primary key, kind text, operation_version integer, target_type text,
                 target_id integer, lock_key text, input text, state text, status text, sequence integer, started_at text,
                 cancel_requested_at text, note text)",
            )
            .statement()
            .await?;
        setup
            .query(
                "insert into operations (id, kind, operation_version, target_type, target_id, input, state, status, sequence)
                 values (7, 'project.detect', 1, 'project', 32, '{}', '{}', 'succeeded', 1)",
            )
            .statement()
            .await?;
        setup.commit().await?;
        // PHP holds the write lock, writes, and commits a moment later.
        let (locked, held) = tokio::sync::oneshot::channel::<()>();
        let php_file = file.clone();
        let release = tokio::spawn(async move {
            let mut php =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&php_file))
                    .await
                    .unwrap();
            let mut writing = php.begin_with("BEGIN IMMEDIATE").await.unwrap();
            sqlx::query("update operations set note = 'php' where id = 7")
                .execute(&mut *writing)
                .await
                .unwrap();
            let _ = locked.send(());
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            writing.commit().await.unwrap();
        });
        held.await.unwrap();
        let mut tx = db.begin().await?;
        // An ended Operation: settle takes the write lock, reads it and changes nothing.
        settle(&mut tx, 7, false, None).await?;
        tx.commit().await?;
        release.await.unwrap();
        let (note,) = db
            .begin()
            .await?
            .query("select note from operations where id = 7")
            .select_one_as::<(String,)>()
            .await?
            .unwrap();
        assert_eq!(note, "php");
        Ok(())
    }

    #[tokio::test]
    async fn an_open_inspection_admits_its_group_and_names_it() -> laravel::Result<()> {
        let (row, inspected, groups) = open_settle(&[], "composer check").await?;
        assert_eq!(
            (row["status"].as_str(), inspected.as_deref(), groups),
            (Some("succeeded"), Some("b".repeat(40).as_str()), 1)
        );
        let admitted = &row["result"]["admitted_group_ids"];
        assert_eq!(
            (
                admitted.as_array().map(Vec::len),
                &row["maintenance_group_id"]
            ),
            (Some(1), &admitted[0])
        );
        assert!(
            row["result"]["requests"][0]["key"]
                .as_str()
                .unwrap()
                .starts_with("batch-")
        );
        assert!(row["result"].get("admission_blocked").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn an_ambiguous_match_fails_the_run_and_writes_nothing() -> laravel::Result<()> {
        let (row, inspected, groups) =
            open_settle(&["backlog", "backlog"], "composer check").await?;
        assert_eq!(
            (
                row["status"].as_str(),
                row["error_code"].as_str(),
                inspected,
                groups
            ),
            (
                Some("failed"),
                Some("project.maintenance_ambiguous"),
                None,
                2
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn changed_project_settings_block_admission_and_keep_the_inspection()
    -> laravel::Result<()> {
        let (row, inspected, groups) = open_settle(&[], "composer test").await?;
        assert_eq!(
            (row["status"].as_str(), inspected.is_some(), groups),
            (Some("succeeded"), true, 0)
        );
        assert_eq!(row["result"]["admitted_group_ids"], json!([]));
        assert_eq!(
            row["result"]["admission_blocked"],
            json!("project_settings_changed")
        );
        Ok(())
    }

    #[tokio::test]
    async fn detect_projects_once_and_preserves_registry_data() -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        for statement in [
            "create table operations (id integer primary key, kind text, operation_version integer,
             target_type text, target_id integer, input text, state text, status text, sequence integer,
             cancel_requested_at text, started_at text, finished_at text, error_code text, result text,
             current_step text, failed_step text, lock_key text, updated_at text)",
            "create table projects (id integer primary key, maintenance integer, repository_url text,
             default_branch text, task_check text)",
            "create table project_inspections (project_id integer primary key, source_commit text,
             manifests text, sources text, targets text, blocked text, registry_checked_at text,
             inspected_at text, created_at text, updated_at text)",
            "create table project_registry_facts (id integer primary key, ecosystem text, name text, facts text,
             fetched_at text, created_at text, updated_at text, unique (ecosystem, name))",
            "create table rust_firewall_notices (type text, fleet integer, notice text)",
            "create table tasks (id integer primary key, project_id integer, parent_id integer,
             watched_pr_url text, watched_pr_number integer, watched_pr_state text, maintenance text, updated_at text)",
            "insert into tasks (id, project_id, watched_pr_url, watched_pr_state)
             values (10, 32, 'https://github.com/nckrtl/launch/pull/42', 'open'),
                    (11, 32, 'https://github.com/nckrtl/launch/pull/42', 'merged')",
            "insert into project_inspections (project_id, source_commit, manifests, sources, targets, blocked, registry_checked_at)
             values (32, 'old', '{}', '[1]', '[2]', '[3]', 'registry-stamp')",
        ] {
            tx.query(statement).statement().await?;
        }
        let routine: Value = serde_json::from_str(include_str!(
            "../../../../swamp/project/routine/fulfilled-slot.json"
        ))
        .unwrap();
        let snapshot = &routine["project"];
        tx.query("insert into projects values (32, 1, ?, ?, ?)")
            .bind(snapshot["repository"].as_str())
            .bind(snapshot["default_branch"].as_str())
            .bind(snapshot["check"].as_str())
            .statement()
            .await?;
        let commit = "b".repeat(40);
        let pull_url = "https://github.com/nckrtl/launch/pull/42";
        let groups = [10, 11].map(|id| {
            json!({"id": id, "project_id": 32, "status": "in_progress",
            "watched_pr_url": pull_url, "watched_pr_state": "open"})
        });
        let merge_intent = json!({"project_id": 32, "repository": "nckrtl/launch", "pr_number": 42, "head_sha": commit});
        let mut merge = merge_intent.clone();
        let merge_sha = "c".repeat(40);
        merge["outcome"] = json!({"status": "ambiguous", "readback": {
            "repository": "nckrtl/launch", "number": 42, "head_sha": commit,
            "merged": true, "merge_commit_sha": merge_sha
        }});
        let mut refused = merge.clone();
        refused["outcome"]["readback"]["head_sha"] = json!("d".repeat(40));
        for (id, kind, input, cancelled) in [
            (
                1,
                "project.detect",
                json!({"project": snapshot, "open": false}),
                None,
            ),
            (
                2,
                "project.detect",
                json!({"project": snapshot, "open": false}),
                Some("2026-01-01 00:00:00"),
            ),
            (3, "project.routine", routine.clone(), None),
            (
                4,
                "project.observe",
                json!({"project": snapshot, "groups": groups, "pr_urls": [pull_url]}),
                None,
            ),
            (5, "project.pr_merge", merge_intent.clone(), None),
            (6, "project.pr_merge", merge_intent, None),
        ] {
            let mut state = json!({
                "swamp_run_id": format!("engine-{id}"),
                "engine": {"owner": "rust", "local_plan": kind, "start_pending": true,
                    "deadline_ms": crate::engine::now_ms() + 60_000, "budget_seconds": 60,
                    "project_observe": {"operation_id": id, "outcome": {"project": snapshot,
                        "findings": {"status": "no_index"},
                        "readings": [{"number": 42, "url": pull_url, "state": "CLOSED", "headRefOid": commit}]
                    }},
                    "project_pr_merge": {"operation_id": id, "outcome": if id == 6 { &refused } else { &merge }}

                }
            });
            if id == 5 {
                state["project_native_run_id"] = json!("fixture-original-merge");
                state["engine"]["provider_terminal"] = json!({"started_ms": 1_767_225_600_000_i64, "finished_ms": 1_767_225_600_500_i64});
                state["engine"]["deadline_ms"] = json!(1_767_225_660_000_i64);
            }
            tx.query("insert into operations (id, kind, operation_version, target_type, target_id, input,
                state, status, sequence, lock_key, cancel_requested_at) values (?, ?, 1, 'project', 32, ?, ?, 'queued', 0, 'project:32', ?)")
                .bind(id).bind(kind).bind(input.to_string()).bind(state.to_string()).bind(cancelled)
                .statement().await?;
        }

        // Detect (1) settles a prepared run of an unchanged commit: no sources, registries or updates.
        let prepared = |id: i64| {
            (id == 1).then(|| {
                Ok(Prepared {
                    commit: commit.clone(),
                    manifests: serde_json::Map::new(),
                    changed: 0,
                    sources: None,
                    registries_checked_at: None,
                    updates: None,
                    fetched: Vec::new(),
                    request: None,
                    gateway_models: (None, None),
                })
            })
        };
        for id in 1..=6 {
            settle(&mut tx, id, true, None).await?;
            settle(&mut tx, id, false, prepared(id)).await?;
        }
        let (source, sources, stamp) = tx.query("select source_commit, sources, registry_checked_at from project_inspections where project_id = 32")
            .select_one_as::<(String, String, String)>().await?.unwrap();
        assert_eq!(
            (source, sources.as_str(), stamp.as_str()),
            (commit.clone(), "[1]", "registry-stamp")
        );
        let watched = tx
            .query("select id, watched_pr_number, watched_pr_state from tasks order by id")
            .select_as::<(i64, Option<i64>, String)>()
            .await?;
        assert_eq!(
            watched,
            vec![(10, Some(42), "closed".into()), (11, None, "merged".into())]
        );
        // A replay must not reapply Detect projection over a newer inspection.
        tx.query("update project_inspections set source_commit = 'newer'")
            .statement()
            .await?;
        settle(&mut tx, 1, false, prepared(1)).await?;
        let (source,) = tx
            .query("select source_commit from project_inspections")
            .select_one_as::<(String,)>()
            .await?
            .unwrap();
        assert_eq!(source, "newer");

        for (id, expected_status, expected_result) in [
            (
                1,
                "succeeded",
                Some(json!({
                    "project_id": 32, "source_commit": commit, "changed_sources": 0, "targets": 1,
                    "blocked": 1, "requests": [], "admitted_group_ids": []
                })),
            ),
            (2, "cancelled", None),
            (
                3,
                "succeeded",
                Some(json!({
                    "project_id": 32, "key": "32-routine-2026-11-16", "blocked": [],
                    "requests": [], "admitted_group_ids": []
                })),
            ),
            (
                4,
                "succeeded",
                Some(json!({
                    "project_id": 32,
                    "observations": ([10, 11].map(|id| json!({
                        "group_id": id, "url": pull_url, "state": "closed", "head": commit
                    }))),
                    "resume_group_ids": [], "requests": [], "admitted_group_ids": []
                })),
            ),
            (
                5,
                "succeeded",
                Some(json!({"pull_request_number": 42, "head_sha": commit,
                "merged": true, "merge_sha": merge_sha})),
            ),
            (
                6,
                "failed",
                Some(json!({"error_code": "tasks_pr.merge_refused"})),
            ),
        ] {
            let (status, result, sequence, lock) = tx
                .query("select status, result, sequence, lock_key from operations where id = ?")
                .bind(id)
                .select_one_as::<(String, Option<String>, i64, Option<String>)>()
                .await?
                .unwrap();
            assert_eq!(status, expected_status);
            assert_eq!(
                result.map(|text| serde_json::from_str::<Value>(&text).unwrap()),
                expected_result
            );
            assert_eq!(sequence, 1);
            assert_eq!(lock, None);
        }
        tx.commit().await?;
        Ok(())
    }
}
