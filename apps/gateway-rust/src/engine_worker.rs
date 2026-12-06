//! PHP is the machine bus subscriber. These routes exist only on the private worker socket.
use std::io::Write as _;
use std::os::unix::fs::MetadataExt;

use laravel::axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use orbit_nats::subjects;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Event {
    subject: String,
    operation: i64,
}

#[derive(Deserialize)]
pub struct NodeReceipt {
    /// PHP takes the node from the authenticated receipt subject.
    node: i64,
    line: serde_json::Value,
    message_id: Option<String>,
}

pub async fn event(Json(event): Json<Event>) -> StatusCode {
    if event.operation <= 0
        || !matches!(
            event.subject.as_str(),
            subjects::ENGINE_START | subjects::ENGINE_DEADLINE
        )
    {
        return StatusCode::BAD_REQUEST;
    }
    settled(
        super::engine::advance(event.operation, event.subject == subjects::ENGINE_DEADLINE).await,
    )
}

pub async fn receipt(Json(receipt): Json<NodeReceipt>) -> Response {
    if receipt.node <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if !receipt.line.is_object() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error":{"code":"engine.receipt_invalid"}})),
        )
            .into_response();
    };
    settled(super::engine::on_receipt(receipt.node, receipt.line, receipt.message_id).await)
        .into_response()
}

fn settled(result: laravel::Result<()>) -> StatusCode {
    match result {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(error) => {
            tracing::error!(%error, "engine transition failed; subscriber must redeliver");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

pub(crate) fn report_projection_failure(
    operation: i64,
    step: &str,
    code: &str,
    error: &laravel::Error,
    failure_error: Option<&laravel::Error>,
) {
    let diagnostic = |error: &laravel::Error| {
        serde_json::json!({
            "type": error.type_name(),
            "origin": error.location().map(ToString::to_string),
            "chain": error.chain().map(crate::public_http::diagnostic_cause).collect::<Vec<_>>(),
        })
    };
    let record = serde_json::json!({
        "message": "engine receipt projection failed",
        "level": "error",
        "operation": operation,
        "step": step,
        "code": code,
        "error": diagnostic(error),
        "failure_projection_error": failure_error.map(diagnostic),
    });
    // The private listener writes to the journal via stderr. Error messages may contain receipt values.
    let _ = writeln!(std::io::stderr().lock(), "<3>{record}");
}

/// Qualify the key-holding worker against this listener's Gateway file.
pub(crate) async fn supports_local_plan(plan: &str) -> bool {
    let Some(socket) = std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").filter(|path| !path.is_empty())
    else {
        return false;
    };
    let Ok(store) = std::fs::metadata(super::var("DB_DATABASE", "gateway.sqlite")) else {
        return false;
    };
    let Ok(client) = reqwest::Client::builder()
        .unix_socket(std::path::PathBuf::from(socket))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(1))
        .build()
    else {
        return false;
    };
    let Ok(reply) = client
        .get("http://127.0.0.1/engine/local-plans")
        .send()
        .await
    else {
        return false;
    };
    if !reply.status().is_success() {
        return false;
    }
    let Ok(bytes) = reply.bytes().await else {
        return false;
    };
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    body["store"]["device"].as_u64() == Some(store.dev())
        && body["store"]["inode"].as_u64() == Some(store.ino())
        && body["plans"]
            .as_array()
            .is_some_and(|plans| plans.iter().any(|entry| entry.as_str() == Some(plan)))
}

pub async fn local_plans() -> Result<Json<serde_json::Value>, StatusCode> {
    let store = std::fs::metadata(super::var("DB_DATABASE", "gateway.sqlite"))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let plans = [
        "schedule.first-timer-enable",
        "schedule.container.r1",
        crate::families::core_ops::schedule_install::PLAN,
        crate::families::core_ops::schedule_run::PLAN,
        "metrics.credentials_reset",
        "metrics.enable.r1",
        "metrics.disable.r1",
        "vault.setup.r1",
        "vault.sync.r1",
        "vault.teardown.r1",
        "analytics.update.r1",
        "analytics.enable.r1",
        "ai_router.task_guard.r1",
        "ai_router.model_forwarder.r1",
        crate::families::fleet::rollout::PLAN,
        crate::families::gateway::release::PLAN,
        crate::families::fleet::cli_converge::PLAN,
        crate::families::fleet::conn_server_rollout::PLAN,
        "tool.apt_repository_add.r1",
        "tool.apt_repository_remove.r1",
        "tool.release.r1",
        "tool.install.r1",
        "tool.remove.r1",
        "tool.update.r1",
        "tool.converge.r1",
        "cluster.router_set.r2",
    ]
    .into_iter()
    .chain(crate::families::node_tool::ssh_operations::plans())
    .chain(crate::families::registered_local_plans())
    .chain(
        crate::families::conn_tasks::project::LOCAL_PLANS
            .iter()
            .copied(),
    )
    .chain(
        crate::families::conn_tasks::tasks_pull_request::LOCAL_PLANS
            .iter()
            .copied(),
    )
    .chain(
        crate::families::core_ops::PROCESS_LIFECYCLE_PLANS
            .iter()
            .copied(),
    )
    .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({
        "plans": plans,
        "store": {"device": store.dev(), "inode": store.ino()},
    })))
}
