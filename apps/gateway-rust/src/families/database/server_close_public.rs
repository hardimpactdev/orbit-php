use std::net::SocketAddr;

use super::{
    server_close,
    server_create::{invalid, missing, reject},
    user_public::{fingerprint_for, replay_kind},
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    firewall_ingress::PhpIngress,
    public_http::{CommandAudit, PublicInput},
};
use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};

const COMMAND: &str = "database:server:update";

crate::firewall_notices::activity_command!("database:server:update");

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
            COMMAND,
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
    let input = match PublicInput::from_http(&headers, &uri, body) {
        Ok(input) => input,
        Err((status, body, _)) => return activity_http::respond(status, &id, body),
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
    if status == StatusCode::ACCEPTED {
        match CommandAudit::start_for(COMMAND, &id, peer, &Method::PATCH, &uri, &input.fields).await
        {
            Ok(audit) => {
                if audit.finish(None, status.as_u16(), &body).await.is_err() {
                    tracing::error!("Database server Activity completion failed");
                }
            }
            Err(_) => {
                tracing::error!("Database close Activity could not be recorded");
            }
        }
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
        if let Some(answer) = replay_kind(server_close::KIND, &mut tx, &replay, id).await? {
            return Ok(answer);
        }
        Some(replay)
    } else {
        None
    };
    if let Err(answer) = server_close::validate(body) {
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
