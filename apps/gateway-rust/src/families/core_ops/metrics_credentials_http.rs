use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header::CACHE_CONTROL},
    response::Response,
};
use serde_json::{Value, json};

use super::metrics_credential_admission;
use crate::activity_http::{self, Answer, error, gateway_db};
use crate::credential_admission::{self, Operation, Request};
use crate::public_http::{
    CommandAudit, PublicInput, operation_identity, operation_replay_receipt, strict_body,
};

const COMMAND: &str = "metrics:credentials:reset";

pub(super) async fn reset(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    mut headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    headers.remove("x-orbit-ingress-peer");
    let id = activity_http::request_id(&headers);
    let response = laravel::task::spawn(run(peer, uri, headers, bytes, id.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            COMMAND,
            &id,
            Err(std::io::Error::other("Metrics credential admission task failed").into()),
        )
    })
}

async fn run(peer: SocketAddr, uri: Uri, headers: HeaderMap, bytes: Bytes, id: String) -> Response {
    let input = match PublicInput::from_http(&headers, &uri, bytes) {
        Ok(input) => input,
        Err(answer) => {
            return CommandAudit::refuse_unparsed(
                COMMAND,
                &id,
                peer,
                &laravel::axum::http::Method::POST,
                &uri,
                answer,
            )
            .await;
        }
    };
    let audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &input.fields).await {
        Ok(audit) => audit,
        Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
    };
    let (status, body, _) = prepare(peer, &headers, &input.bytes, &id)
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
        tracing::error!("Metrics credential Activity completion failed");
    }
    response(status, &id, body)
}

fn response(status: StatusCode, id: &str, body: Value) -> Response {
    let mut response = activity_http::respond(status, id, body);
    if status == StatusCode::ACCEPTED {
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store, private"));
    }
    response
}

async fn prepare(
    peer: SocketAddr,
    headers: &HeaderMap,
    bytes: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let consumer = match activity_http::active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&consumer).await? {
        return Ok(answer);
    }
    let replay = match operation_identity(headers, bytes, &json!([])) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) =
            operation_replay_receipt(&mut tx, metrics_credential_admission::KIND, identity, id)
                .await?
        {
            return Ok(answer);
        }
    }
    if let Err(answer) = strict_body(bytes, &[], false) {
        return Ok(answer);
    }
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: consumer.id,
        replay,
        operation: Operation::MetricsCredentialReset {},
    })
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "metrics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    }))
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("metrics:credentials:reset");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_reset_disables_caching() {
        let reply = response(StatusCode::ACCEPTED, "request", json!({}));
        assert_eq!(reply.headers()[CACHE_CONTROL], "no-store, private");
    }

    #[test]
    fn reset_rejects_fields_and_duplicate_keys_before_worker_admission() {
        assert!(strict_body(b"", &[], false).is_ok());
        assert!(strict_body(b" {} ", &[], false).is_ok());
        for (body, reason) in [
            (r#"[]"#, "The request body must be a valid JSON object."),
            (
                r#"{"password":"fixture"}"#,
                "The request body contains unsupported top-level keys.",
            ),
            (
                r#"{"a":1,"\u0061":2}"#,
                "The request body contains duplicate top-level keys.",
            ),
        ] {
            let (status, reply, _) = strict_body(body.as_bytes(), &[], false).unwrap_err();
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(reply["error"]["details"]["body"][0], reason);
            assert!(!reply.to_string().contains("fixture"));
        }
    }

    #[test]
    fn stock_fingerprint_preserves_empty_body_retries_and_canonical_objects() {
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", "rotate-1".parse().unwrap());
        let hash = |body: &[u8]| {
            operation_identity(&headers, body, &json!([]))
                .unwrap()
                .unwrap()
                .fingerprint
        };
        assert_eq!(hash(b"{}"), hash(b" { }"));
        assert_ne!(hash(b""), hash(b"{}"));
        headers.append("idempotency-key", "rotate-2".parse().unwrap());
        assert_eq!(
            operation_identity(&headers, b"", &json!([]))
                .err()
                .unwrap()
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}
