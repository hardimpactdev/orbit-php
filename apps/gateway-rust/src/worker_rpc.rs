//! Closed, private worker calls for the managed public listener.
use std::{path::PathBuf, time::Duration};

use laravel::axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine;

pub(crate) fn public_listener() -> bool {
    std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
        && std::env::args_os()
            .nth(1)
            .is_some_and(|command| command == "serve")
}

pub(crate) fn client(timeout: Duration) -> laravel::Result<reqwest::Client> {
    let path = std::env::var_os("ORBIT_RUST_ENGINE_SOCKET")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| engine::fail("private worker unavailable"))?;
    reqwest::Client::builder()
        .unix_socket(PathBuf::from(path))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(engine::fail)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum BusRequest {
    NodeReport {
        node: i64,
    },
    AnalyticsPublicationProbe {
        node: i64,
        dns: bool,
    },
    DatabaseWriteDrain {
        operation: i64,
    },
    Start {
        operation: i64,
    },
    LaunchControl {
        operation: i64,
    },
    Cancel {
        operation: i64,
        native: bool,
        promotion: bool,
    },
}

impl BusRequest {
    pub(crate) async fn execute(self) -> laravel::Result<Value> {
        if public_listener() {
            return client(Duration::from_secs(5))?
                .post("http://127.0.0.1/engine/bus")
                .json(&self)
                .send()
                .await
                .map_err(engine::fail)?
                .error_for_status()
                .map_err(engine::fail)?
                .json()
                .await
                .map_err(engine::fail);
        }
        self.on_worker().await
    }

    async fn on_worker(self) -> laravel::Result<Value> {
        use orbit_nats::subjects::{ENGINE_DEADLINE, ENGINE_START};
        use serde_json::json;
        let (subject, id, body) = match self {
            Self::NodeReport { node } if node > 0 => return engine::read_node_report(node).await,
            Self::DatabaseWriteDrain { operation } if operation > 0 => {
                return crate::families::database::check_held_write(operation).await;
            }
            Self::AnalyticsPublicationProbe { node, dns } if node > 0 => {
                let path = if dns {
                    "/etc/dnsmasq.d/orbit-records.conf"
                } else {
                    crate::route_engine::CADDYFILE
                };
                let receipt =
                    Box::pin(engine::request_file(i64::MAX, node, json!({"path":path}))).await?;
                return Ok(json!(
                    receipt.is_some_and(|line| line["status"] == "output")
                ));
            }

            Self::Start { operation } if operation > 0 => (
                ENGINE_START,
                format!("start-{operation}"),
                json!({"operation": operation}),
            ),
            Self::LaunchControl { operation } if operation > 0 => (
                ENGINE_START,
                format!("conn-launch-control-{operation}-{}", uuid::Uuid::new_v4()),
                json!({"operation": operation}),
            ),
            Self::Cancel {
                operation,
                native,
                promotion,
            } if operation > 0 && !(native && promotion) => (
                if native || promotion {
                    ENGINE_START
                } else {
                    ENGINE_DEADLINE
                },
                format!("conn-cancel-{}-{operation}", uuid::Uuid::new_v4()),
                json!({"operation": operation, "conn_native_cancel": native, "conn_cancel_promote_routes": promotion}),
            ),
            _ => return Err(engine::fail("invalid engine bus request")),
        };
        engine::publish(
            subject.into(),
            engine::headers(&[("Nats-Msg-Id", id)]),
            body.to_string().into_bytes(),
        )
        .await?;
        Ok(Value::Null)
    }
}

pub(crate) async fn bus(Json(request): Json<BusRequest>) -> Result<Json<Value>, StatusCode> {
    request
        .on_worker()
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
