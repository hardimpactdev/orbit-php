//! One closed request envelope for admission on the key-holding worker.
//! The private worker listener checks the Unix peer UID before this route is reached.
pub(crate) mod conn;
pub(crate) mod project_merge;

use std::{cell::Cell, future::Future, time::Duration};

use laravel::axum::{
    Json,
    extract::rejection::JsonRejection,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};

use crate::activity_http::{self, Answer};
use crate::families::conn_tasks::conn::public::relay::Deadline;
use crate::families::core_ops::vault_public;
use crate::families::core_ops::{
    analytics_disable, analytics_http, analytics_update, metrics_credential_admission,
};
use crate::families::database::{
    public_create, public_destroy, public_server_create, public_sql, public_update, server_close,
    server_create, server_destroy, user_create,
};
use crate::route_publication::{
    contributions::{Contributions, MAX_BYTES},
    dns,
};

pub(crate) const PATH: &str = "/engine/credential-admission";
pub(crate) const DEADLINE_HEADER: &str = "x-orbit-admission-deadline-ms";

pub(crate) struct RelayDeadline;

impl laravel::http::Middleware for RelayDeadline {
    async fn handle(
        &self,
        request: laravel::http::Request,
        next: laravel::http::Next,
    ) -> laravel::Result<laravel::http::Response> {
        if let Some(deadline) = relay_deadline(request.headers()) {
            laravel::context::add_hidden(DEADLINE_HEADER, deadline);
        }
        Ok(next.run(request).await)
    }
}

fn relay_deadline(headers: &HeaderMap) -> Option<i64> {
    headers.get(DEADLINE_HEADER).map(|value| {
        value
            .to_str()
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) request_id: String,
    pub(crate) caller: i64,
    pub(crate) replay: Option<Replay>,
    pub(crate) operation: Operation,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Replay {
    pub(crate) key: String,
    pub(crate) fingerprint: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Operation {
    AnalyticsUpdate {
        version: String,
    },
    AnalyticsDisable {
        instance: i64,
    },
    InstanceMailUpdate {
        instance: i64,
    },
    MetricsCredentialReset {},
    CaddyContributions {
        node: i64,
    },
    NodeWorkWaits {
        nodes: Vec<i64>,
    },
    DnsContributions {},
    WebsocketAppCreate {
        name: String,
    },
    WebsocketAppRotate {
        name: String,
    },
    DatabaseSql {
        slug: String,
        connection: i64,
        input: public_sql::Sql,
    },
    Conn {
        input: conn::Request,
    },
    ConnAliasCreate {
        deadline: Deadline,
        project_id: i64,
        body: Vec<u8>,
    },
    ConnAliasDestroy {
        deadline: Deadline,
        instance_id: i64,
        acknowledge_unsaved: bool,
    },
    ConnEnvironmentRenew {
        deadline: Deadline,
        environment_id: String,
    },
    ConnGatewaySessionsRevoke {
        environment: i64,
        deadline: Deadline,
        deferred: bool,
    },
    ProjectMergeEvidence {
        project: i64,
        number: i64,
        head: String,
    },
    DatabaseUserCreate {
        slug: String,
        connection: i64,
        input: user_create::Input,
    },
    #[serde(rename = "database_server_close")]
    ServerClose {
        slug: String,
        server: i64,
    },
    #[serde(rename = "database_server_destroy")]
    ServerDestroy {
        slug: String,
    },
    DatabaseServerCreate {
        input: server_create::Input,
    },
    DatabaseCreate {
        fields: serde_json::Map<String, Value>,
    },
    DatabaseDestroy {
        slug: String,
    },
    DatabaseUpdate {
        slug: String,
        connection: i64,
        fields: serde_json::Map<String, serde_json::Value>,
    },
    Vault {
        input: vault_public::Admission,
    },
}

impl Operation {
    fn budget(&self) -> Duration {
        match self {
            Self::AnalyticsDisable { .. } => Duration::from_secs(12),
            Self::ProjectMergeEvidence { .. } => Duration::from_secs(120),
            Self::Vault {
                input:
                    vault_public::Admission::Sync {
                        scheduled: true, ..
                    },
            } => Duration::from_secs(10),
            Self::ConnAliasCreate { deadline, .. }
            | Self::ConnAliasDestroy { deadline, .. }
            | Self::ConnEnvironmentRenew { deadline, .. }
            | Self::ConnGatewaySessionsRevoke { deadline, .. } => {
                deadline.remaining().min(Duration::from_secs(15))
            }
            _ => Duration::from_secs(8),
        }
    }

    fn read_only(&self) -> bool {
        matches!(
            self,
            Self::CaddyContributions { .. }
                | Self::DnsContributions {}
                | Self::NodeWorkWaits { .. }
                | Self::Conn { .. }
                | Self::ProjectMergeEvidence { .. }
        )
    }
}

struct Admission {
    deadline: Instant,
    committing: Cell<bool>,
}

tokio::task_local! {
    static ADMISSION: Admission;
}

async fn within_budget<T>(budget: Duration, work: impl Future<Output = T>) -> Option<T> {
    let deadline = Instant::now() + budget;
    ADMISSION
        .scope(
            Admission {
                deadline,
                committing: Cell::new(false),
            },
            async {
                tokio::pin!(work);
                tokio::select! {
                    biased;
                    _ = sleep_until(deadline) => {
                        // SQLx can finish a COMMIT after its future is dropped. Keep waiting once
                        // the writer has chosen to commit, so the caller gets the definitive reply.
                        if ADMISSION.with(|admission| admission.committing.get()) {
                            Some(work.await)
                        } else {
                            None
                        }
                    }
                    result = &mut work => ADMISSION.with(|admission| {
                        (admission.committing.get() || Instant::now() < deadline).then_some(result)
                    }),
                }
            },
        )
        .await
}

/// Authorize the durable write while holding SQLite's writer. All admission rows
/// are staged in this transaction, so dropping it before COMMIT rolls them back.
pub(crate) async fn commit(tx: laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    let expired = ADMISSION
        .try_with(|admission| {
            if Instant::now() >= admission.deadline {
                return true;
            }
            admission.committing.set(true);
            false
        })
        .unwrap_or(false); // The same handlers can also run without the private RPC.
    if expired {
        return Err(laravel::abort_with(503, "operation.admission_unavailable"));
    }
    tx.commit().await
}

enum WorkerError {
    Unreachable,
    Unconfirmed,
}

async fn request_worker(request: &Request) -> Result<reqwest::Response, WorkerError> {
    let socket = std::env::var_os("ORBIT_RUST_ENGINE_SOCKET")
        .filter(|p| !p.is_empty())
        .ok_or(WorkerError::Unreachable)?;
    let budget = request.operation.budget();
    let now = crate::engine::now_ms();
    let deadline = now + budget.as_millis() as i64;
    let deadline = laravel::context::get_hidden::<i64>(DEADLINE_HEADER)
        .map_or(deadline, |relay| relay.min(deadline));
    let timeout = if request.operation.read_only() {
        budget
    } else {
        Duration::from_millis(deadline.saturating_sub(now).max(0) as u64) + Duration::from_secs(30)
    };
    reqwest::Client::builder()
        .unix_socket(std::path::PathBuf::from(socket))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(1))
        .timeout(timeout)
        .build()
        .map_err(|_| WorkerError::Unreachable)?
        .post(format!("http://127.0.0.1{PATH}"))
        .header(DEADLINE_HEADER, deadline)
        .json(request)
        .send()
        .await
        .map_err(|error| {
            if error.is_connect() {
                WorkerError::Unreachable
            } else {
                WorkerError::Unconfirmed
            }
        })
}

#[allow(
    dead_code,
    reason = "Shared worker client for Caddy admission families"
)]
pub(crate) async fn caddy_contributions(
    request_id: &str,
    caller: i64,
    node: i64,
) -> laravel::Result<Contributions> {
    let request = Request {
        request_id: request_id.to_owned(),
        caller,
        replay: None,
        operation: Operation::CaddyContributions { node },
    };
    let bytes = contribution_bytes(&request, contributions_unavailable).await?;
    Contributions::from_provider(node, &bytes).map_err(|_| contributions_unavailable())
}

#[allow(dead_code, reason = "Shared worker client for DNS admission families")]
pub(crate) async fn dns_contributions(
    request_id: &str,
    caller: i64,
) -> laravel::Result<Vec<dns::Hostname>> {
    let request = Request {
        request_id: request_id.to_owned(),
        caller,
        replay: None,
        operation: Operation::DnsContributions {},
    };
    let bytes = contribution_bytes(&request, || {
        laravel::abort_with(503, "private_dns.contributions_unavailable")
    })
    .await?;
    dns::decode_contributions(&bytes)
}

async fn contribution_bytes(
    request: &Request,
    unavailable: impl Fn() -> laravel::Error + Copy,
) -> laravel::Result<Vec<u8>> {
    let mut response = request_worker(request)
        .await
        .ok()
        .filter(|reply| reply.status() == StatusCode::OK)
        .ok_or_else(unavailable)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        if chunk.len() > MAX_BYTES - bytes.len() {
            return Err(unavailable());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn contributions_unavailable() -> laravel::Error {
    laravel::abort_with(503, "caddy.contributions_unavailable")
}

pub(crate) async fn send(request: &Request) -> Option<Answer> {
    let response = match request_worker(request).await {
        Ok(response) => response,
        Err(WorkerError::Unreachable)
            if matches!(
                request.operation,
                Operation::DatabaseSql {
                    input: public_sql::Sql::Write { .. },
                    ..
                }
            ) =>
        {
            return Some(public_sql::write_worker_unavailable());
        }
        Err(_) => {
            eprintln!("Credential admission worker did not answer");
            return None;
        }
    };
    let status = response.status();
    if status == StatusCode::REQUEST_TIMEOUT {
        return None;
    }
    match response.json().await {
        Ok(body) => Some((status, body, None)),
        Err(_) => {
            eprintln!("Credential admission worker returned an invalid envelope (HTTP {status})");
            None
        }
    }
}

pub(crate) async fn admit(
    headers: HeaderMap,
    request: Result<Json<Request>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = request else {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (status, body, _) = invalid();
        return activity_http::respond(status, &request_id, body);
    };
    let valid = uuid::Uuid::parse_str(&request.request_id).is_ok()
        && request.caller > 0
        && request.replay.as_ref().is_none_or(|value| {
            (1..=128).contains(&value.key.len())
                && value
                    .key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
                && value.fingerprint.len() == 64
                && value.fingerprint.bytes().all(|c| c.is_ascii_hexdigit())
        });
    let conn = matches!(&request.operation, Operation::Conn { .. });
    let budget = request.operation.budget();
    let budget = relay_deadline(&headers).map_or(budget, |deadline| {
        budget.min(Duration::from_millis(
            deadline
                .saturating_sub(crate::engine::now_ms())
                .try_into()
                .unwrap_or(0),
        ))
    });
    let work = async {
        match request.operation {
            Operation::AnalyticsUpdate { version } if analytics_http::valid_version(&version) => {
                analytics_update::admit(&version, &request.request_id, request.replay).await
            }
            Operation::AnalyticsUpdate { .. } => Ok(invalid()),
            Operation::AnalyticsDisable { instance } if instance > 0 => {
                analytics_disable::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    instance,
                )
                .await
            }
            Operation::AnalyticsDisable { .. } => Ok(invalid()),
            Operation::InstanceMailUpdate { instance } if instance > 0 => {
                crate::families::instance::mail_update::admit::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    instance,
                )
                .await
            }
            Operation::InstanceMailUpdate { .. } => Ok(invalid()),
            Operation::MetricsCredentialReset {} => {
                metrics_credential_admission::commit(&request.request_id, request.replay).await
            }
            Operation::CaddyContributions { node } => {
                if node <= 0 || request.replay.is_some() {
                    Ok(invalid())
                } else {
                    Contributions::read(node)
                        .await
                        .and_then(|sites| serde_json::to_value(sites).map_err(Into::into))
                        .map(|body| (StatusCode::OK, body, None))
                }
            }
            Operation::NodeWorkWaits { nodes } => {
                if nodes.is_empty()
                    || nodes.iter().any(|&node| node < 1)
                    || request.replay.is_some()
                {
                    Ok(invalid())
                } else {
                    crate::node_work_admission::read_php_waits(&nodes)
                        .await
                        .map(|body| (StatusCode::OK, body, None))
                }
            }
            Operation::DnsContributions {} if request.replay.is_none() => dns::read_contributions()
                .await
                .and_then(|records| serde_json::to_value(records).map_err(Into::into))
                .map(|body| (StatusCode::OK, body, None)),
            Operation::DnsContributions {} => Ok(invalid()),
            Operation::WebsocketAppCreate { name } => Ok(
                crate::families::core_ops::websocket_admission::commit_create(
                    &name,
                    request.caller,
                    request.replay,
                )
                .await,
            ),
            Operation::WebsocketAppRotate { name } => Ok(
                crate::families::core_ops::websocket_admission::commit_rotate(
                    &name,
                    request.caller,
                    request.replay,
                )
                .await,
            ),
            Operation::DatabaseSql {
                slug,
                connection,
                input,
            } => {
                public_sql::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    slug,
                    connection,
                    input,
                )
                .await
            }
            Operation::Conn { input } => conn::apply(request.caller, request.replay, input).await,
            Operation::ConnAliasCreate {
                project_id, body, ..
            } => {
                crate::families::conn_tasks::conn::public::create_alias::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    project_id,
                    body,
                )
                .await
            }
            Operation::ConnAliasDestroy {
                instance_id,
                acknowledge_unsaved,
                ..
            } => {
                crate::families::conn_tasks::conn::public::destroy_alias::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    instance_id,
                    acknowledge_unsaved,
                )
                .await
            }
            Operation::ConnEnvironmentRenew { environment_id, .. } => {
                crate::families::conn_tasks::conn::public::renew::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    &environment_id,
                )
                .await
            }
            Operation::ConnGatewaySessionsRevoke {
                environment,
                deferred,
                ..
            } => {
                if environment <= 0 || request.replay.is_some() {
                    Ok(invalid())
                } else {
                    crate::families::conn_tasks::access_revoke::admit_cleanup(
                        &request.request_id,
                        request.caller,
                        environment,
                        deferred,
                    )
                    .await
                }
            }
            Operation::ProjectMergeEvidence {
                project,
                number,
                head,
            } => project_merge::evidence(request.caller, project, number, head).await,
            Operation::DatabaseUserCreate {
                slug,
                connection,
                input,
            } => {
                user_create::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    connection,
                    slug,
                    input,
                )
                .await
            }
            Operation::ServerClose { slug, server } => {
                server_close::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    server,
                    slug,
                )
                .await
            }
            Operation::DatabaseServerCreate { input } => {
                public_server_create::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    &input,
                )
                .await
            }
            Operation::DatabaseCreate { fields } => {
                public_create::commit(&request.request_id, request.caller, request.replay, fields)
                    .await
            }
            Operation::DatabaseDestroy { slug } => {
                public_destroy::commit(&request.request_id, request.caller, request.replay, &slug)
                    .await
            }
            Operation::DatabaseUpdate {
                slug,
                connection,
                fields,
            } => {
                public_update::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    slug,
                    connection,
                    fields,
                )
                .await
            }
            Operation::Vault { input } => {
                vault_public::commit(&request.request_id, request.caller, request.replay, input)
                    .await
            }
            Operation::ServerDestroy { slug } => {
                server_destroy::commit(&request.request_id, request.caller, request.replay, &slug)
                    .await
            }
        }
        .unwrap_or_else(|err| {
            crate::public_http::report_failure(
                &request.request_id,
                "credential_admission",
                StatusCode::SERVICE_UNAVAILABLE,
                Some("operation.admission_unavailable"),
                Some(&err),
            );
            unavailable(StatusCode::SERVICE_UNAVAILABLE)
        })
    };
    let result = if valid {
        within_budget(budget, work)
            .await
            .unwrap_or_else(|| unavailable(StatusCode::REQUEST_TIMEOUT))
    } else {
        invalid()
    };
    let mut response = activity_http::respond(result.0, &request.request_id, result.1);
    if conn {
        response.headers_mut().insert(
            laravel::axum::http::header::CACHE_CONTROL,
            laravel::axum::http::HeaderValue::from_static("no-store"),
        );
    }
    response
}

fn invalid() -> Answer {
    activity_http::error(
        StatusCode::BAD_REQUEST,
        "operation.admission_invalid",
        "The worker admission request is invalid.",
        json!({}),
    )
}

fn unavailable(status: StatusCode) -> Answer {
    activity_http::error(
        status,
        "operation.admission_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

pub(crate) fn untargeted_replay(
    headers: &HeaderMap,
    body: &[u8],
    secrets: &[&str],
) -> Result<Option<Replay>, Answer> {
    let mut keys = headers.get_all("idempotency-key").iter();
    let Some(key) = keys.next() else {
        return Ok(None);
    };
    let Some(key) = key.to_str().ok().filter(|key| {
        keys.next().is_none()
            && (1..=128).contains(&key.len())
            && key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
    }) else {
        return Err(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"Idempotency-Key":["The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -."]}),
        ));
    };
    use sha2::{Digest, Sha256};
    let body = match crate::public_http::unique_json(body) {
        Some(mut value) => {
            if let Some(fields) = value.as_object_mut() {
                for secret in secrets {
                    fields.remove(*secret);
                }
            }
            crate::php_json::encode(&canonical(value))
        }
        None => format!("invalid-json:{}", hex::encode(Sha256::digest(body))),
    };
    // Laravel fingerprints the route parameter array before the canonical input.
    let fingerprint = hex::encode(Sha256::digest(format!(
        "{{\"target\":[],\"input\":{}}}",
        crate::php_json::encode(&json!(body))
    )));
    Ok(Some(Replay {
        key: key.to_owned(),
        fingerprint,
    }))
}

fn canonical(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, canonical(value)))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        value => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn caddy_rpc_rejects_bad_nodes_and_operation_replay() {
        for (node, replay) in [
            (0, None),
            (
                7,
                Some(Replay {
                    key: "key".into(),
                    fingerprint: "a".repeat(64),
                }),
            ),
        ] {
            let request = Request {
                request_id: uuid::Uuid::new_v4().to_string(),
                caller: 1,
                replay,
                operation: Operation::CaddyContributions { node },
            };
            let encoded = serde_json::to_value(&request).unwrap();
            assert_eq!(
                encoded["operation"],
                json!({"kind":"caddy_contributions","node":node})
            );
            assert_eq!(
                admit(HeaderMap::new(), Ok(Json(request))).await.status(),
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[tokio::test]
    async fn deadline_rolls_back_staged_rows_and_waits_for_an_authorized_commit() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .create();
        app.scope(async || {
            let db = activity_http::gateway_db().unwrap();
            db.query("create table intents(id integer)")
                .statement()
                .await
                .unwrap();

            let mut tx = db.begin().await.unwrap();
            tx.query("insert into intents values (1)")
                .statement()
                .await
                .unwrap();
            let expired = Admission {
                deadline: Instant::now(),
                committing: Cell::new(false),
            };
            assert!(ADMISSION.scope(expired, commit(tx)).await.is_err());
            assert_eq!(
                db.query("select count(*) from intents")
                    .scalar::<i64>()
                    .await
                    .unwrap(),
                Some(0)
            );

            let mut tx = db.begin().await.unwrap();
            tx.query("insert into intents values (1)")
                .statement()
                .await
                .unwrap();
            let result = within_budget(Duration::from_millis(100), async {
                commit(tx).await.unwrap();
                let deadline = ADMISSION.with(|admission| admission.deadline);
                sleep_until(deadline + Duration::from_millis(10)).await;
                "accepted"
            })
            .await;
            assert_eq!(result, Some("accepted"));
            assert_eq!(
                db.query("select count(*) from intents")
                    .scalar::<i64>()
                    .await
                    .unwrap(),
                Some(1)
            );
        })
        .await;
    }

    #[test]
    fn caddy_reply_requires_the_requested_node_and_a_complete_typed_envelope() {
        for reply in [
            br#"{"node_id":8,"sites":[]}"#.as_slice(),
            br#"{"node_id":7,"error":"provider failed"}"#,
            br#"{"node_id":7,"sites":null}"#,
        ] {
            assert!(Contributions::from_provider(7, reply).is_err());
        }
        assert!(Contributions::from_provider(7, br#"{"node_id":7,"sites":[]}"#).is_ok());
    }
}
