//! Private entry points for the PHP Gateway's admitted Conn provider work.
//! Only the Gateway's Unix listener supplies PhpIngress.
use crate::firewall_ingress::PhpIngress;
use laravel::{
    axum::{Extension, Json, extract::rejection::JsonRejection, http::StatusCode},
    crypt,
    routing::Routing,
    time::Timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Pairing, Receipt, RevocationError,
    attempt::{self, Effect},
    http::{Conn, Failure, PairingRequest},
};

pub(in crate::families::conn_tasks) fn register(routing: &mut Routing) {
    routing.api(|router| {
        router.post("/v1/private/conn/pairing-create", pairing_create);
        router.post("/v1/private/conn/terminal-attempt", terminal_attempt);
        router.post("/v1/private/conn/retire-attempts", retire_attempts);
        router.post("/v1/private/conn/session-hold/link", hold_link);
        router.post("/v1/private/conn/session-hold/redeem", hold_redeem);
        router.post("/v1/private/conn/pairing-revoke", pairing_revoke);
        router.post(
            "/v1/private/conn/gateway-sessions-revoke",
            gateway_sessions_revoke,
        );
    });
}

// Registered only on the private engine worker socket, with its Unix peer UID check.
pub(in crate::families::conn_tasks) fn register_worker(routing: &mut Routing) {
    routing.routes(|router| {
        router.post("/engine/conn/gateway-sessions-revoke", admitted_cleanup);
        router.post("/engine/conn/pairing-create", admitted_pairing);
        router.post("/engine/conn/pairing-revoke", admitted_revocation);
        router.post("/engine/conn/terminal-attempt", worker_terminal);
        router.post("/engine/conn/retire-attempts", worker_retire);
    });
}

async fn worker_terminal(input: Body<AttemptOwner>) -> Response {
    let owner = body(input)?;
    attempt::terminal(owner.operation_id, &owner.run)
        .await
        .map(Json)
}

async fn worker_retire(input: Body<AttemptOwner>) -> Result<StatusCode, StatusCode> {
    let owner = body(input)?;
    attempt::retire(owner.operation_id, &owner.run).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn admitted_cleanup(input: Body<AttemptOwner>) -> Response {
    let owner = body(input)?;
    let db = crate::activity_http::gateway_db().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let request = db.query("select json_object(
        'operation_id', id, 'run', json_extract(state,'$.swamp_run_id'),
        'server', json_object('url', json_extract(input,'$.intent.url'),
            'admin_session', json_extract(state,'$.engine.conn_admin_snapshot')),
        'labels', json_extract(input,'$.intent.labels'), 'revision', json_extract(input,'$.intent.revision'))
        from operations where id = ? and kind = 'conn.gateway_sessions_revoke'
        and json_extract(state,'$.engine.conn_public_admission') = 1
        and json_extract(state,'$.swamp_run_id') = ?")
        .bind(owner.operation_id).bind(&owner.run).scalar::<String>().await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::CONFLICT)?;
    execute_cleanup(provider_request(&request)?).await
}

async fn admitted_pairing(input: Body<AttemptOwner>) -> Response {
    let owner = body(input)?;
    let db = crate::activity_http::gateway_db().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let request = db.query("select json_object(
        'run', json_extract(state,'$.swamp_run_id'),
        'owner', json_object('operation_id', id, 'environment_id', json_extract(input,'$.conn_environment_id'),
            'pairing_id', target_id, 'caller_node_id', json_extract(input,'$.caller_node_id')),
        'server', json_object('url', json_extract(input,'$.intent.url'),
            'admin_session', json_extract(state,'$.engine.conn_admin_snapshot')),
        'label', json_extract(input,'$.intent.label'),
        'scopes', json_extract(input,'$.intent.request_body') -> '$.scopes',
        'session_ttl', json_extract(json_extract(input,'$.intent.request_body'), '$.sessionTtl'))
        from operations where id = ? and kind = 'conn.pairing_create'
        and json_extract(state,'$.engine.conn_public_admission') = 1
        and json_extract(state,'$.swamp_run_id') = ?")
        .bind(owner.operation_id).bind(&owner.run).scalar::<String>().await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::CONFLICT)?;
    issue(provider_request(&request)?, Purpose::Pairing).await
}

async fn admitted_revocation(input: Body<AttemptOwner>) -> Response {
    let owner = body(input)?;
    let db = crate::activity_http::gateway_db().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let request = db.query("select json_object(
        'operation_id', id, 'run', json_extract(state,'$.swamp_run_id'),
        'server', json_object('url', json_extract(input,'$.intent.url'),
            'admin_session', json_extract(state,'$.engine.conn_admin_snapshot')),
        'pairings', json_extract(input,'$.intent.pairings'), 'links', json_extract(input,'$.intent.links'))
        from operations where id = ? and kind = 'conn.pairing_revoke'
        and json_extract(state,'$.engine.conn_public_admission') = 1
        and json_extract(state,'$.swamp_run_id') = ?")
        .bind(owner.operation_id).bind(&owner.run).scalar::<String>().await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::CONFLICT)?;
    execute_revocation(provider_request(&request)?).await
}

fn provider_request<T: serde::de::DeserializeOwned>(stored: &str) -> Result<T, StatusCode> {
    let mut request: Value = serde_json::from_str(stored).map_err(|_| StatusCode::CONFLICT)?;
    let secret = request["server"]["admin_session"]
        .as_str()
        .ok_or(StatusCode::CONFLICT)?;
    request["server"]["admin_session"] =
        json!(crypt::decrypt_string(secret).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?);
    serde_json::from_value(request).map_err(|_| StatusCode::CONFLICT)
}

type Body<T> = Result<Json<T>, JsonRejection>;
type Response = Result<Json<Value>, StatusCode>;

fn body<T>(input: Body<T>) -> Result<T, StatusCode> {
    input
        .map(|Json(input)| input)
        .map_err(|error| error.status())
}

#[derive(Deserialize)]
struct AttemptOwner {
    operation_id: i64,
    run: String,
}

async fn terminal_attempt(
    Extension(_ingress): Extension<PhpIngress>,
    input: Body<AttemptOwner>,
) -> Response {
    worker_terminal(input).await
}

async fn retire_attempts(
    Extension(_ingress): Extension<PhpIngress>,
    input: Body<AttemptOwner>,
) -> Result<StatusCode, StatusCode> {
    worker_retire(input).await
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
struct PairingOwner {
    operation_id: i64,
    environment_id: i64,
    pairing_id: i64,
    caller_node_id: i64,
}

impl PairingOwner {
    fn valid(&self) -> bool {
        [
            self.operation_id,
            self.environment_id,
            self.pairing_id,
            self.caller_node_id,
        ]
        .into_iter()
        .all(|id| id > 0)
    }
}

#[derive(Deserialize, Serialize, Clone)]
struct Registered {
    url: String,
    admin_session: String,
}

impl Registered {
    fn conn(&self) -> Result<Conn<'_>, StatusCode> {
        Conn::from_registration(&self.url, &self.admin_session)
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)
    }
}

#[derive(Deserialize, Serialize, Clone)]
struct Issue {
    run: String,
    owner: PairingOwner,
    server: Registered,
    label: String,
    scopes: Vec<String>,
    session_ttl: String,
    orbit_held: Option<bool>,
}

#[derive(Deserialize, Serialize)]
struct PrivateCredential {
    owner: PairingOwner,
    purpose: Purpose,
    registered_url: String,
    link_id: String,
    link_expires_at: String,
    credential: String,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Purpose {
    Pairing,
    HoldLink,
    HeldSession,
}

async fn issue(input: Issue, purpose: Purpose) -> Response {
    let effect = match purpose {
        Purpose::Pairing => Effect::Pairing,
        Purpose::HoldLink => Effect::HoldLink,
        Purpose::HeldSession => unreachable!(),
    };
    if !input.owner.valid() || input.session_ttl != "until-revoked" {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    input.server.conn()?;
    let request = input.clone();
    attempt::execute(
        input.owner.operation_id,
        &input.run,
        effect,
        &input,
        || async move { issue_link(request, purpose).await },
    )
    .await
    .map(Json)
}

async fn issue_link(input: Issue, purpose: Purpose) -> Value {
    let Some(conn) = Conn::from_registration(&input.server.url, &input.server.admin_session) else {
        return json!({"error_code": Failure::ResponseInvalid.code()});
    };
    let scopes: Vec<_> = input.scopes.iter().map(String::as_str).collect();
    let intent = PairingRequest {
        label: &input.label,
        scopes: &scopes,
        session_ttl: &input.session_ttl,
        orbit_held: input.orbit_held,
    };
    let link = match conn.pairing_create(&intent).await {
        Ok(link) => link,
        Err(failure) => return json!({"error_code": failure.code()}),
    };
    let output = PrivateCredential {
        owner: input.owner,
        purpose,
        registered_url: input.server.url,
        link_id: link.id,
        link_expires_at: link.expires_at,
        credential: link.credential,
    };
    let ciphertext = match crypt::encrypt(&output) {
        Ok(ciphertext) => ciphertext,
        Err(_) => return json!({"error_code": Failure::PairingUnknown.code()}),
    };
    json!({
        "backend": "issued",
        "pairing_id": output.owner.pairing_id,
        "pairing_link_id": output.link_id,
        "expires_at": output.link_expires_at,
        "private_result": ciphertext,
    })
}

async fn pairing_create(
    Extension(_ingress): Extension<PhpIngress>,
    input: Body<Issue>,
) -> Response {
    issue(body(input)?, Purpose::Pairing).await
}

async fn hold_link(Extension(_ingress): Extension<PhpIngress>, input: Body<Issue>) -> Response {
    issue(body(input)?, Purpose::HoldLink).await
}

#[derive(Deserialize, Serialize, Clone)]
struct Redeem {
    run: String,
    owner: PairingOwner,
    server: Registered,
    private_link: String,
}

async fn hold_redeem(Extension(_ingress): Extension<PhpIngress>, input: Body<Redeem>) -> Response {
    let input = body(input)?;
    let link: PrivateCredential =
        crypt::decrypt(&input.private_link).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if !input.owner.valid()
        || input.owner != link.owner
        || link.purpose != Purpose::HoldLink
        || input.server.url != link.registered_url
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    input.server.conn()?;
    let request = input.clone();
    attempt::execute(
        input.owner.operation_id,
        &input.run,
        Effect::HoldRedeem,
        &input,
        || async move { redeem(request, link).await },
    )
    .await
    .map(Json)
}

async fn redeem(input: Redeem, mut link: PrivateCredential) -> Value {
    let Some(conn) = Conn::from_registration(&input.server.url, &input.server.admin_session) else {
        return json!({"error_code": Failure::ResponseInvalid.code()});
    };
    let held = match conn.session_hold(&link.credential).await {
        Ok(held) => held,
        Err(failure) => return json!({"error_code": failure.code()}),
    };
    let expires_at = held.expires_at(Timestamp::now());
    link.purpose = Purpose::HeldSession;
    link.credential = held.access_token;
    match (expires_at, crypt::encrypt(&link)) {
        (Some(expires_at), Ok(ciphertext)) => json!({
            "backend": "held",
            "pairing_id": link.owner.pairing_id,
            "pairing_link_id": link.link_id,
            "link_expires_at": link.link_expires_at,
            "session_expires_at": expires_at.to_string(),
            "private_result": ciphertext,
        }),
        _ => json!({"error_code": Failure::SessionUnknown.code()}),
    }
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PairingSelector {
    label: String,
    ip_address: String,
    issued_after: String,
    expires_at: String,
    delivered: bool,
    #[serde(default)]
    held: bool,
}

impl PairingSelector {
    fn view(&self) -> Result<Pairing<'_>, StatusCode> {
        let timestamp = |value: &str| {
            value
                .parse::<Timestamp>()
                .map(|at| at.as_millisecond())
                .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
        };
        Ok(Pairing {
            label: &self.label,
            ip_address: &self.ip_address,
            issued_after_ms: timestamp(&self.issued_after)?,
            expires_at_ms: timestamp(&self.expires_at)?,
            delivered: self.delivered,
            held: self.held,
        })
    }
}

#[derive(Deserialize, Serialize, Clone)]
struct Revoke {
    run: String,
    operation_id: i64,
    server: Registered,
    pairings: Vec<PairingSelector>,
    links: Vec<String>,
}

fn revocation_code(failure: RevocationError) -> &'static str {
    match failure {
        RevocationError::Failed => "conn.revocation_failed",
        RevocationError::Unmatched => "conn.revocation_unmatched",
    }
}

fn capture(receipt: Receipt) -> Value {
    let mut data = json!({
        "valid": receipt.error.is_none(),
        "completed": receipt.completed,
        "revoked": receipt.revoked,
    });
    if receipt.error == Some(RevocationError::Unmatched) {
        data["error_code"] = json!(revocation_code(RevocationError::Unmatched));
    }
    data
}

async fn pairing_revoke(
    Extension(_ingress): Extension<PhpIngress>,
    input: Body<Revoke>,
) -> Response {
    execute_revocation(body(input)?).await
}

async fn execute_revocation(input: Revoke) -> Response {
    input.server.conn()?;
    input
        .pairings
        .iter()
        .try_for_each(|selector| selector.view().map(|_| ()))?;
    let request = input.clone();
    attempt::execute(
        input.operation_id,
        &input.run,
        Effect::Revoke,
        &input,
        || async move { revoke(request).await },
    )
    .await
    .map(Json)
}

async fn revoke(input: Revoke) -> Value {
    let pairings = input
        .pairings
        .iter()
        .map(PairingSelector::view)
        .collect::<Result<Vec<_>, _>>();
    let (Ok(pairings), Ok(conn)) = (pairings, input.server.conn()) else {
        return json!({"error_code": revocation_code(RevocationError::Failed)});
    };
    let links: Vec<_> = input.links.iter().map(String::as_str).collect();
    match conn.pairing_revoke(&pairings, &links).await {
        Ok((sessions, links)) => {
            json!({"session_receipt": capture(sessions), "link_receipt": capture(links)})
        }
        Err(failure) => json!({"error_code": revocation_code(failure)}),
    }
}

#[derive(Deserialize, Serialize, Clone)]
struct Cleanup {
    run: String,
    operation_id: i64,
    server: Registered,
    revision: i64,
    labels: Vec<String>,
}

async fn gateway_sessions_revoke(
    Extension(_ingress): Extension<PhpIngress>,
    input: Body<Cleanup>,
) -> Response {
    execute_cleanup(body(input)?).await
}

async fn execute_cleanup(input: Cleanup) -> Response {
    if input.revision <= 0 || input.labels != ["Orbit Gateway"] {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    input.server.conn()?;
    let request = input.clone();
    attempt::execute(
        input.operation_id,
        &input.run,
        Effect::Cleanup,
        &input,
        || async move { cleanup(request).await },
    )
    .await
    .map(Json)
}

async fn cleanup(input: Cleanup) -> Value {
    let Ok(conn) = input.server.conn() else {
        return json!({"error_code": revocation_code(RevocationError::Failed)});
    };
    let labels: Vec<_> = input.labels.iter().map(String::as_str).collect();
    match conn.gateway_sessions_revoke(&labels).await {
        Ok(sessions) if sessions.error.is_none() => json!({
            "revision": input.revision,
            "backend": "revoked",
            "revoked_sessions": sessions.revoked,
        }),
        _ => json!({"error_code": revocation_code(RevocationError::Failed)}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_hold_link_rejects_another_owner_or_origin() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(|config, _| {
                config.app.key = Some(crypt::Encrypter::generate_key(crypt::Cipher::Aes256Cbc));
            })
            .create();
        app.scope(async || {
            let origin = "http://127.0.0.1:1";
            let owner = |id| PairingOwner {
                operation_id: id,
                environment_id: 17,
                pairing_id: 18,
                caller_node_id: 19,
            };
            let private_link = crypt::encrypt(&PrivateCredential {
                owner: owner(16),
                purpose: Purpose::HoldLink,
                registered_url: origin.into(),
                link_id: "fixture-pairing".into(),
                link_expires_at: "2030-01-01T00:00:00Z".into(),
                credential: "fixture-secret".into(),
            })
            .unwrap();
            assert!(!private_link.contains("fixture-secret"));
            for (id, url) in [(20, origin), (16, "http://127.0.0.1:2")] {
                let input = Redeem {
                    run: "engine-16".into(),
                    owner: owner(id),
                    server: Registered {
                        url: url.into(),
                        admin_session: "fixture-admin".into(),
                    },
                    private_link: private_link.clone(),
                };
                let response =
                    hold_redeem(Extension(PhpIngress { fingerprint: None }), Ok(Json(input))).await;
                assert_eq!(response.err(), Some(StatusCode::UNPROCESSABLE_ENTITY));
            }
        })
        .await;
    }
}
