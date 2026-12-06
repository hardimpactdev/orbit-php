//! Admission and Activity share PHP's relay budget. The worker receives the same
//! absolute cutoff so dropping the public socket cannot authorize a late write.
use std::{net::SocketAddr, time::Duration};

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, rejection::BytesRejection},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    activity_http::{Answer, error, request_id, respond},
    engine::now_ms,
    public_http::{CommandAudit, PublicInput, report_failure},
};

use super::{create_alias, destroy_alias, renew};

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Deadline(i64);

impl Deadline {
    fn from_headers(headers: &HeaderMap) -> Self {
        let latest = now_ms() + 14_750;
        Self(
            headers
                .get("x-orbit-admission-deadline-ms")
                .map_or(latest, |value| {
                    value
                        .to_str()
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0)
                })
                .min(latest),
        )
    }

    pub(crate) fn remaining(self) -> Duration {
        Duration::from_millis(self.0.saturating_sub(now_ms()).try_into().unwrap_or(0))
    }

    pub(in crate::families::conn_tasks) fn check(self) -> laravel::Result<()> {
        if self.remaining().is_zero() {
            return Err(laravel::abort_with(503, "conn.gateway_unavailable"));
        }
        Ok(())
    }
    pub(in crate::families::conn_tasks) async fn commit(
        self,
        tx: laravel::db::AnyTransaction<'_>,
    ) -> laravel::Result<()> {
        self.check()?;
        tx.commit().await
    }
}

pub(super) type Subject = (&'static str, i64, Option<i64>);

pub(super) struct Request<'a> {
    pub peer: SocketAddr,
    pub selector: &'a str,
    pub headers: &'a HeaderMap,
    pub id: &'a str,
    pub deadline: Deadline,
    pub body: Bytes,
}

#[derive(Clone, Copy)]
pub(super) enum Command {
    Create,
    Destroy,
    Renew,
}

type Parts = (ConnectInfo<SocketAddr>, Path<String>, Uri, HeaderMap);

impl Command {
    pub async fn handle(
        self,
        (ConnectInfo(peer), Path(selector), uri, headers): Parts,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let id = request_id(&headers);
        let response_id = id.clone();
        let deadline = Deadline::from_headers(&headers);
        let (command, unhandled): (_, fn() -> Answer) = match self {
            Self::Create => (create_alias::COMMAND, create_alias::unhandled),
            Self::Destroy => (destroy_alias::COMMAND, destroy_alias::unhandled),
            Self::Renew => (renew::COMMAND, renew::unhandled),
        };
        let answer = laravel::task::spawn(async move {
            let input = match body {
                Ok(bytes) => PublicInput::from_http(&headers, &uri, bytes),
                Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                    Err(crate::public_http::payload_too_large())
                }
                Err(e) => Err(error(
                    e.status(),
                    "http.400",
                    "The request body could not be read.",
                    json!({}),
                )),
            };
            let input = match input {
                Ok(input) => input,
                Err(answer) => {
                    let audit = CommandAudit::start(command, &id, peer, &uri, &json!({})).await?;
                    audit.finish(None, answer.0.as_u16(), &answer.1).await?;
                    return Ok(answer);
                }
            };
            let audit = CommandAudit::start(command, &id, peer, &uri, &input.fields).await?;
            let request = Request {
                peer,
                selector: &selector,
                headers: &headers,
                id: &id,
                deadline,
                body: input.bytes,
            };
            let mut subject = None;
            let admit = async {
                match self {
                    Self::Create => create_alias::admit_http(&request, &mut subject).await,
                    Self::Destroy => destroy_alias::admit_http(&request, &mut subject).await,
                    Self::Renew => renew::admit_http(&request, &mut subject).await,
                }
            };
            let answer = match tokio::time::timeout(deadline.remaining(), admit).await {
                Ok(Ok(answer)) => answer,
                Ok(Err(err)) => {
                    let answer = unhandled();
                    report_failure(&id, command, answer.0, answer.2, Some(&err));
                    answer
                }
                Err(_) => error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "conn.gateway_unavailable",
                    "The Gateway could not reach the handler for this family.",
                    json!({}),
                ),
            };
            audit
                .finish_subject(subject, answer.0.as_u16(), &answer.1)
                .await?;
            Ok::<_, laravel::Error>(answer)
        })
        .await;
        let answer = match answer {
            Ok(Ok(answer)) => answer,
            _ => {
                tracing::error!(request_id=%response_id, command, "Conn Activity failed");
                unhandled()
            }
        };
        respond(answer.0, &response_id, answer.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worker_refuses_expired_commit_and_rolls_back() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application
            .scope(async || {
                let db = crate::activity_http::gateway_db()?;
                db.query("create table intents(id integer)")
                    .statement()
                    .await?;
                for (cutoff, admitted) in [(0, false), (now_ms() + 10_000, true)] {
                    let mut tx = db.begin().await?;
                    tx.query("insert into intents values (1)")
                        .statement()
                        .await?;
                    assert_eq!(Deadline(cutoff).commit(tx).await.is_ok(), admitted);
                    assert_eq!(
                        db.query("select count(*) from intents")
                            .scalar::<i64>()
                            .await?,
                        Some(i64::from(admitted))
                    );
                }
                Ok(())
            })
            .await
    }
}
