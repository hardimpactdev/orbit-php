//! Conn provider work after Gateway admission. Secret-bearing replies have no
//! public serialization or Debug implementation.
use futures_util::StreamExt;
use laravel::{
    http::client,
    time::{Timestamp, ToSpan},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::process::Stdio;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use super::{MAX_ROWS, Pairing, Receipt, RevocationError, Session, link_receipt, select, valid_id};

const MAX_REPLY: usize = 4 * 1024 * 1024;
const MAX_SECRET: usize = 16384;
const READER: &str = include_str!(
    "../../../../../../swamp/extensions/behaviors/operations/conn-revocation/read_sessions.ts"
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::families::conn_tasks) enum Failure {
    PairingUnknown,
    SessionRejected,
    RequestRefused,
    ResponseInvalid,
    RedeemRefused,
    SessionUnknown,
}

impl Failure {
    pub(in crate::families::conn_tasks) fn code(self) -> &'static str {
        match self {
            Self::PairingUnknown => "conn.pairing_outcome_unknown",
            Self::SessionRejected => "conn.session_rejected",
            Self::RequestRefused => "conn.request_refused",
            Self::ResponseInvalid => "conn.response_invalid",
            Self::RedeemRefused => "conn.redeem_refused",
            Self::SessionUnknown => "conn.session_outcome_unknown",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::families::conn_tasks) struct PairingRequest<'a> {
    pub label: &'a str,
    pub scopes: &'a [&'a str],
    pub session_ttl: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orbit_held: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::families::conn_tasks) struct IssuedPairing {
    pub id: String,
    pub expires_at: String,
    pub credential: String,
    label: String,
}

#[derive(Deserialize)]
pub(in crate::families::conn_tasks) struct HeldSession {
    pub access_token: String,
    token_type: String,
    expires_in: u64,
    scope: String,
}

impl HeldSession {
    pub(in crate::families::conn_tasks) fn expires_at(&self, now: Timestamp) -> Option<Timestamp> {
        now.checked_add(i64::try_from(self.expires_in).ok()?.seconds())
            .ok()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientSession {
    session_id: String,
    #[serde(default, deserialize_with = "present")]
    current: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    subject: Option<String>,
    issued_at: Option<String>,
    client: Option<ClientIdentity>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientIdentity {
    label: Option<String>,
    ip_address: Option<String>,
}

impl ClientSession {
    fn view(&self, held: bool) -> Result<Session<'_>, RevocationError> {
        if held && (self.current.is_none() || self.subject.is_none() || self.client.is_none()) {
            return Err(RevocationError::Failed);
        }
        let issued_at_ms = self
            .issued_at
            .as_deref()
            .map(|value| {
                if !value.ends_with('Z') {
                    return Err(RevocationError::Failed);
                }
                value
                    .parse::<Timestamp>()
                    .map(|at| at.as_millisecond())
                    .map_err(|_| RevocationError::Failed)
            })
            .transpose()?;
        Ok(Session {
            id: &self.session_id,
            current: self.current.unwrap_or_default(),
            subject: self.subject.as_deref().unwrap_or_default(),
            label: self
                .client
                .as_ref()
                .and_then(|client| client.label.as_deref()),
            ip_address: self
                .client
                .as_ref()
                .and_then(|client| client.ip_address.as_deref()),
            issued_at_ms,
        })
    }
}

#[derive(Deserialize)]
struct Revoked {
    revoked: bool,
}

enum Reply<T> {
    Valid(T),
    Refused(u16),
    Invalid,
    Lost,
}

fn request(url: String) -> client::PendingRequest {
    client::post(url)
        .timeout(10.seconds())
        .configure_transport(|transport| {
            transport
                .redirect(client::reqwest::redirect::Policy::none())
                .retry(client::reqwest::retry::never())
                .no_proxy()
        })
}

async fn reply<T: DeserializeOwned>(request: client::PendingRequest) -> Reply<T> {
    let Ok(response) = request.stream().await else {
        return Reply::Lost;
    };
    let status = response.status();
    if !status.is_success() {
        return Reply::Refused(status.as_u16());
    }
    let mut body = Vec::new();
    let mut chunks = response.chunks();
    while let Some(chunk) = chunks.next().await {
        let Ok(chunk) = chunk else { return Reply::Lost };
        if body.len() + chunk.len() > MAX_REPLY {
            return Reply::Invalid;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_or(Reply::Invalid, Reply::Valid)
}

fn secret(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_SECRET
}

pub(in crate::families::conn_tasks) struct Conn<'a> {
    base: String,
    admin: &'a str,
}

impl<'a> Conn<'a> {
    /// The base and token come from the same authorized registration snapshot.
    pub(in crate::families::conn_tasks) fn from_registration(
        base: &str,
        admin: &'a str,
    ) -> Option<Self> {
        let parsed = client::reqwest::Url::parse(base).ok()?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || !secret(admin)
            || !admin.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return None;
        }
        Some(Self {
            base: parsed.as_str().trim_end_matches('/').to_owned(),
            admin,
        })
    }

    pub(super) async fn shell<T: DeserializeOwned>(&self) -> Result<T, &'static str> {
        let request = client::get(format!("{}/api/orchestration/shell", self.base))
            .token(self.admin)
            .header("x-t3-orchestration-protocol", "2")
            .configure_transport(|transport| {
                transport
                    .redirect(client::reqwest::redirect::Policy::none())
                    .retry(client::reqwest::retry::never())
                    .no_proxy()
            });
        match reply(request).await {
            Reply::Valid(shell) => Ok(shell),
            Reply::Refused(401) => Err("conn.session_rejected"),
            Reply::Refused(_) => Err("conn.request_refused"),
            Reply::Invalid => Err("conn.response_invalid"),
            Reply::Lost => Err("conn.server_unreachable"),
        }
    }

    fn post(&self, path: &str) -> client::PendingRequest {
        request(format!("{}{path}", self.base))
    }

    pub(in crate::families::conn_tasks) async fn pairing_create(
        &self,
        intent: &PairingRequest<'_>,
    ) -> Result<IssuedPairing, Failure> {
        if intent.label.is_empty() || intent.label.encode_utf16().count() > 1024 {
            return Err(Failure::ResponseInvalid);
        }
        let call = self
            .post("/api/auth/pairing-token")
            .token(self.admin)
            .json(intent);
        match reply::<IssuedPairing>(call).await {
            Reply::Valid(link)
                if valid_id(&link.id)
                    && link.expires_at.parse::<Timestamp>().is_ok()
                    && secret(&link.credential)
                    && link.label == intent.label
                    && [&link.id, &link.expires_at].into_iter().all(|value| {
                        !value.contains(&link.credential) && !value.contains(self.admin)
                    }) =>
            {
                Ok(link)
            }
            Reply::Valid(_) | Reply::Invalid => Err(Failure::ResponseInvalid),
            Reply::Refused(401) => Err(Failure::SessionRejected),
            Reply::Refused(_) => Err(Failure::RequestRefused),
            Reply::Lost => Err(Failure::PairingUnknown),
        }
    }

    /// The caller records the exact issued link in private storage before
    /// consuming it. An uncertain redemption requires revocation by label.
    pub(in crate::families::conn_tasks) async fn session_hold(
        &self,
        credential: &str,
    ) -> Result<HeldSession, Failure> {
        let call = self.post("/oauth/token").form([
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            (
                "subject_token_type",
                "urn:t3:params:oauth:token-type:environment-bootstrap",
            ),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("subject_token", credential),
        ]);
        match reply::<HeldSession>(call).await {
            Reply::Valid(held)
                if secret(&held.access_token)
                    && held.token_type == "Bearer"
                    && held.expires_in > 0
                    && held.expires_at(Timestamp::now()).is_some()
                    && !held.scope.is_empty()
                    && [held.access_token.as_str(), credential, self.admin]
                        .into_iter()
                        .all(|value| !held.scope.contains(value)) =>
            {
                Ok(held)
            }
            Reply::Refused(_) => Err(Failure::RedeemRefused),
            Reply::Valid(_) | Reply::Invalid | Reply::Lost => Err(Failure::SessionUnknown),
        }
    }

    async fn inventory(&self) -> Result<Vec<ClientSession>, RevocationError> {
        // Reuse the stock upstream websocket protocol. Credentials go over
        // stdin and never appear in the child command line or its environment.
        let (reader, _) = READER
            .split_once("if (import.meta.main)")
            .ok_or(RevocationError::Failed)?;
        let script = format!(
            "{reader}\nconst [url, token] = await new Response(Deno.stdin.readable).json();\nconsole.log(JSON.stringify(await readSessions(url, token)));"
        );
        let input =
            serde_json::to_vec(&[&self.base, self.admin]).map_err(|_| RevocationError::Failed)?;
        let mut child = Command::new("deno")
            .args(["eval", "--ext=ts", "--no-config", &script])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| RevocationError::Failed)?;
        let mut stdin = child.stdin.take().ok_or(RevocationError::Failed)?;
        let stdout = child.stdout.take().ok_or(RevocationError::Failed)?;
        let data = timeout(Duration::from_secs(15), async {
            stdin.write_all(&input).await.ok()?;
            drop(stdin);
            let mut data = Vec::new();
            stdout
                .take((MAX_REPLY + 1) as u64)
                .read_to_end(&mut data)
                .await
                .ok()?;
            if data.len() > MAX_REPLY || !child.wait().await.ok()?.success() {
                return None;
            }
            Some(data)
        })
        .await
        .ok()
        .flatten()
        .ok_or(RevocationError::Failed)?;
        serde_json::from_slice(&data).map_err(|_| RevocationError::Failed)
    }

    async fn revoke(call: client::PendingRequest) -> Option<bool> {
        match reply::<Revoked>(call).await {
            Reply::Valid(receipt) => Some(receipt.revoked),
            _ => None,
        }
    }

    async fn revocations(&self, ids: &[&str], path: &str, key: &str) -> Vec<Option<bool>> {
        let calls: Vec<_> = ids
            .iter()
            .map(|id| {
                self.post(path)
                    .token(self.admin)
                    .json(serde_json::json!({key: id}))
            })
            .collect();
        futures_util::stream::iter(calls)
            .map(Self::revoke)
            .buffered(8)
            .collect()
            .await
    }

    async fn revoke_selected(
        &self,
        labels: &[&str],
        pairings: &[Pairing<'_>],
        links: &[&str],
    ) -> Result<(Receipt, Receipt), RevocationError> {
        if links.len() > MAX_ROWS || links.iter().any(|id| !valid_id(id)) {
            return Err(RevocationError::Failed);
        }
        let inventory = self.inventory().await?;
        let held = pairings.iter().any(|pairing| pairing.held);
        let rows = inventory
            .iter()
            .map(|session| session.view(held))
            .collect::<Result<Vec<_>, _>>()?;
        let selection = select(&rows, labels, pairings)?;
        let sessions = self.revocations(
            &selection.session_ids,
            "/api/auth/clients/revoke",
            "sessionId",
        );
        let links = self.revocations(links, "/api/auth/pairing-links/revoke", "id");
        let (sessions, links) = tokio::join!(sessions, links);
        Ok((selection.session_receipt(&sessions), link_receipt(&links)))
    }

    pub(in crate::families::conn_tasks) async fn pairing_revoke(
        &self,
        pairings: &[Pairing<'_>],
        links: &[&str],
    ) -> Result<(Receipt, Receipt), RevocationError> {
        self.revoke_selected(&[], pairings, links).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    const PROVIDER: &str = include_str!("../../../../swamp/conn/paired/provider.ts");

    #[test]
    fn held_revocation_requires_complete_client_rows() {
        let complete = serde_json::json!({
            "sessionId": "held", "current": false, "subject": "orbit-held-session",
            "client": {"label": "Held"}
        });
        for field in ["current", "subject", "client"] {
            let mut row = complete.clone();
            row.as_object_mut().unwrap().remove(field);
            let client: ClientSession = serde_json::from_value(row).unwrap();
            assert!(client.view(false).is_ok());
            assert!(matches!(client.view(true), Err(RevocationError::Failed)));
        }
    }

    #[tokio::test]
    async fn conn_provider_boundary() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        app.scope(async || exercise_provider().await).await;
    }

    async fn exercise_provider() {
        let mut provider = Command::new("deno")
            .args(["eval", "--ext=ts", "--no-config", PROVIDER])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start disposable provider");
        let mut lines = BufReader::new(provider.stdout.take().unwrap()).lines();
        let port = timeout(Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let url = format!("http://127.0.0.1:{port}");
        let conn = Conn::from_registration(&url, "fixture-admin-token").unwrap();
        let intent = |label, orbit_held| PairingRequest {
            label,
            scopes: &["orchestration:read"],
            session_ttl: "until-revoked",
            orbit_held,
        };
        let link = conn.pairing_create(&intent("Phone", None)).await.unwrap();
        assert_eq!(link.id, "fixture-pairing");
        assert!(link.credential == "fixture-link-credential");
        assert_eq!(
            conn.pairing_create(&intent("Malformed", None)).await.err(),
            Some(Failure::ResponseInvalid)
        );
        assert_eq!(
            conn.pairing_create(&intent("Redirect", None)).await.err(),
            Some(Failure::RequestRefused)
        );
        assert_eq!(
            conn.pairing_create(&intent("Ambiguous", None)).await.err(),
            Some(Failure::PairingUnknown)
        );
        let bad_admin = Conn::from_registration(&url, "wrong-token").unwrap();
        assert_eq!(
            bad_admin.pairing_create(&intent("Phone", None)).await.err(),
            Some(Failure::SessionRejected)
        );

        let hold_link = conn
            .pairing_create(&intent("Held", Some(true)))
            .await
            .unwrap();
        let held = conn.session_hold(&hold_link.credential).await.unwrap();
        assert!(held.access_token == "fixture-held-session");
        let now: Timestamp = "2030-01-01T00:00:00Z".parse().unwrap();
        assert_eq!(
            held.expires_at(now).unwrap().as_second() - now.as_second(),
            3600
        );
        assert_eq!(
            conn.session_hold(&hold_link.credential).await.err(),
            Some(Failure::SessionUnknown)
        );
        let (sessions, links) = conn
            .pairing_revoke(
                &[Pairing {
                    label: "Phone",
                    ip_address: "192.0.2.1",
                    issued_after_ms: 0,
                    expires_at_ms: 1,
                    delivered: true,
                    held: false,
                }],
                &[&link.id],
            )
            .await
            .unwrap();
        assert_eq!((sessions.revoked, sessions.error), (1, None));
        assert_eq!((links.revoked, links.error), (1, None));
        let (sessions, _) = conn
            .pairing_revoke(
                &[Pairing {
                    label: "Held",
                    ip_address: "192.0.2.1",
                    issued_after_ms: 0,
                    expires_at_ms: 1,
                    delivered: true,
                    held: true,
                }],
                &[],
            )
            .await
            .unwrap();
        assert_eq!((sessions.revoked, sessions.error), (1, None));
        let counts = client::get(format!("{url}/counts"))
            .token(conn.admin)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .unwrap();
        assert_eq!(counts["/api/auth/pairing-token"], 6);
        assert_eq!(counts["/oauth/token"], 2);
        assert_eq!(counts["/api/auth/clients/revoke"], 2);
        assert_eq!(counts["/api/auth/pairing-links/revoke"], 1);
        assert!(counts.get("/unexpected").is_none());
        provider.kill().await.unwrap();
        provider.wait().await.unwrap();
    }
}
