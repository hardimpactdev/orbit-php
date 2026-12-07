use std::net::SocketAddr;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{
    server_create::{accepted, invalid, missing, reject, replay},
    user_create::{self, Input, KIND, reserved, valid_identifier, valid_username},
    validation,
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine,
    firewall::operation_data,
    firewall_ingress::PhpIngress,
    public_http::{CommandAudit, PublicInput, unique_json},
};

const COMMAND: &str = "database:user:create";
crate::firewall_notices::activity_command!("database:user:create");

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = activity_http::request_id(&headers);
    let response = laravel::task::spawn(public(peer, slug, uri, headers, body, id.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            COMMAND,
            &id,
            Err(std::io::Error::other("credential admission task failed").into()),
        )
    })
}

async fn public(
    peer: SocketAddr,
    slug: String,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    id: String,
) -> Response {
    let input = match PublicInput::from_http(&headers, &uri, body) {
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
    let answer = prepare(peer, slug, &headers, &input.bytes, &id).await;
    let (status, body, _) = answer.unwrap_or_else(|_| {
        reject(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.unhandled",
            "The gateway could not complete the request.",
        )
    });
    if status != StatusCode::CONFLICT || body["error"]["code"] != "database.executor_unavailable" {
        match CommandAudit::start(COMMAND, &id, peer, &uri, &input.fields).await {
            Ok(audit) => {
                if audit.finish(None, status.as_u16(), &body).await.is_err() {
                    tracing::error!("Database user Activity completion failed");
                }
            }
            Err(_) => tracing::error!("Database user Activity creation failed"),
        }
    }
    activity_http::respond(status, &id, body)
}

async fn prepare(
    peer: SocketAddr,
    slug: String,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let connection = gateway_db()?
        .query("select id from database_connections where slug=?")
        .bind(&slug)
        .scalar::<i64>()
        .await?;
    let Some(connection) = connection else {
        return Ok(missing());
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    let replay = if headers.contains_key("idempotency-key") {
        let keys = headers.get_all("idempotency-key");
        let Some(key) = keys
            .iter()
            .next()
            .and_then(|v| v.to_str().ok())
            .filter(|key| {
                keys.iter().count() == 1
                    && (1..=128).contains(&key.len())
                    && key
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
            })
        else {
            return Ok(invalid(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            ));
        };
        Some(Replay {
            key: key.to_owned(),
            fingerprint: fingerprint(connection, body),
        })
    } else {
        None
    };
    if let Some(identity) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay_kind(KIND, &mut tx, identity, id).await? {
            return Ok(answer);
        }
    }
    let input = match parse(body) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseUserCreate {
            slug,
            connection,
            input,
        },
    })
    .await
    .unwrap_or_else(|| {
        reject(
            StatusCode::SERVICE_UNAVAILABLE,
            "database_user.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

pub(super) async fn replay_kind(
    kind: &str,
    tx: &mut laravel::db::AnyTransaction<'_>,
    identity: &Replay,
    request_id: &str,
) -> laravel::Result<Option<Answer>> {
    let mut headers = HeaderMap::new();
    if let Ok(value) = identity.key.parse() {
        headers.insert("idempotency-key", value);
    }
    let ingress = PhpIngress {
        fingerprint: Some(identity.fingerprint.clone()),
    };
    replay(tx, kind, &headers, &ingress, request_id).await
}

fn parse(body: &[u8]) -> Result<Input, Answer> {
    let object = super::create::object(body, &["username", "password", "read_only", "replication"])
        .map_err(|message| invalid("body", message))?;
    let mut errors = serde_json::Map::new();
    for field in ["username", "password"] {
        let value = object.get(field).unwrap_or(&Value::Null);
        if validation::required(&mut errors, field, value) {
            let max = if field == "username" { 32 } else { 1024 };
            validation::string(&mut errors, field, value, 0, max);
            validation::format(&mut errors, field, value, |s| {
                if field == "username" {
                    valid_username(s)
                } else {
                    !s.contains(['\0', '\r', '\n'])
                }
            });
        }
    }
    for (field, label) in [("read_only", "read only"), ("replication", "replication")] {
        if object
            .get(field)
            .is_some_and(|v| !validation::blank(v) && !v.is_boolean())
        {
            validation::add(
                &mut errors,
                field,
                format!("The {label} field must be true or false."),
            );
        }
    }
    if !errors.is_empty() {
        return Err(super::server_create::invalid_fields(Value::Object(errors)));
    }
    Ok(Input {
        username: object["username"]
            .as_str()
            .expect("validated username")
            .to_owned(),
        password: object["password"]
            .as_str()
            .expect("validated password")
            .to_owned(),
        read_only: object.get("read_only") == Some(&Value::Bool(true)),
        replication: object.get("replication") == Some(&Value::Bool(true)),
    })
}

fn fingerprint(connection: i64, body: &[u8]) -> String {
    request_fingerprint(connection, body, Some("password"))
}

pub(super) fn request_fingerprint(connection: i64, body: &[u8], secret: Option<&str>) -> String {
    fingerprint_for("database_connection", connection, body, secret)
}

pub(super) fn fingerprint_for(
    target: &str,
    selector: impl Into<Value>,
    body: &[u8],
    secret: Option<&str>,
) -> String {
    let input = match unique_json(body) {
        Some(mut value) => {
            if let (Some(fields), Some(secret)) = (value.as_object_mut(), secret) {
                fields.remove(secret);
            }
            crate::php_json::encode(&canonical(value))
        }
        None => format!("invalid-json:{}", hex::encode(Sha256::digest(body))),
    };
    let target = crate::php_json::encode(&json!({target: selector.into()}));
    let outer = format!(
        "{{\"target\":{target},\"input\":{}}}",
        crate::php_json::encode(&json!(input))
    );
    hex::encode(Sha256::digest(outer))
}

fn canonical(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let sorted: std::collections::BTreeMap<_, _> = fields.into_iter().collect();
            Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, value)| (key, canonical(value)))
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
        value => value,
    }
}

#[derive(laravel::db::FromRow)]
struct Target {
    connection: i64,
    connection_driver: String,
    owner: Option<String>,
    database: Option<String>,
    server: Option<i64>,
    server_slug: Option<String>,
    driver: Option<String>,
    node: Option<i64>,
    process: Option<i64>,
    process_name: Option<String>,
    host: Option<String>,
    port: Option<i64>,
    server_status: Option<String>,
    admin_password: Option<String>,
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    identity: Option<Replay>,
    connection: i64,
    slug: String,
    input: Input,
) -> laravel::Result<Answer> {
    let input = match input.validate() {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update database_connections set id=id where 0")
        .statement()
        .await?;
    let Some(actor) = tx
        .query("select id,name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<activity_http::NodeRow>()
        .await?
    else {
        return Ok(reject(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
        ));
    };
    let Some(target) = tx.query(r#"select c.id as connection,c.driver as connection_driver,c.username as owner,c."database" as "database",
        s.id as server,s.slug as server_slug,s.driver,s.node_id as node,p.id as process,p.name as process_name,
        n.wireguard_ip as host,s.port,s.status as server_status,s.root_password as admin_password
        from database_connections c left join database_servers s on s.id=c.database_server_id
        left join processes p on p.id=s.process_id left join nodes n on n.id=s.node_id and n.status='active'
        where c.slug=? and c.id=?"#)
        .bind(&slug).bind(connection).select_one_as::<Target>().await?
    else { return Ok(missing()); };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if let Some(identity) = &identity
        && let Some(answer) = replay_kind(KIND, &mut tx, identity, id).await?
    {
        return Ok(answer);
    }
    let driver = target.driver.as_deref().unwrap_or_default();
    let server_slug = target.server_slug.as_deref().unwrap_or_default();
    if input.replication
        && (target.connection_driver != "pgsql" || (target.server.is_some() && driver != "pgsql"))
    {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            "Replication users require a PostgreSQL Database server.",
        ));
    }
    if driver == "redis" {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            &format!(
                "Database connection [{slug}] is on Valkey server [{server_slug}], where each user is a connection. Run database:create --server instead."
            ),
        ));
    }
    let (Some(server), Some(node), Some(database)) = (target.server, target.node, target.database)
    else {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.server_required",
            &format!("Database connection [{slug}] is not on a Database server."),
        ));
    };
    if driver == "pgsql" && !input.password.bytes().all(|c| (b' '..=b'~').contains(&c)) {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "A PostgreSQL password must contain printable ASCII characters.",
        ));
    }
    if let Some(answer) = super::public_create::removal_guard(&mut tx, server).await? {
        return Ok(answer);
    }
    let lock = format!("database_user:{server}");
    if tx
        .query("select id from operations where lock_key in (?,?,?) limit 1")
        .bind(&lock)
        .bind(format!("database_server:{server}"))
        .bind(target.process.map(|process| format!("process:{process}")))
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(reject(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
        ));
    }
    let username = &input.username;
    if reserved(driver, username) {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.user_reserved",
            &format!(
                "User [{username}] is the server's admin login or a system role. Orbit never makes or changes it."
            ),
        ));
    }
    if tx
        .query(
            "select id from database_connections where database_server_id=? and username=? limit 1",
        )
        .bind(server)
        .bind(username)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(reject(
            StatusCode::CONFLICT,
            "database.name_conflict",
            &format!(
                "User [{username}] belongs to a connection on Database server [{server_slug}]."
            ),
        ));
    }
    if tx.query("select u.id from database_users u join database_connections c on c.id=u.database_connection_id
        where c.database_server_id=? and c.id<>? and u.username=? limit 1")
        .bind(server).bind(target.connection).bind(username).scalar::<i64>().await?.is_some() {
        return Ok(reject(StatusCode::CONFLICT, "database.name_conflict", &format!(
            "User [{username}] belongs to another connection on Database server [{server_slug}].")));
    }
    #[derive(laravel::db::FromRow)]
    struct RecordedUser {
        replication: i64,
        privileges: String,
    }

    let recorded = tx
        .query("select replication, privileges from database_users where database_connection_id=? and username=? limit 1")
        .bind(target.connection)
        .bind(username)
        .select_one_as::<RecordedUser>()
        .await?;
    let known = recorded.is_some();
    let limit = if driver == "pgsql" { 63 } else { 64 };
    if !valid_identifier(&database, limit) {
        return Ok(invalid("database", "The database name is invalid."));
    }
    let Some((process, name)) = target
        .process
        .zip(target.process_name.as_deref())
        .filter(|(_, name)| super::create::valid_slug(name))
    else {
        return Ok(user_create::unavailable());
    };
    let (Some(owner), Some(host), Some(port), Some(encrypted)) = (
        target.owner.as_deref(),
        target.host.as_deref(),
        target.port,
        target.admin_password.as_deref(),
    ) else {
        return Ok(user_create::unavailable());
    };
    if target.server_status.as_deref() != Some("active")
        || target.connection_driver != driver
        || host.parse::<std::net::Ipv4Addr>().is_err()
        || !valid_identifier(owner, limit)
        || !(1..=65535).contains(&port)
    {
        return Ok(user_create::unavailable());
    }
    let Some(executor) = super::public_create::executor_target_for(
        &mut tx,
        (server, node, driver),
        user_create::REQUIRED,
        user_create::FEATURES,
    )
    .await?
    else {
        return Ok(user_create::unavailable());
    };
    let admin =
        laravel::crypt::decrypt_string(encrypted).map_err(|_| super::read::intent_invalid())?;
    // Use only this connection's last unrecorded attempt. Live verification is still required on both orders.
    let attempt = if known {
        None
    } else {
        tx.query("select case when status in ('failed','cancelled') then json_extract(input,'$.create_attempt') end
            from operations where kind=? and target_type='database_server' and target_id=?
            and json_extract(input,'$.connection_id')=? and json_extract(input,'$.username')=?
            and json_type(input,'$.create_attempt')='text' order by id desc limit 1")
            .bind(KIND).bind(server).bind(target.connection).bind(username).scalar::<String>().await?
    };
    let attempt = attempt.unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let read_only = input.read_only || input.replication;
    let privilege_text = |read_only| match (driver, read_only) {
        ("pgsql", true) => format!("CONNECT, USAGE, SELECT ON \"{database}\""),
        ("pgsql", false) => format!("DATA WRITE ON \"{database}\""),
        (_, true) => format!("SELECT ON `{database}`.*"),
        (_, false) => format!("ALL PRIVILEGES ON `{database}`.*"),
    };
    let recorded_read_only = match recorded.as_ref() {
        Some(user) if user.privileges == privilege_text(true) => Some(true),
        Some(user) if user.privileges == privilege_text(false) => Some(false),
        Some(_) => {
            return Ok(reject(
                StatusCode::CONFLICT,
                "database.name_conflict",
                "The recorded grants for this database user cannot be restored.",
            ));
        }
        None => None,
    };
    let privilege = privilege_text(read_only);
    let mut public = json!({
        "connection_id":target.connection,"server_id":server,"node_id":node,
        "driver":driver,"container":format!("orbit-process-{process}-{name}"),"process_id":process,
        "database":database,"owner":owner,"username":username,"read_only":read_only,
        "replication":input.replication,"known_user":known,"create_attempt":attempt,
        "recorded_replication":recorded.is_some_and(|user| user.replication == 1),
        "recorded_read_only":recorded_read_only,
        "host":host,"port":port,"user":executor.admin,"container_port":executor.container_port,
        "recipient":executor.recipient,"server_revision":executor.server_revision,
        "process_revision":executor.process_revision,"privileges":privilege,"created_by":actor.name,
    });
    if let Err(answer) = user_create::check_live(&public, admin, &executor.recipient).await? {
        return Ok(answer);
    }
    let mut salt = [0; 16];
    getrandom::fill(&mut salt).map_err(|_| std::io::Error::other("credential salt unavailable"))?;
    let payload = json!({"salt":STANDARD.encode(salt), "password":input.password});
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())
        .map_err(|_| std::io::Error::other("credential sealing unavailable"))?;
    let now = engine::now();
    let intent = tx.query("insert into database_execution_intents (target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_server',?,?,?,?,?) returning id")
        .bind(server).bind(node).bind(sealed).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no credential intent id"))?;
    public["intent_id"] = json!(intent);
    let operation = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(server).bind(node).bind(public.to_string()).bind(id)
        .bind(identity.as_ref().map(|v| v.key.as_str())).bind(identity.as_ref().map(|v| v.fingerprint.as_str()))
        .bind(lock).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no operation id"))?;
    super::engine::record_start(&mut tx, operation, &user_create::ENGINE).await?;
    crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = operation_data(&mut tx, operation, false).await?;
    crate::credential_admission::commit(tx).await?;
    drop(writer);
    if engine::publish_start(operation).await.is_err() {
        tracing::error!(
            operation,
            "Database user create start publish was not confirmed"
        );
    }
    Ok(accepted(data, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_excluded_from_the_public_key() {
        let one = br#"{"username":"guest","password":"one","read_only":true}"#;
        let two = br#"{"read_only":true,"password":"two","username":"guest"}"#;
        assert_eq!(fingerprint(3, one), fingerprint(3, two));
        assert_ne!(fingerprint(3, one), fingerprint(4, one));
        assert!(parse(br#"{"username":"1guest","password":"one"}"#).is_err());
    }
}
