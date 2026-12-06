use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};

use super::{
    server_close,
    server_create::{accepted, invalid, missing, reject, server},
    user_public::{fingerprint_for, replay_kind},
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine,
    firewall::operation_data,
    firewall_ingress::PhpIngress,
    public_http::{CommandAudit, PublicInput},
};

const KIND: &str = "database_server.close";

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(ingress) = ingress {
        return server_close::admit(ConnectInfo(peer), Path(slug), ingress, headers, body).await;
    }
    let id = activity_http::request_id(&headers);
    let response = laravel::task::spawn(public(peer, slug, uri, headers, body, id.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            "database:server:update",
            &id,
            Err(std::io::Error::other("credential admission task failed").into()),
        )
    })
}

async fn public(
    peer: SocketAddr,
    slug: String,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    id: String,
) -> Response {
    let method = Method::PATCH;
    let input = match PublicInput::from_http(&headers, &uri, body) {
        Ok(input) => input,
        Err(answer) => {
            return CommandAudit::refuse_unparsed(
                "database:server:update",
                &id,
                peer,
                &method,
                &uri,
                answer,
            )
            .await;
        }
    };
    let audit = match CommandAudit::start_for(
        "database:server:update",
        &id,
        peer,
        &method,
        &uri,
        &input.fields,
    )
    .await
    {
        Ok(audit) => audit,
        Err(error) => {
            return activity_http::gateway_response("database:server:update", &id, Err(error));
        }
    };
    let (status, body, _) = prepare(peer, slug, &headers, &input.bytes, &id)
        .await
        .unwrap_or_else(|_| {
            reject(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
            )
        });
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Database server Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

async fn prepare(
    peer: SocketAddr,
    slug: String,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    let replay = if headers.contains_key("idempotency-key") {
        let keys = headers.get_all("idempotency-key");
        let Some(key) = keys
            .iter()
            .next()
            .and_then(|v| v.to_str().ok())
            .filter(|key| {
                keys.iter().count() == 1
                    && (1..=128).contains(&key.len())
                    && key
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
            })
        else {
            return Ok(invalid(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            ));
        };
        let replay = Replay {
            key: key.to_owned(),
            fingerprint: fingerprint_for("database_server", slug.as_str(), body, None),
        };
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay_kind(KIND, &mut tx, &replay, id).await? {
            return Ok(answer);
        }
        Some(replay)
    } else {
        None
    };
    let fields = match super::create::object(body, &["require_password"]) {
        Ok(fields) => fields,
        Err(error) => return Ok(invalid("body", error)),
    };
    if fields
        .get("require_password")
        .is_none_or(super::validation::required_value_missing)
    {
        return Ok(invalid(
            "require_password",
            "The require password field is required.",
        ));
    }
    if fields.get("require_password") != Some(&Value::Bool(true)) {
        return Ok(invalid(
            "require_password",
            "The require_password field must be true.",
        ));
    }
    let target = gateway_db()?
        .query("select id from database_servers where slug=?")
        .bind(&slug)
        .scalar::<i64>()
        .await?;
    let Some(target) = target else {
        return Ok(missing());
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::ServerClose {
            slug,
            server: target,
        },
    })
    .await
    .unwrap_or_else(|| {
        reject(
            StatusCode::SERVICE_UNAVAILABLE,
            "database_server.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    identity: Option<Replay>,
    target: i64,
    slug: String,
) -> laravel::Result<Answer> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update database_servers set id=id where 0")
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
        ));
    };
    let Some(server) = server(&mut tx, &slug)
        .await?
        .filter(|server| server.id == target)
    else {
        return Ok(missing());
    };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if let Some(identity) = &identity
        && let Some(answer) = replay_kind(KIND, &mut tx, identity, id).await?
    {
        return Ok(answer);
    }
    if server.driver != "redis" {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            "Only a redis server can close its default user.",
        ));
    }
    if server.status != "active" {
        return Ok(reject(
            StatusCode::CONFLICT,
            "database.server_inactive",
            "The Database server is not active.",
        ));
    }
    #[derive(laravel::db::FromRow)]
    struct ConnectionPassword {
        password: Option<String>,
    }
    let passwords = tx
        .query("select password from database_connections where database_server_id=?")
        .bind(server.id)
        .select_as::<ConnectionPassword>()
        .await?;
    for row in passwords {
        if read_password(row.password)?.is_none_or(|password| password.trim().is_empty()) {
            return Ok(reject(
                StatusCode::CONFLICT,
                "database.server_in_use",
                "A connection still has no password. Move its clients first.",
            ));
        }
    }
    #[derive(laravel::db::FromRow)]
    struct Credentials {
        host: Option<String>,
        port: i64,
        root_password: Option<String>,
    }
    let credentials = tx.query("select n.wireguard_ip as host,s.port,s.root_password from database_servers s join nodes n on n.id=s.node_id where s.id=?")
        .bind(server.id).select_one_as::<Credentials>().await?
        .ok_or_else(|| std::io::Error::other("database server credential source missing"))?;
    let password = read_password(credentials.root_password)?;
    let default_open = server.default_open.unwrap_or(false);
    let public = json!({"server_id":server.id,"driver":"redis"});
    let payload = json!({"commands":{"database-apply":{
        "transport":"remote_program","name":"database.valkey",
        "input":{"host":credentials.host,"port":credentials.port,"password":password,"default_open":default_open,
            "action":if default_open { "close" } else { "ready" },"payload":{}},
        "protected":["password","payload"],"backend":"active","redactions":[password],
    }},"projection":{"server":{"default_open":false}},"admission":{"kind":KIND,"input":public}});
    let ciphertext = laravel::crypt::encrypt_string(&payload.to_string())
        .map_err(|_| std::io::Error::other("credential sealing unavailable"))?;
    let now = engine::now();
    let intent = tx.query("insert into database_execution_intents (target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_server',?,?,?,?,?) returning id")
        .bind(server.id).bind(server.node_id).bind(ciphertext).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no credential intent id"))?;
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
        triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(server.id)
        .bind(server.node_id)
        .bind(json!({"server_id":server.id,"driver":"redis","intent_id":intent}).to_string())
        .bind(id)
        .bind(identity.as_ref().map(|value| value.key.as_str()))
        .bind(identity.as_ref().map(|value| value.fingerprint.as_str()))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no operation id"))?;
    crate::swamp_start::start(
        &mut tx,
        operation,
        server.node_id,
        Some("operation-database-server-close"),
    )
    .await?;
    crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(accepted(data, id))
}

fn read_password(value: Option<String>) -> laravel::Result<Option<String>> {
    value
        .map(|sealed| {
            laravel::crypt::decrypt_string(&sealed)
                .map_err(|_| std::io::Error::other("database credential unavailable").into())
        })
        .transpose()
}
