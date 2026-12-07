//! The receipt-bound SQL user operation and its signed admission read.

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit as _, Mac as _};
use laravel::db::AnyTransaction;
use laravel::{axum::http::StatusCode, routing::Routing};
use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{
    engine as worker, read,
    server_create::{invalid, reject},
};
use crate::{
    activity_http::{Answer, gateway_db},
    engine as bus,
};

pub(super) const KIND: &str = "database_user.create";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post(
            "/v1/database-connections/{database_connection}/users",
            super::user_public::dispatch,
        );
    });
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(super) username: String,
    pub(super) password: String,
    #[serde(default)]
    pub(super) read_only: bool,
    #[serde(default)]
    pub(super) replication: bool,
}

impl Input {
    pub(super) fn validate(self) -> Result<Self, Answer> {
        if !valid_username(&self.username) {
            return Err(invalid("username", "The username format is invalid."));
        }
        if super::sql_validation::trim(&self.password).is_empty()
            || self.password.chars().count() > 1024
            || self
                .password
                .bytes()
                .any(|c| matches!(c, 0 | b'\r' | b'\n'))
        {
            return Err(invalid("password", "The password format is invalid."));
        }
        Ok(self)
    }
}

pub(super) fn reserved(driver: &str, username: &str) -> bool {
    let name = username.to_ascii_lowercase();
    match driver {
        "mysql" => matches!(
            name.as_str(),
            "root" | "mysql" | "sys" | "public" | "mariadb"
        ),
        "pgsql" => {
            name.starts_with("pg_")
                || matches!(
                    name.as_str(),
                    "postgres"
                        | "public"
                        | "none"
                        | "current_user"
                        | "session_user"
                        | "current_role"
                        | "system_user"
                )
        }
        _ => false,
    }
}

pub(super) fn valid_username(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && valid_identifier(name, 32)
}

pub(super) fn valid_identifier(name: &str, max: usize) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub(super) fn scram(password: &[u8], salt: &[u8; 16]) -> String {
    fn mac(key: &[u8], data: &[u8]) -> [u8; 32] {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
        mac.update(data);
        mac.finalize().into_bytes().into()
    }
    let mut first = [0; 20];
    first[..16].copy_from_slice(salt);
    first[19] = 1;
    let mut block = mac(password, &first);
    let mut salted = block;
    for _ in 1..4096 {
        block = mac(password, &block);
        for (byte, next) in salted.iter_mut().zip(block) {
            *byte ^= next;
        }
    }
    let stored = Sha256::digest(mac(&salted, b"Client Key"));
    let server = mac(&salted, b"Server Key");
    format!(
        "SCRAM-SHA-256$4096:{}${}:{}",
        STANDARD.encode(salt),
        STANDARD.encode(stored),
        STANDARD.encode(server)
    )
}

fn id(value: &Value) -> laravel::Result<i64> {
    value.as_i64().ok_or_else(read::intent_invalid)
}

pub(super) const REQUIRED: &[Action] = &[
    Action::DockerContainerRead,
    Action::DatabaseRoleRead,
    Action::DatabaseRoleEnsure,
];

pub(super) const FEATURES: &[&str] = &[
    "docker.container.read_membership",
    "docker.container.read_replay",
    "database.role.ensure_attempt",
    "database.role.ensure_restore_grants",
];

pub(super) fn unavailable() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot create this database user on its executor.",
    )
}

const CHECK_ROLE: &str = "check-role";
const ENSURE: &str = "ensure-role";

pub(super) fn recovery(spec: &worker::StepDefinition) -> Option<worker::StepDefinition> {
    (spec.name == ENSURE).then_some(worker::StepDefinition {
        name: "resume-ensure-role",
        ..*spec
    })
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| Some(format!("database_user:{}", intent["server_id"].as_i64()?)),
    steps: &[
        worker::StepDefinition {
            resend_ms: 35_000,
            budget_ms: 60_000,
            ..read::INSPECT
        },
        worker::StepDefinition {
            name: CHECK_ROLE,
            action: Action::DatabaseRoleRead,
            order_input: role_input,
            evidence: |_, previous, outcome| {
                let mut proof = previous?.clone();
                let result = read::output(outcome)?;
                if !matches!(result["state"].as_str(), Some("absent" | "own"))
                    || result["server"]
                        .as_str()
                        .is_none_or(|server| server.len() > 128)
                {
                    return None;
                }
                proof["server"] = result["server"].clone();
                Some(proof)
            },
            failure_code,
            resend_ms: 35_000,
            budget_ms: 60_000,
        },
        worker::StepDefinition {
            name: ENSURE,
            action: Action::DatabaseRoleEnsure,
            order_input: |intent, previous| {
                let mut input = role_input(intent, previous)?;
                input["server"] = previous.ok_or_else(read::intent_invalid)?["server"].clone();
                Ok(input)
            },
            evidence: |intent, previous, outcome| {
                let result = read::output(outcome)?;
                (result["server"] == previous?["server"]
                    && result["username"] == intent["username"]
                    && result["attempt"] == intent["create_attempt"]
                    && result["authenticated"] == true
                    && result["grants"] == true)
                    .then_some(result)
            },
            failure_code,
            resend_ms: 35_000,
            budget_ms: 60_000,
        },
    ],
    project: |tx, intent, _| Box::pin(project(tx, intent)),
    project_failure: Some(|_, _, _, _, code| {
        Box::pin(async move {
            Ok(match code {
                "database.wal_level_not_logical" => "Check logical WAL",
                "database.user_login_failed" => "Check the user",
                _ => "Apply login and grants",
            })
        })
    }),
};

fn failure_code(code: Option<&str>) -> &'static str {
    match code {
        Some("database.name_conflict") => "database.name_conflict",
        Some("database.wal_level_not_logical") => "database.wal_level_not_logical",
        Some("database.user_login_failed") => "database.user_login_failed",
        _ => "database.server_admin_failed",
    }
}

fn role_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let run = previous.ok_or_else(read::intent_invalid)?;
    Ok(json!({
        "run":{"id":run["id"],"started_at":run["started_at"],"host":intent["host"],
               "port":intent["port"],"container_port":intent["container_port"],"user":intent["user"]},
        "driver":intent["driver"],"database":intent["database"],"owner":intent["owner"],
        "username":intent["username"],"attempt":intent["create_attempt"],"adopt":intent["known_user"],
        "grants":{"read_only":intent["read_only"],"replication":intent["replication"],
                  "recorded_replication":intent["recorded_replication"],
                  "recorded_read_only":intent["recorded_read_only"]},
    }))
}

/// A live foreign name is refused while the server's admission transaction is held. The worker repeats the check,
/// including WAL, because the run or a DBA may change between the read and the write.
pub(super) async fn check_live(
    intent: &Value,
    admin: String,
    recipient: &str,
) -> laravel::Result<Result<(), Answer>> {
    let node = id(&intent["node_id"])?;
    let connection = id(&intent["connection_id"])?;
    let mut inspect = (read::INSPECT.order_input)(intent, None)?;
    inspect
        .as_object_mut()
        .ok_or_else(read::intent_invalid)?
        .remove("replay");
    let inspect = tokio::time::timeout(
        Duration::from_secs(2),
        bus::request_read(
            connection,
            node,
            "user-admit-inspect",
            "docker.container.read",
            inspect,
        ),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .flatten();
    let run = inspect.and_then(|line| {
        if line["status"] != "output" {
            return None;
        }
        let stdout = line["stdout"].as_str()?.to_owned();
        (read::INSPECT.evidence)(intent, None, Outcome::Output { stdout })
    });
    let Some(run) = run else {
        return Ok(Err(unavailable()));
    };
    let (wire, _, _) = bus::sign_order_with(
        connection,
        "user-admit-role",
        node,
        Action::DatabaseRoleRead.name(),
        &node.to_string(),
        role_input(intent, Some(&run))?,
        |payload| worker::seal_secret(payload, recipient, &json!({"password":admin})),
    )?;
    let role = tokio::time::timeout(
        Duration::from_secs(2),
        bus::request_signed_read(
            connection,
            node,
            "user-admit-role",
            Action::DatabaseRoleRead.name(),
            &node.to_string(),
            wire,
        ),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .flatten();
    Ok(match role {
        Some(line) if line["status"] == "output" => Ok(()),
        // WAL is evaluated again by the worker, before any role change.
        Some(line) if line["code"] == "database.wal_level_not_logical" => Ok(()),
        Some(line) if line["code"] == "database.name_conflict" => Err(reject(
            StatusCode::CONFLICT,
            "database.name_conflict",
            "This database user belongs to someone else.",
        )),
        _ => Err(unavailable()),
    })
}

async fn private(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<Value> {
    let ciphertext = tx
        .query(
            "select payload from database_execution_intents
            where id=? and target_type='database_server' and target_id=? and node_id=?",
        )
        .bind(id(&intent["intent_id"])?)
        .bind(id(&intent["server_id"])?)
        .bind(id(&intent["node_id"])?)
        .scalar::<String>()
        .await?
        .ok_or_else(read::intent_invalid)?;
    let plaintext =
        laravel::crypt::decrypt_string(&ciphertext).map_err(|_| read::intent_invalid())?;
    serde_json::from_str(&plaintext).map_err(|_| read::intent_invalid())
}

pub(super) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    if action == Action::DockerContainerRead {
        return Ok(None);
    }
    let admin = super::create::worker::admin(intent).await?;
    let mut secret = json!({"password":admin});
    if action == Action::DatabaseRoleEnsure {
        let private = private(&mut gateway_db()?.begin().await?, intent).await?;
        secret["credential"] = private["password"].clone();
        if intent["driver"] == "pgsql" {
            let salt = STANDARD
                .decode(private["salt"].as_str().ok_or_else(read::intent_invalid)?)
                .map_err(|_| read::intent_invalid())?;
            let salt = salt.try_into().map_err(|_| read::intent_invalid())?;
            let password = private["password"]
                .as_str()
                .ok_or_else(read::intent_invalid)?;
            secret["verifier"] = json!(scram(password.as_bytes(), &salt));
        }
    }
    let recipient = intent["recipient"]
        .as_str()
        .ok_or_else(read::intent_invalid)?;
    Ok(Some((recipient.to_owned(), secret)))
}

async fn project(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<Value> {
    let private = private(tx, intent).await?;
    let password = private["password"]
        .as_str()
        .ok_or_else(read::intent_invalid)?;
    let sealed = laravel::crypt::encrypt_string(password).map_err(|_| read::intent_invalid())?;
    let now = bus::now();
    tx.query("insert into database_users
        (database_connection_id,username,password,privileges,replication,created_by,created_at,updated_at)
        values (?,?,?,?,?,?,?,?) on conflict(database_connection_id,username) do update set
        password=excluded.password, privileges=excluded.privileges, replication=excluded.replication,
        created_by=excluded.created_by, updated_at=excluded.updated_at")
        .bind(id(&intent["connection_id"])?)
        .bind(intent["username"].as_str())
        .bind(sealed)
        .bind(intent["privileges"].as_str())
        .bind(intent["replication"].as_bool())
        .bind(intent["created_by"].as_str())
        .bind(&now)
        .bind(&now)
        .statement().await?;
    Ok(json!({"backend":"active"}))
}

pub(crate) use super::user_public::commit;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scram_matches_the_postgresql_verifier_format() {
        let salt = std::array::from_fn(|index| index as u8);
        assert_eq!(
            scram(b"test password", &salt),
            concat!(
                "SCRAM-SHA-256$4096:AAECAwQFBgcICQoLDA0ODw==$",
                "wzuoNbPnLP8i3CoPOQZvBUT5V/unjJ4Iqkf5iWoCU/4=:",
                "CToSZwWnU3f8O3xSf5riglgjjSqdnsOcUMRHVUf6d4M="
            )
        );
    }
}
