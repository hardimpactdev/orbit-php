//! Conn credential operations on the private key-holding worker.
use hmac::{Hmac, KeyInit as _, Mac as _};
use laravel::axum::http::StatusCode;
use laravel::crypt::Encrypter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::activity_http::{Answer, error, gateway_db};

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    SealLaunch {
        private_request: String,
    },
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
        Request::SealLaunch { private_request } => {
            seal_launch(&encrypter, caller, &private_request)
        }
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

fn seal_launch(
    encrypter: &Encrypter,
    caller: i64,
    private_request: &str,
) -> laravel::Result<Answer> {
    let Some(Value::Object(body)) = crate::public_http::unique_json(private_request.as_bytes())
    else {
        return Ok(super::invalid());
    };
    if body.get("expected_node_id").and_then(Value::as_i64) != Some(caller) {
        return Ok(super::invalid());
    }
    let inner = crate::public_http::operation_fingerprint_preserving_fractions(
        Some((caller, "conn:launch:create")),
        "[]",
        private_request.as_bytes(),
    );
    let mut mac =
        Hmac::<Sha256>::new_from_slice(encrypter.key()).expect("HMAC accepts any key size");
    mac.update(b"conn.launch:v1.1:");
    mac.update(inner.as_bytes());
    Ok((
        StatusCode::OK,
        json!({
            "request": encrypter.encrypt_string(private_request)?,
            "fingerprint": hex::encode(mac.finalize().into_bytes()),
        }),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::axum::{Json, body::to_bytes};
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    fn php(input: &Value) -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/conn-credential-parity.php");
        let mut child = Command::new("php")
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the PHP parity fixture");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let reply = child.wait_with_output().unwrap();
        assert!(reply.status.success(), "PHP parity fixture failed");
        serde_json::from_slice(&reply.stdout).expect("fixture returned JSON")
    }

    async fn worker(caller: i64, input: Request) -> (StatusCode, Value) {
        let reply = super::super::admit(Ok(Json(super::super::Request {
            request_id: uuid::Uuid::new_v4().to_string(),
            caller,
            replay: None,
            operation: super::super::Operation::Conn { input },
        })))
        .await;
        assert_eq!(reply.headers()["cache-control"], "no-store");
        let status = reply.status();
        let bytes = to_bytes(reply.into_body(), 64 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn conn_encryption_hmac_and_php_rollback() {
        use base64::Engine as _;
        let base64 = base64::engine::general_purpose::STANDARD;
        let key = base64.encode([23u8; 32]);
        let old_key = base64.encode([42u8; 32]);
        let database_file = tempfile::NamedTempFile::new().unwrap();
        let database = format!("sqlite://{}", database_file.path().display());
        let private_request = r#"{"expected_node_id":17,"expected_profile_id":6,"project_id":2,"prompt":"café / launch","workspace_id":null,"model_selection":{"options":{"small":1.0e-5,"whole":1.0,"enabled":true}},"target":{"kind":"existing","instance_id":3}}"#;
        let fixture = json!({
            "fixture_key": key, "fixture_previous_key": old_key, "caller": 17,
            "private_request": private_request, "session": "disposable held-session fixture"
        });
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(format!("base64:{key}"));
                config.app.previous_keys = vec![format!("base64:{old_key}")];
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        let php_enabled = std::env::var_os("CONN_PHP_CREDENTIAL_PARITY").is_some();
        let baseline = php_enabled.then(|| php(&fixture));
        app.scope(async || {
            let db = gateway_db().unwrap();
            db.query("create table conn_pairings (id integer primary key, conn_environment_id integer, node_id integer,
                held integer, session text, withdrawn_at text, revoked_at text, session_expires_at text)").statement().await.unwrap();
            let current = Encrypter::from_config(&laravel::config::config().app).unwrap();
            let existing = baseline.as_ref().map(|php| php["existing_session"].as_str().unwrap().to_owned())
                .unwrap_or_else(|| Encrypter::new([42u8; 32], laravel::crypt::Cipher::Aes256Cbc)
                    .unwrap().encrypt_string(fixture["session"].as_str().unwrap()).unwrap());
            db.query("insert into conn_pairings values (1, 4, 17, 1, ?, null, null, datetime('now','+1 hour'))")
                .bind(existing).statement().await.unwrap();
            let read = || Request::ReadHeldSession {pairing_id: 1, environment_id: 4};
            let (status, session) = worker(17, read()).await;
            assert_eq!(status, StatusCode::OK);
            assert!(session["session"] == fixture["session"]);
            assert_eq!(worker(18, read()).await.0, StatusCode::NOT_FOUND);
            assert_eq!(worker(17, Request::ReadHeldSession { pairing_id: 1, environment_id: 5 }).await.0, StatusCode::NOT_FOUND);
            db.query("update conn_pairings set revoked_at = datetime('now') where id = 1").statement().await.unwrap();
            assert_eq!(worker(17, read()).await.0, StatusCode::NOT_FOUND);

            let seal = || Request::SealLaunch { private_request: private_request.into() };
            let (status, sealed) = worker(17, seal()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(worker(18, seal()).await.0, StatusCode::BAD_REQUEST);
            assert!(current.decrypt_string(sealed["request"].as_str().unwrap()).unwrap() == private_request);
            let (_, retry) = worker(17, seal()).await;
            assert_eq!(sealed["fingerprint"], retry["fingerprint"]);
            assert_eq!(sealed["fingerprint"], "b1d89710b78434dbf6303a5a144d4af0ddc401e5330853ecb18cb8ae0c44e2fb");
            if let Some(baseline) = baseline {
                assert_eq!(sealed["fingerprint"], baseline["fingerprint"]);
                let mut rollback = fixture;
                rollback["rust_ciphertext"] = sealed["request"].clone();
                assert_eq!(php(&rollback)["rollback_matches"], true);
            }
        }).await;
    }
}
