use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use serde_json::json;

use super::{
    server_close,
    server_create::{accepted, invalid, missing, reject, server},
    server_destroy,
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

const KIND: &str = server_close::KIND;

crate::firewall_notices::activity_command!("database:server:update");
const DESTROY: &str = "database_server.destroy";

#[derive(Clone, Copy)]
enum ServerCommand {
    Close,
    Destroy,
}

impl ServerCommand {
    fn kind(self) -> &'static str {
        match self {
            Self::Close => KIND,
            Self::Destroy => DESTROY,
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Close => "database:server:update",
            Self::Destroy => "database:server:destroy",
        }
    }
}

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let command = if method == Method::DELETE {
        ServerCommand::Destroy
    } else {
        ServerCommand::Close
    };
    if let Some(ingress) = ingress {
        return match command {
            ServerCommand::Close => {
                server_close::admit(ConnectInfo(peer), Path(slug), ingress, headers, body).await
            }
            ServerCommand::Destroy => {
                server_destroy::admit(ConnectInfo(peer), Path(slug), ingress, headers).await
            }
        };
    }
    let id = activity_http::request_id(&headers);
    let response =
        laravel::task::spawn(public(command, peer, slug, uri, headers, body, id.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            command.command(),
            &id,
            Err(std::io::Error::other("credential admission task failed").into()),
        )
    })
}

async fn public(
    command: ServerCommand,
    peer: SocketAddr,
    slug: String,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    id: String,
) -> Response {
    let method = match command {
        ServerCommand::Close => laravel::axum::http::Method::PATCH,
        ServerCommand::Destroy => laravel::axum::http::Method::DELETE,
    };
    let input = match PublicInput::from_http(&headers, &uri, body) {
        Ok(input) => input,
        Err((status, body, _)) if matches!(command, ServerCommand::Close) => {
            return activity_http::respond(status, &id, body);
        }
        Err(answer) => {
            return CommandAudit::refuse_unparsed(
                command.command(),
                &id,
                peer,
                &method,
                &uri,
                answer,
            )
            .await;
        }
    };
    let audit = if matches!(command, ServerCommand::Destroy) {
        match CommandAudit::start_for(command.command(), &id, peer, &method, &uri, &input.fields)
            .await
        {
            Ok(audit) => Some(audit),
            Err(error) => {
                return activity_http::gateway_response(command.command(), &id, Err(error));
            }
        }
    } else {
        None
    };
    let (status, body, _) = prepare(command, peer, slug, &headers, &input.bytes, &id)
        .await
        .unwrap_or_else(|_| {
            reject(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
            )
        });
    let audit = if matches!(command, ServerCommand::Close) && status == StatusCode::ACCEPTED {
        match CommandAudit::start_for(command.command(), &id, peer, &method, &uri, &input.fields)
            .await
        {
            Ok(audit) => Some(audit),
            Err(_) => {
                tracing::error!("Database close Activity could not be recorded");
                None
            }
        }
    } else {
        audit
    };
    if let Some(audit) = audit
        && audit.finish(None, status.as_u16(), &body).await.is_err()
    {
        tracing::error!("Database server Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

async fn prepare(
    command: ServerCommand,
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
        if let Some(answer) = replay_kind(command.kind(), &mut tx, &replay, id).await? {
            return Ok(answer);
        }
        Some(replay)
    } else {
        None
    };
    if matches!(command, ServerCommand::Close)
        && let Err(answer) = server_close::validate(body)
    {
        return Ok(answer);
    }
    let target = gateway_db()?
        .query("select id from database_servers where slug=?")
        .bind(&slug)
        .scalar::<i64>()
        .await?;
    let Some(target) = target else {
        return Ok(missing());
    };
    let operation = match command {
        ServerCommand::Destroy => Operation::ServerDestroy {
            slug,
            server: target,
        },
        ServerCommand::Close => Operation::ServerClose {
            slug,
            server: target,
        },
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation,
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

pub(crate) async fn destroy(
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
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if let Some(identity) = &identity
        && let Some(answer) = replay_kind(DESTROY, &mut tx, identity, id).await?
    {
        return Ok(answer);
    }
    let Some(server) = server(&mut tx, &slug)
        .await?
        .filter(|server| server.id == target)
    else {
        return Ok(missing());
    };
    if tx
        .query("select id from database_connections where database_server_id=? limit 1")
        .bind(server.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(reject(
            StatusCode::CONFLICT,
            "database.server_in_use",
            "The server still holds databases. Destroy their connections first.",
        ));
    }
    if let Some(kind) = tx.query("select kind from operations where target_type='database_server' and target_id=?
        and status not in ('succeeded','failed','cancelled','interrupted') and kind in ('database_server.create','database_server.destroy') order by id limit 1")
        .bind(server.id).scalar::<String>().await? {
        return Ok(reject(StatusCode::CONFLICT, "database.server_busy", server_destroy::pending_message(&kind)));
    }
    let name = match server.process_id {
        Some(process) => {
            tx.query("select name from processes where id=?")
                .bind(process)
                .scalar::<String>()
                .await?
        }
        None => None,
    };
    let (process, container) = if let (Some(process), Some(name)) = (server.process_id, name) {
        if tx.query("select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1")
            .bind(format!("process:{process}")).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "An engine run holds a Process this removal would delete."));
        }
        if let Err(answer) = crate::swamp_start::ssh_input(&mut tx, server.node_id).await? {
            return Ok(answer);
        }
        if !super::create::valid_slug(&name) {
            return Ok(reject(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
            ));
        }
        (
            Some(process),
            Some(format!("orbit-process-{process}-{name}")),
        )
    } else {
        (None, None)
    };
    let now = engine::now();
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id",
        )
        .bind(DESTROY)
        .bind(server.id)
        .bind(server.node_id)
        .bind(json!({"server_id":server.id,"process_id":process,"container":container}).to_string())
        .bind(id)
        .bind(identity.as_ref().map(|value| value.key.as_str()))
        .bind(identity.as_ref().map(|value| value.fingerprint.as_str()))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no operation id"))?;
    crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
    if process.is_some() {
        tx.query("update database_servers set status='removing', updated_at=? where id=?")
            .bind(&now)
            .bind(server.id)
            .statement()
            .await?;
        crate::swamp_start::start(
            &mut tx,
            operation,
            server.node_id,
            Some("operation-database-server-destroy"),
        )
        .await?;
    } else {
        tx.query(
            "update operations set status='succeeded',sequence=2,result='{\"backend\":\"absent\"}',
            started_at=?,finished_at=? where id=?",
        )
        .bind(&now)
        .bind(&now)
        .bind(operation)
        .statement()
        .await?;
        crate::firewall_notices::operation(&mut tx, operation, false, true).await?;
        tx.query("delete from database_servers where id=?")
            .bind(server.id)
            .statement()
            .await?;
    }
    let data = operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(accepted(data, id))
}
