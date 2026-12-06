//! Bounded native revocation against the provider from a signed order.

use std::{collections::HashSet, path::Path, time::Duration};

use futures_util::{stream, SinkExt, StreamExt};
use orbit_executor_core::{
    conn_access::{ErrorCode, LinkReceipt, Receipt, Request, Selection, SessionReceipt},
    conn_selection::{link_receipt, select, valid_id, Pairing, RevocationError, Session, MAX_ROWS},
    order::VerifiedOrder,
};
use reqwest::{
    header::{
        CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_EXTENSIONS, SEC_WEBSOCKET_KEY,
        SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE,
    },
    Client, StatusCode, Url, Version,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_tungstenite::{
    tungstenite::{
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig},
        Message,
    },
    WebSocketStream,
};
use zeroize::Zeroizing;

use crate::{database_run, Failure};

const MAX_SNAPSHOT: usize = 4 * 1024 * 1024;
const MAX_REPLY: usize = 4096;
const REQUEST_ID: &str = "1";
const WORK_TIME: Duration = Duration::from_secs(90);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Secret {
    admin_session: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    session_id: String,
    current: Option<bool>,
    subject: Option<String>,
    issued_at: Option<String>,
    client: Option<ClientIdentity>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientIdentity {
    label: Option<String>,
    ip_address: Option<String>,
}

#[derive(Clone, Copy)]
enum SessionIdentity {
    Optional,
    Required,
}

impl Row {
    fn view(&self, identity: SessionIdentity) -> Result<Session<'_>, Failure> {
        if matches!(identity, SessionIdentity::Required)
            && (self.current.is_none() || self.subject.is_none() || self.client.is_none())
        {
            return Err(failed());
        }
        let issued_at_ms = self
            .issued_at
            .as_deref()
            .map(|value| {
                if !value.ends_with('Z') {
                    return Err(failed());
                }
                chrono::DateTime::parse_from_rfc3339(value)
                    .map(|date| date.timestamp_millis())
                    .map_err(|_| failed())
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

fn failed() -> Failure {
    Failure::new(
        "conn.revocation_failed",
        "the provider did not confirm the requested revocation",
    )
}

/// Execute one revocation selection. The credential opens only for this signed order.
///
/// # Errors
///
/// Returns `conn.revocation_failed` when the signed input or the provider's response is invalid.
pub fn revoke_access(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let mut input = order.input().clone();
    input.as_object_mut().ok_or_else(failed)?.remove("sealed");
    let request = serde_json::from_value::<Request>(input).map_err(|_| failed())?;
    let Secret { admin_session } = database_run::secret(order, key).map_err(|_| failed())?;
    let token = Zeroizing::new(admin_session);
    let provider = Provider::new(&request.url, &token)?;
    if request.environment_id <= 0 {
        return Err(failed());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| failed())?;
    let receipt = runtime.block_on(provider.revoke(request.environment_id, &request.selection))?;
    serde_json::to_value(receipt).map_err(|_| failed())
}

struct Provider<'a> {
    base: String,
    token: &'a str,
    http: Client,
}

impl<'a> Provider<'a> {
    fn new(base: &str, token: &'a str) -> Result<Self, Failure> {
        let url = Url::parse(base).map_err(|_| failed())?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || token.is_empty()
            || token.len() > 16384
            || !token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(failed());
        }
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| failed())?;
        Ok(Self {
            base: url.as_str().trim_end_matches('/').to_owned(),
            token,
            http,
        })
    }

    async fn inventory(&self) -> Result<Vec<Row>, Failure> {
        timeout(Duration::from_secs(15), self.snapshot())
            .await
            .map_err(|_| failed())?
    }

    async fn snapshot(&self) -> Result<Vec<Row>, Failure> {
        let mut url = Url::parse(&format!("{}/ws", self.base)).map_err(|_| failed())?;
        url.query_pairs_mut()
            .append_pair("orchestrationProtocol", "2");
        // The WebSocket library traces raw handshake requests. Upgrade with the same HTTP client
        // that carries redacted Authorization headers, then use the WebSocket framing library.
        let key = generate_key();
        let response = self
            .http
            .get(url)
            .version(Version::HTTP_11)
            .bearer_auth(self.token)
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, "websocket")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .header(SEC_WEBSOCKET_KEY, &key)
            .send()
            .await
            .map_err(|_| failed())?;
        let headers = response.headers();
        let upgrade = headers.get(UPGRADE).and_then(|value| value.to_str().ok());
        let accepted = headers
            .get(SEC_WEBSOCKET_ACCEPT)
            .and_then(|value| value.to_str().ok());
        let connection_upgrade = headers
            .get_all(CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
            });
        if response.status() != StatusCode::SWITCHING_PROTOCOLS
            || !connection_upgrade
            || !upgrade.is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
            || accepted != Some(derive_accept_key(key.as_bytes()).as_str())
            || headers.contains_key(SEC_WEBSOCKET_PROTOCOL)
            || headers.contains_key(SEC_WEBSOCKET_EXTENSIONS)
        {
            return Err(failed());
        }
        let upgraded = response.upgrade().await.map_err(|_| failed())?;
        let config = WebSocketConfig::default()
            .max_frame_size(Some(MAX_SNAPSHOT))
            .max_message_size(Some(MAX_SNAPSHOT));
        let mut socket =
            WebSocketStream::from_raw_socket(upgraded, Role::Client, Some(config)).await;
        let frame = json!({"_tag":"Request", "id":REQUEST_ID, "tag":"subscribeAuthAccess", "payload":{}, "headers":[]});
        socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .map_err(|_| failed())?;
        while let Some(message) = socket.next().await {
            match message.map_err(|_| failed())? {
                Message::Text(text) => match decode(&text)? {
                    Some(rows) => return Ok(rows),
                    None => socket
                        .send(Message::Text(r#"{"_tag":"Pong"}"#.into()))
                        .await
                        .map_err(|_| failed())?,
                },
                // Tungstenite queues the protocol Pong with the matching payload.
                Message::Ping(_) => socket.flush().await.map_err(|_| failed())?,
                Message::Pong(_) => (),
                Message::Close(_) | Message::Binary(_) | Message::Frame(_) => return Err(failed()),
            }
        }
        Err(failed())
    }

    async fn revoke(&self, environment_id: i64, selection: &Selection) -> Result<Receipt, Failure> {
        let deadline = Instant::now() + WORK_TIME;
        match selection {
            Selection::GatewayCleanup { revision, label } if *revision > 0 && !label.is_empty() => {
                let rows = self.inventory().await?;
                let sessions = views(&rows, SessionIdentity::Optional)?;
                let selected = select(&sessions, &[label], &[]).map_err(|_| failed())?;
                let replies = self
                    .revocations(
                        &selected.session_ids,
                        "/api/auth/clients/revoke",
                        "sessionId",
                        deadline,
                    )
                    .await;
                let receipt = selected.session_receipt(&replies);
                if receipt.error.is_some() {
                    return Err(failed());
                }
                Ok(Receipt::GatewayCleanup {
                    environment_id,
                    revision: *revision,
                    revoked_sessions: receipt.revoked,
                })
            }
            Selection::Pairing {
                subject_node_id,
                pairings,
                links,
            } if *subject_node_id > 0 => {
                self.revoke_pairings(environment_id, *subject_node_id, pairings, links, deadline)
                    .await
            }
            _ => Err(failed()),
        }
    }

    async fn revoke_pairings(
        &self,
        environment_id: i64,
        subject_node_id: i64,
        pairings: &[orbit_executor_core::conn_access::Pairing],
        links: &[String],
        deadline: Instant,
    ) -> Result<Receipt, Failure> {
        let mut ids = HashSet::new();
        let mut link_ids = HashSet::new();
        if pairings.is_empty()
            || pairings.len() > MAX_ROWS
            || links.len() > MAX_ROWS
            || pairings
                .iter()
                .any(|pairing| pairing.id <= 0 || !ids.insert(pairing.id))
            || links.iter().any(|id| !valid_id(id) || !link_ids.insert(id))
        {
            return Err(failed());
        }
        let selectors: Vec<_> = pairings
            .iter()
            .map(|pairing| Pairing {
                label: &pairing.label,
                ip_address: &pairing.ip_address,
                issued_after_ms: pairing.issued_after_ms,
                expires_at_ms: pairing.expires_at_ms,
                delivered: pairing.delivered,
                held: pairing.held,
            })
            .collect();
        let rows = self.inventory().await?;
        let identity = if selectors.iter().any(|pairing| pairing.held) {
            SessionIdentity::Required
        } else {
            SessionIdentity::Optional
        };
        let rows = views(&rows, identity)?;
        let selected = match select(&rows, &[], &selectors) {
            Ok(selected) => selected,
            Err(RevocationError::Unmatched) => {
                return Ok(Receipt::Pairing {
                    environment_id,
                    subject_node_id,
                    session_receipt: None,
                    link_receipt: None,
                    error_code: Some(ErrorCode::Unmatched),
                })
            }
            Err(_) => return Err(failed()),
        };
        let links: Vec<_> = links.iter().map(String::as_str).collect();
        let (session_replies, link_replies) = tokio::join!(
            self.revocations(
                &selected.session_ids,
                "/api/auth/clients/revoke",
                "sessionId",
                deadline
            ),
            self.revocations(&links, "/api/auth/pairing-links/revoke", "id", deadline),
        );
        let sessions = selected.session_receipt(&session_replies);
        let links = link_receipt(&link_replies);
        let error_code = match (sessions.error, links.error) {
            (Some(RevocationError::Unmatched), _) => Some(ErrorCode::Unmatched),
            (None, None) => None,
            _ => Some(ErrorCode::Failed),
        };
        Ok(Receipt::Pairing {
            environment_id,
            subject_node_id,
            session_receipt: Some(SessionReceipt {
                valid: sessions.error.is_none(),
                revoked: sessions.revoked,
                error_code: match sessions.error {
                    Some(RevocationError::Unmatched) => Some(ErrorCode::Unmatched),
                    Some(_) => Some(ErrorCode::Failed),
                    None => None,
                },
            }),
            link_receipt: Some(LinkReceipt {
                valid: links.error.is_none(),
                completed: links.completed,
            }),
            error_code,
        })
    }

    async fn revocations(
        &self,
        ids: &[&str],
        path: &str,
        key: &str,
        deadline: Instant,
    ) -> Vec<Option<bool>> {
        stream::iter(ids.iter().map(|id| async move {
            if Instant::now() >= deadline {
                return None;
            }
            timeout_at(deadline, self.post(path, key, id))
                .await
                .ok()
                .flatten()
        }))
        .buffered(8)
        .collect()
        .await
    }

    async fn post(&self, path: &str, key: &str, id: &str) -> Option<bool> {
        #[derive(Deserialize)]
        struct Revoked {
            revoked: bool,
        }
        let mut response = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(self.token)
            .json(&json!({key:id}))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(chunk) = response.chunk().await.ok()? {
            if chunk.len() > MAX_REPLY - bytes.len() {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice::<Revoked>(&bytes)
            .ok()
            .map(|receipt| receipt.revoked)
    }
}

fn views(rows: &[Row], identity: SessionIdentity) -> Result<Vec<Session<'_>>, Failure> {
    // Without an identified authenticating session the selector cannot distinguish it from stale access.
    if rows.iter().filter(|row| row.current == Some(true)).count() != 1 {
        return Err(failed());
    }
    rows.iter().map(|row| row.view(identity)).collect()
}

fn decode(text: &str) -> Result<Option<Vec<Row>>, Failure> {
    let frame: Value = serde_json::from_str(text).map_err(|_| failed())?;
    if frame["_tag"] == "Ping" {
        return Ok(None);
    }
    let snapshot = &frame["values"][0];
    if frame["_tag"] != "Chunk"
        || frame["requestId"] != REQUEST_ID
        || snapshot["type"] != "snapshot"
        || snapshot["version"] != 1
    {
        return Err(failed());
    }
    let rows = snapshot["payload"]["clientSessions"]
        .as_array()
        .filter(|rows| rows.len() <= MAX_ROWS)
        .ok_or_else(failed)?;
    rows.iter()
        .map(|row| Row::deserialize(row).map_err(|_| failed()))
        .collect::<Result<_, _>>()
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_the_snapshot_to_the_subscription_and_keeps_the_current_session() {
        let mut frame = json!({"_tag":"Chunk", "requestId":REQUEST_ID, "values":[{
            "type":"snapshot", "version":1, "payload":{"clientSessions":[
                {"sessionId":"current", "current":true, "client":{"label":"Gateway"}},
                {"sessionId":"old", "current":false, "client":{"label":"Gateway"}},
                {"sessionId":"backup", "current":false, "client":{"label":"Gateway backup"}},
            ]},
        }]});
        let inventory = decode(&frame.to_string())
            .expect("fixture reply is valid")
            .expect("fixture reply is valid");
        let rows = views(&inventory, SessionIdentity::Optional).expect("fixture reply is valid");
        assert_eq!(
            select(&rows, &["Gateway"], &[])
                .expect("fixture reply is valid")
                .session_ids,
            ["old"]
        );
        assert!(decode(r#"{"_tag":"Ping"}"#)
            .expect("fixture reply is valid")
            .is_none());
        frame["requestId"] = json!("another");
        assert!(decode(&frame.to_string()).is_err());
        frame["requestId"] = json!(REQUEST_ID);
        frame["values"][0]["version"] = json!(2);
        assert!(decode(&frame.to_string()).is_err());
    }

    #[test]
    fn requires_a_single_identified_current_session() {
        let inventory = r#"[{"sessionId":"one","current":false}]"#;
        let rows: Vec<Row> = serde_json::from_str(inventory).expect("fixture reply is valid");
        assert!(views(&rows, SessionIdentity::Optional).is_err());
        let inventory =
            r#"[{"sessionId":"one","current":true},{"sessionId":"two","current":true}]"#;
        let rows: Vec<Row> = serde_json::from_str(inventory).expect("fixture reply is valid");
        assert!(views(&rows, SessionIdentity::Optional).is_err());
    }
}
