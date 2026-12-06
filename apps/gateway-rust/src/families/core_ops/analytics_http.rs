use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, error, gateway_db},
    credential_admission::{self, Operation, Request},
    public_http::{self, CommandAudit, PublicInput, validation_error},
};

const UPDATE: &str = "analytics:update";

pub(super) async fn update(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let id = activity_http::request_id(&headers);
    let response = laravel::task::spawn(run_update(peer, uri, headers, bytes, id.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            UPDATE,
            &id,
            Err(std::io::Error::other("Analytics update admission task failed").into()),
        )
    })
}

async fn run_update(
    peer: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    id: String,
) -> Response {
    let input = match PublicInput::from_http(&headers, &uri, bytes) {
        Ok(input) => input,
        Err(answer) => {
            return CommandAudit::refuse_unparsed(
                UPDATE,
                &id,
                peer,
                &laravel::axum::http::Method::POST,
                &uri,
                answer,
            )
            .await;
        }
    };
    let audit = match CommandAudit::start(UPDATE, &id, peer, &uri, &input.fields).await {
        Ok(audit) => audit,
        Err(error) => return activity_http::gateway_response(UPDATE, &id, Err(error)),
    };
    let (status, body, _) = prepare(peer, &headers, input, &id)
        .await
        .unwrap_or_else(|_| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Analytics update Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

fn version(fields: &Value) -> Result<&str, Answer> {
    let value = &fields["version"];
    if value.is_null()
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(serde_json::Map::is_empty)
    {
        return Err(validation_error(
            "version",
            "The version field is required.",
        ));
    }
    let Some(value) = value.as_str() else {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"version":["The version field must be a string.", "The version field format is invalid."]}),
        ));
    };
    if !valid_version(value) {
        return Err(validation_error(
            "version",
            "The version field format is invalid.",
        ));
    }
    Ok(value)
}

pub(crate) fn valid_version(version: &str) -> bool {
    let mut parts = version.split('.');
    for part in parts.by_ref().take(3) {
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) {
            return false;
        }
    }
    version.matches('.').count() == 2 && parts.next().is_none()
}

async fn prepare(
    peer: SocketAddr,
    headers: &HeaderMap,
    input: PublicInput,
    id: &str,
) -> laravel::Result<Answer> {
    let consumer = match activity_http::active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&consumer).await? {
        return Ok(answer);
    }
    let replay = match public_http::operation_identity(headers, &input.bytes, &json!([])) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, "analytics.update", identity, id).await?
        {
            return Ok(answer);
        }
    }
    let version = match version(&input.fields) {
        Ok(version) => version,
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: consumer.id,
        replay,
        operation: Operation::AnalyticsUpdate {
            version: version.to_owned(),
        },
    })
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "analytics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    }))
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("analytics:update");
