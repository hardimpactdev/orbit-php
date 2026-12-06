//! Signed Wake for a managed, routed web guest.
use laravel::{
    axum::{Extension, Json, http::StatusCode},
    db::AnyTransaction,
};
use serde_json::{Value, json};

use super::power::{self, Binding, Power, PowerRun};
use crate::{engine, firewall_notices};

pub(super) const ENGINE_HANDLER: super::super::EngineHandler = super::super::EngineHandler {
    supports: |kind| kind == "instance.wake",
    advance: |id, deadline| Box::pin(power::advance(Power::Wake, id, deadline)),
    on_receipt: |node, delivery| Box::pin(power::deliver(Power::Wake, node, delivery)),
};

pub(super) async fn admit(
    ingress: Option<Extension<crate::firewall_ingress::PhpIngress>>,
    Json(binding): Json<Binding>,
) -> StatusCode {
    power::preflight(Power::Wake, ingress, binding).await
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome<'a> {
    Awake,
    BootRequired,
    Failed(&'a str),
}

fn outcome(receipt: &Value) -> Outcome<'_> {
    match (receipt["status"].as_str(), receipt["code"].as_str()) {
        (Some("done" | "partial"), _) => Outcome::Awake,
        (Some("failed"), Some("instance.container_stopped")) => Outcome::BootRequired,
        (_, code) => Outcome::Failed(code.unwrap_or("executor.power_failed")),
    }
}

fn result(receipt: &Value) -> Value {
    // InstancePower::signedResult keeps the line verbatim and projects only top-level phase facts.
    let mut result = json!({"power_state": "running", "executor": receipt});
    for field in [
        "wake",
        "marker_found",
        "resume_seconds",
        "web_probe_seconds",
        "server_version",
    ] {
        if let Some(value) = receipt.get(field) {
            result[field] = value.clone();
        }
    }
    let prepared = &receipt["prepared_restore"];
    if let Some(status @ ("complete" | "partial" | "skipped" | "timed_out" | "not_applicable")) =
        prepared["status"].as_str()
    {
        result["prepared_restore"] = json!({"status": status});
        if let Some(
            reason @ ("no_plan" | "plan_invalid" | "plan_stale" | "unsupported"
            | "placement_unproven" | "deadline" | "nothing_read"),
        ) = prepared["reason"].as_str()
        {
            result["prepared_restore"]["reason"] = reason.into();
        }
        result["restore_mode"] = if matches!(status, "complete" | "partial" | "timed_out") {
            "prepared"
        } else {
            "ordinary"
        }
        .into();
    }
    if let Some(at) = receipt["ready_at"].as_str()
        && pcre2::bytes::Regex::new(
            r"\A[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]{3})?Z\z",
        )
        .is_ok_and(|pattern| pattern.is_match(at.as_bytes()).unwrap_or(false))
        && matches!(
            receipt["ready_at_resolution_seconds"].as_f64(),
            Some(1.0 | 0.001)
        )
    {
        result["ready_at"] = at.into();
        result["ready_at_resolution_seconds"] = receipt["ready_at_resolution_seconds"].clone();
    }
    result
}

pub(super) async fn project(
    tx: &mut AnyTransaction<'_>,
    run: &mut PowerRun,
    raw: &Value,
    receipt: Value,
    delivery: &str,
) -> laravel::Result<()> {
    power::record_receipt(tx, run, raw, &receipt, delivery).await?;
    match outcome(&receipt) {
        Outcome::Awake => {
            let binding = &run.binding;
            tx.query("update instance_runtimes set power_state='running', updated_at=?
                where id=? and instance_id=? and node_id=? and incus_project=? and container_name=?")
                .bind(super::timestamp())
                .bind(binding.runtime_id)
                .bind(binding.instance_id)
                .bind(binding.node_id)
                .bind(&binding.project)
                .bind(&binding.container)
                .statement()
                .await?;
            // PHP's existing recoverable hook sees only the terminal obligation.
            run.state["wake_executor"] = true.into();
            run.state["wake_executor_completion"] = "delivered".into();
            run.state["wake_executor_follow_up"] = "pending".into();
            power::finish(tx, run, "succeeded", None, Some(result(&receipt))).await
        }
        Outcome::Failed(code) => {
            power::finish(
                tx,
                run,
                "failed",
                Some(code),
                Some(json!({"executor": receipt})),
            )
            .await
        }
        Outcome::BootRequired => {
            // The first receipt ends issuance. The original hold stays until a bound native run proves boot.
            let now = engine::now_ms();
            let at = super::timestamp();
            run.state["engine"]["wake_boot_pending"] = true.into();
            tx.query(
                "update operation_engine_steps set status='failed', done_ms=?, error_code=?,
                resend_at_ms=null, updated_at=? where operation_id=? and name='wake'",
            )
            .bind(now)
            .bind("instance.container_stopped")
            .bind(&at)
            .bind(run.id)
            .statement()
            .await?;
            tx.query("update operations set status='running', finished_at=null, error_code=null, current_step=null,
                state=?, sequence=sequence+1, updated_at=? where id=?")
                .bind(run.state.to_string())
                .bind(at)
                .bind(run.id)
                .statement()
                .await?;
            firewall_notices::operation(tx, run.id, false, true).await
        }
    }
}

crate::families::engine_handler!(ENGINE_HANDLER);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_receipt_requires_boot_and_other_failures_remain_terminal() {
        let stopped = json!({"status": "failed", "code": "instance.container_stopped"});
        assert_eq!(outcome(&stopped), Outcome::BootRequired);
        assert_eq!(
            outcome(&json!({"status": "failed", "code": "instance.web_unready"})),
            Outcome::Failed("instance.web_unready")
        );
        assert_eq!(outcome(&json!({"status": "partial"})), Outcome::Awake);
    }

    #[test]
    fn signed_result_preserves_the_line_and_projects_only_stock_fields() {
        let receipt =
            json!({"status": "partial", "receipt": {"wake": "resumed", "restore": "partial"}});
        assert_eq!(
            result(&receipt),
            json!({"power_state": "running", "executor": receipt})
        );
        let receipt = json!({"status": "done", "wake": "resumed", "ready_at": "2026-12-02T10:52:01.123Z",
            "ready_at_resolution_seconds": 0.001, "prepared_restore": {"status": "timed_out", "reason": "deadline", "extra": 1}});
        assert_eq!(
            result(&receipt),
            json!({"power_state": "running", "executor": receipt,
            "wake": "resumed", "ready_at": "2026-12-02T10:52:01.123Z", "ready_at_resolution_seconds": 0.001,
            "restore_mode": "prepared", "prepared_restore": {"status": "timed_out", "reason": "deadline"}})
        );
    }
}
