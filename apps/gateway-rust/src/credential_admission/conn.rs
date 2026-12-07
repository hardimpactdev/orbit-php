//! Conn credential operations on the private key-holding worker.
use laravel::axum::http::StatusCode;
use laravel::crypt::Encrypter;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::activity_http::{Answer, error, gateway_db};

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    ReadHeldSession {
        pairing_id: i64,
        environment_id: i64,
    },
    DevelopmentRetryUnit {
        instance: i64,
        process: i64,
        definition: String,
    },
}

pub(super) async fn apply(
    caller: i64,
    replay: Option<super::Replay>,
    input: Request,
) -> laravel::Result<Answer> {
    if replay.is_some() {
        return Ok(super::invalid());
    }
    let encrypter = Encrypter::from_config(&laravel::config::config().app)?;
    match input {
        Request::DevelopmentRetryUnit {
            instance,
            process,
            definition,
        } => {
            let mut tx = gateway_db()?.begin().await?;
            let unit = crate::families::conn_tasks::conn::public::development_unit::render(
                &mut tx,
                instance,
                process,
                &definition,
            )
            .await?;
            tx.rollback().await?;
            Ok((StatusCode::OK, json!({"unit": unit}), None))
        }
        Request::ReadHeldSession {
            pairing_id,
            environment_id,
        } => {
            if pairing_id < 1 || environment_id < 1 {
                return Ok(super::invalid());
            }
            // Load only Conn's currently usable session for the caller. Never
            // accept arbitrary ciphertext supplied by the listener.
            #[derive(laravel::db::FromRow)]
            struct HeldSession {
                session: String,
                expires_at: String,
            }
            let held = gateway_db()?
                .query("select session, strftime('%Y-%m-%dT%H:%M:%S',session_expires_at)||'+00:00' expires_at
                    from conn_pairings where id = ? and node_id = ?
                    and conn_environment_id = ? and held = 1 and session is not null
                    and withdrawn_at is null and revoked_at is null
                    and session_expires_at > datetime('now')")
                .bind(pairing_id)
                .bind(caller)
                .bind(environment_id)
                .select_one_as::<HeldSession>()
                .await?;
            match held {
                Some(held) => Ok((
                    StatusCode::OK,
                    json!({"session": encrypter.decrypt_string(&held.session)?, "expires_at": held.expires_at}),
                    None,
                )),
                None => Ok(error(
                    StatusCode::NOT_FOUND,
                    "http.404",
                    "Resource not found.",
                    json!({}),
                )),
            }
        }
    }
}
