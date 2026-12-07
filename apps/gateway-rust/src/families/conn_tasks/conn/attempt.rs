//! SQLite fence for provider calls that have no replayable result at Conn.
use laravel::{axum::http::StatusCode, crypt};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{future::Future, time::Duration};

#[derive(Clone, Copy)]
pub(super) enum Effect {
    Pairing,
    HoldLink,
    HoldRedeem,
    Revoke,
}

impl Effect {
    fn kind(self) -> &'static str {
        match self {
            Self::Pairing => "conn.pairing_create",
            Self::HoldLink | Self::HoldRedeem => "conn.session_hold",
            Self::Revoke => "conn.pairing_revoke",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Pairing => "pairing",
            Self::HoldLink => "hold_link",
            Self::HoldRedeem => "hold_redeem",
            Self::Revoke => "revoke",
        }
    }

    fn budget(self) -> Duration {
        match self {
            // The session and link batches run in parallel, with eight requests each.
            Self::Revoke => Duration::from_secs(20 + (super::MAX_ROWS.div_ceil(8) as u64) * 10),
            _ => Duration::from_secs(15),
        }
    }

    fn unknown(self) -> &'static str {
        match self {
            Self::Pairing => "conn.pairing_outcome_unknown",
            Self::HoldLink | Self::HoldRedeem => "conn.session_outcome_unknown",
            Self::Revoke => "conn.revocation_failed",
        }
    }
}

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    target_type: String,
    target_id: i64,
    status: String,
    input: String,
    state: String,
    cancel_requested_at: Option<String>,
}

fn unavailable(_: laravel::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

/// The owner writes the encrypted credential snapshot and run identity into the Operation
/// at admission. Request bytes are never put into the journal in plaintext.
pub(super) async fn execute<T, F>(
    id: i64,
    run: &str,
    effect: Effect,
    request: &T,
    call: impl FnOnce() -> F,
) -> Result<Value, StatusCode>
where
    T: Serialize,
    F: Future<Output = Value> + Send + 'static,
{
    let db = crate::activity_http::gateway_db().map_err(unavailable)?;
    let mut tx = db.begin().await.map_err(unavailable)?;
    // Acquire the write lock before reading admission, cancellation or an attempt.
    tx.query("update operations set id = id where id = ?")
        .bind(id)
        .statement()
        .await
        .map_err(unavailable)?;
    let row = tx.query("select kind, target_type, target_id, status, input, state, cancel_requested_at from operations where id = ?")
        .bind(id).select_one_as::<Operation>().await.map_err(unavailable)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let state: Value =
        serde_json::from_str(&row.state).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let admitted: Value =
        serde_json::from_str(&row.input).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let request = serde_json::to_value(request).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    let engine = &state["engine"];
    if run.is_empty()
        || state["swamp_run_id"] != run
        || engine["owner"] != "rust"
        || row.kind != effect.kind()
        || !matches!(row.status.as_str(), "queued" | "running")
        || admitted["intent"]["url"] != request["server"]["url"]
        || !matches_admission(effect, &row, &admitted, &request)
    {
        return Err(StatusCode::CONFLICT);
    }
    let snapshot: String = engine["conn_admin_snapshot"]
        .as_str()
        .ok_or(StatusCode::CONFLICT)
        .and_then(|ciphertext| {
            crypt::decrypt_string(ciphertext).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        })?;
    if request["server"]["admin_session"] != snapshot {
        return Err(StatusCode::CONFLICT);
    }
    let key = effect.key();
    let fingerprint = hex::encode(Sha256::digest(request.to_string()));
    let attempt = &engine["conn_attempts"][key];
    if !attempt.is_null() {
        let recorded = attempt["fingerprint"]
            .as_str()
            .ok_or(StatusCode::CONFLICT)?;
        let recorded =
            crypt::decrypt_string(recorded).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if recorded != fingerprint || attempt["run"] != run {
            return Err(StatusCode::CONFLICT);
        }
        let mut receipt = attempt["receipt"]
            .as_str()
            .map(|ciphertext| {
                crypt::decrypt(ciphertext).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            })
            .transpose()?;
        if receipt.is_none() {
            receipt = recover(&mut tx, id, key, attempt).await?;
        }
        tx.commit().await.map_err(unavailable)?;
        return receipt.ok_or(StatusCode::CONFLICT);
    }
    if row.cancel_requested_at.is_some() {
        return Err(StatusCode::CONFLICT);
    }
    if matches!(effect, Effect::HoldRedeem) {
        let link: Value = crypt::decrypt(
            engine["conn_attempts"]["hold_link"]["receipt"]
                .as_str()
                .ok_or(StatusCode::CONFLICT)?,
        )
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if link["private_result"].is_null() || link["private_result"] != request["private_link"] {
            return Err(StatusCode::CONFLICT);
        }
    }

    let path = format!("$.engine.conn_attempts.{key}");
    // Verify that key custody is available before beginning an irreversible effect.
    let unknown = crypt::encrypt(json!({"error_code": effect.unknown()}))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let fingerprint =
        crypt::encrypt_string(&fingerprint).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let budget = effect.budget();
    let expires_ms = crate::engine::now_ms() + (budget.as_secs() as i64 + 5) * 1000;
    tx.query("update operations set state = json_set(state, ?, json(?)) where id = ?")
        .bind(&path)
        .bind(json!({"fingerprint": fingerprint, "run": run, "expires_ms": expires_ms, "unknown": unknown,
            "started_at": laravel::time::Timestamp::now().to_string()}).to_string())
        .bind(id).statement().await.map_err(unavailable)?;
    tx.commit().await.map_err(unavailable)?;

    // An abandoned caller must not cancel an in-process effect. A restarted
    // worker resolves the elapsed attempt through recover(), without resending.
    let run = run.to_owned();
    let work = call();
    let context = laravel::context::Context::current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    tokio::spawn(context.scope(async move {
        let result = tokio::time::timeout(budget, work)
            .await
            .unwrap_or_else(|_| json!({"error_code": effect.unknown()}));
        let ciphertext = crypt::encrypt(&result).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let changed = db
            .query(
                "update operations set state = json_set(state, ?, ?) where id = ?
                and json_extract(state, '$.swamp_run_id') = ?
                and json_extract(state, ?) = ? and json_extract(state, ?) is null
                and status in ('queued', 'running')",
            )
            .bind(format!("{path}.receipt"))
            .bind(ciphertext)
            .bind(id)
            .bind(run)
            .bind(format!("{path}.fingerprint"))
            .bind(fingerprint)
            .bind(format!("{path}.receipt"))
            .statement()
            .await
            .map_err(unavailable)?;
        if changed.rows_affected() != 1 {
            return Err(StatusCode::CONFLICT);
        }
        Ok(result)
    }))
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

fn matches_admission(effect: Effect, row: &Operation, admitted: &Value, request: &Value) -> bool {
    let intent = &admitted["intent"];
    match effect {
        Effect::Pairing | Effect::HoldLink | Effect::HoldRedeem => {
            let owner = &request["owner"];
            if row.target_type != "conn_pairing"
                || owner["pairing_id"] != row.target_id
                || owner["pairing_id"] != intent["pairing_id"]
                || owner["caller_node_id"] != admitted["caller_node_id"]
                || owner["environment_id"] != admitted["conn_environment_id"]
            {
                return false;
            }
            if matches!(effect, Effect::HoldRedeem) {
                return true;
            }
            let body = intent["request_body"]
                .as_str()
                .and_then(|body| serde_json::from_str::<Value>(body).ok());
            body.is_some_and(|body| {
                body["label"] == request["label"]
                    && body["scopes"] == request["scopes"]
                    && body["sessionTtl"] == request["session_ttl"]
                    && body["orbitHeld"] == request["orbit_held"]
            })
        }
        Effect::Revoke => {
            let selectors = intent["pairings"].as_array().map(|selectors| {
                selectors
                    .iter()
                    .map(|entry| {
                        let mut entry = entry.clone();
                        if let Some(fields) = entry.as_object_mut() {
                            fields.remove("id");
                            fields.entry("held").or_insert(json!(false));
                        }
                        entry
                    })
                    .collect::<Vec<_>>()
            });
            row.target_type == "conn_pairing_node"
                && admitted["subject_node_id"] == row.target_id
                && selectors.as_ref() == request["pairings"].as_array()
                && intent["links"] == request["links"]
        }
    }
}

async fn recover(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    key: &str,
    attempt: &Value,
) -> Result<Option<Value>, StatusCode> {
    let Some(ciphertext) = attempt["unknown"].as_str().filter(|_| {
        attempt["expires_ms"]
            .as_i64()
            .is_some_and(|ms| ms <= crate::engine::now_ms())
    }) else {
        return Ok(None);
    };
    let receipt = crypt::decrypt(ciphertext).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    tx.query("update operations set state = json_set(state, ?, ?) where id = ?")
        .bind(format!("$.engine.conn_attempts.{key}.receipt"))
        .bind(ciphertext)
        .bind(id)
        .statement()
        .await
        .map_err(unavailable)?;
    Ok(Some(receipt))
}

/// Return the receipt and terminal decision to the Gateway's stock projector.
/// A held link is intermediate unless its issuance failed.
pub(super) async fn terminal(id: i64, run: &str) -> Result<Value, StatusCode> {
    let db = crate::activity_http::gateway_db().map_err(unavailable)?;
    let mut tx = db.begin().await.map_err(unavailable)?;
    tx.query("update operations set id = id where id = ?")
        .bind(id)
        .statement()
        .await
        .map_err(unavailable)?;
    let (kind, state, cancelled, created_at) = tx
        .query(
            "select kind, state, cancel_requested_at, created_at from operations
        where id = ? and json_extract(state, '$.swamp_run_id') = ?
        and json_extract(state, '$.engine.owner') = 'rust'
        and status in ('queued', 'running')",
        )
        .bind(id)
        .bind(run)
        .select_one_as::<(String, String, Option<String>, Option<String>)>()
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::CONFLICT)?;
    let state: Value = serde_json::from_str(&state).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let attempts = &state["engine"]["conn_attempts"];
    let effect = match kind.as_str() {
        "conn.pairing_create" => Effect::Pairing,
        "conn.session_hold" if !attempts["hold_redeem"].is_null() => Effect::HoldRedeem,
        "conn.session_hold" => Effect::HoldLink,
        "conn.pairing_revoke" => Effect::Revoke,
        _ => return Err(StatusCode::CONFLICT),
    };
    let attempt = &attempts[effect.key()];
    if attempt.is_null() && cancelled.is_some() {
        tx.commit().await.map_err(unavailable)?;
        return Ok(json!({
            "operation_id": id, "run_id": run,
            "started_at": created_at.unwrap_or_else(|| laravel::time::Timestamp::now().to_string()),
            "status": "cancelled", "private_receipt": {},
        }));
    }
    if attempt["run"] != run {
        return Err(StatusCode::CONFLICT);
    }
    let receipt: Value = match attempt["receipt"].as_str() {
        Some(ciphertext) => {
            crypt::decrypt(ciphertext).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        }
        None => recover(&mut tx, id, effect.key(), attempt)
            .await?
            .ok_or(StatusCode::CONFLICT)?,
    };
    tx.commit().await.map_err(unavailable)?;
    let error = if cancelled.is_some()
        && matches!(effect, Effect::HoldLink)
        && receipt["backend"] == "issued"
    {
        Some(Effect::HoldLink.unknown())
    } else {
        terminal_error(effect, &receipt)?
    };
    let started_at = if matches!(effect, Effect::HoldRedeem) {
        &attempts["hold_link"]["started_at"]
    } else {
        &attempt["started_at"]
    };
    Ok(json!({
        "operation_id": id,
        "run_id": run,
        "started_at": started_at,
        "status": if error.is_some() { "failed" } else { "succeeded" },
        "error_code": error,
        "private_receipt": receipt,
    }))
}

fn terminal_error(effect: Effect, receipt: &Value) -> Result<Option<&str>, StatusCode> {
    if let Some(code) = receipt["error_code"].as_str() {
        return Ok(Some(match (effect, code) {
            (Effect::HoldLink, "conn.pairing_outcome_unknown") => effect.unknown(),
            _ => code,
        }));
    }
    let error = match effect {
        Effect::HoldLink => return Err(StatusCode::CONFLICT),
        Effect::Pairing if receipt["backend"] == "issued" => None,
        Effect::HoldRedeem if receipt["backend"] == "held" => None,
        Effect::Revoke => {
            let sessions = &receipt["session_receipt"];
            let links = &receipt["link_receipt"];
            if sessions["error_code"] == "conn.revocation_unmatched"
                || (sessions["valid"] == true && sessions["revoked"] == 0)
            {
                Some("conn.revocation_unmatched")
            } else if sessions["valid"] == true && links["valid"] == true {
                None
            } else {
                Some(effect.unknown())
            }
        }
        _ => Some(effect.unknown()),
    };
    Ok(error)
}

/// Retire the private snapshot and receipts after the stock projector commits.
/// A repeated acknowledgement has the same result.
pub(super) async fn retire(id: i64, run: &str) -> Result<(), StatusCode> {
    let db = crate::activity_http::gateway_db().map_err(unavailable)?;
    let changed = db
        .query(
            "update operations set state = json_remove(state,
        '$.engine.conn_admin_snapshot', '$.engine.conn_attempts')
        where id = ? and json_extract(state, '$.swamp_run_id') = ?
        and json_extract(state, '$.engine.owner') = 'rust'
        and kind in ('conn.pairing_create', 'conn.session_hold', 'conn.pairing_revoke')
        and status in ('succeeded', 'failed', 'cancelled', 'interrupted')",
        )
        .bind(id)
        .bind(run)
        .statement()
        .await
        .map_err(unavailable)?;
    if changed.rows_affected() != 1 {
        return Err(StatusCode::CONFLICT);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn held_link_attempt_requires_the_admitted_provenance() {
        let admitted = json!({
            "conn_environment_id": 7, "caller_node_id": 2,
            "intent": {"pairing_id": 3, "request_body": json!({
                "label": "Held", "scopes": ["orchestration:read"],
                "sessionTtl": "until-revoked", "orbitHeld": true
            }).to_string()}
        });
        let row = Operation {
            kind: "conn.session_hold".into(),
            target_type: "conn_pairing".into(),
            target_id: 3,
            status: "running".into(),
            input: admitted.to_string(),
            state: String::new(),
            cancel_requested_at: None,
        };
        let mut request = json!({
            "owner": {"pairing_id": 3, "caller_node_id": 2, "environment_id": 7},
            "label": "Held", "scopes": ["orchestration:read"], "session_ttl": "until-revoked"
        });
        let effect = Effect::HoldLink;
        let matches = |request: &Value| matches_admission(effect, &row, &admitted, request);
        assert!(!matches(&request));
        request["orbit_held"] = json!(false);
        assert!(!matches(&request));
        request["orbit_held"] = json!(true);
        assert!(matches(&request));
    }

    #[tokio::test]
    async fn attempt_replays_recovers_and_retires_only_under_its_owner() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let database = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(crypt::Encrypter::generate_key(crypt::Cipher::Aes256Cbc));
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db().unwrap();
            db.query("create table operations (id integer primary key, kind text, target_type text,
                target_id integer, status text, input text, state text, cancel_requested_at text, created_at text)")
                .statement().await.unwrap();

            let snapshot = crypt::encrypt_string("fixture-admin").unwrap();
            let input = json!({"conn_environment_id": 7, "subject_node_id": 2,
                "intent": {"url": "http://127.0.0.1:1", "pairings": [], "links": ["link"]}});
            let request = json!({"pairings": [], "links": ["link"],
                "server": {"url": "http://127.0.0.1:1", "admin_session": "fixture-admin"}});
            let state = json!({"swamp_run_id": "engine-42",
                "engine": {"owner": "rust", "conn_admin_snapshot": snapshot}});
            db.query("insert into operations values (42, 'conn.pairing_revoke',
                'conn_pairing_node', 2, 'running', ?, ?, null, null)")
                .bind(input.to_string()).bind(state.to_string()).statement().await.unwrap();

            db.query("update operations set cancel_requested_at = '2026-12-02' where id = 42")
                .statement().await.unwrap();
            let cancelled = terminal(42, "engine-42").await.unwrap();
            assert_eq!(cancelled["status"], "cancelled");
            assert_eq!(execute(42, "engine-42", Effect::Revoke, &request, || async {
                panic!("cancelled attempt reached provider")
            }).await, Err(StatusCode::CONFLICT));
            db.query("update operations set cancel_requested_at = null where id = 42")
                .statement().await.unwrap();

            let calls = AtomicUsize::new(0);
            let result = json!({"session_receipt": {"valid": true, "revoked": 1}, "link_receipt": {"valid": true}});
            for run in ["another-run", "engine-42", "engine-42"] {
                let observed = execute(42, run, Effect::Revoke, &request, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(result.clone())
                }).await;
                if run == "engine-42" {
                    assert_eq!(observed, Ok(result.clone()));
                } else {
                    assert_eq!(observed, Err(StatusCode::CONFLICT));
                }
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let decision = terminal(42, "engine-42").await.unwrap();
            assert_eq!(decision["status"], "succeeded");
            assert_eq!(decision["private_receipt"], result);
            assert!(decision["started_at"].is_string());
            assert_eq!(terminal(42, "another-run").await, Err(StatusCode::CONFLICT));
            let mut changed = request.clone();
            changed["links"] = json!(["another-link"]);
            assert_eq!(execute(42, "engine-42", Effect::Revoke, &changed, || async {
                panic!("another link reached provider")
            }).await, Err(StatusCode::CONFLICT));

            assert_eq!(retire(42, "engine-42").await, Err(StatusCode::CONFLICT));
            db.query("update operations set state = json_set(
                json_remove(state, '$.engine.conn_attempts.revoke.receipt'),
                '$.engine.conn_attempts.revoke.expires_ms', 1)").statement().await.unwrap();
            let observed = execute(42, "engine-42", Effect::Revoke, &request, || async {
                panic!("lost attempt reached provider")
            }).await.unwrap();
            assert_eq!(observed["error_code"], Effect::Revoke.unknown());

            let decision = terminal(42, "engine-42").await.unwrap();
            assert_eq!(decision["status"], "failed");
            assert_eq!(decision["error_code"], "conn.revocation_failed");

            db.query("update operations set status = 'failed'").statement().await.unwrap();
            retire(42, "engine-42").await.unwrap();
            retire(42, "engine-42").await.unwrap();
            let (remaining,): (String,) = db.query("select state from operations")
                .select_one_as().await.unwrap().unwrap();
            assert_eq!(serde_json::from_str::<Value>(&remaining).unwrap(),
                json!({"swamp_run_id": "engine-42", "engine": {"owner": "rust"}}));
        }).await;
    }
}
