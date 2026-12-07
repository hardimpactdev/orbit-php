use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::ConnectInfo,
        http::{HeaderMap, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{
    create::{self, managed_name, system_database, system_database_error, valid_slug},
    notices, public_update,
    server_create::{accepted, invalid, invalid_fields, reject},
    user_public::replay_kind,
    validation,
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    public_http::{CommandAudit, PublicInput},
    swamp_start,
};

const KIND: &str = "database.create";
const COMMAND: &str = "database:create";
const FIELDS: &[&str] = &[
    "slug",
    "driver",
    "node_id",
    "host",
    "port",
    "database",
    "path",
    "username",
    "password",
    "server",
    "instance_id",
    "patterns",
    "allow",
    "locale",
    "test_processes",
];

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
                    &laravel::axum::http::Method::POST,
                    &uri,
                    answer,
                )
                .await;
            }
        };
        let audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &input.fields).await {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let (status, data, _) = prepare(peer, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(|_| unavailable());
        if audit.finish(None, status.as_u16(), &data).await.is_err() {
            tracing::error!("Database creation Activity completion failed");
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
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    let replay = match credential_admission::untargeted_replay(headers, body, &[]) {
        Ok(replay) => replay,
        Err(answer) => return Ok(answer),
    };
    if let Some(replay) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay_kind(KIND, &mut tx, replay, id).await? {
            return Ok(answer);
        }
    }
    let fields = match create::object(body, FIELDS) {
        Ok(fields) => fields,
        Err(message) => return Ok(invalid("body", message)),
    };
    {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(selector) = fields.get("server") {
            let driver = tx
                .query("select driver from database_servers where slug=?")
                .bind(selector.as_str())
                .scalar::<String>()
                .await?;
            let exists = validation::reference_exists(&mut tx, &fields, "instance_id").await?;
            if let Err(answer) = managed(&fields, driver.as_deref(), exists) {
                return Ok(answer);
            }
        } else {
            let exists = validation::reference_exists(&mut tx, &fields, "node_id").await?;
            if let Err(answer) = registration(&fields, exists) {
                return Ok(answer);
            }
        }
    }
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseCreate { fields },
    })
    .await
    .unwrap_or_else(unavailable))
}

fn registration(
    fields: &Map<String, Value>,
    node_exists: bool,
) -> Result<(&str, Map<String, Value>), Answer> {
    let mut errors = Map::new();
    validation::slug(
        &mut errors,
        "slug",
        fields.get("slug").unwrap_or(&Value::Null),
    );
    validation::required(
        &mut errors,
        "driver",
        fields.get("driver").unwrap_or(&Value::Null),
    );
    public_update::validate_fields(fields, &mut errors, node_exists);
    for &field in &[
        "server",
        "instance_id",
        "patterns",
        "allow",
        "locale",
        "test_processes",
    ] {
        if fields.contains_key(field) {
            validation::missing(&mut errors, field);
        }
    }
    if !errors.is_empty() {
        return Err(invalid_fields(Value::Object(errors)));
    }
    let defaults = public_update::FIELDS
        .iter()
        .map(|name| ((*name).to_owned(), Value::Null))
        .collect();
    let mut supplied = fields.clone();
    let slug = fields["slug"].as_str().expect("validated slug");
    supplied.remove("slug");
    let profile = public_update::normalized(&defaults, &supplied)?;
    if matches!(profile["driver"].as_str(), Some("mysql" | "pgsql"))
        && profile["password"].is_null()
    {
        return Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "A mysql or pgsql connection requires a password.",
        ));
    }
    Ok((slug, profile))
}

#[derive(laravel::db::FromRow)]
struct Server {
    id: i64,
    node: i64,
    driver: String,
    status: String,
    port: i64,
    host: Option<String>,
    process: Option<i64>,
    process_name: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Managed<'a> {
    slug: &'a str,
    server: &'a str,
    instance_id: Option<i64>,
    patterns: Vec<&'a str>,
    allow: Vec<&'a str>,
    database: Option<i64>,
    locale: Option<&'a str>,
    test_processes: Option<i64>,
}

fn acl_list<'a>(
    errors: &mut Map<String, Value>,
    field: &str,
    value: &'a Value,
    limit: usize,
) -> Vec<(String, &'a Value)> {
    if !validation::required(errors, field, value) {
        return Vec::new();
    }
    let entries: Vec<_> = match value {
        Value::Array(values) => values
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        Value::Object(values) => values.iter().map(|(k, v)| (k.clone(), v)).collect(),
        _ => {
            validation::add(
                errors,
                field,
                format!("The {field} field must be an array."),
            );
            Vec::new()
        }
    };
    if !value.is_array()
        && !(value.is_object()
            && entries
                .iter()
                .enumerate()
                .all(|(i, (k, _))| *k == i.to_string()))
    {
        validation::add(errors, field, format!("The {field} field must be a list."));
    }
    let size = validation::size(value);
    if size < 1 {
        validation::add(
            errors,
            field,
            format!("The {field} field must have at least 1 items."),
        );
    }
    if size > limit {
        validation::add(
            errors,
            field,
            format!("The {field} field must not have more than {limit} items."),
        );
    }
    entries
}

fn acl_entries<'a>(
    errors: &mut Map<String, Value>,
    field: &str,
    entries: Vec<(String, &'a Value)>,
) -> Vec<&'a str> {
    let (limit, pattern) = if field == "patterns" {
        (255, r"\A(?![~%&*?\[\\])[\x21-\x7e]+\z")
    } else {
        (
            128,
            r"\A(?:@[a-z]+|[a-z][a-z0-9_.-]*(?:\|[a-z][a-z0-9_.-]*)?)\z",
        )
    };
    let regex = pcre2::bytes::Regex::new(pattern).expect("constant Valkey ACL expression");
    let mut list = Vec::new();
    for (key, value) in entries {
        let name = format!("{field}.{key}");
        if validation::required(errors, &name, value) {
            validation::string(errors, &name, value, 0, limit);
            validation::format(errors, &name, value, |s| {
                regex.is_match(s.as_bytes()).unwrap_or(false)
            });
            if field == "allow" && refused_value(value, &["@all", "@scripting"]) {
                validation::add(errors, &name, format!("The selected {name} is invalid."));
            }
            if let Some(s) = value.as_str() {
                list.push(s);
            }
        }
    }
    list
}

fn refused_value(value: &Value, refused: &[&str]) -> bool {
    let refused = |v: &Value| v.as_str().is_some_and(|s| refused.contains(&s));
    match value {
        Value::Array(values) => values.iter().any(refused),
        Value::Object(values) => values.values().any(refused),
        _ => refused(value),
    }
}

fn managed<'a>(
    fields: &'a Map<String, Value>,
    driver: Option<&str>,
    instance_exists: bool,
) -> Result<Managed<'a>, Answer> {
    let mut errors = Map::new();
    let value = |key: &str| fields.get(key).unwrap_or(&Value::Null);
    let redis = driver == Some("redis");
    let sql = matches!(driver, Some("mysql" | "pgsql"));
    validation::slug(&mut errors, "slug", value("slug"));
    if redis && refused_value(value("slug"), &["default"]) {
        validation::add(&mut errors, "slug", "The selected slug is invalid.".into());
    }
    validation::slug(&mut errors, "server", value("server"));
    if let Some(count) = fields.get("test_processes") {
        if !sql {
            validation::missing(&mut errors, "test_processes");
        } else if validation::required(&mut errors, "test_processes", count) {
            validation::integer(&mut errors, "test_processes", count, true);
        }
    }
    if !validation::required_value_missing(value("test_processes"))
        && validation::required_value_missing(value("instance_id"))
    {
        validation::add(
            &mut errors,
            "instance_id",
            "The instance id field is required when test processes is present.".into(),
        );
    } else if let Some(instance) = fields.get("instance_id").filter(|v| !validation::blank(v)) {
        validation::integer(&mut errors, "instance_id", instance, instance_exists);
    }
    for &name in public_update::FIELDS {
        if let Some(v) = fields.get(name) {
            if name == "database" && redis {
                if !validation::blank(v) {
                    validation::integer(&mut errors, name, v, true);
                }
            } else if name != "database" || driver.is_some() {
                validation::missing(&mut errors, name);
            }
        }
    }
    let mut patterns = Vec::new();
    let mut allow = Vec::new();
    if redis {
        if fields.contains_key("locale") {
            validation::missing(&mut errors, "locale");
        }
        let pattern_values = acl_list(&mut errors, "patterns", value("patterns"), 32);
        let allow_values = acl_list(&mut errors, "allow", value("allow"), 64);
        patterns = acl_entries(&mut errors, "patterns", pattern_values);
        allow = acl_entries(&mut errors, "allow", allow_values);
    } else if sql {
        let extras = if driver == Some("pgsql") {
            ["patterns", "allow", "locale"]
        } else {
            ["locale", "patterns", "allow"]
        };
        for name in extras {
            if let Some(v) = fields.get(name) {
                if name == "locale" && driver == Some("pgsql") {
                    if validation::required(&mut errors, name, v) {
                        if !v.is_string() {
                            validation::add(
                                &mut errors,
                                name,
                                "The locale field must be a string.".into(),
                            );
                        }
                        if !matches!(v.as_str(), Some("C" | "C.UTF-8")) {
                            validation::add(
                                &mut errors,
                                name,
                                "The selected locale is invalid.".into(),
                            );
                        }
                    }
                } else {
                    validation::missing(&mut errors, name);
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(invalid_fields(Value::Object(errors)));
    }
    Ok(Managed {
        slug: value("slug").as_str().expect("validated slug"),
        server: value("server").as_str().expect("validated server"),
        instance_id: value("instance_id").as_i64(),
        test_processes: value("test_processes").as_i64(),
        locale: value("locale").as_str(),
        patterns,
        allow,
        database: value("database").as_i64(),
    })
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    fields: Map<String, Value>,
) -> laravel::Result<Answer> {
    if fields.keys().any(|k| !FIELDS.contains(&k.as_str())) {
        return Ok(invalid(
            "body",
            "The request body contains unsupported top-level keys.",
        ));
    }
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
    if let Some(replay) = &replay
        && let Some(answer) = replay_kind(KIND, &mut tx, replay, id).await?
    {
        return Ok(answer);
    }
    let answer = if let Some(selector) = fields.get("server") {
        let server = tx.query("select s.id,s.node_id as node,s.driver,s.status,s.port,n.wireguard_ip as host,p.id as process,p.name as process_name
            from database_servers s join nodes n on n.id=s.node_id left join processes p on p.id=s.process_id where s.slug=?")
            .bind(selector.as_str()).select_one_as::<Server>().await?;
        let exists = validation::reference_exists(&mut tx, &fields, "instance_id").await?;
        let input = match managed(
            &fields,
            server.as_ref().map(|server| server.driver.as_str()),
            exists,
        ) {
            Ok(input) => input,
            Err(answer) => return Ok(answer),
        };
        let Some(server) = server else {
            return Ok(reject(
                StatusCode::NOT_FOUND,
                "database.server_missing",
                &format!("Database server [{}] does not exist.", input.server),
            ));
        };
        match admit_managed(&mut tx, id, replay.as_ref(), &actor.name, &input, &server).await? {
            Ok((data, operation)) => {
                crate::credential_admission::commit(tx).await?;
                create::worker::publish(operation).await;
                return Ok(accepted(data, id));
            }
            Err(answer) => return Ok(answer),
        }
    } else {
        let exists = validation::reference_exists(&mut tx, &fields, "node_id").await?;
        let (slug, profile) = match registration(&fields, exists) {
            Ok(profile) => profile,
            Err(answer) => return Ok(answer),
        };
        match register(&mut tx, slug, profile).await? {
            Ok(data) => (
                StatusCode::CREATED,
                json!({"data":data,"meta":{"request_id":id}}),
                None,
            ),
            Err(answer) => return Ok(answer),
        }
    };
    crate::credential_admission::commit(tx).await?;
    Ok(answer)
}

async fn register(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
    fields: Map<String, Value>,
) -> laravel::Result<Result<Value, Answer>> {
    if tx
        .query("select id from database_connections where slug=?")
        .bind(slug)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(slug_conflict(slug)));
    }
    let password = fields["password"]
        .as_str()
        .map(laravel::crypt::encrypt_string)
        .transpose()?;
    let now = engine::now();
    let connection = tx.query(r#"insert into database_connections (slug,driver,node_id,host,port,"database",path,username,password,created_at,updated_at)
        values (?,?,?,?,?,?,?,?,?,?,?) returning id"#)
        .bind(slug).bind(fields["driver"].as_str()).bind(fields["node_id"].as_i64()).bind(fields["host"].as_str())
        .bind(fields["port"].as_i64()).bind(fields["database"].as_str()).bind(fields["path"].as_str())
        .bind(fields["username"].as_str()).bind(password.as_deref()).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no registered connection id"))?;
    notices::connection(tx, "database.created", connection).await?;
    let mut data = fields;
    data.remove("password");
    data.extend(json!({"id":connection,"slug":slug,"has_password":password.is_some(),"server":null,
         "owner_instance_id":null,"test_database":null,"lan_host":null,"locale":null,"test_processes":null})
        .as_object().cloned().unwrap_or_default());
    Ok(Ok(Value::Object(data)))
}

fn slug_conflict(slug: &str) -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.slug_conflict",
        &format!("Database connection [{slug}] already exists."),
    )
}

#[derive(laravel::db::FromRow)]
struct Instance {
    project: String,
    name: String,
}

#[derive(laravel::db::FromRow)]
struct Stored {
    id: i64,
    attributes: String,
}

async fn admit_managed(
    tx: &mut AnyTransaction<'_>,
    id: &str,
    replay: Option<&Replay>,
    actor: &str,
    input: &Managed<'_>,
    server: &Server,
) -> laravel::Result<Result<(Value, i64), Answer>> {
    let instance = if let Some(instance) = input.instance_id {
        let found = tx.query("select p.slug as project,i.name from instances i join projects p on p.id=i.project_id where i.id=?")
            .bind(instance).select_one_as::<Instance>().await?;
        if found.is_none() {
            return Ok(Err(invalid(
                "instance_id",
                "The selected instance id is invalid.",
            )));
        }
        found
    } else {
        None
    };
    if server.status != "active" {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "database.server_inactive",
            &format!(
                "Database server [{}] is not active. Run database:server:create again to finish it.",
                input.server
            ),
        )));
    }
    if let Some(answer) = server_guard(tx, server.id).await? {
        return Ok(Err(answer));
    }
    let existing = stored(tx, input.slug).await?;
    if let Some(connection) = &existing
        && let Some(public) = retry(tx, input, connection).await?
    {
        let target = match executor_target(tx, server).await? {
            Ok(target) => target,
            Err(answer) => return Ok(Err(answer)),
        };
        return start(tx, id, replay, server, &target, as_retry(public)).await;
    }
    if instance.is_some() && server.driver == "redis" {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            &format!(
                "Database server [{}] is a Valkey server, which holds no Instance databases.",
                input.server
            ),
        )));
    }
    let DatabaseNames {
        database,
        test,
        count,
    } = match names(input, server, instance.is_some()) {
        Ok(names) => names,
        Err(answer) => return Ok(Err(answer)),
    };
    // The executor check follows the request's own refusals (slug, driver, names), as PHP orders them, and precedes the
    // first record. `adopt` marks an owner the Gateway already recorded: the Instance's shared owner, or a repair's.
    let (connection, repair, adopt, target) = if let Some(connection) = existing {
        let data: Value = serde_json::from_str(&connection.attributes)?;
        if server.driver != "pgsql"
            || instance.is_none()
            || data["database_server_id"] != server.id
            || data["owner_instance_id"] != json!(input.instance_id)
            || data["database"] != json!(database)
            || data["test_database"] != json!(test)
            || data["test_processes"] != json!(count)
            || data["locale"] != json!(input.locale)
        {
            return Ok(Err(slug_conflict(input.slug)));
        }
        let target = match executor_target(tx, server).await? {
            Ok(target) => target,
            Err(answer) => return Ok(Err(answer)),
        };
        (connection, true, true, target)
    } else {
        let (user, password, new) =
            credentials(tx, input, server, instance.as_ref(), database.as_deref()).await?;
        if let Some(answer) = names_guard(
            tx,
            input,
            server,
            database.as_deref(),
            test.as_deref(),
            count,
            &user,
            new,
        )
        .await?
        {
            return Ok(Err(answer));
        }
        let target = match executor_target(tx, server).await? {
            Ok(target) => target,
            Err(answer) => return Ok(Err(answer)),
        };
        let now = engine::now();
        let password = laravel::crypt::encrypt_string(&password)?;
        let connection = tx.query(r#"insert into database_connections
            (slug,driver,node_id,database_server_id,owner_instance_id,host,port,"database",locale,test_processes,test_database,
             username,password,created_at,updated_at)
             values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) returning id"#)
            .bind(input.slug).bind(&server.driver).bind(server.node).bind(server.id).bind(input.instance_id)
            .bind(server.host.as_deref()).bind(server.port).bind(database.as_deref()).bind(input.locale).bind(count)
            .bind(test.as_deref()).bind(&user).bind(password).bind(&now).bind(&now).insert_returning_id().await?
            .ok_or_else(|| std::io::Error::other("no managed database connection id"))?;
        let privileges = privileges(
            input,
            &server.driver,
            database.as_deref().unwrap_or_default(),
            test.as_deref(),
        );
        tx.query("insert into database_users (database_connection_id,username,privileges,created_by,created_at,updated_at)
            values (?,?,?,?,?,?)").bind(connection).bind(user).bind(privileges).bind(actor).bind(&now).bind(&now).statement().await?;
        (
            stored(tx, input.slug)
                .await?
                .ok_or_else(|| std::io::Error::other("reserved database connection disappeared"))?,
            false,
            !new,
            target,
        )
    };
    let Some((process, name)) = server
        .process
        .zip(server.process_name.as_deref())
        .filter(|(_, name)| valid_slug(name))
    else {
        return Ok(Err(reject(
            StatusCode::BAD_GATEWAY,
            "database.server_command_failed",
            "The server has no Process.",
        )));
    };
    let mut record = unsealed(&connection)?;
    let password = record["password"]
        .as_str()
        .ok_or_else(|| std::io::Error::other("managed database credential missing"))?;
    let mut salt = [0; 16];
    getrandom::fill(&mut salt)
        .map_err(|_| std::io::Error::other("database salt generation failed"))?;
    use base64::Engine as _;
    let mut databases: Vec<_> = if server.driver == "redis" {
        vec![]
    } else {
        database.into_iter().collect()
    };
    databases.extend(pool(test.as_deref(), count));
    let safe = json!({"repair":repair,"driver":server.driver,"username":record["username"],
        "databases":databases,"test_prefix":test.filter(|_|server.driver=="mysql"),"locale":input.locale,
        "host":server.host,"port":server.port,"container":format!("orbit-process-{process}-{name}"),
        "index":input.database,"patterns":input.patterns,"allow":input.allow,
        "payload":{"password":password,"salt":base64::engine::general_purpose::STANDARD.encode(salt)}});
    let planned = (
        safe["username"].clone(),
        safe["databases"].clone(),
        safe["test_prefix"].clone(),
    );
    let now = engine::now();
    let mut public =
        json!({"connection_id":connection.id,"server_id":server.id,"driver":server.driver});
    let payload = json!({"commands":{"database-apply":{"name":KIND,"input":safe,"protected":["payload"],"redactions":[password]}},
        "projection":{"created_connection":connection.id,"attach_instance":input.instance_id},
        "admission":{"kind":KIND,"input":public},"request":input,"record":record.take()});
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())?;
    let intent = tx.query("insert into database_execution_intents(target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_server',?,?,?,?,?) returning id").bind(server.id).bind(server.node).bind(sealed)
        .bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(||std::io::Error::other("no database create intent id"))?;
    public["intent_id"] = json!(intent);
    // A repair runs the same create again: the attempt of the connection's last create tags what it made.
    let attempt = tx
        .query("select json_extract(input,'$.create_attempt') from operations where kind=? and json_extract(input,'$.connection_id')=?
            and json_type(input,'$.create_attempt')='text' order by id desc limit 1")
        .bind(KIND)
        .bind(connection.id)
        .scalar::<String>()
        .await?
        .filter(|_| repair)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let extra = json!({"node_id":server.node, "process_id":process, "container":format!("orbit-process-{process}-{name}"),
        "owner":planned.0, "databases":planned.1, "test_prefix":planned.2, "locale":input.locale,
        "host":server.host, "port":server.port, "container_port":target.container_port, "user":target.admin,
        "attach_instance":input.instance_id, "create_attempt":attempt, "adopt_owner":adopt,
        "reserved_connection":!repair});
    public
        .as_object_mut()
        .ok_or_else(|| std::io::Error::other("database create input is not an object"))?
        .extend(extra.as_object().cloned().unwrap_or_default());
    start(tx, id, replay, server, &target, public).await
}

/// A retry follows a run that kept its connection: check-names passed, so the owner and maybe databases exist. The retry
/// never gives the connection back, whatever step it fails at.
fn as_retry(mut public: Value) -> Value {
    public["reserved_connection"] = json!(false);
    public
}

/// What the executor needs before anything is recorded: a driver with create actions (Valkey has none yet), the server's
/// running Docker Process, the Node's recipient key and its report of the create actions, and a usable admin credential.
/// Any gap is `409 database.executor_unavailable`.
pub(super) struct ExecutorTarget {
    pub(super) admin: &'static str,
    pub(super) container_port: i64,
    pub(super) recipient: String,
    pub(super) server_revision: Option<String>,
    pub(super) process_revision: Option<String>,
}

async fn executor_target(
    tx: &mut AnyTransaction<'_>,
    server: &Server,
) -> laravel::Result<Result<ExecutorTarget, Answer>> {
    Ok(executor_target_for(
        tx,
        (server.id, server.node, &server.driver),
        create::worker::REQUIRED,
        create::worker::FEATURES,
    )
    .await?
    .ok_or_else(create::executor_unavailable))
}

/// The executor check for one server's SQL operation: its running Docker Process, its admin credential, the Node's
/// recipient key and the Node's report of `required` with `features`. `None` is any gap; the caller refuses with its own
/// `409 database.executor_unavailable` before anything is recorded. database.destroy shares it.
pub(super) async fn executor_target_for(
    tx: &mut AnyTransaction<'_>,
    (server_id, node, driver): (i64, i64, &str),
    required: &[orbit_executor_core::action::Action],
    features: &[&str],
) -> laravel::Result<Option<ExecutorTarget>> {
    let (admin, container_port) = match driver {
        "pgsql" => ("postgres", 5432),
        "mysql" => ("root", 3306),
        _ => return Ok(None),
    };
    let row = tx
        .query(
            r"select s.root_password,s.updated_at,p.updated_at,p.runtime,p.status,p.desired_state from database_servers s
            left join processes p on p.id=s.process_id and p.owner_id=s.node_id and p.owner_type='App\Models\Node' where s.id=?",
        )
        .bind(server_id)
        .select_one_as::<(String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)>()
        .await?;
    let Some((root, server_revision, process_revision, runtime, status, desired)) = row else {
        return Ok(None);
    };
    let process_ready = runtime.as_deref() == Some("docker")
        && status.as_deref() == Some("active")
        && desired.as_deref() == Some("running");
    let admin_ready = laravel::crypt::decrypt_string(&root).is_ok_and(|password| {
        !password.is_empty() && password.len() <= 1024 && !password.contains('\0')
    });
    let Some(recipient) = super::credentials::recipient_in(tx, node)
        .await?
        .filter(|_| process_ready && admin_ready)
    else {
        return Ok(None);
    };
    let report = tokio::time::timeout(std::time::Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| {
            serde_json::from_value::<orbit_nats::machine::NodeCapabilities>(report).ok()
        });
    let featured = report.as_ref().is_some_and(|report| {
        features
            .iter()
            .all(|feature| report.features.iter().any(|entry| entry == feature))
    });
    if !featured || !create::reports_actions(report.as_ref(), required) {
        return Ok(None);
    }
    Ok(Some(ExecutorTarget {
        admin,
        container_port,
        recipient,
        server_revision,
        process_revision,
    }))
}

/// Records the engine-run Operation under the server fence and admits its first step; the caller publishes the start
/// after its commit. Another Operation on the server or its Process refuses before anything is recorded.
async fn start(
    tx: &mut AnyTransaction<'_>,
    id: &str,
    replay: Option<&Replay>,
    server: &Server,
    target: &ExecutorTarget,
    mut input: Value,
) -> laravel::Result<Result<(Value, i64), Answer>> {
    let fence = format!("database_server:{}", server.id);
    input["server_revision"] = json!(target.server_revision);
    input["process_revision"] = json!(target.process_revision);
    input["recipient"] = json!(target.recipient);
    let process = input["process_id"].as_i64();
    if tx
        .query("select id from operations where lock_key=? or (status in ('queued','running','waiting')
            and (lock_key in (?,?) or (target_type='database_server' and target_id=?))) limit 1")
        .bind(&fence)
        .bind(format!("database_user:{}", server.id))
        .bind(process.map(|process| format!("process:{process}")))
        .bind(server.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target.")));
    }
    let now = engine::now();
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(server.id)
        .bind(server.node)
        .bind(input.to_string())
        .bind(id)
        .bind(replay.map(|value| value.key.as_str()))
        .bind(replay.map(|value| value.fingerprint.as_str()))
        .bind(&fence)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database create Operation"))?;
    create::worker::admit(tx, operation).await?;
    let data = firewall::operation_data(tx, operation, false).await?;
    Ok(Ok((data, operation)))
}

pub(super) async fn server_guard(
    tx: &mut AnyTransaction<'_>,
    server: i64,
) -> laravel::Result<Option<Answer>> {
    if tx.query("select id from operations where kind in ('database.create','database.destroy','database.import')
        and lock_key=? and json_extract(state,'$.engine.owner')='rust'
        and (status in ('queued','running','waiting') or json_extract(state,'$.engine.hold_resource')=1)")
        .bind(format!("database_server:{server}")).scalar::<i64>().await?.is_some()
    {
        return Ok(Some(reject(StatusCode::CONFLICT,"operation.target_busy","Another Operation owns this target.")));
    }
    removal_guard(tx, server).await
}

pub(super) async fn removal_guard(
    tx: &mut AnyTransaction<'_>,
    server: i64,
) -> laravel::Result<Option<Answer>> {
    if tx.query("select id from operations where kind in ('database.destroy','instance.destroy')
        and status in ('queued','running','waiting') and ((target_type='database_server' and target_id=?)
        or (kind='instance.destroy' and exists(select 1 from json_each(input,'$.direct_destroy.database.servers') as s
          where s.type='object' and json_extract(s.value,'$.server_id')=?)))")
        .bind(server).bind(server).scalar::<i64>().await?.is_some()
    {
        return Ok(Some(reject(StatusCode::CONFLICT,"database.server_in_use","Database removal is unfinished on this server.")));
    }
    Ok(None)
}

fn normalize(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b.to_ascii_lowercase() {
            b @ (b'a'..=b'z' | b'0'..=b'9' | b'_') => char::from(b),
            _ => '_',
        })
        .collect()
}

struct DatabaseNames {
    database: Option<String>,
    test: Option<String>,
    count: Option<i64>,
}

fn names(input: &Managed<'_>, server: &Server, attached: bool) -> Result<DatabaseNames, Answer> {
    if server.driver == "redis" {
        return Ok(DatabaseNames {
            database: input.database.map(|index| index.to_string()),
            test: None,
            count: None,
        });
    }
    let name = managed_name(&normalize(input.slug), 64, true);
    let mut database = if server.driver == "pgsql" {
        managed_name(&name, 63, false)
    } else {
        name
    };
    let count = attached.then_some(input.test_processes.unwrap_or(8));
    if attached && server.driver == "pgsql" {
        database = managed_name(&database, 63 - "_test_test_32".len(), false);
    }
    let test = attached
        .then(|| managed_name(&format!("{database}_test"), 64 - "_test_32".len() - 1, true));
    if system_database(&database)
        || test.as_ref().is_some_and(|test| {
            let prefix = test.to_ascii_lowercase();
            prefix.starts_with("template")
                || [
                    "mysql",
                    "sys",
                    "performance_schema",
                    "information_schema",
                    "postgres",
                    "template",
                ]
                .iter()
                .any(|system| system.starts_with(&prefix))
        })
    {
        return Err(system_database_error());
    }
    Ok(DatabaseNames {
        database: Some(database),
        test,
        count,
    })
}

fn pool(test: Option<&str>, count: Option<i64>) -> Vec<String> {
    let Some(test) = test else { return vec![] };
    let mut names = vec![test.to_owned()];
    if let Some(count) = count.filter(|count| (1..=32).contains(count)) {
        names.extend((1..=count).map(|token| format!("{test}_test_{token}")));
    }
    names
}

async fn credentials(
    tx: &mut AnyTransaction<'_>,
    input: &Managed<'_>,
    server: &Server,
    instance: Option<&Instance>,
    database: Option<&str>,
) -> laravel::Result<(String, String, bool)> {
    let user = if let Some(instance) = instance {
        if let Some((Some(user), Some(password))) = tx
            .query(
                "select username,password from database_connections
            where database_server_id=? and owner_instance_id=? order by id limit 1",
            )
            .bind(server.id)
            .bind(input.instance_id)
            .select_one_as::<(Option<String>, Option<String>)>()
            .await?
        {
            return Ok((user, laravel::crypt::decrypt_string(&password)?, false));
        }
        managed_name(
            &normalize(&format!("{}_{}", instance.project, instance.name)),
            32,
            false,
        )
    } else if server.driver == "redis" {
        input.slug.to_owned()
    } else {
        managed_name(&normalize(database.unwrap_or_default()), 32, false)
    };
    let mut random = [0; 20];
    getrandom::fill(&mut random)
        .map_err(|_| std::io::Error::other("database credential generation failed"))?;
    Ok((user, hex::encode(random), true))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Compare the complete planned database and owner identity against existing reservations"
)]
async fn names_guard(
    tx: &mut AnyTransaction<'_>,
    input: &Managed<'_>,
    server: &Server,
    database: Option<&str>,
    test: Option<&str>,
    count: Option<i64>,
    user: &str,
    new: bool,
) -> laravel::Result<Option<Answer>> {
    let rows = tx.query(r#"select "database",test_database,test_processes from database_connections where database_server_id=?"#)
        .bind(server.id).select_as::<(Option<String>,Option<String>,Option<i64>)>().await?;
    let mut planned = vec![database.unwrap_or_default().to_owned()];
    planned.extend(pool(test, count));
    for (recorded, prefix, processes) in rows {
        let conflict = if server.driver == "pgsql" {
            let mut names = pool(prefix.as_deref(), processes);
            names.extend(recorded);
            names.iter().any(|name| planned.contains(name))
        } else {
            recorded.as_deref() == Some(database.unwrap_or_default())
                || prefix
                    .as_deref()
                    .is_some_and(|prefix| database.unwrap_or_default().starts_with(prefix))
                || (test
                    .zip(recorded.as_deref())
                    .is_some_and(|(prefix, name)| name.starts_with(prefix)))
        };
        if conflict {
            return Ok(Some(name_conflict(
                input.server,
                database.unwrap_or_default(),
            )));
        }
    }
    if new && super::public_destroy::reserved(&server.driver, user) {
        return Ok(Some(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.user_reserved",
            &format!(
                "User [{user}] is the server's admin login or a system role. Orbit never makes or changes it."
            ),
        )));
    }
    if new && tx.query("select c.id from database_connections c where c.database_server_id=? and
        (c.username=? or exists(select 1 from database_users u where u.database_connection_id=c.id and u.username=?))")
        .bind(server.id).bind(user).bind(user).scalar::<i64>().await?.is_some()
    {
        return Ok(Some(name_conflict(input.server,user)));
    }
    Ok(None)
}

fn name_conflict(server: &str, name: &str) -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.name_conflict",
        &format!("Database server [{server}] already has a database or user named [{name}]."),
    )
}

fn privileges(input: &Managed<'_>, driver: &str, database: &str, test: Option<&str>) -> String {
    match driver {
        "redis" => std::iter::once("on".to_owned())
            .chain(input.patterns.iter().map(|p| format!("~{p}")))
            .chain(["resetchannels".to_owned(), "-@all".to_owned()])
            .chain(input.allow.iter().map(|p| format!("+{p}")))
            .chain(["-@admin", "-@dangerous", "-function", "-script"].map(str::to_owned))
            .collect::<Vec<_>>()
            .join(" "),
        "pgsql" => format!("DATA WRITE ON \"{database}\""),
        _ => format!(
            "ALL PRIVILEGES ON `{database}`.*{}",
            test.map_or_else(String::new, |test| format!(
                ", `{}%`.*",
                test.replace('_', "\\_")
            ))
        ),
    }
}

async fn stored(tx: &mut AnyTransaction<'_>, slug: &str) -> laravel::Result<Option<Stored>> {
    tx.query(r#"select id,json_object('slug',slug,'database_server_id',database_server_id,'owner_instance_id',owner_instance_id,
        'node_id',node_id,'host',host,'port',port,'database',"database",'path',path,'username',username,'password',password,
        'locale',locale,'test_database',test_database,'test_processes',test_processes,'driver',driver) as attributes
        from database_connections where slug=?"#).bind(slug).select_one_as().await
}

fn unsealed(connection: &Stored) -> laravel::Result<Value> {
    let mut data: Value = serde_json::from_str(&connection.attributes)?;
    if let Some(password) = data["password"].as_str() {
        data["password"] = json!(laravel::crypt::decrypt_string(password)?);
    }
    Ok(data)
}

async fn retry(
    tx: &mut AnyTransaction<'_>,
    input: &Managed<'_>,
    connection: &Stored,
) -> laravel::Result<Option<Value>> {
    let Some((status, finished, public)) = tx
        .query(
            "select status,finished_at,input from operations where kind='database.create'
        and json_extract(input,'$.connection_id')=? order by id desc limit 1",
        )
        .bind(connection.id)
        .select_one_as::<(String, Option<String>, String)>()
        .await?
    else {
        return Ok(None);
    };
    if !matches!(status.as_str(), "cancelled" | "failed") || finished.is_none() {
        return Ok(None);
    }
    let public: Value = serde_json::from_str(&public)?;
    // Operations are found by the connection's id: a reservation a refused create deleted leaves none, so its request
    // is admitted fresh and checked again. A create the Swamp path admitted has no attempt or engine fields; the request
    // runs as a repair instead.
    if !public["create_attempt"].is_string() {
        return Ok(None);
    }
    let Some(intent) = public["intent_id"].as_i64() else {
        return Ok(None);
    };
    let Some(sealed) = tx.query("select di.payload from database_execution_intents di where di.id=? and datetime(?) >= datetime('now','-24 hours')")
        .bind(intent).bind(finished).scalar::<String>().await? else { return Ok(None); };
    let payload: Value = serde_json::from_str(&laravel::crypt::decrypt_string(&sealed)?)?;
    Ok((payload["request"] == serde_json::to_value(input)?
        && payload["record"] == unsealed(connection)?)
    .then_some(public))
}

pub(crate) struct PreparedInstanceDatabase {
    pub(crate) intent_id: i64,
    pub(crate) connection_id: i64,
    pub(crate) server_id: i64,
    pub(crate) node_id: i64,
    pub(crate) driver: String,
    pub(crate) database: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) port: Option<i64>,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
}

pub(crate) fn owned_slug(project_slug: &str, instance_name: &str, suffix: Option<&str>) -> String {
    let raw = match suffix {
        Some(suffix) => format!("{project_slug}-{instance_name}-{suffix}"),
        None => format!("{project_slug}-{instance_name}"),
    };
    if raw.len() <= 63 {
        return raw;
    }
    let digest = hex::encode(crate::firewall_list::sha1(raw.as_bytes()));
    let mut end = 54;
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}-{}", raw[..end].trim_end_matches('-'), &digest[..8])
}

async fn load_server_by_slug(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
) -> laravel::Result<Option<Server>> {
    tx.query(
        "select s.id,s.node_id as node,s.driver,s.status,s.port,n.wireguard_ip as host,p.id as process,p.name as process_name
         from database_servers s join nodes n on n.id=s.node_id left join processes p on p.id=s.process_id where s.slug=?",
    )
    .bind(slug)
    .select_one_as::<Server>()
    .await
}

async fn load_server_by_id(
    tx: &mut AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<Option<Server>> {
    tx.query(
        "select s.id,s.node_id as node,s.driver,s.status,s.port,n.wireguard_ip as host,p.id as process,p.name as process_name
         from database_servers s join nodes n on n.id=s.node_id left join processes p on p.id=s.process_id where s.id=?",
    )
    .bind(id)
    .select_one_as::<Server>()
    .await
}

async fn seal_instance_intent(
    tx: &mut AnyTransaction<'_>,
    server: &Server,
    connection: &Stored,
    repair: bool,
    instance_id: i64,
    redis: Option<(Option<i64>, &[&str], &[&str])>,
    request: Option<&Managed<'_>>,
) -> laravel::Result<Result<PreparedInstanceDatabase, Answer>> {
    let Some((process, name)) = server
        .process
        .zip(server.process_name.as_deref())
        .filter(|(_, name)| valid_slug(name))
    else {
        return Ok(Err(reject(
            StatusCode::BAD_GATEWAY,
            "database.server_command_failed",
            "The server has no Process.",
        )));
    };
    let mut record = unsealed(connection)?;
    let password = record["password"]
        .as_str()
        .ok_or_else(|| std::io::Error::other("managed database credential missing"))?
        .to_owned();
    let username = record["username"].as_str().map(str::to_owned);
    let database = record["database"].as_str().map(str::to_owned);
    let test = record["test_database"].as_str();
    let count = record["test_processes"].as_i64();
    let locale = record["locale"].as_str();
    let mut salt = [0; 16];
    getrandom::fill(&mut salt)
        .map_err(|_| std::io::Error::other("database salt generation failed"))?;
    use base64::Engine as _;
    let mut databases: Vec<String> = if redis.is_some() {
        vec![]
    } else {
        database.clone().into_iter().collect()
    };
    databases.extend(pool(test, count));
    let (index, patterns, allow) = redis.unwrap_or((None, &[], &[]));
    let safe = json!({
        "repair": repair,
        "driver": server.driver,
        "username": username,
        "databases": databases,
        "test_prefix": test.filter(|_| server.driver == "mysql"),
        "locale": locale,
        "host": server.host,
        "port": server.port,
        "container": format!("orbit-process-{process}-{name}"),
        "index": index,
        "patterns": patterns,
        "allow": allow,
        "payload": {
            "password": password,
            "salt": base64::engine::general_purpose::STANDARD.encode(salt),
        }
    });
    let now = engine::now();
    let public = json!({
        "connection_id": connection.id,
        "server_id": server.id,
        "driver": server.driver,
    });
    let mut payload = json!({
        "commands": {
            "database-apply": {
                "name": KIND,
                "input": safe,
                "protected": ["payload"],
                "redactions": [password],
            }
        },
        "projection": {
            "created_connection": connection.id,
            "attach_instance": instance_id,
        },
        "admission": {
            "kind": KIND,
            "input": public,
        }
    });
    if let Some(request) = request {
        payload["request"] = serde_json::to_value(request)?;
        payload["record"] = record.take();
    }
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())?;
    let intent_id = tx
        .query(
            "insert into database_execution_intents(target_type,target_id,node_id,payload,created_at,updated_at)
             values ('database_server',?,?,?,?,?) returning id",
        )
        .bind(server.id)
        .bind(server.node)
        .bind(sealed)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database create intent id"))?;
    Ok(Ok(PreparedInstanceDatabase {
        intent_id,
        connection_id: connection.id,
        server_id: server.id,
        node_id: server.node,
        driver: server.driver.clone(),
        database,
        host: server.host.clone(),
        port: Some(server.port),
        username,
        password: Some(password),
    }))
}

/// Mirror `CreateServerDatabaseAction::prepareForInstance` inside the caller's writer transaction.
pub(crate) async fn prepare_for_instance(
    tx: &mut AnyTransaction<'_>,
    server_slug: &str,
    instance_id: i64,
) -> laravel::Result<Result<PreparedInstanceDatabase, Answer>> {
    let instance = tx
        .query("select p.slug as project,i.name from instances i join projects p on p.id=i.project_id where i.id=?")
        .bind(instance_id)
        .select_one_as::<Instance>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let slug = owned_slug(&instance.project, &instance.name, None);
    let Some(server) = load_server_by_slug(tx, server_slug).await? else {
        return Ok(Err(reject(
            StatusCode::NOT_FOUND,
            "database.server_missing",
            &format!("Database server [{server_slug}] does not exist."),
        )));
    };
    if let Some(existing) = stored(tx, &slug).await? {
        let data: Value = serde_json::from_str(&existing.attributes)?;
        if data["owner_instance_id"].as_i64() != Some(instance_id)
            || data["database_server_id"].as_i64() != Some(server.id)
        {
            return Ok(Err(slug_conflict(&slug)));
        }
        if server.status != "active" {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "database.server_inactive",
                &format!(
                    "Database server [{server_slug}] is not active. Run database:server:create again to finish it."
                ),
            )));
        }
        return seal_instance_intent(tx, &server, &existing, true, instance_id, None, None).await;
    }

    if server.status != "active" {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "database.server_inactive",
            &format!(
                "Database server [{server_slug}] is not active. Run database:server:create again to finish it."
            ),
        )));
    }
    if let Some(answer) = server_guard(tx, server.id).await? {
        return Ok(Err(answer));
    }
    if let Err(answer) = swamp_start::ssh_input(tx, server.node).await? {
        return Ok(Err(answer));
    }
    if server.driver == "redis" {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            &format!(
                "Database server [{server_slug}] is a Valkey server, which holds no Instance databases."
            ),
        )));
    }
    let input = Managed {
        slug: &slug,
        server: server_slug,
        instance_id: Some(instance_id),
        patterns: vec![],
        allow: vec![],
        database: None,
        locale: None,
        test_processes: None,
    };
    let DatabaseNames {
        database,
        test,
        count,
    } = match names(&input, &server, true) {
        Ok(names) => names,
        Err(answer) => return Ok(Err(answer)),
    };
    let (user, password, new) =
        credentials(tx, &input, &server, Some(&instance), database.as_deref()).await?;
    if let Some(answer) = names_guard(
        tx,
        &input,
        &server,
        database.as_deref(),
        test.as_deref(),
        count,
        &user,
        new,
    )
    .await?
    {
        return Ok(Err(answer));
    }
    let now = engine::now();
    let encrypted = laravel::crypt::encrypt_string(&password)?;
    let connection_id = tx
        .query(
            r#"insert into database_connections
                (slug,driver,node_id,database_server_id,owner_instance_id,host,port,"database",locale,test_processes,test_database,
                 username,password,created_at,updated_at)
               values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) returning id"#,
        )
        .bind(&slug)
        .bind(&server.driver)
        .bind(server.node)
        .bind(server.id)
        .bind(instance_id)
        .bind(server.host.as_deref())
        .bind(server.port)
        .bind(database.as_deref())
        .bind(Option::<&str>::None)
        .bind(count)
        .bind(test.as_deref())
        .bind(&user)
        .bind(encrypted)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no managed database connection id"))?;
    let privs = privileges(
        &input,
        &server.driver,
        database.as_deref().unwrap_or_default(),
        test.as_deref(),
    );
    tx.query(
        "insert into database_users (database_connection_id,username,privileges,created_by,created_at,updated_at)
         values (?,?,?,null,?,?)",
    )
    .bind(connection_id)
    .bind(user)
    .bind(privs)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    let connection = stored(tx, &slug)
        .await?
        .ok_or_else(|| std::io::Error::other("reserved database connection disappeared"))?;
    seal_instance_intent(
        tx,
        &server,
        &connection,
        false,
        instance_id,
        None,
        Some(&input),
    )
    .await
}

/// Mirror `CreateServerDatabaseAction::prepareValkeyForInstance` inside the caller's writer transaction.
pub(crate) async fn prepare_valkey_for_instance(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
    source_connection_id: i64,
) -> laravel::Result<Result<PreparedInstanceDatabase, Answer>> {
    #[derive(laravel::db::FromRow)]
    struct SourceValkey {
        slug: String,
        database_server_id: Option<i64>,
        database: Option<String>,
        username: Option<String>,
    }
    let source = tx
        .query(r#"select slug,database_server_id,"database",username from database_connections where id=?"#)
        .bind(source_connection_id)
        .select_one_as::<SourceValkey>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let server = match source.database_server_id {
        Some(server_id) => load_server_by_id(tx, server_id).await?,
        None => None,
    };
    let source_privileges = tx
        .query("select privileges from database_users where database_connection_id=? and username=? order by id limit 1")
        .bind(source_connection_id)
        .bind(source.username.as_deref().unwrap_or_default())
        .scalar::<String>()
        .await?;
    let (Some(server), Some(source_privileges)) =
        (server.filter(|s| s.driver == "redis"), source_privileges)
    else {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.database_clone_unsupported",
            &format!(
                "The default Instance's Valkey connection [{}] has no Orbit-made user on a Valkey server.",
                source.slug
            ),
        )));
    };
    let server_slug = tx
        .query("select slug from database_servers where id=?")
        .bind(server.id)
        .scalar::<String>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    if server.status != "active" {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "database.server_inactive",
            &format!(
                "Database server [{server_slug}] is not active. Run database:server:create again to finish it."
            ),
        )));
    }
    if let Some(answer) = server_guard(tx, server.id).await? {
        return Ok(Err(answer));
    }
    if let Err(answer) = swamp_start::ssh_input(tx, server.node).await? {
        return Ok(Err(answer));
    }
    let instance = tx
        .query("select p.slug as project,i.name from instances i join projects p on p.id=i.project_id where i.id=?")
        .bind(instance_id)
        .select_one_as::<Instance>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let slug = owned_slug(&instance.project, &instance.name, Some("valkey"));
    let pattern = format!("orbit_instance_{instance_id}_*");
    let allow_owned = match clone_valkey_allow(&source_privileges) {
        Ok(allow) => allow,
        Err(answer) => return Ok(Err(answer)),
    };
    let patterns_ref = [pattern.as_str()];
    let allow_ref: Vec<&str> = allow_owned.iter().map(String::as_str).collect();
    let db_index = source
        .database
        .as_deref()
        .map(|value| value.parse::<i64>().unwrap_or(0));

    if let Some(existing) = stored(tx, &slug).await? {
        let data: Value = serde_json::from_str(&existing.attributes)?;
        if data["owner_instance_id"].as_i64() != Some(instance_id)
            || data["database_server_id"].as_i64() != Some(server.id)
        {
            return Ok(Err(slug_conflict(&slug)));
        }
        return seal_instance_intent(
            tx,
            &server,
            &existing,
            true,
            instance_id,
            Some((db_index, &patterns_ref, &allow_ref)),
            None,
        )
        .await;
    }

    let input = Managed {
        slug: &slug,
        server: &server_slug,
        instance_id: None,
        patterns: patterns_ref.to_vec(),
        allow: allow_ref.clone(),
        database: db_index,
        locale: None,
        test_processes: None,
    };
    if let Some(answer) =
        names_guard(tx, &input, &server, Some(""), None, None, &slug, true).await?
    {
        return Ok(Err(answer));
    }
    let mut random = [0; 20];
    getrandom::fill(&mut random)
        .map_err(|_| std::io::Error::other("database credential generation failed"))?;
    let password = hex::encode(random);
    let encrypted = laravel::crypt::encrypt_string(&password)?;
    let now = engine::now();
    let connection_id = tx
        .query(
            r#"insert into database_connections
                (slug,driver,node_id,database_server_id,owner_instance_id,host,port,"database",username,password,created_at,updated_at)
               values (?,'redis',?,?,?,?,?,?,?,?,?,?) returning id"#,
        )
        .bind(&slug)
        .bind(server.node)
        .bind(server.id)
        .bind(instance_id)
        .bind(server.host.as_deref())
        .bind(server.port)
        .bind(source.database.as_deref())
        .bind(&slug)
        .bind(encrypted)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no managed valkey connection id"))?;
    let privs = privileges(&input, "redis", "", None);
    tx.query(
        "insert into database_users (database_connection_id,username,privileges,created_by,created_at,updated_at)
         values (?,?,?,null,?,?)",
    )
    .bind(connection_id)
    .bind(&slug)
    .bind(privs)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    let connection = stored(tx, &slug)
        .await?
        .ok_or_else(|| std::io::Error::other("reserved valkey connection disappeared"))?;
    seal_instance_intent(
        tx,
        &server,
        &connection,
        false,
        instance_id,
        Some((db_index, &patterns_ref, &allow_ref)),
        None,
    )
    .await
}

fn clone_valkey_allow(privileges: &str) -> Result<Vec<String>, Answer> {
    const PUBSUB: [&str; 6] = [
        "@pubsub",
        "publish",
        "spublish",
        "subscribe",
        "ssubscribe",
        "psubscribe",
    ];
    let mut raw = Vec::new();
    for token in privileges.split_whitespace() {
        if let Some(rule) = token.strip_prefix('+') {
            raw.push(rule);
        }
    }
    if raw.is_empty()
        || raw
            .iter()
            .any(|rule| PUBSUB.contains(&rule.to_ascii_lowercase().as_str()))
    {
        return Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.database_clone_unsupported",
            "The default Instance's Valkey user grants no commands or grants pub/sub; a clone's own user gets no channels.",
        ));
    }
    let mut deduped = Vec::new();
    for rule in raw {
        if rule.eq_ignore_ascii_case("flushdb") {
            continue;
        }
        if !deduped.iter().any(|existing: &String| existing == rule) {
            deduped.push(rule.to_owned());
        }
    }
    Ok(deduped)
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("database:create");

#[cfg(test)]
mod retry_tests {
    use super::as_retry;
    use serde_json::json;

    #[test]
    fn a_retried_input_never_owns_a_reservation() {
        let retried =
            as_retry(json!({"connection_id":4,"reserved_connection":true,"create_attempt":"a"}));
        assert_eq!(retried["reserved_connection"], false);
        assert_eq!(
            retried["create_attempt"], "a",
            "the retry keeps its attempt"
        );
        assert!(
            !super::super::create::releases_reservation_for_test(
                &retried,
                "check-names",
                "database.name_conflict"
            ),
            "a retried run that fails at check-names keeps the connection"
        );
    }
}
