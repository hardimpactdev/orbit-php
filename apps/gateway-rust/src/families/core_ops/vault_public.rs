//! Public Vault admission. Setup uses the Rust worker. Sync and teardown can stage a sealed Swamp copy.
use std::{net::SocketAddr, time::Duration};

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use laravel::db::AnyTransaction;
use orbit_gateway::swamp_vault::VaultTransport;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    firewall_ingress::PhpIngress,
    firewall_notices,
    public_http::{CommandAudit, PublicInput},
    swamp_start,
};

use super::{vault_catalog, vault_session};

const VAULT: &str = "orbit-control-inputs";
// The queued admission budget in OperationRunBudgets::AdmissionSeconds.
const ADMISSION_SECONDS: i64 = 600;
/// The engine worker's plans for vault.setup and vault.sync (`/engine/local-plans`, vault_worker.rs).
fn local_plan(kind: &str) -> String {
    format!("{kind}.r1")
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Admission {
    Setup {
        setup: Setup,
    },
    /// `scheduled` marks the Gateway scheduler's own sync, which PHP admits over the worker socket; a public request never sets it.
    Sync {
        #[serde(default)]
        scheduled: bool,
        /// An operator confirms the removals a sync holds back as a mass delete; the scheduler never does.
        #[serde(default)]
        confirm_deletes: bool,
    },
    Teardown {
        keep_items: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Setup {
    url: String,
    client_id: String,
    client_secret: String,
    master_password: String,
    organization: String,
    collection: String,
}

impl Admission {
    fn kind(&self) -> &'static str {
        match self {
            Self::Setup { .. } => "vault.setup",
            Self::Sync { .. } => "vault.sync",
            Self::Teardown { .. } => "vault.teardown",
        }
    }

    fn swamp_workflow(&self) -> Option<&'static str> {
        match self {
            Self::Setup { .. } => None,
            Self::Sync { .. } => Some("operation-vault-sync"),
            Self::Teardown { .. } => Some("operation-vault-teardown"),
        }
    }
}

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    legacy: Option<Extension<PhpIngress>>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(legacy) = legacy
        && method == Method::DELETE
    {
        return match serde_json::from_slice(&body) {
            Ok(capture) => {
                super::vault_retention::retain(legacy, headers, laravel::axum::Json(capture)).await
            }
            Err(_) => activity_http::respond(
                StatusCode::UNPROCESSABLE_ENTITY,
                &activity_http::request_id(&headers),
                validation("body", "The request body must be a JSON object.").1,
            ),
        };
    }
    let id = activity_http::request_id(&headers);
    let response_id = id.clone();
    laravel::task::spawn(async move {
        let command = match method {
            Method::PUT => "vault:setup",
            Method::DELETE => "vault:destroy",
            _ => "vault:sync",
        };
        let input = match PublicInput::from_http(&headers, &uri, body) {
            Ok(input) => input,
            Err(answer) => {
                return CommandAudit::refuse_unparsed(command, &id, peer, &method, &uri, answer)
                    .await;
            }
        };
        let audit =
            match CommandAudit::start_for(command, &id, peer, &method, &uri, &input.fields).await {
                Ok(audit) => audit,
                Err(_) => {
                    return activity_http::respond(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &id,
                        unavailable().1,
                    );
                }
            };
        let (status, data, _) = prepare(peer, method, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(|_| unavailable());
        if audit.finish(None, status.as_u16(), &data).await.is_err() {
            tracing::error!("Vault Activity completion failed");
        }
        activity_http::respond(status, &id, data)
    })
    .await
    .unwrap_or_else(|_| {
        activity_http::respond(
            StatusCode::SERVICE_UNAVAILABLE,
            &response_id,
            unavailable().1,
        )
    })
}

async fn prepare(
    peer: SocketAddr,
    method: Method,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let actor = match activity_http::active_peer(peer).await? {
        Ok(actor) => actor,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if !enabled().await? {
        return Ok(disabled());
    }
    let kind = match method {
        Method::PUT => "vault.setup",
        Method::DELETE => "vault.teardown",
        _ => "vault.sync",
    };
    let replay = match credential_admission::untargeted_replay(
        headers,
        body,
        if method == Method::PUT {
            &["client_secret", "master_password"]
        } else {
            &[]
        },
    ) {
        Ok(replay) => replay,
        Err(answer) => return Ok(answer),
    };
    if let Some(replay) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = find_replay(&mut tx, kind, replay, id).await? {
            return Ok(answer);
        }
    }
    let input = match parse(method, body) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    if matches!(input, Admission::Setup { .. } | Admission::Sync { .. }) {
        // The serving process holds no key, so it checks the Gateway and asks the worker for the plan before admission.
        let mut tx = gateway_db()?.begin().await?;
        if active_gateway(&mut tx).await?.is_none() {
            return Ok(gateway_missing());
        }
        drop(tx);
        if !crate::engine_worker::supports_local_plan(&local_plan(input.kind())).await {
            return Ok(worker_unavailable("plan_unavailable"));
        }
    }
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: actor.id,
        replay,
        operation: Operation::Vault { input },
    })
    .await
    .unwrap_or_else(unavailable))
}

fn parse(method: Method, body: &[u8]) -> Result<Admission, Answer> {
    if method == Method::POST {
        if matches!(
            std::str::from_utf8(body).unwrap_or_default().trim(),
            "" | "[]" | "{}"
        ) {
            return Ok(Admission::Sync {
                scheduled: false,
                confirm_deletes: false,
            });
        }
        let fields = object(body, &["confirm_deletes"])?;
        let confirm_deletes = match fields.get("confirm_deletes") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(validation(
                    "confirm_deletes",
                    "The confirm deletes field must be true or false.",
                ));
            }
        };
        return Ok(Admission::Sync {
            scheduled: false,
            confirm_deletes,
        });
    }
    if method == Method::DELETE {
        if matches!(
            std::str::from_utf8(body).unwrap_or_default().trim(),
            "" | "[]" | "{}"
        ) {
            return Ok(Admission::Teardown { keep_items: false });
        }
        let fields = object(body, &["keep_items"])?;
        let keep_items = match fields.get("keep_items") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(validation(
                    "keep_items",
                    "The keep items field must be true or false.",
                ));
            }
        };
        return Ok(Admission::Teardown { keep_items });
    }
    let keys = [
        "url",
        "client_id",
        "client_secret",
        "master_password",
        "organization",
        "collection",
    ];
    let fields = object(body, &keys)?;
    let mut errors = serde_json::Map::new();
    for (field, limit) in keys.into_iter().zip([2048, 255, 1024, 1024, 255, 255]) {
        let label = field.replace('_', " ");
        let message = match fields.get(field) {
            None | Some(Value::Null) => Some(format!("The {label} field is required.")),
            Some(Value::String(value)) if value.trim().is_empty() => {
                Some(format!("The {label} field is required."))
            }
            Some(Value::String(value)) if value.chars().count() > limit => Some(format!(
                "The {label} field must not be greater than {limit} characters."
            )),
            Some(Value::String(value)) if field == "url" && !valid_origin(value) => Some(
                "The url must be an HTTPS origin on a .orbit host, such as https://vault.orbit."
                    .to_owned(),
            ),
            Some(Value::String(_)) => None,
            Some(_) => Some(format!("The {label} field must be a string.")),
        };
        if let Some(message) = message {
            errors.insert(field.to_owned(), json!([message]));
        }
    }
    if !errors.is_empty() {
        return Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    let setup = serde_json::from_value(Value::Object(fields)).map_err(|_| {
        validation(
            "body",
            "The request body contains missing or invalid fields.",
        )
    })?;
    Ok(Admission::Setup { setup })
}

fn object(body: &[u8], allowed: &[&str]) -> Result<serde_json::Map<String, Value>, Answer> {
    crate::families::database::object(body, allowed).map_err(|message| validation("body", message))
}

fn valid_origin(value: &str) -> bool {
    value.starts_with("https://")
        && !value.bytes().any(|byte| {
            byte.is_ascii_whitespace() || byte.is_ascii_control() || matches!(byte, b'@' | b'\\')
        })
        && reqwest::Url::parse(value).is_ok_and(|url| {
            url.host_str().is_some_and(|host| host.ends_with(".orbit"))
                && url.query().is_none()
                && url.fragment().is_none()
                && matches!(
                    value[8..].split_once('/').map(|(_, suffix)| suffix),
                    None | Some("")
                )
        })
}

fn reject(status: StatusCode, code: &'static str, message: &str, details: Value) -> Answer {
    activity_http::error(status, code, message, details)
}

fn validation(field: &str, message: &str) -> Answer {
    reject(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({field:[message]}),
    )
}

fn unavailable() -> Answer {
    reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "vault.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

fn gateway_missing() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "vault.gateway_missing",
        "Vault needs one active Gateway Node.",
        json!({}),
    )
}

/// No Swamp fallback: a setup the Rust worker cannot run is refused and records nothing.
fn worker_unavailable(reason: &str) -> Answer {
    reject(
        StatusCode::CONFLICT,
        "vault.worker_unavailable",
        "The Gateway's Vault worker cannot run this operation.",
        json!({"reason": reason}),
    )
}

async fn active_gateway(tx: &mut AnyTransaction<'_>) -> laravel::Result<Option<i64>> {
    tx.query(
        "select n.id from nodes n join node_roles r on r.node_id=n.id
        where n.status='active' and r.role='gateway' and r.status='active' order by n.id limit 1",
    )
    .scalar::<i64>()
    .await
}

fn disabled() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "extension.disabled",
        "The vault extension is disabled.",
        json!({}),
    )
}

async fn enabled() -> laravel::Result<bool> {
    Ok(gateway_db()?.query("select value from settings where scope_type='gateway' and scope_id=0 and key='extension.vault.enabled'")
        .scalar::<String>().await?.as_deref() == Some("1"))
}

#[derive(laravel::db::FromRow)]
struct StoredConfiguration {
    value: String,
    is_secret: bool,
}

async fn find_replay(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
    replay: &Replay,
    id: &str,
) -> laravel::Result<Option<Answer>> {
    let existing = tx
        .query(
            "select id,idempotency_fingerprint from operations
        where kind=? and idempotency_key=? union all select operation_id,fingerprint
        from operation_idempotency_aliases where kind=? and key=? limit 1",
        )
        .bind(kind)
        .bind(&replay.key)
        .bind(kind)
        .bind(&replay.key)
        .select_one_as::<(i64, Option<String>)>()
        .await?;
    match existing {
        Some((operation, fingerprint)) if fingerprint.as_deref() == Some(&replay.fingerprint) => {
            Ok(Some(accepted(
                firewall::operation_data(tx, operation, false).await?,
                id,
            )))
        }
        Some(_) => Ok(Some(reject(
            StatusCode::CONFLICT,
            "operation.idempotency_conflict",
            "This operation kind already has the Idempotency-Key with another target or input.",
            json!({}),
        ))),
        None => Ok(None),
    }
}

fn accepted(data: Value, id: &str) -> Answer {
    (
        StatusCode::ACCEPTED,
        json!({"data":data,"meta":{"request_id":id}}),
        None,
    )
}

/// The sources the last sync held as a mass delete, from its `vault.items_skipped` last error; none when it held nothing.
async fn held_removals(tx: &mut AnyTransaction<'_>) -> laravel::Result<Vec<String>> {
    let error = tx
        .query("select value from settings where scope_type='gateway' and scope_id=0 and key='vault.last_error'")
        .scalar::<String>()
        .await?;
    Ok(held_in(error.as_deref()))
}

fn held_in(error: Option<&str>) -> Vec<String> {
    let Some(error) = error.and_then(|error| serde_json::from_str::<Value>(error).ok()) else {
        return Vec::new();
    };
    if error["code"] != "vault.items_skipped" {
        return Vec::new();
    }
    error["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["error_code"] == "vault.mass_delete_held")
        .filter_map(|item| item["source"].as_str().map(str::to_owned))
        .collect()
}

async fn configuration(tx: &mut AnyTransaction<'_>) -> laravel::Result<Option<Value>> {
    let Some(row) = tx
        .query(
            "select value,is_secret from settings where scope_type='gateway' and scope_id=0
        and key='vault.configuration' and value is not null",
        )
        .select_one_as::<StoredConfiguration>()
        .await?
    else {
        return Ok(None);
    };
    let value = if row.is_secret {
        laravel::crypt::decrypt_string(&row.value)?
    } else {
        row.value
    };
    let Ok(value) = serde_json::from_str::<Value>(&value) else {
        return Ok(None);
    };
    let keys = [
        "url",
        "client_id",
        "client_secret",
        "master_password",
        "device_identifier",
        "email",
        "organization_id",
        "organization_name",
        "collection_id",
        "collection_name",
    ];
    Ok(keys
        .iter()
        .all(|key| value[*key].as_str().is_some_and(|value| !value.is_empty()))
        .then(|| {
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.to_owned(), value[key].clone()))
                    .collect(),
            )
        }))
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    input: Admission,
) -> laravel::Result<Answer> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update settings set id=id where 0")
        .statement()
        .await?;
    let Some(actor) = tx
        .query("select id,name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<activity_http::NodeRow>()
        .await?
    else {
        return Ok(reject(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
            json!({}),
        ));
    };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if !enabled().await? {
        return Ok(disabled());
    }
    let kind = input.kind();
    if let Some(replay) = &replay
        && let Some(answer) = find_replay(&mut tx, kind, replay, id).await?
    {
        return Ok(answer);
    }
    let Some(gateway) = active_gateway(&mut tx).await? else {
        return Ok(gateway_missing());
    };
    let local = matches!(input, Admission::Setup { .. } | Admission::Sync { .. });
    let trigger = if matches!(
        input,
        Admission::Sync {
            scheduled: true,
            ..
        }
    ) {
        "schedule"
    } else {
        "operator"
    };
    if local && vault_session::cli().await.is_err() {
        return Ok(worker_unavailable("cli_unavailable"));
    }
    let lock = format!("vault:{gateway}");
    if tx
        .query("select id from operations where lock_key=?")
        .bind(&lock)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(reject(
            StatusCode::CONFLICT,
            "vault.sync_busy",
            "Another setup, sync or teardown is running.",
            json!({}),
        ));
    }
    let existing = configuration(&mut tx).await?;
    if !matches!(input, Admission::Setup { .. }) && existing.is_none() {
        let message = if matches!(input, Admission::Sync { .. }) {
            "Vaultwarden is not set up. Run vault:setup first."
        } else {
            "Vaultwarden is not set up."
        };
        return Ok(reject(
            StatusCode::CONFLICT,
            "vault.not_configured",
            message,
            json!({}),
        ));
    }
    let workflow = input.swamp_workflow();
    let keep = matches!(input, Admission::Teardown { keep_items: true });
    if !keep && !local && laravel::resolve::<VaultTransport>().await.is_err() {
        return Ok(unavailable());
    }
    let now = engine::now();
    let (intent, secret) = match input {
        Admission::Setup { setup } => {
            if !valid_origin(&setup.url) {
                return Ok(validation(
                    "url",
                    "The url must be an HTTPS origin on a .orbit host, such as https://vault.orbit.",
                ));
            }
            let previous = existing.as_ref().map(|value| json!({"organization_id": value["organization_id"], "collection_id": value["collection_id"]}));
            let published = tx
                .query("select id from vault_items limit 1")
                .scalar::<i64>()
                .await?
                .is_some();
            let device = existing
                .as_ref()
                .and_then(|value| value["device_identifier"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let url = setup.url.trim_end_matches('/');
            let mut intent = json!({"url":url,"client_id":setup.client_id,"organization":setup.organization,"collection":setup.collection,"published":published});
            if let Some(previous) = &previous {
                intent["previous"] = previous.clone();
            }
            let mut secret = intent.clone();
            secret["previous"] = json!(previous);
            secret["client_secret"] = json!(setup.client_secret);
            secret["master_password"] = json!(setup.master_password);
            secret["device_identifier"] = json!(device);
            secret["ca_file"] = json!(ca_file()?);
            vault_catalog::installation(&mut tx).await?;
            (intent, Some(secret))
        }
        Admission::Teardown { keep_items: true } => (json!({"keep_items":true}), None),
        Admission::Sync { .. } | Admission::Teardown { keep_items: false } => {
            let mut secret = existing.unwrap_or_default();
            let ledger = vault_catalog::ledger(&mut tx).await?;
            let sync = matches!(input, Admission::Sync { .. });
            let confirm_deletes = matches!(
                input,
                Admission::Sync {
                    confirm_deletes: true,
                    ..
                }
            );
            let installation = vault_catalog::installation(&mut tx).await?;
            let wanted = if sync {
                vault_catalog::wanted(&mut tx, &secret, &installation).await?
            } else {
                Vec::new()
            };
            let mut intent = json!({"url":secret["url"],"client_id":secret["client_id"],
                "organization_id":secret["organization_id"],"collection_id":secret["collection_id"],"ledger":ledger,
                "wanted":wanted.iter().map(|item| json!({"source":item.source,"fingerprint":item.fingerprint})).collect::<Vec<_>>()});
            secret["ledger"] = json!(ledger);
            // A confirmation applies only the removals the last sync held and listed; a removal added since is held again.
            let confirmed = if confirm_deletes {
                held_removals(&mut tx).await?
            } else {
                Vec::new()
            };
            if confirm_deletes {
                intent["confirm_deletes"] = json!(true);
                intent["confirmed_removals"] = json!(confirmed);
            }
            if sync {
                secret["wanted"] = json!(wanted);
                secret["confirm_deletes"] = json!(confirm_deletes);
                secret["confirmed_removals"] = json!(confirmed);
                secret["present"] = json!(vault_catalog::present(&mut tx).await?);
                secret["installation"] = json!(installation);
                secret["ca_file"] = json!(ca_file()?);
            } else {
                secret["keep_items"] = json!(false);
            }
            (intent, Some(secret))
        }
    };
    let mut public = json!({"intent":intent});
    let state = if local {
        json!([])
    } else if let Some(workflow) = workflow.filter(|_| secret.is_some()) {
        let key = format!("{kind}-{}", uuid::Uuid::new_v4()).replace('.', "-");
        public["intent"]["ca_file"] = json!("/usr/local/share/ca-certificates/orbit-root.crt");
        public["execution_secrets"] = json!({"configuration":{"vault":VAULT,"key":key}});
        json!({"vault_copy_pending":workflow})
    } else {
        json!([])
    };
    let operation = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
        input,state,child_versions,status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'vault',?,?,?, ?,?,'[]','queued',1,0,?,?,?,?,?,?) returning id")
        .bind(kind).bind(gateway).bind(gateway).bind(&lock)
        .bind(public.to_string()).bind(state.to_string()).bind(trigger)
        .bind(id).bind(replay.as_ref().map(|v| v.key.as_str())).bind(replay.as_ref().map(|v| v.fingerprint.as_str()))
        .bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("Vault admission did not create an Operation"))?;
    let sealed = secret
        .map(|secret| laravel::crypt::encrypt_string(&secret.to_string()))
        .transpose()?;
    if local && let Some(sealed) = &sealed {
        // RustLocalOperation::admit: the worker binds this run by its plan, its fence and the digest of the sealed snapshot.
        let state = json!({
            "swamp_run_id": format!("engine-{operation}"),
            "engine": {
                "owner": "rust", "local_plan": local_plan(kind), "receipt_plan": {"kind": kind, "fence": lock},
                "deadline_ms": engine::now_ms() + ADMISSION_SECONDS * 1000, "budget_seconds": ADMISSION_SECONDS,
                "start_pending": true, "vault_snapshot": snapshot_digest(sealed),
            },
        });
        tx.query("update operations set state=? where id=?")
            .bind(state.to_string())
            .bind(operation)
            .statement()
            .await?;
    }
    firewall_notices::committed_operation(&mut tx, operation, true, true).await?;
    if let Some(sealed) = sealed {
        tx.query(
            "insert into settings (scope_type,scope_id,key,is_secret,value,created_at,updated_at)
            values ('gateway',0,?,1,?,?,?)",
        )
        .bind(format!("vault.operation.{operation}"))
        .bind(sealed)
        .bind(&now)
        .bind(&now)
        .statement()
        .await?;
    } else {
        tx.query("delete from vault_items").statement().await?;
        tx.query("delete from settings where scope_type='gateway' and scope_id=0 and
            key in ('vault.configuration','vault.last_synced_at','vault.last_verified_at','vault.last_error')")
            .statement().await?;
        tx.query("update operations set status='succeeded', sequence=2, lock_key=null,
            result='{\"outcome\":\"succeeded\",\"data\":{\"backend\":\"absent\"}}',started_at=?,finished_at=?,updated_at=? where id=?")
            .bind(&now).bind(&now).bind(&now).bind(operation).statement().await?;
        firewall_notices::committed_operation(&mut tx, operation, false, true).await?;
    }
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    if local && let Err(error) = engine::publish_start(operation).await {
        // The reconciler republishes the start of a queued run whose event was lost.
        tracing::warn!(operation, %error, "Vault setup start remains pending");
    }
    Ok(accepted(data, id))
}

/// VaultOperationSecrets::store: the digest the worker checks before it decrypts the snapshot.
fn snapshot_digest(sealed: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(sealed.as_bytes()))
}

/// The Orbit root CA the worker pins for the Vaultwarden origin: `$ORBIT_HOME/ca/root.pem`, as PHP's admission records it.
fn ca_file() -> laravel::Result<String> {
    let home = std::env::var("ORBIT_HOME")
        .ok()
        .filter(|home| home.starts_with('/'))
        .ok_or_else(|| engine::fail("vault.custody_failed"))?;
    Ok(format!("{}/ca/root.pem", home.trim_end_matches('/')))
}

#[derive(laravel::db::FromRow)]
struct Pending {
    id: i64,
    node: i64,
    kind: String,
    workflow: String,
    key: String,
    sealed: String,
    expired: bool,
}

pub(crate) async fn drain_copies() {
    let Ok(transport) = laravel::resolve::<VaultTransport>().await else {
        return;
    };
    loop {
        if drain_one(&transport).await.is_err() {
            tracing::warn!("Swamp Vault execution copy remains pending");
            tokio::time::sleep(Duration::from_secs(5)).await;
        } else {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

async fn drain_one(transport: &VaultTransport) -> laravel::Result<()> {
    let Some(pending) = gateway_db()?.query("select o.id,o.node_id as node,o.kind,
        json_extract(o.state,'$.vault_copy_pending') as workflow,
        json_extract(o.input,'$.execution_secrets.configuration.key') as key,s.value as sealed,
        (unixepoch('now') - unixepoch(o.created_at) >= ?) as expired
        from operations o join settings s on s.scope_type='gateway' and s.scope_id=0 and s.is_secret
          and s.key='vault.operation.' || o.id
        where o.status='queued' and o.cancel_requested_at is null and o.kind in ('vault.setup','vault.sync','vault.teardown')
          and json_type(o.state,'$.vault_copy_pending')='text' order by o.id limit 1")
        .bind(ADMISSION_SECONDS).select_one_as::<Pending>().await?
    else { return Ok(()) };
    let refusal = if pending.kind == "vault.setup" {
        Some("vault.executor_unavailable")
    } else if pending.expired {
        Some("swamp.vault_sync_unavailable")
    } else {
        None
    };
    if refusal.is_none() {
        let secret = laravel::crypt::decrypt_string(&pending.sealed)?;
        transport
            .put(VAULT, &pending.key, &secret)
            .await
            .map_err(|stage| {
                tracing::debug!(?stage, "Swamp Vault execution copy was not confirmed");
                std::io::Error::other("Swamp execution copy unavailable")
            })?;
    }
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set id=id where 0")
        .statement()
        .await?;
    if tx.query("select id from operations where id=? and status='queued' and cancel_requested_at is null
        and json_extract(state,'$.vault_copy_pending')=?")
        .bind(pending.id).bind(&pending.workflow).scalar::<i64>().await?.is_some()
    {
        if let Some(code) = refusal {
            let at = engine::now();
            tx.query("update operations set status='failed',sequence=sequence+1,finished_at=?,updated_at=?,
                state='[]',lock_key=null,error_code=?,result=json_object('error_code',?) where id=?")
                .bind(&at).bind(&at).bind(code).bind(code).bind(pending.id).statement().await?;
            tx.query("delete from settings where scope_type='gateway' and scope_id=0 and key=?")
                .bind(format!("vault.operation.{}", pending.id)).statement().await?;
            firewall_notices::committed_operation(&mut tx, pending.id, false, true).await?;
        } else {
            swamp_start::start(&mut tx, pending.id, pending.node, Some(&pending.workflow)).await?;
        }
    }
    tx.commit().await
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("vault:setup");
crate::firewall_notices::activity_command!("vault:sync");

#[cfg(test)]
mod tests {
    use super::*;

    /// No Swamp fallback: without the pinned CLI (ORBIT_RUST_VAULT_CLI is unset in tests) a valid setup is refused with
    /// 409 vault.worker_unavailable, and nothing is recorded: no Operation and no sealed snapshot.
    #[test]
    fn a_confirmation_takes_only_the_sources_the_last_sync_held() {
        let error = r#"{"code":"vault.items_skipped","message":"m","items":[
            {"source":"database-connection:1","error_code":"vault.mass_delete_held"},
            {"source":"database-connection:2","error_code":"vault.item_shared"},
            {"source":"database-connection:3","error_code":"vault.mass_delete_held"}]}"#;
        assert_eq!(
            held_in(Some(error)),
            ["database-connection:1", "database-connection:3"]
        );
        assert!(held_in(Some(r#"{"code":"vault.sync_failed","message":"m"}"#)).is_empty());
        assert!(held_in(Some("not json")).is_empty());
        assert!(held_in(None).is_empty());
    }

    #[tokio::test]
    async fn setup_without_the_cli_is_refused_and_records_nothing() {
        use laravel::axum::{Json, body::to_bytes};
        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .try_create()
            .unwrap();
        app.scope(async || {
            let db = gateway_db().unwrap();
            for sql in [
                "create table nodes (id integer primary key, name text, status text)",
                "create table node_roles (node_id integer, role text, status text)",
                "create table settings (id integer primary key, scope_type text, scope_id integer, key text, value text, is_secret integer,
                    created_at text, updated_at text, unique(scope_type, scope_id, key))",
                "create table operations (id integer primary key, kind text, lock_key text, status text)",
                "insert into nodes values (1,'gateway','active')",
                "insert into node_roles values (1,'gateway','active')",
                "insert into settings (scope_type,scope_id,key,value,is_secret) values ('gateway',0,'extension.vault.enabled','1',0)",
            ] {
                db.query(sql).statement().await.unwrap();
            }
            let request = serde_json::from_value(json!({
                "request_id": uuid::Uuid::new_v4().to_string(), "caller": 1, "operation": {"kind": "vault", "input": {"action": "setup",
                "setup": {"url": "https://vault.orbit", "client_id": "user.fixture", "client_secret": "fixture-secret",
                    "master_password": "fixture-password", "organization": "Orbit", "collection": "Databases"}}}
            }))
            .unwrap();
            let response = credential_admission::admit(Ok(Json(request))).await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = to_bytes(response.into_body(), 8192).await.unwrap();
            assert_eq!(
                std::str::from_utf8(&body).unwrap(),
                json!({"error": {"code": "vault.worker_unavailable",
                    "message": "The Gateway's Vault worker cannot run this operation.",
                    "details": {"reason": "cli_unavailable"}}})
                .to_string()
            );
            let operations = db.query("select count(*) from operations").scalar::<i64>().await.unwrap();
            let settings = db.query("select count(*) from settings").scalar::<i64>().await.unwrap();
            assert_eq!((operations, settings), (Some(0), Some(1)));
        })
        .await;
    }

    #[tokio::test]
    async fn a_legacy_queued_setup_is_settled_without_uploading_or_starting_swamp() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .try_create()
            .unwrap();
        app.scope(async || {
            let db = gateway_db().unwrap();
            for sql in [
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "create table operations (id integer primary key, kind text, node_id integer, target_type text, target_id integer,
                    input text, state text, status text, sequence integer, lock_key text, created_at text, updated_at text,
                    finished_at text, cancelled_at text, cancel_requested_at text, error_code text, result text, current_step text)",
                "create table rust_firewall_notices (type text, fleet integer, notice text)",
                "insert into operations (id,kind,node_id,target_type,target_id,input,state,status,sequence,lock_key,created_at)
                    values (1,'vault.setup',1,'vault',1,
                    json_object('execution_secrets',json_object('configuration',json_object('key','fixture-key'))),
                    json_object('vault_copy_pending','operation-vault-setup'),'queued',1,'vault:1',datetime('now'))",
                "insert into settings values ('gateway',0,'vault.operation.1','not a ciphertext',1)",
            ] {
                db.query(sql).statement().await.unwrap();
            }
            // An upload attempt would fail before reaching Swamp: this copy has no valid ciphertext or transport config.
            let transport = VaultTransport::new("unused.invalid".into(), "".into(), "".into());
            drain_one(&transport).await.unwrap();
            let failed = db.query("select count(*) from operations where status='failed' and lock_key is null
                and error_code='vault.executor_unavailable' and json_extract(result,'$.error_code')=error_code
                and json_extract(state,'$.vault_copy_pending') is null").scalar::<i64>().await.unwrap();
            let settings = db.query("select count(*) from settings").scalar::<i64>().await.unwrap();
            assert_eq!((failed, settings), (Some(1), Some(0)));
        })
        .await;
    }

    #[test]
    fn a_sync_body_may_only_confirm_held_deletes() {
        for body in [&b""[..], b"{}", b"[]", b"{\"confirm_deletes\":false}"] {
            assert!(matches!(
                parse(Method::POST, body),
                Ok(Admission::Sync {
                    scheduled: false,
                    confirm_deletes: false
                })
            ));
        }
        assert!(matches!(
            parse(Method::POST, b"{\"confirm_deletes\":true}"),
            Ok(Admission::Sync {
                scheduled: false,
                confirm_deletes: true
            })
        ));
        for body in [
            &b"{\"confirm_deletes\":\"yes\"}"[..],
            b"{\"scheduled\":true}",
        ] {
            assert!(matches!(
                parse(Method::POST, body),
                Err((StatusCode::UNPROCESSABLE_ENTITY, _, _))
            ));
        }
    }

    #[test]
    fn worker_refusals_name_their_reason() {
        for reason in ["cli_unavailable", "plan_unavailable"] {
            let (status, body, _) = worker_unavailable(reason);
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["error"]["code"], "vault.worker_unavailable");
            assert_eq!(body["error"]["details"], json!({"reason": reason}));
        }
    }

    #[test]
    fn the_snapshot_digest_is_the_sha256_of_the_ciphertext() {
        use sha2::{Digest, Sha256};
        assert_eq!(
            snapshot_digest("sealed"),
            hex::encode(Sha256::digest(b"sealed"))
        );
    }

    #[test]
    fn only_a_bare_https_orbit_origin_is_valid() {
        for origin in ["https://vault.orbit", "https://Vault.orbit:8443/"] {
            assert!(valid_origin(origin));
        }
        for origin in [
            "http://vault.orbit",
            "https://vault.orbit.attacker.invalid",
            "https://attacker.invalid@vault.orbit",
            "https://vault.orbit@attacker.invalid",
            "https://vault.orbit/private/..",
            "https://vault.orbit/?",
            "https://vault.orbit/#",
            "https://vault.orbit\\attacker.invalid",
        ] {
            assert!(!valid_origin(origin));
        }
    }

    #[test]
    fn setup_fingerprint_omits_passwords_and_keeps_php_empty_route_parameters() {
        let headers = HeaderMap::from_iter([(
            laravel::axum::http::HeaderName::from_static("idempotency-key"),
            laravel::axum::http::HeaderValue::from_static("vault-proof"),
        )]);
        let request =
            br#"{"url":"https://vault.orbit","client_secret":"one","master_password":"two"}"#;
        let replay = credential_admission::untargeted_replay(
            &headers,
            request,
            &["client_secret", "master_password"],
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            replay.fingerprint,
            credential_admission::untargeted_replay(
                &headers,
                br#"{"master_password":"next","url":"https://vault.orbit"}"#,
                &["client_secret", "master_password"]
            )
            .unwrap()
            .unwrap()
            .fingerprint
        );
        use sha2::{Digest, Sha256};
        assert_eq!(
            replay.fingerprint,
            hex::encode(Sha256::digest(
                br#"{"target":[],"input":"{\"url\":\"https:\\\/\\\/vault.orbit\"}"}"#
            ))
        );
    }
}
