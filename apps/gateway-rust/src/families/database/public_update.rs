use std::net::SocketAddr;

use super::{
    notices,
    server_create::{accepted, invalid, missing, reject},
    update,
    user_public::{replay_kind, request_fingerprint},
    validation,
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    firewall_ingress::PhpIngress,
    firewall_notices,
    public_http::{CommandAudit, PublicInput},
    swamp_start,
};
use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use laravel::db::AnyTransaction;
use serde_json::{Map, Value, json};

const KIND: &str = "database.update";
const COMMAND: &str = "database:update";
pub(super) const FIELDS: &[&str] = &[
    "driver", "node_id", "host", "port", "database", "path", "username", "password",
];

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(ingress) = ingress {
        return update::admit(ConnectInfo(peer), Path(slug), Some(ingress), headers, body).await;
    }
    let id = activity_http::request_id(&headers);
    let response_id = id.clone();
    laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, body) {
            Ok(input) => input,
            Err(answer) => {
                return CommandAudit::refuse_unparsed(
                    COMMAND,
                    &id,
                    peer,
                    &laravel::axum::http::Method::PATCH,
                    &uri,
                    answer,
                )
                .await;
            }
        };
        let audit = match CommandAudit::start_for(
            COMMAND,
            &id,
            peer,
            &laravel::axum::http::Method::PATCH,
            &uri,
            &input.fields,
        )
        .await
        {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let (status, data, _) = prepare(peer, slug, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(|_| unavailable());
        if audit.finish(None, status.as_u16(), &data).await.is_err() {
            tracing::error!("Database update Activity completion failed");
        }
        activity_http::respond(status, &id, data)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, data, _) = unavailable();
        activity_http::respond(status, &response_id, data)
    })
}

fn unavailable() -> Answer {
    reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "database.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
    )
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
    let Some(connection) = gateway_db()?
        .query("select id from database_connections where slug=?")
        .bind(&slug)
        .scalar::<i64>()
        .await?
    else {
        return Ok(missing());
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    let mut keys = headers.get_all("idempotency-key").iter();
    let replay = if let Some(key) = keys.next() {
        let Some(key) = key.to_str().ok().filter(|key| {
            keys.next().is_none()
                && (1..=128).contains(&key.len())
                && key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
        }) else {
            return Ok(invalid(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            ));
        };
        let replay = Replay {
            key: key.to_owned(),
            fingerprint: request_fingerprint(connection, body, Some("password")),
        };
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay_kind(KIND, &mut tx, &replay, id).await? {
            return Ok(answer);
        }
        Some(replay)
    } else {
        None
    };
    let fields = match super::create::object(body, FIELDS) {
        Ok(fields) => fields,
        Err(message) => return Ok(invalid("body", message)),
    };
    let exists =
        validation::reference_exists(&mut gateway_db()?.begin().await?, &fields, "node_id").await?;
    if let Err(answer) = validate(&fields, exists) {
        return Ok(answer);
    }
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseUpdate {
            slug,
            connection,
            fields,
        },
    })
    .await
    .unwrap_or_else(unavailable))
}

fn validate(fields: &Map<String, Value>, node_exists: bool) -> Result<(), Answer> {
    if fields.is_empty() {
        return Err(invalid(
            "body",
            "Provide at least one database connection field.",
        ));
    }
    if fields.keys().any(|key| !FIELDS.contains(&key.as_str())) {
        return Err(invalid(
            "body",
            "The request body contains unsupported top-level keys.",
        ));
    }
    let mut errors = Map::new();
    validate_fields(fields, &mut errors, node_exists);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(super::server_create::invalid_fields(Value::Object(errors)))
    }
}

pub(super) fn validate_fields(
    fields: &Map<String, Value>,
    errors: &mut Map<String, Value>,
    node_exists: bool,
) {
    for &field in FIELDS {
        let Some(value) = fields.get(field) else {
            continue;
        };
        if errors.contains_key(field)
            || validation::blank(value)
            || (field != "driver" && value.is_null())
        {
            continue;
        }
        match field {
            "driver" => {
                if !matches!(value.as_str(), Some("mysql" | "pgsql" | "redis" | "sqlite")) {
                    validation::add(errors, field, "The selected driver is invalid.".into());
                }
            }
            "node_id" => validation::integer(errors, field, value, node_exists),
            "port" => validation::integer(errors, field, value, true),
            _ => {
                let (pattern, max) = match field {
                    "host" => (r"\A[A-Za-z0-9](?:[A-Za-z0-9.-]{0,253}[A-Za-z0-9])?\z", 255),
                    "database" => (r"\A(?:[A-Za-z_][A-Za-z0-9_$]{0,63}|[0-9]{1,3})\z", 64),
                    "path" => (r"\A/[^\x00]{1,1023}\z", 1024),
                    "username" => (r"\A[\x21-\x7e]{1,128}\z", 128),
                    "password" => (r"\A[^\x00]*\z", 1024),
                    _ => unreachable!("declared connection field"),
                };
                validation::string(errors, field, value, 0, max);
                validation::format(errors, field, value, |s| {
                    pcre2::bytes::Regex::new(pattern)
                        .expect("constant pattern")
                        .is_match(s.as_bytes())
                        .unwrap_or(false)
                });
            }
        }
    }
}

#[derive(laravel::db::FromRow)]
struct Stored {
    attributes: String,
    server: Option<i64>,
    server_driver: Option<String>,
    server_node: Option<i64>,
    process: Option<i64>,
    process_name: Option<String>,
}

pub(super) fn normalized(
    old: &Map<String, Value>,
    fields: &Map<String, Value>,
) -> Result<Map<String, Value>, Answer> {
    let mut profile = old.clone();
    profile.extend(fields.clone());
    // The PHP payload keeps nullable integer keys but converts non-integers to null.
    for field in ["node_id", "port"] {
        if fields.get(field).is_some_and(validation::blank) {
            profile.insert(field.into(), Value::Null);
        }
    }
    let driver = profile["driver"].as_str().unwrap_or_default();
    let present = |name: &str| fields.contains_key(name) && !profile[name].is_null();
    let refusal = |message| {
        reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            message,
        )
    };
    match driver {
        "sqlite" => {
            if ["host", "port", "database"].into_iter().any(present) {
                return Err(refusal(
                    "A sqlite connection does not accept host, port, or database.",
                ));
            }
            if profile["path"].is_null() {
                return Err(refusal(
                    "A sqlite connection requires a Unix absolute path.",
                ));
            }
            for field in ["host", "port", "database"] {
                profile.insert(field.to_owned(), Value::Null);
            }
        }
        "mysql" | "pgsql" | "redis" => {
            if present("path") {
                return Err(refusal(
                    "A mysql, pgsql, or redis connection does not accept a sqlite path.",
                ));
            }
            if driver == "redis" && profile["host"].is_null() {
                return Err(refusal("A redis connection requires a host."));
            }
            if driver != "redis" {
                if ["host", "database", "username"]
                    .into_iter()
                    .any(|field| profile[field].is_null())
                {
                    return Err(refusal(
                        "A mysql or pgsql connection requires host, database, and username.",
                    ));
                }
                if old["password"].is_null() && !fields.contains_key("password") {
                    return Err(refusal("A mysql or pgsql connection requires a password."));
                }
            }
            let default = match driver {
                "mysql" => 3306,
                "pgsql" => 5432,
                _ => 6379,
            };
            if profile["port"].is_null() {
                profile.insert("port".into(), json!(default));
            }
            profile.insert("path".into(), Value::Null);
        }
        _ => {
            return Err(reject(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
            ));
        }
    }
    Ok(profile)
}

async fn router_guard(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
    profile: &Map<String, Value>,
) -> laravel::Result<Option<Answer>> {
    let router = tx.query("select cast(value as integer) from settings where scope_type='gateway' and scope_id=0
        and key='ai_router.node_id' and value<>'' and value not glob '*[^0-9]*'
        and exists(select 1 from settings where scope_type='gateway' and scope_id=0 and key='ai_router.enabled' and value='1')
        and exists(select 1 from settings where scope_type='gateway' and scope_id=0 and key='ai_router.cache_connection' and value=?)")
        .bind(slug).scalar::<i64>().await?;
    let Some(router) = router else {
        return Ok(None);
    };
    if tx
        .query(
            "select id from nodes where id=? and status='active' and platform='linux'
        and wireguard_ip is not null and wireguard_ip<>''",
        )
        .bind(router)
        .scalar::<i64>()
        .await?
        .is_none()
    {
        return Ok(Some(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "ai_router.node_invalid",
            "ai-router enable requires an active Linux Node with a WireGuard address.",
        )));
    }
    if profile["driver"] != "redis" {
        return Ok(Some(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "ai_router.cache_invalid",
            "The ai-router cache connection must use the redis driver.",
        )));
    }
    if let Some(node) = profile["node_id"].as_i64()
        && tx.query("select node_id from node_roles where node_id=? and role='database' and status='active'")
            .bind(node).scalar::<i64>().await?.is_none()
    {
        return Ok(Some(reject(StatusCode::UNPROCESSABLE_ENTITY, "ai_router.cache_unplaced",
            "Shared Valkey must run on a Node with the active database role.")));
    }
    Ok(Some(reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "operation.kind_unavailable",
        "AI-router cache updates require native runtime reconvergence.",
    )))
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    slug: String,
    connection: i64,
    fields: Map<String, Value>,
) -> laravel::Result<Answer> {
    let _writer = engine::WRITER.lock().await;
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
            "Active WireGuard peer identity required.",
        ));
    };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    let Some(target) = tx.query(r#"select json_object('driver',c.driver,'node_id',c.node_id,'host',c.host,
        'port',c.port,'database',c."database",'path',c.path,'username',c.username,'password',c.password) as attributes,
        s.id as server,s.driver as server_driver,s.node_id as server_node,p.id as process,p.name as process_name
        from database_connections c left join database_servers s on s.id=c.database_server_id
        left join processes p on p.id=s.process_id where c.id=? and c.slug=?"#)
        .bind(connection).bind(&slug).select_one_as::<Stored>().await?
    else { return Ok(missing()); };
    if let Some(replay) = &replay
        && let Some(answer) = replay_kind(KIND, &mut tx, replay, id).await?
    {
        return Ok(answer);
    }
    if super::write::pending(&mut tx, connection).await? {
        return Ok(super::write::busy());
    }
    let exists = validation::reference_exists(&mut tx, &fields, "node_id").await?;
    if let Err(answer) = validate(&fields, exists) {
        return Ok(answer);
    }
    let mut old: Map<String, Value> = serde_json::from_str(&target.attributes)?;
    if let Some(password) = old["password"].as_str() {
        old.insert(
            "password".into(),
            json!(laravel::crypt::decrypt_string(password)?),
        );
    }
    let profile = match normalized(&old, &fields) {
        Ok(profile) => profile,
        Err(answer) => return Ok(answer),
    };
    if profile["driver"] == "sqlite"
        && tx.query("select t.instance_id from database_connection_targets t join instances i on i.id=t.instance_id
        where t.database_connection_id=? and i.node_id is not ? limit 1")
            .bind(connection).bind(profile["node_id"].as_i64()).scalar::<i64>().await?.is_some()
    {
        return Ok(reject(StatusCode::UNPROCESSABLE_ENTITY, "database.node_mismatch",
            "A SQLite connection must be on the same Node as every attached Instance."));
    }
    if let Some(driver) = &target.server_driver {
        let changed = FIELDS.iter().any(|field| {
            (*field != "database" || driver != "redis") && old[*field] != profile[*field]
        });
        if changed {
            let message = if driver == "redis" {
                "Create a new Valkey connection and move its clients instead of changing its identity or credentials."
            } else {
                "Create a new managed connection and move its consumers instead of changing its identity or credentials."
            };
            return Ok(reject(
                StatusCode::CONFLICT,
                "database.server_connection_managed",
                message,
            ));
        }
    }
    let index = if target.server_driver.as_deref() == Some("redis")
        && old["database"] != profile["database"]
    {
        match profile["database"].as_str() {
            Some(value) => match value
                .parse::<i64>()
                .ok()
                .filter(|_| value.bytes().all(|b| b.is_ascii_digit()))
            {
                Some(index) => Some(index),
                None => {
                    return Ok(invalid(
                        "database",
                        "The database index is outside the range configured on this server.",
                    ));
                }
            },
            None => None,
        }
    } else {
        None
    };
    if let Some(answer) = router_guard(&mut tx, &slug, &profile).await? {
        return Ok(answer);
    }
    let mut patch: Map<String, Value> = profile
        .into_iter()
        .filter(|(key, _)| {
            fields.contains_key(key)
                || (fields.contains_key("driver")
                    && matches!(key.as_str(), "host" | "port" | "database" | "path"))
        })
        .collect();
    let node = if let Some(node) = target.server_node {
        Some(node)
    } else {
        tx.query(
            "select n.id from nodes n join node_roles r on r.node_id=n.id where n.status='active'
            and r.role='gateway' and r.status='active' order by n.id limit 1",
        )
        .scalar::<i64>()
        .await?
    };
    let Some(node) = node else {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.node_unavailable",
            "This update needs an active Gateway Node to record it.",
        ));
    };
    let now = engine::now();
    let mut public = json!({});
    if let Some(index) = index {
        let (Some(process), Some(name)) = (target.process, target.process_name) else {
            return Ok(reject(
                StatusCode::BAD_GATEWAY,
                "database.server_command_failed",
                "The server has no Process.",
            ));
        };
        if !super::create::valid_slug(&name) {
            return Ok(unavailable());
        }
        if let Err(answer) = swamp_start::ssh_input(&mut tx, node).await? {
            return Ok(answer);
        }
        public = json!({"server_id":target.server,"container":format!("orbit-process-{process}-{name}"),"index":index});
        let payload = json!({"commands":[],"projection":{"connection_update":patch},
            "admission":{"kind":KIND,"input":public}});
        let sealed = laravel::crypt::encrypt_string(&payload.to_string())?;
        let intent = tx.query("insert into database_execution_intents(target_type,target_id,node_id,payload,created_at,updated_at)
            values ('database_connection',?,?,?,?,?) returning id").bind(connection).bind(node).bind(sealed)
            .bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(|| std::io::Error::other("no update intent id"))?;
        public["intent_id"] = json!(intent);
    } else {
        if let Some(password) = patch.get("password").and_then(Value::as_str) {
            patch.insert(
                "password".into(),
                json!(laravel::crypt::encrypt_string(password)?),
            );
        }
        apply_patch(&mut tx, connection, patch, &now).await?;
        notices::connection(&mut tx, "database.updated", connection).await?;
    }
    let operation = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'database_connection',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id")
        .bind(KIND).bind(connection).bind(node).bind(public.to_string()).bind(id)
        .bind(replay.as_ref().map(|value| value.key.as_str()))
        .bind(replay.as_ref().map(|value| value.fingerprint.as_str()))
        .bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no database update Operation"))?;
    firewall_notices::operation(&mut tx, operation, true, true).await?;
    if index.is_some() {
        swamp_start::start(
            &mut tx,
            operation,
            node,
            Some("operation-database-connection-update"),
        )
        .await?;
    } else {
        tx.query(
            "update operations set status='succeeded',sequence=2,result='{\"backend\":\"active\"}',
            started_at=?,finished_at=? where id=?",
        )
        .bind(&now)
        .bind(&now)
        .bind(operation)
        .statement()
        .await?;
        firewall_notices::operation(&mut tx, operation, false, true).await?;
    }
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    crate::credential_admission::commit(tx).await?;
    Ok(accepted(data, id))
}

async fn apply_patch(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    patch: Map<String, Value>,
    now: &str,
) -> laravel::Result<()> {
    tx.query(r#"with patch(value) as (values (?)) update database_connections set
        driver=case when json_type(value,'$.driver') is null then driver else json_extract(value,'$.driver') end,
        node_id=case when json_type(value,'$.node_id') is null then node_id else json_extract(value,'$.node_id') end,
        host=case when json_type(value,'$.host') is null then host else json_extract(value,'$.host') end,
        port=case when json_type(value,'$.port') is null then port else json_extract(value,'$.port') end,
        "database"=case when json_type(value,'$.database') is null then "database" else json_extract(value,'$.database') end,
        path=case when json_type(value,'$.path') is null then path else json_extract(value,'$.path') end,
        username=case when json_type(value,'$.username') is null then username else json_extract(value,'$.username') end,
        password=case when json_type(value,'$.password') is null then password else json_extract(value,'$.password') end,
        updated_at=? from patch where id=?"#)
        .bind(Value::Object(patch).to_string()).bind(now).bind(id).statement().await?;
    Ok(())
}
