mod cancel;
mod cancel_create;
pub(crate) mod create_alias;
pub(crate) mod destroy_alias;
pub(crate) mod development_unit;
mod held_session;
pub(crate) mod launch;
mod pairing;
mod provider;
pub(crate) mod readiness;
pub(crate) mod relay;
pub(crate) mod renew;

use laravel::axum::http::StatusCode;
use serde_json::{Value, json};

use crate::activity_http::{Answer, NodeRow, allows_serving, error, gateway_db};

pub(in crate::families::conn_tasks) fn register(routing: &mut laravel::routing::Routing) {
    routing.api(|route| {
        route.post("/v1/conn/operations/{operation}/cancel", cancel::cancel);
        route.post(
            "/v1/conn/projects/{project}/instances",
            async |parts, body| relay::Command::Create.handle(parts, body).await,
        );
        route.post(
            "/v1/conn/instances/{instance_id}/destroy",
            async |parts, body| relay::Command::Destroy.handle(parts, body).await,
        );
        route.post("/v1/conn/launches", launch::create);
        route.post(
            "/v1/conn/launches/{operation_id}/cancel",
            launch::control::cancel,
        );
        route.post(
            "/v1/conn/launches/{operation_id}/retry",
            launch::control::retry,
        );
        route.post(
            "/v1/conn/environments/{environment}/renew",
            async |parts, body| relay::Command::Renew.handle(parts, body).await,
        );
        route.post(
            "/v1/conn/environments/{environment}/pairings",
            pairing::create,
        );
        route.post(
            "/v1/conn/environments/{environment}/pairings/revoke",
            pairing::revoke,
        );
        route.get(
            "/v1/conn/environments/{environment}/session",
            held_session::show,
        );
    });
}

pub(in crate::families::conn_tasks) async fn enabled() -> laravel::Result<bool> {
    Ok(gateway_db()?
        .query("select value from settings where scope_type = 'gateway' and scope_id = 0 and key = 'extension.conn.enabled' and is_secret = 0")
        .scalar::<String>().await?.as_deref() == Some("1"))
}

async fn active_gateway() -> laravel::Result<Option<i64>> {
    gateway_db()?
        .query("select n.id from nodes n join node_roles r on r.node_id = n.id
            where n.status = 'active' and r.role = 'gateway' and r.status = 'active' order by n.id limit 1")
        .scalar::<i64>().await
}

async fn gateway_authority(caller: i64, gateway: Option<i64>) -> laravel::Result<bool> {
    if let Some(gateway) = gateway {
        return allows_serving(caller, gateway).await;
    }
    let serving_host = gateway_db()?
        .query("select value from settings where scope_type = 'gateway' and scope_id = 0 and key = 'gateway.serving_node_id' and is_secret = 0")
        .scalar::<String>().await?;
    Ok(serving_host.as_deref() == Some(caller.to_string().as_str()))
}

async fn collection_access(caller: i64, gateway: Option<i64>) -> laravel::Result<bool> {
    if gateway_authority(caller, gateway).await? {
        return Ok(true);
    }
    Ok(gateway_db()?
        .query("select 1 from node_access where consumer_node_id = ? limit 1")
        .bind(caller)
        .scalar::<i64>()
        .await?
        .is_some())
}

fn denied(caller: &NodeRow, serving: Option<&NodeRow>) -> Answer {
    error(
        StatusCode::FORBIDDEN,
        "node_access.required",
        "Node access is required.",
        json!({"consumer_node": {"id": caller.id, "name": caller.name},
            "serving_node": serving.map(|node| json!({"id": node.id, "name": node.name}))}),
    )
}

fn missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

async fn worker_php_json(command: &str, args: &[String]) -> laravel::Result<Value> {
    let provider = std::env::var("ORBIT_RUST_CADDY_PROVIDER")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| laravel::abort_with(503, "conn.gateway_unavailable"))?;
    let php = std::env::var("ORBIT_RUST_CADDY_PHP")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "php".to_owned());
    let mut cmd = tokio::process::Command::new(php);
    cmd.kill_on_drop(true).arg(&provider).arg(command);
    for arg in args {
        cmd.arg(arg);
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| laravel::abort_with(503, "conn.gateway_unavailable"))?
        .map_err(|_| laravel::abort_with(503, "conn.gateway_unavailable"))?;
    if !output.status.success() {
        return Err(laravel::abort_with(503, "conn.gateway_unavailable"));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|_| laravel::abort_with(503, "conn.gateway_unavailable"))
}
