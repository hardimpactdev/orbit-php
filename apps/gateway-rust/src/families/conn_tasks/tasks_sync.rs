//! Durable transition owner for the signed tasks.sync steps. PHP binds them and projects completion.
use serde_json::{Value, json};

use super::super::EngineHandler;
use super::tasks_sync_plan::{KIND, PLAN, Sync, output_valid};
use crate::activity_http::gateway_db;
use crate::engine::{
    EXPIRES_AFTER_MS, OpRow, StepRow, TERMINAL, WRITER, change, claim, crash, fail, now_ms,
    operation, progress, put_content, receipt_bound, receipt_step, state_of, step_update, steps,
};

pub(super) const ENGINE_HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(on_receipt(node, line)),
};

fn owns(row: &OpRow, state: &Value) -> bool {
    row.kind == KIND
        && state["engine"]["owner"] == "rust"
        && state["engine"]["plan"] == PLAN
        && state["swamp_run_id"] == format!("engine-{}", row.id)
}

async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    let batch = {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        let batch = reserve(&mut tx, &row, deadline).await?;
        tx.commit().await?;
        batch
    };
    dispatch(id, batch).await
}

async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = receipt_step(&line)? else {
        return Ok(());
    };
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        let state = state_of(&row);
        if !owns(&row, &state) {
            return Err(fail("engine.owner_mismatch"));
        }
        let Some(step) = steps(&mut tx, id)
            .await?
            .into_iter()
            .find(|step| step.name == name)
        else {
            return Ok(());
        };
        if step.node_id != node {
            return Ok(());
        }
        if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
            if !matches!(step.status.as_str(), "done" | "failed") {
                return Ok(());
            }
        } else {
            fence(&row)?;
        }
        let Some(result) = receipt_bound::result(
            &step,
            &line,
            &format!("{id}:{name}"),
            step.success
                .as_deref()
                .unwrap_or(if step.action == "file.ensure" {
                    "applied"
                } else {
                    "output"
                }),
            |stdout| output_valid(&step, stdout),
        ) else {
            return Ok(());
        };
        receipt_bound::record(&mut tx, &step, result).await?;
        tx.commit().await?;
    }
    crash("crash-after-receipt-commit");
    advance(id, false).await
}

fn fence(row: &OpRow) -> laravel::Result<(Value, String)> {
    let intent: Value = serde_json::from_str(&row.input).map_err(fail)?;
    let instance = intent["instance_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| fail("tasks.sync.target_invalid"))?;
    let fence = format!("instance:{instance}");
    if row.lock_key.as_deref() != Some(fence.as_str()) || row.status != "running" {
        return Err(fail("engine.fence_missing"));
    }
    Ok((intent, fence))
}

struct Dispatch {
    sends: Vec<StepRow>,
    intent: Value,
    digest: Value,
    fence: String,
}

async fn reserve(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    deadline: bool,
) -> laravel::Result<Option<Dispatch>> {
    let mut state = state_of(row);
    if !owns(row, &state) {
        return Err(fail("engine.owner_mismatch"));
    }
    if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
        return Ok(None);
    }
    let (intent, fence) = fence(row)?;
    let digest = state["engine_credential"]["sha256"].clone();
    let now = now_ms();
    let mut graph = steps(tx, row.id).await?;
    if graph.is_empty() {
        return Err(fail("engine.steps_missing"));
    }
    let mut sends = transition(tx, row, &intent, &mut graph, deadline, now).await?;
    let end = finished(row, &graph);
    if end {
        state["engine"]["finished_ms"] = json!(now);
        sends.clear();
    }
    state["native_progress"] = progress(row.id, &graph);
    let current = if end {
        Value::Null
    } else {
        sends
            .last()
            .map_or_else(|| json!(row.current_step), |step| json!(step.name))
    };
    change(
        tx,
        row.id,
        false,
        "state=?, current_step=?",
        vec![state, current],
    )
    .await?;
    Ok(Some(Dispatch {
        sends,
        intent,
        digest,
        fence,
    }))
}

async fn dispatch(id: i64, batch: Option<Dispatch>) -> laravel::Result<()> {
    let Some(Dispatch {
        sends,
        intent,
        digest,
        fence,
    }) = batch.filter(|batch| !batch.sends.is_empty())
    else {
        return Ok(());
    };

    crash("crash-after-send-commit");
    let graph = {
        let mut tx = gateway_db()?.begin().await?;
        steps(&mut tx, id).await?
    };
    let sync = Sync {
        input: &intent,
        steps: &graph,
    };
    let mut invalid = false;
    for step in sends {
        match sync.order(&step.name, &digest) {
            Ok(mut input) => {
                put_content(step.node_id, &mut input).await?;
                invalid |= receipt_bound::publish_step(id, &step, input, &fence).await?;
            }
            Err(_) => invalid |= receipt_bound::fail_unpublished(&step).await?,
        }
    }
    if invalid {
        Box::pin(advance(id, false)).await?;
    }
    Ok(())
}

async fn transition(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    input: &Value,
    graph: &mut [StepRow],
    deadline: bool,
    now: i64,
) -> laravel::Result<Vec<StepRow>> {
    let cancel = row.cancel_requested_at.is_some();
    let mut sends = Vec::new();
    for index in 0..graph.len() {
        let step = &graph[index];
        let failed = has_failure(graph);
        let acted = graph.iter().any(published);
        let pending = graph.iter().any(|step| required(step) && outstanding(step));
        let rescue = (failed || (cancel && acted)) && !pending;
        if !permitted(step, failed, cancel, rescue) {
            continue;
        }
        let spec = step.spec()?;
        let dependency = |name: &str| graph.iter().find(|step| step.name == name);
        if step.on_failure != 0
            && step.status == "pending"
            && spec.after.iter().any(|name| {
                !dependency(name).is_some_and(|dep| {
                    dep.status == "done"
                        || (dep.on_failure != 0
                            && matches!(dep.status.as_str(), "pending" | "sent"))
                })
            })
        {
            step_update(tx, step.id, "status='skipped', done_ms=?", vec![json!(now)]).await?;
            graph[index].status = "skipped".into();
            graph[index].done_ms = Some(now);
            continue;
        }
        let ready = step.status == "pending"
            && spec.after.iter().all(|name| {
                dependency(name).is_some_and(|dep| {
                    dep.status == "done" || (dep.optional != 0 && dep.status == "failed")
                })
            });
        let overdue =
            deadline && step.status == "sent" && now >= step.resend_at_ms.unwrap_or(i64::MAX);
        if !ready && !overdue {
            continue;
        }
        let sync = Sync {
            input,
            steps: graph,
        };
        if step.node_id == 0 {
            let (status, output, error, detail) = match sync.local(&step.name) {
                Ok(output) => ("done", Some(output), None, None),
                Err(error) => ("failed", None, Some(error.code), error.detail),
            };
            // Gateway decisions have no outside effects. Commit their evidence with the transition itself.
            step_update(tx, step.id,
                "status=?, sends=sends+1, first_sent_ms=coalesce(first_sent_ms,?), done_ms=?, output=?, error_code=?, error_detail=?",
                vec![json!(status), json!(now), json!(now), json!(output), json!(error), json!(detail)]).await?;
            let step = &mut graph[index];
            step.first_sent_ms.get_or_insert(now);
            step.done_ms = Some(now);
            step.sends += 1;
            step.status = status.into();
            step.output = output;
            step.error_code = error;
            continue;
        }
        if ready && !sync.needed(&step.name) {
            step_update(
                tx,
                step.id,
                "status='done', done_ms=?, output='not needed'",
                vec![json!(now)],
            )
            .await?;
            graph[index].status = "done".into();
            graph[index].done_ms = Some(now);
            graph[index].output = Some("not needed".into());
            continue;
        }
        if !receipt_bound::within_replay_window(
            step.first_order_expires_ms,
            now + EXPIRES_AFTER_MS as i64,
        ) {
            step_update(tx, step.id, "resend_at_ms=null", vec![]).await?;
            graph[index].resend_at_ms = None;
            continue;
        }
        let resend_at = now + step.resend_ms;
        step_update(
            tx,
            step.id,
            "status='sent', sends=sends+1, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
            vec![json!(now), json!(resend_at)],
        )
        .await?;
        let step = &mut graph[index];
        step.status = "sent".into();
        step.sends += 1;
        step.first_sent_ms.get_or_insert(now);
        step.resend_at_ms = Some(resend_at);
        sends.push(step.clone());
    }
    Ok(sends)
}

fn published(step: &StepRow) -> bool {
    step.first_order_expires_ms.is_some()
}

fn outstanding(step: &StepRow) -> bool {
    step.status == "sent" && published(step)
}

fn required(step: &StepRow) -> bool {
    step.on_failure == 0 && step.optional == 0
}

fn has_failure(graph: &[StepRow]) -> bool {
    graph
        .iter()
        .any(|step| required(step) && step.status == "failed")
}

fn permitted(step: &StepRow, failed: bool, cancel: bool, rescue: bool) -> bool {
    if step.on_failure != 0 {
        return rescue;
    }
    !(failed || cancel) || outstanding(step)
}

fn finished(row: &OpRow, graph: &[StepRow]) -> bool {
    let rescued = graph
        .iter()
        .filter(|step| step.on_failure != 0)
        .all(|step| matches!(step.status.as_str(), "done" | "failed" | "skipped"));
    let outstanding = graph.iter().any(outstanding);
    if has_failure(graph) {
        return rescued && !outstanding;
    }
    let succeeded = graph
        .iter()
        .filter(|step| required(step))
        .all(|step| step.status == "done");
    succeeded
        || (row.cancel_requested_at.is_some()
            && !outstanding
            && (!graph.iter().any(published) || rescued))
}

crate::families::engine_handler!(ENGINE_HANDLER);

#[cfg(test)]
mod tests {
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::DatabaseManager;

    use super::*;
    use crate::engine::receipt_bound::Receipt;

    const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const TASK: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn step(id: i64, name: &str, action: &str, after: &[&str]) -> StepRow {
        StepRow {
            id,
            name: name.into(),
            node_id: if action == KIND { 0 } else { 2 },
            action: action.into(),
            target: "2".into(),
            after: json!(after).to_string(),
            status: "pending".into(),
            sends: 0,
            budget_ms: 60_000,
            resend_ms: 30_000,
            first_sent_ms: None,
            first_order_expires_ms: None,
            on_failure: 0,
            optional: 0,
            success: None,
            resend_at_ms: None,
            done_ms: None,
            output: None,
            error_code: None,
        }
    }

    fn row(cancel: bool) -> OpRow {
        OpRow {
            id: 8,
            kind: "tasks.sync".into(),
            input: "{}".into(),
            state: None,
            status: "running".into(),
            current_step: None,
            lock_key: Some("instance:12".into()),
            cancel_requested_at: cancel.then(String::new),
        }
    }

    fn done(step: &mut StepRow, output: Value) {
        step.status = "done".into();
        step.output = Some(output.to_string());
    }

    async fn fixtures(
        tx: &mut laravel::db::AnyTransaction<'_>,
        graph: &[StepRow],
    ) -> laravel::Result<()> {
        tx.query("create table operation_engine_steps (id integer primary key, status text, sends integer,
            first_sent_ms integer, resend_at_ms integer, done_ms integer, output text, error_code text, error_detail text, updated_at text)")
            .statement().await?;
        for step in graph {
            tx.query(
                "insert into operation_engine_steps (id,status,sends,output) values (?,?,?,?)",
            )
            .bind(step.id)
            .bind(&step.status)
            .bind(step.sends)
            .bind(step.output.as_deref())
            .statement()
            .await?;
        }
        Ok(())
    }

    #[test]
    fn task_sync_requires_the_bound_owner_plan_and_instance_fence() {
        let mut operation = row(false);
        operation.input = json!({"instance_id":12}).to_string();
        let mut state = json!({
            "engine": {"owner":"rust", "plan":PLAN},
            "swamp_run_id":"engine-8",
        });
        assert!(owns(&operation, &state));
        assert_eq!(fence(&operation).unwrap().1, "instance:12");
        operation.lock_key = Some("instance:13".into());
        assert!(fence(&operation).is_err());
        state["engine"]["plan"] = json!("other-plan");
        assert!(!owns(&operation, &state));
        state["engine"]["plan"] = json!(PLAN);
        state["engine"]["owner"] = json!("php");
        assert!(!owns(&operation, &state));
    }

    #[tokio::test]
    async fn task_sync_skip_dependencies_and_optional_failure_follow_stock() -> laravel::Result<()>
    {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        let mut graph = [
            step(1, "fetch", "instance.fetch_branch", &[]),
            step(2, "plan", "tasks.sync", &[]),
            step(3, "import", "git.fetch", &["plan"]),
            step(4, "imported", "tasks.sync", &["import"]),
            step(5, "drop-mirror", "file.read", &["imported"]),
            step(6, "move", "git.ref.ensure", &["drop-mirror"]),
            step(7, "approved", "git.history.read", &["move"]),
            step(8, "readback", "git.history.read", &["approved"]),
        ];
        done(&mut graph[0], json!({"commit": HEAD}));
        done(
            &mut graph[1],
            json!({"bundled": false, "changed": true, "origin": OLD, "branch_commit": TASK}),
        );
        graph[6].optional = 1;
        fixtures(&mut tx, &graph).await?;
        let intent = json!({"instance_id":12,"workspace":{"default_branch":"main","repository":"https://github.com/example/trial.git"},
            "copy":{"mirror":"/var/lib/orbit/instance-repositories/12.git","runtime":{"project":"orbit-instances","name":"instance-12"}}});
        let sends = transition(&mut tx, &row(false), &intent, &mut graph, false, 1_000).await?;
        assert_eq!(
            sends
                .iter()
                .map(|step| step.name.as_str())
                .collect::<Vec<_>>(),
            ["move"]
        );
        assert_eq!(graph[2].output.as_deref(), Some("not needed"));
        assert_eq!(graph[4].output.as_deref(), Some("not needed"));
        let order = Sync {
            input: &intent,
            steps: &graph,
        }
        .order("move", &Value::Null)?;
        assert_eq!(order["expect"], OLD);
        assert_eq!(order["commit"], HEAD);
        assert_eq!(order["ref"], "refs/remotes/origin/main");

        // Optional ancestry failure satisfies a dependency without failing the run.
        done(&mut graph[5], json!({"commit": HEAD, "changes": 1}));
        graph[6].status = "failed".into();
        assert!(!has_failure(&graph));
        let next = transition(&mut tx, &row(false), &intent, &mut graph, false, 1_001).await?;
        assert_eq!(
            next.iter()
                .map(|step| step.name.as_str())
                .collect::<Vec<_>>(),
            ["readback"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn task_sync_cancel_drains_a_published_step_before_cleanup() -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        let mut graph = [
            step(1, "fetch", "instance.fetch_branch", &[]),
            step(2, "read-ref", "git.history.read", &["fetch"]),
            step(3, "clear_after_failure-scratch", "file.ensure", &[]),
        ];
        let fetch = &mut graph[0];
        fetch.status = "sent".into();
        fetch.sends = 1;
        fetch.first_order_expires_ms = Some(8_000);
        fetch.resend_at_ms = Some(30_000);
        graph[2].on_failure = 1;
        fixtures(&mut tx, &graph).await?;
        let operation = row(true);
        assert!(!finished(&operation, &graph));
        let no_sends =
            transition(&mut tx, &operation, &json!({}), &mut graph, true, 29_999).await?;
        assert!(no_sends.is_empty());
        let resend = transition(&mut tx, &operation, &json!({}), &mut graph, true, 30_000).await?;
        assert_eq!(resend.len(), 1);
        assert_eq!(
            (
                resend[0].name.as_str(),
                resend[0].sends,
                resend[0].first_order_expires_ms
            ),
            ("fetch", 2, Some(8_000))
        );
        done(&mut graph[0], json!({"commit": HEAD}));
        let cleanup =
            transition(&mut tx, &operation, &json!({}), &mut graph, false, 30_001).await?;
        assert_eq!(
            cleanup
                .iter()
                .map(|step| step.name.as_str())
                .collect::<Vec<_>>(),
            ["clear_after_failure-scratch"]
        );
        assert_eq!(graph[1].status, "pending");
        Ok(())
    }

    #[test]
    fn task_sync_validates_the_php_projection_before_finishing() {
        let input = json!({
            "workspace": {"branch":"copy", "default_branch":"main"},
            "copy": {"start":TASK},
        });
        let mut graph = [
            step(1, "fetch", "instance.fetch_branch", &[]),
            step(2, "plan", KIND, &[]),
            step(3, "kept-after", "git.worktree.read", &[]),
            step(4, "facts", "git.history.read", &[]),
            step(5, "paths", "git.history.read", &[]),
        ];
        done(&mut graph[0], json!({"commit": HEAD}));
        done(
            &mut graph[1],
            json!({"branch":"copy", "branch_commit":TASK,
            "branch_exists":true, "bundled":false, "changed":true}),
        );
        done(
            &mut graph[2],
            json!({"state":"present", "branch":"copy", "head":TASK,
            "branch_exists":true, "modified":0, "untracked":0, "stashes":0}),
        );
        done(&mut graph[3], json!({"answers":[HEAD, [TASK], 1, TASK]}));
        done(
            &mut graph[4],
            json!({"answers":[{"base_count":0, "count":0, "names":[]}]}),
        );
        let sync = |steps: &[StepRow]| {
            Sync {
                input: &input,
                steps,
            }
            .local("sync")
        };
        let projected: Value = serde_json::from_str(&sync(&graph).ok().unwrap()).unwrap();
        assert_eq!(projected["work"]["state"], "clean");
        assert_eq!(projected["behind_by"], 1);

        // A PHP integer cannot represent this count. Such evidence must fail instead of settling as success.
        done(
            &mut graph[3],
            json!({"answers":[HEAD, [TASK], u64::MAX, TASK]}),
        );
        assert!(sync(&graph).is_err());
    }

    #[test]
    fn task_sync_uses_only_correlated_terminal_receipts_and_honors_the_replay_horizon() {
        let identity = "8:fetch";
        let mut fetch = step(1, "fetch", "instance.fetch_branch", &[]);
        let first = json!({"status":"output","operation":identity,"action":"instance.fetch_branch","target":"2",
            "stdout":json!({"commit":HEAD}).to_string(),"repeat":false});
        let mut success = first.clone();
        success["node_clock_ms"] = json!(999);
        let evidence = |stdout: &str| output_valid(&fetch, stdout);
        assert!(receipt_bound::result(&fetch, &success, identity, "output", evidence).is_none());
        fetch.first_order_expires_ms = Some(8_000);
        let evidence = |stdout: &str| output_valid(&fetch, stdout);
        let expired = json!({"status":"failed","operation":identity,"action":"instance.fetch_branch","target":"2","code":orbit_executor_core::executor::ORDER_EXPIRED,"node_clock_ms":1000});
        assert!(receipt_bound::result(&fetch, &expired, identity, "output", evidence).is_none());
        let replay = json!({"status":"refused","reason":"replayed_nonce","operation":identity,"first":first,"node_clock_ms":1001});
        assert!(matches!(
            receipt_bound::result(&fetch, &replay, identity, "output", evidence),
            Some(Receipt::Done(_))
        ));
        let forged = json!({"status":"output","operation":identity,"action":"instance.fetch_branch","target":"3","stdout":"{}","repeat":false,"node_clock_ms":1002});
        assert!(receipt_bound::result(&fetch, &forged, identity, "output", evidence).is_none());
        assert!(receipt_bound::within_replay_window(
            fetch.first_order_expires_ms,
            40_000
        ));
        assert!(!receipt_bound::within_replay_window(
            fetch.first_order_expires_ms,
            86_500_000
        ));
    }
}
