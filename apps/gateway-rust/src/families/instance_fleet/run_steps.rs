//! Settlement for the Gateway-admitted empty Project setup list.
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::{activity_http::gateway_db, engine, firewall_notices};

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == "instance.run_steps",
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    // The local plan never creates a machine step.
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

const PLAN: &str = "instance.run_steps.empty_setup";
const EMPTY_DIGEST: &str = "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945";

#[derive(laravel::db::FromRow)]
struct Operation {
    target_id: i64,
    node_id: i64,
    input: String,
    state: String,
    status: String,
    cancel_ms: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct Checkout {
    project_id: i64,
    checkout_path: String,
    user: String,
    seed_path: Option<String>,
    seed_commit: Option<String>,
}

fn matches_setup(instance: i64, input: &Value, checkout: &Checkout) -> bool {
    let path = &checkout.checkout_path;
    let user = &checkout.user;
    let name_byte = |c: u8| c.is_ascii_lowercase() || c == b'_';
    let valid_user = user != "root"
        && user.len() <= 64
        && user.bytes().next().is_some_and(name_byte)
        && user
            .bytes()
            .all(|c| name_byte(c) || c.is_ascii_digit() || c == b'-');
    let valid_path = path.strip_prefix('/').is_some_and(|p| {
        p.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        })
    });
    let distinct_seed = checkout.seed_path.as_deref() != Some(path.as_str());
    valid_user
        && valid_path
        && input
            == &json!({
                "instance_id": instance,
                "project_id": checkout.project_id,
                "source": "project",
                "list": "setup",
                "environment": "development",
                "configuration_digest": EMPTY_DIGEST,
                "execution": {
                    "variant": "checkout", "user": user, "directory": path,
                    "seed_path": checkout.seed_path.as_deref().filter(|_| distinct_seed).unwrap_or_default(),
                    "seed_commit": checkout.seed_commit.as_deref().filter(|_| distinct_seed).unwrap_or_default(),
                },
                "steps": [],
            })
}

async fn empty_checkout(
    tx: &mut AnyTransaction<'_>,
    row: &Operation,
) -> laravel::Result<Option<Checkout>> {
    tx.query("select i.project_id, i.checkout_path, n.user, i.seed_path, i.seed_commit
        from instances i join nodes n on n.id=i.node_id
        where i.id=? and i.node_id=? and i.status='active'
        and exists (select 1 from node_roles where node_id=n.id and role='app-dev')
        and not exists (select 1 from node_roles where node_id=n.id and role='app-prod')
        and not exists (select 1 from instance_runtimes where instance_id=i.id)
        and not exists (select 1 from project_lifecycle_steps where project_id=i.project_id and phase='setup')")
        .bind(row.target_id).bind(row.node_id).select_one_as().await
}

async fn advance(id: i64, deadline_event: bool) -> laravel::Result<()> {
    let mismatch = || laravel::abort_with(503, "engine.local_plan_mismatch");
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set id=id where id=?")
        .bind(id)
        .statement()
        .await?;
    let row = tx
        .query(
            "select target_id, node_id, input, state, status,
        cast(round(unixepoch(cancel_requested_at,'subsec')*1000) as integer) as cancel_ms
        from operations where id=? and kind='instance.run_steps' and operation_version=1
        and target_type='instance' and parent_operation_id is null
        and not exists (select 1 from operation_engine_steps where operation_id=operations.id)",
        )
        .bind(id)
        .select_one_as::<Operation>()
        .await?
        .ok_or_else(mismatch)?;
    let mut state: Value = serde_json::from_str(&row.state).map_err(|_| mismatch())?;
    if state["engine"]["owner"] != "rust"
        || state["engine"]["local_plan"] != PLAN
        || state["swamp_run_id"] != format!("engine-{id}")
    {
        return Err(mismatch());
    }
    if matches!(
        row.status.as_str(),
        "succeeded" | "failed" | "cancelled" | "interrupted"
    ) {
        return Ok(());
    }
    if row.status != "queued" || state["engine"]["start_pending"] != true {
        return Err(mismatch());
    }
    let deadline = state["engine"]["deadline_ms"]
        .as_i64()
        .filter(|ms| *ms > 0)
        .ok_or_else(mismatch)?;
    let budget = state["engine"]["budget_seconds"]
        .as_i64()
        .filter(|secs| *secs > 0)
        .ok_or_else(mismatch)?;
    let now = engine::now_ms();
    let input = serde_json::from_str(&row.input).map_err(|_| mismatch())?;
    let mut started = None;
    let (status, error, result) = if row.cancel_ms.is_some_and(|at| at < deadline) {
        ("cancelled", None, None)
    } else if now >= deadline {
        let code = "operation.timed_out";
        state["native_failure"] =
            json!({"detail": format!("The Operation exceeded its {budget}-second run budget.")});
        ("failed", Some(code), Some(json!({"error_code": code})))
    } else if deadline_event {
        return Ok(());
    } else if let Some(checkout) = empty_checkout(&mut tx, &row).await?
        && matches_setup(row.target_id, &input, &checkout)
    {
        started = Some(now);
        tx.query(
            "update instances set first_setup_pending=0, failed_step=null, error_code=null,
            updated_at=datetime(? / 1000, 'unixepoch') where id=?",
        )
        .bind(now)
        .bind(row.target_id)
        .statement()
        .await?;
        (
            "succeeded",
            None,
            Some(json!({"instance_id": row.target_id, "outcome": "succeeded", "no_op": true})),
        )
    } else {
        let code = "instance.step_not_admitted";
        let detail = "The Project list does not match its admitted target and configuration.";
        state["native_failure"] = json!({"detail": detail, "stderr_recorded": false});
        (
            "failed",
            Some(code),
            Some(json!({"error": {"code": code, "message": detail, "details": []}})),
        )
    };
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["started_ms"] = json!(started);
    state["engine"]["finished_ms"] = json!(now);
    tx.query("update operations set status=?, result=?, error_code=?, state=?, sequence=sequence+1,
        started_at=datetime(? / 1000,'unixepoch'), finished_at=datetime(? / 1000,'unixepoch'),
        updated_at=datetime(? / 1000,'unixepoch'), lock_key=null, current_step=null, failed_step=null
        where id=?")
        .bind(status).bind(result.map(|v| v.to_string())).bind(error).bind(state.to_string())
        .bind(started).bind(now).bind(now).bind(id).statement().await?;
    firewall_notices::operation(&mut tx, id, false, true).await?;
    tx.commit().await
}

crate::families::engine_handler!(HANDLER);

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn only_the_captured_empty_setup_can_settle() {
        assert_eq!(EMPTY_DIGEST, hex::encode(Sha256::digest(b"[]")));
        let mut checkout = Checkout {
            project_id: 3,
            checkout_path: "/srv/checkout".into(),
            user: "orbit".into(),
            seed_path: None,
            seed_commit: None,
        };
        let mut input = json!({
            "instance_id": 1, "project_id": 3, "source": "project", "list": "setup",
            "environment": "development", "configuration_digest": EMPTY_DIGEST,
            "execution": {"variant": "checkout", "user": "orbit", "directory": "/srv/checkout", "seed_path": "", "seed_commit": ""},
            "steps": [],
        });
        assert!(matches_setup(1, &input, &checkout));
        assert!(!matches_setup(2, &input, &checkout));
        checkout.checkout_path = "/srv/moved".into();
        assert!(!matches_setup(1, &input, &checkout));
        checkout.checkout_path = "/srv/checkout".into();
        input["steps"] = json!([{"name":"new-step"}]);
        assert!(!matches_setup(1, &input, &checkout));
    }
}
