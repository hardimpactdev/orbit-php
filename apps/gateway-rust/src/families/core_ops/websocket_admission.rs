//! WebSocket registry admission through public HTTP and the credential worker.

mod rotation;
use std::net::SocketAddr;

use laravel::axum::body::Bytes;
use laravel::axum::extract::{ConnectInfo, FromRequest, Path, Request as HttpRequest};
use laravel::axum::http::{HeaderMap, Method, StatusCode};
use laravel::axum::response::{IntoResponse, Response};
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::activity_http::{
    Answer, active_peer, error, gateway_access, gateway_db, request_id, respond,
};
use crate::credential_admission::{self, Operation, Replay};
use crate::public_http::{CommandAudit, PublicInput};
use crate::{firewall, firewall_notices};

#[derive(Clone, Copy)]
enum Change<'a> {
    Sync,
    Destroy(&'a str),
    Create(&'a str),
    Rotate(&'a str),
}

impl<'a> Change<'a> {
    fn kind(self) -> &'static str {
        match self {
            Self::Sync => "websocket.sync",
            Self::Destroy(_) => "websocket.app_destroy",
            Self::Create(..) => "websocket.app_create",
            Self::Rotate(..) => "websocket.app_rotate",
        }
    }

    fn registry_kind(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Destroy(_) => "destroy",
            Self::Create(..) => "create",
            Self::Rotate(..) => "rotate",
        }
    }

    fn name(self) -> Option<&'a str> {
        match self {
            Self::Sync => None,
            Self::Destroy(name) | Self::Create(name) | Self::Rotate(name) => Some(name),
        }
    }

    fn target_type(self) -> &'static str {
        match self {
            Self::Sync => "websocket_sync",
            Self::Destroy(_) | Self::Create(..) | Self::Rotate(..) => "websocket_revision",
        }
    }

    fn matches(self, receipt: &RegistryReceipt) -> bool {
        receipt.kind == self.registry_kind() && receipt.app_name.as_deref() == self.name()
    }
}

struct Request {
    actor_node_id: i64,
    registry_key: String,
}

pub(crate) async fn commit_create(name: &str, caller: i64, replay: Option<Replay>) -> Answer {
    commit_credentials(Change::Create(name), caller, replay).await
}

pub(crate) async fn commit_rotate(name: &str, caller: i64, replay: Option<Replay>) -> Answer {
    commit_credentials(Change::Rotate(name), caller, replay).await
}

async fn commit_credentials(change: Change<'_>, caller: i64, replay: Option<Replay>) -> Answer {
    let request = Request {
        actor_node_id: caller,
        registry_key: replay.as_ref().map_or_else(
            || uuid::Uuid::new_v4().to_string(),
            |replay| replay.key.clone(),
        ),
    };
    admission_answer(
        admit(
            change,
            &request,
            replay.as_ref().map(|replay| replay.fingerprint.as_str()),
        )
        .await,
    )
}

#[derive(laravel::db::FromRow)]
struct RegistryVersion {
    epoch: String,
    revision: i64,
}

#[derive(laravel::db::FromRow)]
struct RegistryReceipt {
    id: String,
    kind: String,
    app_name: Option<String>,
    epoch: String,
    revision: i64,
    credential_generation: Option<i64>,
    result: String,
}

impl RegistryReceipt {
    fn input(&self, actor_node_id: i64, app: Value) -> Value {
        json!({
            "registry_operation_id": self.id, "epoch": self.epoch, "revision": self.revision,
            "app": app, "caller_node_id": actor_node_id,
        })
    }

    fn app_result(&self, name: &str, change: Change<'_>) -> laravel::Result<Value> {
        let result: Value = serde_json::from_str(&self.result).map_err(|_| inconsistent())?;
        let rotating = matches!(change, Change::Rotate(..));
        let fields = if rotating { 6 } else { 5 };
        let valid = result.as_object().is_some_and(|app| {
            app.len() == fields
                && app
                    .get("id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0)
                && app.get("name").and_then(Value::as_str) == Some(name)
                && ["app_id", "key"].into_iter().all(|field| {
                    app.get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|v| !v.is_empty())
                })
                && app
                    .get("instance_ids")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| {
                        if matches!(change, Change::Destroy(_)) {
                            ids.is_empty()
                        } else {
                            ids.iter().all(|id| id.as_i64().is_some_and(|id| id > 0))
                        }
                    })
                && (!rotating || valid_rollout(&result))
        });
        let valid_generation = if rotating {
            self.credential_generation
                .is_some_and(|generation| generation >= 2)
        } else {
            self.credential_generation.is_none()
        };
        if !valid
            || !valid_generation
            || self.revision < 1
            || uuid::Uuid::parse_str(&self.id).is_err()
            || uuid::Uuid::parse_str(&self.epoch).is_err()
        {
            return Err(inconsistent());
        }
        Ok(result)
    }
}

fn valid_rollout(result: &Value) -> bool {
    result["instance_rollout"]
        .as_object()
        .is_some_and(|rollout| rollout.len() == 4)
        && result["instance_rollout"]["state"] == "configuration_stored"
        && result["instance_rollout"]["instance_ids"] == result["instance_ids"]
        && result["instance_rollout"]["requires_env_sync"] == true
        && result["instance_rollout"]["requires_reload"] == true
}

#[derive(laravel::db::FromRow)]
struct App {
    id: i64,
    name: String,
    app_id: String,
    key: String,
}

enum RegistryIntent {
    Recorded(RegistryReceipt),
    Issued(RegistryReceipt),
    Observe(RegistryVersion),
    Remove(App),
}

type Refusal = (StatusCode, &'static str);
const NOT_FOUND: Refusal = (StatusCode::NOT_FOUND, "http.404");
const RESERVED: Refusal = (StatusCode::CONFLICT, "websocket.app_reserved");
const IN_USE: Refusal = (StatusCode::CONFLICT, "websocket.app_in_use");
const REGISTRY_KEY_CONFLICT: Refusal = (StatusCode::CONFLICT, "websocket.idempotency_conflict");
const NAME_INVALID: Refusal = (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed");
const APP_LIMIT: Refusal = (StatusCode::CONFLICT, "websocket.app_limit");

#[derive(Clone, Copy)]
enum PublicChange {
    Sync,
    Destroy,
    Create,
    Rotate,
}

impl PublicChange {
    fn command(self) -> (&'static str, Method) {
        match self {
            Self::Sync => ("websocket:sync", Method::POST),
            Self::Destroy => ("websocket:app:destroy", Method::DELETE),
            Self::Create => ("websocket:app:create", Method::POST),
            Self::Rotate => ("websocket:app:rotate", Method::POST),
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Sync => Change::Sync.kind(),
            Self::Destroy => Change::Destroy("").kind(),
            Self::Create => Change::Create("").kind(),
            Self::Rotate => Change::Rotate("").kind(),
        }
    }
}

pub(crate) async fn public_create(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: HttpRequest,
) -> Response {
    public_http(PublicChange::Create, None, peer, request).await
}

pub(crate) async fn public_sync(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: HttpRequest,
) -> Response {
    public_http(PublicChange::Sync, None, peer, request).await
}

pub(crate) async fn public_destroy(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    request: HttpRequest,
) -> Response {
    public_http(PublicChange::Destroy, Some(name), peer, request).await
}

pub(crate) async fn public_rotate(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    request: HttpRequest,
) -> Response {
    public_http(PublicChange::Rotate, Some(name), peer, request).await
}

async fn public_http(
    action: PublicChange,
    name: Option<String>,
    peer: SocketAddr,
    request: HttpRequest,
) -> Response {
    laravel::task::spawn(async move {
        let request_id = request_id(request.headers());
        let uri = request.uri().clone();
        let headers = request.headers().clone();
        let (command, method) = action.command();
        let mut audit =
            match CommandAudit::start_for(command, &request_id, peer, &method, &uri, &json!({}))
                .await
            {
                Ok(audit) => audit,
                Err(error) => {
                    let (status, body, _) =
                        public_error(StatusCode::INTERNAL_SERVER_ERROR, "gateway.unhandled");
                    crate::public_http::report_failure(
                        &request_id,
                        command,
                        status,
                        Some("gateway.unhandled"),
                        Some(&error),
                    );
                    return respond(status, &request_id, body);
                }
            };
        let body = match Bytes::from_request(request, &()).await {
            Ok(body) => body,
            Err(error) => return audit.refuse_extraction(&request_id, error).await,
        };
        let input = match PublicInput::from_http(&headers, &uri, body) {
            Ok(input) => input,
            Err(answer) => return audit.refuse_input(&request_id, answer).await,
        };
        audit.record_input(&input.fields);
        let (status, body, _) = match public_admit(
            action,
            name.as_deref(),
            peer,
            &headers,
            &input.bytes,
            &request_id,
        )
        .await
        {
            Ok(answer) => answer,
            Err(error) => {
                let status = StatusCode::INTERNAL_SERVER_ERROR;
                crate::public_http::report_failure(
                    &request_id,
                    command,
                    status,
                    Some("gateway.unhandled"),
                    Some(&error),
                );
                public_error(status, "gateway.unhandled")
            }
        };
        if let Err(error) = audit.finish(None, status.as_u16(), &body).await {
            tracing::error!(%error, "Activity completion failed");
        }
        let mut body = body;
        if status.is_success() {
            body["meta"] = json!({"request_id": request_id});
        }
        respond(status, &request_id, body)
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn public_admit(
    action: PublicChange,
    name: Option<&str>,
    peer: SocketAddr,
    headers: &HeaderMap,
    content: &[u8],
    request_id: &str,
) -> laravel::Result<Answer> {
    let actor = match active_peer(peer).await? {
        Ok(actor) => actor,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = gateway_access(&actor).await? {
        return Ok(answer);
    }
    let (registry_key, fingerprint) = match crate::public_http::idempotency_key(headers) {
        Ok(Some(key)) => {
            let target = name.map_or_else(|| json!([]), |name| json!({"websocket_app": name}));
            (
                key.to_owned(),
                Some(crate::public_http::operation_fingerprint(
                    Some((actor.id, action.command().0)),
                    &crate::php_json::encode(&target),
                    content,
                )),
            )
        }
        Ok(None) => (uuid::Uuid::new_v4().to_string(), None),
        Err(answer) => return Ok(answer),
    };
    let rotation = match action {
        PublicChange::Rotate => {
            let Some(name) = name.filter(|name| valid_slug(name)) else {
                return Ok(public_error(NOT_FOUND.0, NOT_FOUND.1));
            };
            Some(Operation::WebsocketAppRotate { name: name.into() })
        }
        _ => None,
    };
    if (matches!(action, PublicChange::Create) || rotation.is_some())
        && let Some(fingerprint) = fingerprint.as_deref()
    {
        let mut tx = gateway_db()?.begin().await?;
        match crate::public_http::operation_replay(
            &mut tx,
            action.kind(),
            &registry_key,
            fingerprint,
        )
        .await?
        {
            Ok(Some(id)) => {
                return Ok((
                    StatusCode::ACCEPTED,
                    json!({"data": firewall::operation_data(&mut tx, id, true).await?}),
                    None,
                ));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    let credentials = if matches!(action, PublicChange::Create) {
        match validated_create(content) {
            Ok(name) => Some(Operation::WebsocketAppCreate { name }),
            Err(answer) => return Ok(answer),
        }
    } else {
        rotation
    };
    if matches!(action, PublicChange::Create) && !runtime_serves().await? {
        return Ok(runtime_unavailable());
    }
    if let Some(operation) = credentials {
        let request = credential_admission::Request {
            request_id: request_id.to_owned(),
            caller: actor.id,
            replay: fingerprint.map(|fingerprint| Replay {
                key: registry_key,
                fingerprint,
            }),
            operation,
        };
        return Ok(credential_admission::send(&request)
            .await
            .unwrap_or_else(|| {
                public_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "websocket.gateway_unavailable",
                )
            }));
    }
    let change = name.map_or(Change::Sync, Change::Destroy);
    let request = Request {
        actor_node_id: actor.id,
        registry_key,
    };
    Ok(admission_answer(
        admit(change, &request, fingerprint.as_deref()).await,
    ))
}

/// Seconds within which a required Reverb runtime must have reported to count as serving the registry. The apply status
/// (ReadWebSocketApplyStatusAction) uses the same window for a fresh report.
const RUNTIME_FRESH_SECONDS: i64 = 15;

/// Whether a Reverb process serves the registry: the websocket role exists and at least one required runtime reported
/// within `RUNTIME_FRESH_SECONDS`. A runtime that has not reported in that window counts as none.
async fn runtime_serves() -> laravel::Result<bool> {
    let serving = gateway_db()?
        .query(RUNTIME_SERVES)
        .bind(runtime_window())
        .scalar::<i64>()
        .await?;
    Ok(serving == Some(1))
}

/// `runtime_serves` inside an admission transaction, where a destroy's guards run first.
async fn runtime_serves_in(tx: &mut AnyTransaction<'_>) -> laravel::Result<bool> {
    let serving = tx
        .query(RUNTIME_SERVES)
        .bind(runtime_window())
        .scalar::<i64>()
        .await?;
    Ok(serving == Some(1))
}

const RUNTIME_SERVES: &str = "select exists (select 1 from node_roles where role = 'websocket')
    and exists (select 1 from websocket_runtimes where required = 1 and reported_at >= datetime('now', ?))";

fn runtime_window() -> String {
    format!("-{RUNTIME_FRESH_SECONDS} seconds")
}

fn runtime_unavailable() -> Answer {
    error(
        StatusCode::CONFLICT,
        "websocket.runtime_unavailable",
        "No Reverb process serves the registry. Nothing was stored; repeat when Reverb runs.",
        json!({"reason": "no_runtime"}),
    )
}

fn validated_create(content: &[u8]) -> Result<String, Answer> {
    let validation = |details| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            details,
        )
    };
    let fields = crate::public_http::strict_body(content, &["name"], false)?;
    let name = match fields.get("name") {
        None | Some(Value::Null) => {
            return Err(validation(json!({"name": ["The name field is required."]})));
        }
        Some(Value::String(name)) if name.trim().is_empty() => {
            return Err(validation(json!({"name": ["The name field is required."]})));
        }
        Some(Value::String(name)) => name,
        Some(_) => {
            return Err(validation(
                json!({"name": ["The name field must be a string."]}),
            ));
        }
    };
    let mut messages = Vec::new();
    if name.chars().count() > 63 {
        messages.push("The name field must not be greater than 63 characters.");
    }
    if !valid_slug(name) {
        messages.push("The name field format is invalid.");
    }
    if name == "gateway" {
        messages.push("The selected name is invalid.");
    }
    if messages.is_empty() {
        Ok(name.clone())
    } else {
        Err(validation(json!({"name": messages})))
    }
}

fn valid_slug(name: &str) -> bool {
    name.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    })
}

fn admission_answer(result: laravel::Result<Result<Value, Answer>>) -> Answer {
    match result {
        Ok(Ok(data)) => (StatusCode::ACCEPTED, json!({"data": data}), None),
        Ok(Err(answer)) => answer,
        Err(error) if error.to_string().contains("operation.version_deprecated") => {
            public_error(StatusCode::CONFLICT, "operation.version_deprecated")
        }
        Err(_) => {
            tracing::error!("WebSocket admission transaction failed");
            public_error(StatusCode::INTERNAL_SERVER_ERROR, "gateway.unhandled")
        }
    }
}

fn public_error(status: StatusCode, code: &'static str) -> Answer {
    let message = match code {
        "validation.failed" => {
            return error(
                status,
                code,
                "The request data is invalid.",
                json!({"name": ["The app name is reserved or taken."]}),
            );
        }
        "websocket.gateway_unavailable" => {
            "The Gateway could not reach the handler for this family."
        }
        "websocket.app_limit" => "The registry supports at most 10000 apps.",
        "http.404" => "Resource not found.",
        "websocket.app_reserved" => "The gateway app is reserved.",
        "websocket.app_in_use" => "Remove the app from each Instance first.",
        "websocket.gateway_missing" => "A registry change requires an active Gateway Node.",
        "websocket.idempotency_conflict" => "This operation key belongs to another change.",
        "operation.version_deprecated" => {
            "This Gateway cannot admit the selected Operation version."
        }
        "operation.idempotency_conflict" => {
            "This operation kind already has the Idempotency-Key with another target or input."
        }
        _ => "The gateway could not complete the request.",
    };
    error(status, code, message, json!({}))
}

pub(crate) fn trace_attachment_queries() {
    laravel::db::listen(|query| {
        if query.connection == "gateway"
            && query.read
            && query.sql.contains("from websocket_app_targets")
        {
            eprintln!("websocket-attachment-select");
        }
    });
}

/// Scoped fixture instrumentation. Record categories without SQL or bindings.
pub(crate) fn trace_rotate_queries() {
    laravel::db::listen(|query| {
        if query.connection != "gateway" {
            return;
        }
        let sql = query.sql.trim_start();
        let category = if sql.starts_with("select") {
            if sql.contains("from websocket_app_targets") {
                "target"
            } else if sql.contains("from websocket_apps") {
                "app"
            } else if sql.contains("from websocket_registry_operations") {
                "registry-receipt-read"
            } else if sql.contains("idempotency") {
                "generic-replay-read"
            } else if sql.contains("from operations o") {
                "operation-serialization"
            } else if sql.contains("from nodes n") {
                "gateway-read"
            } else {
                return;
            }
        } else if sql.starts_with("pragma foreign_keys") {
            "foreign-key-readiness"
        } else if sql.starts_with("update websocket_apps") {
            "replacement-write"
        } else if sql.starts_with("update websocket_registry set revision = revision + 1") {
            "revision-write-returning"
        } else if sql.starts_with("update websocket_registry set revision = revision where") {
            "registry-writer"
        } else if sql.starts_with("insert into websocket_registry_operations") {
            "registry-receipt-write"
        } else if sql.starts_with("insert into operations") {
            "operation-write"
        } else if sql.starts_with("insert into rust_firewall_notices") {
            "notice-write"
        } else {
            return;
        };
        eprintln!("websocket-rotate-sql {category}");
    });
}

async fn admit(
    change: Change<'_>,
    request: &Request,
    fingerprint: Option<&str>,
) -> laravel::Result<Result<Value, Answer>> {
    let mut tx = gateway_db()?.begin().await?;
    // Take the stock writer before any authoritative receipt, app, or attachment read.
    tx.query("update websocket_registry set revision = revision where id = 1")
        .statement()
        .await?;
    if matches!(change, Change::Create(_) | Change::Rotate(_))
        && tx.query("pragma foreign_keys").scalar::<i64>().await? != Some(1)
    {
        tx.rollback().await?;
        return Ok(Err(public_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "websocket.gateway_unavailable",
        )));
    }
    match record(&mut tx, change, request, fingerprint).await? {
        Ok((data, false)) => {
            crate::credential_admission::commit(tx).await?;
            Ok(Ok(data))
        }
        Ok((data, true)) => {
            tx.rollback().await?;
            Ok(Ok(data))
        }
        Err(refusal) => {
            tx.rollback().await?;
            Ok(Err(refusal))
        }
    }
}

async fn intent(
    tx: &mut AnyTransaction<'_>,
    change: Change<'_>,
    request: &Request,
) -> laravel::Result<Result<RegistryIntent, Answer>> {
    let previous = tx
        .query(
            "select id, kind, app_name, epoch, revision, credential_generation, result from websocket_registry_operations
                            where actor_node_id = ? and idempotency_key = ?",
        )
        .bind(request.actor_node_id)
        .bind(request.registry_key.as_str())
        .select_one_as::<RegistryReceipt>()
        .await?;
    if let Some(previous) = previous {
        return Ok(if change.matches(&previous) {
            Ok(RegistryIntent::Recorded(previous))
        } else {
            Err(public_error(
                REGISTRY_KEY_CONFLICT.0,
                REGISTRY_KEY_CONFLICT.1,
            ))
        });
    }

    match change {
        Change::Sync => {
            let version = tx
                .query("select epoch, revision from websocket_registry where id = 1")
                .select_one_as::<RegistryVersion>()
                .await?;
            Ok(version
                .map(RegistryIntent::Observe)
                .ok_or_else(|| public_error(NOT_FOUND.0, NOT_FOUND.1)))
        }
        Change::Destroy(name) | Change::Rotate(name) => {
            let app = tx
                .query("select id, name, app_id, key from websocket_apps where name = ?")
                .bind(name)
                .select_one_as::<App>()
                .await?;
            let Some(app) = app else {
                return Ok(Err(public_error(NOT_FOUND.0, NOT_FOUND.1)));
            };
            if app.name == "gateway" {
                return Ok(Err(public_error(RESERVED.0, RESERVED.1)));
            }
            if matches!(change, Change::Rotate(_)) {
                let secret = random_alphanumeric(40)?;
                let instance_ids = match rotation::update_targets(tx, &app, &secret).await? {
                    Ok(ids) => ids,
                    Err(answer) => return Ok(Err(answer)),
                };
                let ciphertext = laravel::crypt::encrypt_string(&secret)?;
                let generation = tx.query("update websocket_apps set secret = ?, credential_generation = credential_generation + 1,
                                            updated_at = datetime('now') where id = ? returning credential_generation")
                    .bind(ciphertext).bind(app.id).scalar::<i64>().await?.ok_or_else(inconsistent)?;
                let version = advance_registry(tx).await?;
                let result = json!({
                    "id": app.id, "name": app.name, "app_id": app.app_id, "key": app.key,
                    "instance_ids": instance_ids,
                    "instance_rollout": {
                        "state": "configuration_stored", "instance_ids": instance_ids,
                        "requires_env_sync": true, "requires_reload": true,
                    },
                });
                let receipt =
                    store_registry(tx, change, request, version, result, Some(generation)).await?;
                return Ok(Ok(RegistryIntent::Issued(receipt)));
            }
            if tx
                .query("select 1 from websocket_app_targets where websocket_app_id = ? limit 1")
                .bind(app.id)
                .scalar::<i64>()
                .await?
                .is_some()
            {
                return Ok(Err(public_error(IN_USE.0, IN_USE.1)));
            }
            Ok(Ok(RegistryIntent::Remove(app)))
        }
        Change::Create(name) => {
            if name == "gateway"
                || name.len() > 63
                || !name.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                })
            {
                return Ok(Err(public_error(NAME_INVALID.0, NAME_INVALID.1)));
            }
            if tx
                .query("select 1 from websocket_apps where name = ? limit 1")
                .bind(name)
                .scalar::<i64>()
                .await?
                .is_some()
            {
                return Ok(Err(public_error(NAME_INVALID.0, NAME_INVALID.1)));
            }
            if tx
                .query("select count(*) from websocket_apps")
                .scalar::<i64>()
                .await?
                .is_some_and(|count| count >= 10_000)
            {
                return Ok(Err(public_error(APP_LIMIT.0, APP_LIMIT.1)));
            }
            let app_id = random_alphanumeric(20)?;
            let key = random_alphanumeric(20)?;
            let ciphertext = seal_credential()?;
            // The default bind is redacted by laravel-rust, including in QueryInfo and errors.
            let id = tx
                .query(
                    "insert into websocket_apps (name, app_id, key, secret, created_at, updated_at)
                               values (?, ?, ?, ?, datetime('now'), datetime('now')) returning id",
                )
                .bind(name)
                .bind(app_id.as_str())
                .bind(key.as_str())
                .bind(ciphertext.as_str())
                .insert_returning_id()
                .await?
                .ok_or_else(inconsistent)?;
            let version = advance_registry(tx).await?;
            let result =
                json!({"id": id, "name": name, "app_id": app_id, "key": key, "instance_ids": []});
            let receipt = store_registry(tx, change, request, version, result, None).await?;
            Ok(Ok(RegistryIntent::Issued(receipt)))
        }
    }
}

async fn record(
    tx: &mut AnyTransaction<'_>,
    change: Change<'_>,
    request: &Request,
    fingerprint: Option<&str>,
) -> laravel::Result<Result<(Value, bool), Answer>> {
    let kind = change.kind();
    let key = request.registry_key.as_str();
    if let Some(fingerprint) = fingerprint {
        match crate::public_http::operation_replay(tx, kind, key, fingerprint).await? {
            Ok(Some(id)) => return Ok(Ok((firewall::operation_data(tx, id, true).await?, true))),
            Ok(None) => {}
            Err(answer) => return Ok(Err(answer)),
        }
    }

    let pending = match intent(tx, change, request).await? {
        Ok(pending) => pending,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if needs_runtime(change, &pending) && !runtime_serves_in(tx).await? {
        // Rolling back undoes everything the intent wrote, a rotation's Instance environments included.
        return Ok(Err(runtime_unavailable()));
    }
    let gateway = tx.query("select n.id from nodes n where n.status = 'active' and exists
                            (select 1 from node_roles r where r.node_id = n.id and r.role = 'gateway' and r.status = 'active')
                            order by n.id limit 1")
        .scalar::<i64>().await?;
    let Some(gateway) = gateway else {
        return Ok(Err(public_error(
            StatusCode::CONFLICT,
            "websocket.gateway_missing",
        )));
    };

    let receipt = write_registry(tx, change, request, pending).await?;
    let app = match change {
        Change::Sync => json!([]),
        Change::Destroy(name) | Change::Create(name) | Change::Rotate(name) => {
            receipt.app_result(name, change)?
        }
    };
    let input = receipt.input(request.actor_node_id, app);
    // Stock leaves operations.request_id unset. The public envelope and Activity retain it.
    let id = tx.query("insert into operations
                       (operation_version, kind, target_type, target_id, node_id, input, state, child_versions,
                        status, sequence, attempts, triggered_by, idempotency_key, idempotency_fingerprint, created_at, updated_at)
                       values (1, ?, ?, ?, ?, ?, ?, '[]',
                               'queued', 1, 0, 'operator', ?, ?, datetime('now'), datetime('now')) returning id")
        .bind(kind).bind(change.target_type()).bind(receipt.revision).bind(gateway)
        .bind(input.to_string()).bind(admitted_state().to_string())
        .bind(fingerprint.map(|_| key)).bind(fingerprint).insert_returning_id().await?
        .ok_or_else(inconsistent)?;
    let data = firewall::operation_data(tx, id, false).await?;
    if let Some(name) = change.name() {
        validate_app(&data, id, request, change, name, &receipt)?;
    }
    firewall_notices::operation(tx, id, true, true).await?;
    Ok(Ok((data, false)))
}

/// Whether this admission needs a Reverb process to end its Operation: a destroy that removes an app, a rotation that
/// issued a new credential, or a sync that observes the current revision (only Reverb's reports end it). Guards (404, the reserved app, an attached app, an Instance that cannot take the
/// environment write) and replayed receipts answer before this check, so they never meet the refusal. Creates check before
/// the credential worker.
fn needs_runtime(change: Change<'_>, pending: &RegistryIntent) -> bool {
    matches!(
        (change, pending),
        (Change::Destroy(_), RegistryIntent::Remove(_))
            | (Change::Rotate(_), RegistryIntent::Issued(_))
            | (Change::Sync, RegistryIntent::Observe(_))
    )
}

/// The state a new Operation starts with: every registry change records that the Rust Gateway admitted it
/// (`engine.owner`). No engine loop claims it, because none runs without `swamp_run_id`; the Reverb reports close it.
fn admitted_state() -> Value {
    json!({"engine": {"owner": "rust"}})
}

async fn write_registry(
    tx: &mut AnyTransaction<'_>,
    change: Change<'_>,
    request: &Request,
    pending: RegistryIntent,
) -> laravel::Result<RegistryReceipt> {
    let (version, result) = match pending {
        RegistryIntent::Recorded(receipt) | RegistryIntent::Issued(receipt) => return Ok(receipt),
        RegistryIntent::Observe(version) => (version, json!([])),
        RegistryIntent::Remove(app) => {
            let deleted = tx
                .query("delete from websocket_apps where id = ?")
                .bind(app.id)
                .statement()
                .await?;
            if deleted.rows_affected() != 1 {
                return Err(inconsistent());
            }
            let version = advance_registry(tx).await?;
            (
                version,
                json!({"id": app.id, "name": app.name, "app_id": app.app_id, "key": app.key, "instance_ids": []}),
            )
        }
    };
    store_registry(tx, change, request, version, result, None).await
}

async fn advance_registry(tx: &mut AnyTransaction<'_>) -> laravel::Result<RegistryVersion> {
    tx.query("update websocket_registry set revision = revision + 1 where id = 1 returning epoch, revision")
        .select_one_as::<RegistryVersion>().await?.ok_or_else(inconsistent)
}

async fn store_registry(
    tx: &mut AnyTransaction<'_>,
    change: Change<'_>,
    request: &Request,
    version: RegistryVersion,
    result: Value,
    generation: Option<i64>,
) -> laravel::Result<RegistryReceipt> {
    let receipt = tx.query("insert into websocket_registry_operations
              (id, actor_node_id, idempotency_key, kind, app_name, epoch, revision, credential_generation, result, created_at, updated_at)
              values (?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now'), datetime('now'))
              returning id, kind, app_name, epoch, revision, credential_generation, result")
        .bind(uuid::Uuid::new_v4().to_string()).bind(request.actor_node_id).bind(request.registry_key.as_str())
        .bind(change.registry_kind()).bind(change.name()).bind(version.epoch.as_str())
        .bind(version.revision).bind(generation).bind(result.to_string())
        .select_one_as::<RegistryReceipt>().await?.ok_or_else(inconsistent)?;
    if receipt.credential_generation != generation {
        return Err(inconsistent());
    }
    Ok(receipt)
}

fn inconsistent() -> laravel::Error {
    laravel::abort_with(500, "inconsistent WebSocket admission receipt")
}

fn validate_app(
    data: &Value,
    id: i64,
    request: &Request,
    change: Change<'_>,
    name: &str,
    receipt: &RegistryReceipt,
) -> laravel::Result<()> {
    let result = receipt.app_result(name, change)?;
    if !change.matches(receipt)
        || id < 1
        || data["id"] != id
        || data["kind"] != change.kind()
        || data["target_type"] != change.target_type()
        || data["target_id"] != receipt.revision
        || data["input"] != receipt.input(request.actor_node_id, result)
    {
        return Err(inconsistent());
    }
    Ok(())
}

fn random_alphanumeric(length: usize) -> laravel::Result<String> {
    const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut output = String::with_capacity(length);
    while output.len() < length {
        let mut bytes = [0; 40];
        getrandom::fill(&mut bytes).map_err(|_| inconsistent())?;
        output.extend(
            bytes
                .into_iter()
                .filter(|byte| *byte < 248)
                .map(|byte| ALPHABET[usize::from(byte % 62)] as char)
                .take(length - output.len()),
        );
    }
    Ok(output)
}

fn seal_credential() -> laravel::Result<String> {
    laravel::crypt::encrypt_string(&random_alphanumeric(40)?)
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("websocket:app:create");
crate::firewall_notices::activity_command!("websocket:app:destroy");
crate::firewall_notices::activity_command!("websocket:app:rotate");
crate::firewall_notices::activity_command!("websocket:sync");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_public_create_before_credential_admission() {
        assert_eq!(
            validated_create(br#"{"name":"new-app"}"#).unwrap(),
            "new-app"
        );
        for (body, field) in [
            (
                r#"{"prepared_app":{"secret_ciphertext":"private-material"}}"#,
                "body",
            ),
            (r#"{"name":"abc","name":"abc"}"#, "body"),
            (r#"{"name":"gateway"}"#, "name"),
            (r#"{"name":" app "}"#, "name"),
        ] {
            let (status, error, _) = validated_create(body.as_bytes()).unwrap_err();
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(error["error"]["details"][field].is_array());
            assert!(!error.to_string().contains("private-material"));
        }
    }

    #[test]
    fn refuses_without_a_runtime_with_the_no_runtime_reason() {
        let (status, body, _) = runtime_unavailable();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "websocket.runtime_unavailable");
        assert_eq!(body["error"]["details"], json!({"reason": "no_runtime"}));
    }

    #[test]
    fn app_changes_start_owned_by_rust() {
        assert_eq!(admitted_state(), json!({"engine": {"owner": "rust"}}));
    }

    #[test]
    fn only_new_changes_and_syncs_need_a_runtime() {
        let version = || RegistryVersion {
            epoch: "e".into(),
            revision: 1,
        };
        let receipt = || RegistryReceipt {
            id: "r".into(),
            kind: "rotate".into(),
            app_name: Some("app".into()),
            epoch: "e".into(),
            revision: 2,
            credential_generation: Some(2),
            result: "{}".into(),
        };
        let app = || App {
            id: 1,
            name: "app".into(),
            app_id: "a".into(),
            key: "k".into(),
        };
        assert!(needs_runtime(
            Change::Rotate("app"),
            &RegistryIntent::Issued(receipt())
        ));
        assert!(needs_runtime(
            Change::Destroy("app"),
            &RegistryIntent::Remove(app())
        ));
        // A replayed receipt answers its first Operation, with or without a runtime.
        assert!(!needs_runtime(
            Change::Rotate("app"),
            &RegistryIntent::Recorded(receipt())
        ));
        assert!(!needs_runtime(
            Change::Destroy("app"),
            &RegistryIntent::Recorded(receipt())
        ));
        // A sync's Operation ends only through Reverb's reports, so it needs a runtime as a change does.
        assert!(needs_runtime(
            Change::Sync,
            &RegistryIntent::Observe(version())
        ));
    }

    #[tokio::test]
    async fn serves_only_with_the_role_and_a_fresh_required_report() -> laravel::Result<()> {
        use laravel::db::sqlx::{self, Connection, sqlite::SqliteConnection};

        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query("create table node_roles (role text)")
            .execute(&mut db)
            .await?;
        sqlx::query("create table websocket_runtimes (required integer, reported_at text)")
            .execute(&mut db)
            .await?;
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        let cases = [
            // (statement before the read, serves)
            ("select 1", false),
            ("insert into node_roles values ('websocket')", false),
            (
                "insert into websocket_runtimes values (1, datetime('now', '-16 seconds'))",
                false,
            ),
            (
                "insert into websocket_runtimes values (0, datetime('now'))",
                false,
            ),
            (
                "insert into websocket_runtimes values (1, datetime('now', '-5 seconds'))",
                true,
            ),
            ("delete from node_roles", false),
        ];
        for (statement, serves) in cases {
            sqlx::query(statement).execute(&mut db).await?;
            let found = app.scope(async || runtime_serves().await).await?;
            assert_eq!(found, serves, "after {statement}");
            let in_tx = app
                .scope(async || {
                    let mut tx = gateway_db()?.begin().await?;
                    let found = runtime_serves_in(&mut tx).await?;
                    tx.rollback().await?;
                    Ok::<_, laravel::Error>(found)
                })
                .await?;
            assert_eq!(in_tx, serves, "in a transaction after {statement}");
        }
        Ok(())
    }
}
