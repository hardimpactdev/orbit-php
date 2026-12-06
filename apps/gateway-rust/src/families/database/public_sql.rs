use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, FromRequest, Path, Request as HttpRequest},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
    routing::Routing,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    create::object,
    server_create::{accepted, invalid, missing, reject},
    sql_validation,
    user_public::{replay_kind, request_fingerprint},
    validation,
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    public_http::{CommandAudit, PublicInput, report_failure, unique_json},
};

const QUERY_ROUTE: &str = "/api/v1/database-connections/{database_connection}/query";
const IMPORT_ROUTE: &str = "/api/v1/database-connections/{database_connection}/import";
const INSPECT_ROUTE: &str = "/api/v1/database-connections/{database_connection}/{inspection}";

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Sql {
    Read {
        sql: String,
    },
    Write {
        sql: String,
    },
    Import {
        file: String,
    },
    /// A catalog read: `tables`, `schema`, or `describe` with its table.
    Inspect {
        mode: String,
        table: Option<String>,
    },
}

impl Sql {
    fn kind(&self) -> &'static str {
        match self {
            Self::Read { .. } | Self::Inspect { .. } => "database.read",
            Self::Write { .. } => "database.write",
            Self::Import { .. } => "database.import",
        }
    }

    /// The Swamp workflow of a write. A read runs on the executor (`read::ENGINE`), as an import does (`import::ENGINE`), and
    /// never reaches here.
    fn workflow(&self) -> &'static str {
        "operation-database-write"
    }
}

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post(
            "/v1/database-connections/{database_connection}/query",
            query,
        );
        route.post(
            "/v1/database-connections/{database_connection}/import",
            import,
        );
        route.get(
            "/v1/database-connections/{database_connection}/tables",
            tables,
        );
        route.get(
            "/v1/database-connections/{database_connection}/schema",
            schema,
        );
        route.get(
            "/v1/database-connections/{database_connection}/describe/{table}",
            describe,
        );
    });
}

async fn tables(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    inspect(peer, slug, headers, "tables", None).await
}

async fn schema(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    inspect(peer, slug, headers, "schema", None).await
}

async fn describe(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((slug, table)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    inspect(peer, slug, headers, "describe", Some(table)).await
}

/// One catalog read through the credential worker, with its Activity row, as the query route does.
async fn inspect(
    peer: SocketAddr,
    slug: String,
    headers: HeaderMap,
    mode: &'static str,
    table: Option<String>,
) -> Response {
    let id = activity_http::request_id(&headers);
    let request_id = id.clone();
    let command = match mode {
        "tables" => "database:tables",
        "schema" => "database:schema",
        _ => "database:describe",
    };
    laravel::task::spawn(async move {
        let fields = table
            .as_ref()
            .map_or_else(|| json!([]), |table| json!({"table": table}));
        let uri = laravel::axum::http::Uri::from_static("/");
        let mut audit = match CommandAudit::start(command, &id, peer, &uri, &fields).await {
            Ok(audit) => audit,
            Err(error) => {
                let (status, body, _) = logged_internal(&id, INSPECT_ROUTE, &error);
                return activity_http::respond(status, &id, body);
            }
        };
        audit.record_input(&fields);
        let (status, body, _) = match prepare_inspect(peer, slug, &headers, &id, mode, table).await
        {
            Ok(answer) => {
                if answer.0.is_server_error() {
                    report_failure(&id, INSPECT_ROUTE, answer.0, answer.2, None);
                }
                answer
            }
            Err(error) => logged_internal(&id, INSPECT_ROUTE, &error),
        };
        if audit.finish(None, status.as_u16(), &body).await.is_err() {
            tracing::error!("Database inspection Activity completion failed");
        }
        activity_http::respond(status, &id, body)
    })
    .await
    .unwrap_or_else(|error| {
        let (status, body, _) = logged_internal(&request_id, INSPECT_ROUTE, &error.into());
        activity_http::respond(status, &request_id, body)
    })
}

/// The table rule of DescribeDatabaseTableRequest: at most 64 characters, a letter or underscore first, then letters,
/// digits or underscores.
fn table_errors(table: &str) -> Vec<&'static str> {
    let mut errors = Vec::new();
    if table.chars().count() > 64 {
        errors.push("The table field must not be greater than 64 characters.");
    }
    if !(table
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && table
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    {
        errors.push("The table field format is invalid.");
    }
    errors
}

async fn prepare_inspect(
    peer: SocketAddr,
    slug: String,
    headers: &HeaderMap,
    id: &str,
    mode: &'static str,
    table: Option<String>,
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
    if let Some(table) = table.as_deref() {
        let errors = table_errors(table);
        if !errors.is_empty() {
            return Ok(super::server_create::invalid_fields(
                json!({"table": errors}),
            ));
        }
    }
    let replay = if headers.contains_key("idempotency-key") {
        let values = headers.get_all("idempotency-key");
        let Some(key) = values
            .iter()
            .next()
            .and_then(|value| value.to_str().ok())
            .filter(|key| {
                values.iter().count() == 1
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
        // A catalog read has no body: its mode and table are its input.
        let input = json!({"mode": mode, "table": table}).to_string();
        let replay = Replay {
            key: key.to_owned(),
            fingerprint: request_fingerprint(connection, input.as_bytes(), None),
        };
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay_kind("database.read", &mut tx, &replay, id).await? {
            return Ok(answer);
        }
        Some(replay)
    } else {
        None
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseSql {
            slug,
            connection,
            input: Sql::Inspect {
                mode: mode.to_owned(),
                table,
            },
        },
    })
    .await
    .unwrap_or_else(|| {
        reject(
            StatusCode::SERVICE_UNAVAILABLE,
            "database.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

async fn query(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    request: HttpRequest,
) -> Response {
    dispatch(peer, slug, request, false).await
}

async fn import(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    request: HttpRequest,
) -> Response {
    dispatch(peer, slug, request, true).await
}

async fn dispatch(peer: SocketAddr, slug: String, request: HttpRequest, import: bool) -> Response {
    let id = activity_http::request_id(request.headers());
    let (command, route) = if import {
        ("database:import", IMPORT_ROUTE)
    } else {
        ("database:query", QUERY_ROUTE)
    };
    let request_id = id.clone();
    laravel::task::spawn(async move {
        // PHP drops the whole query input because even apparently harmless fields may carry SQL.
        let fields = if import { json!({}) } else { json!([]) };
        let mut audit = match CommandAudit::start(command, &id, peer, request.uri(), &fields).await
        {
            Ok(audit) => audit,
            Err(error) => {
                let (status, body, _) = logged_internal(&id, route, &error);
                return activity_http::respond(status, &id, body);
            }
        };
        let headers = request.headers().clone();
        let uri = request.uri().clone();
        let bytes = match Bytes::from_request(request, &()).await {
            Ok(bytes) => bytes,
            Err(error) => return audit.refuse_extraction(&id, error).await,
        };
        let input = match PublicInput::from_http(&headers, &uri, bytes.clone()) {
            Ok(input) => input,
            Err(answer) => return audit.refuse_input(&id, answer).await,
        };
        if import {
            audit.record_input(&input.fields);
        }
        let (status, body, _) = match prepare(peer, slug, &headers, &bytes, &id, import).await {
            Ok(answer) => {
                if answer.0.is_server_error() {
                    // The worker's response body can contain SQL or credentials. Log only the
                    // local static error code, or the status for a worker response.
                    report_failure(&id, route, answer.0, answer.2, None);
                }
                answer
            }
            Err(error) => logged_internal(&id, route, &error),
        };
        if audit.finish(None, status.as_u16(), &body).await.is_err() {
            tracing::error!("Database SQL Activity completion failed");
        }
        activity_http::respond(status, &id, body)
    })
    .await
    .unwrap_or_else(|error| {
        let (status, body, _) = logged_internal(&request_id, route, &error.into());
        activity_http::respond(status, &request_id, body)
    })
}

fn logged_internal(id: &str, route: &str, error: &laravel::Error) -> Answer {
    let answer = internal();
    report_failure(id, route, answer.0, answer.2, Some(error));
    answer
}

fn internal() -> Answer {
    reject(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
    )
}

async fn prepare(
    peer: SocketAddr,
    slug: String,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
    import: bool,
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
    let kind = if import {
        "database.import"
    } else if unique_json(body)
        .and_then(|value| value.get("write").cloned())
        .as_ref()
        .is_some_and(request_write)
    {
        "database.write"
    } else {
        "database.read"
    };
    let replay = if headers.contains_key("idempotency-key") {
        let values = headers.get_all("idempotency-key");
        let Some(key) = values
            .iter()
            .next()
            .and_then(|value| value.to_str().ok())
            .filter(|key| {
                values.iter().count() == 1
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
        let replay = Replay {
            key: key.to_owned(),
            fingerprint: request_fingerprint(connection, body, (!import).then_some("sql")),
        };
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay_kind(kind, &mut tx, &replay, id).await? {
            return Ok(answer);
        }
        Some(replay)
    } else {
        None
    };
    let input = match parse(body, import) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseSql {
            slug,
            connection,
            input,
        },
    })
    .await
    .unwrap_or_else(|| {
        reject(
            StatusCode::SERVICE_UNAVAILABLE,
            if import {
                "database_import.gateway_unavailable"
            } else {
                "database.gateway_unavailable"
            },
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

fn request_write(value: &Value) -> bool {
    value == true
        || value.as_i64() == Some(1)
        || value
            .as_str()
            .is_some_and(|v| ["1", "true", "on", "yes"].contains(&v.to_ascii_lowercase().as_str()))
}

fn parse(body: &[u8], import: bool) -> Result<Sql, Answer> {
    let fields = if import {
        &["file"][..]
    } else {
        &["sql", "write"][..]
    };
    let input = object(body, fields).map_err(|message| invalid("body", message))?;
    let field = fields[0];
    let limit = if import { 1024 } else { 16384 };
    let mut errors = Map::new();
    let value = input.get(field).unwrap_or(&Value::Null);
    if validation::required(&mut errors, field, value) {
        validation::string(&mut errors, field, value, usize::from(!import), limit);
    }
    let flag = input.get("write");
    if flag.is_some_and(|flag| {
        !validation::blank(flag)
            && !flag.is_boolean()
            && !matches!(flag.as_i64(), Some(0 | 1))
            && !matches!(flag.as_str(), Some("0" | "1"))
    }) {
        errors.insert(
            "write".into(),
            json!(["The write field must be true or false."]),
        );
    }
    if !errors.is_empty() {
        return Err(super::server_create::invalid_fields(Value::Object(errors)));
    }
    let value = value.as_str().expect("validated SQL or import file");
    Ok(if import {
        Sql::Import {
            file: value.to_owned(),
        }
    } else if flag.is_some_and(|v| match v.as_str() {
        // QueryDatabaseConnectionRequest casts the validated value to a PHP boolean.
        Some(text) => !text.is_empty() && text != "0",
        None => request_write(v),
    }) {
        Sql::Write {
            sql: value.to_owned(),
        }
    } else {
        Sql::Read {
            sql: value.to_owned(),
        }
    })
}

#[derive(laravel::db::FromRow)]
struct Target {
    driver: String,
    node: Option<i64>,
    server: Option<i64>,
    server_node: Option<i64>,
    server_status: Option<String>,
    server_host: Option<String>,
    server_port: Option<i64>,
    host: Option<String>,
    port: Option<i64>,
    database: Option<String>,
    username: Option<String>,
    password: Option<String>,
    path: Option<String>,
    owner_instance: Option<i64>,
    process: Option<i64>,
    process_name: Option<String>,
    image: Option<String>,
}

impl Target {
    fn container(&self) -> Result<String, Answer> {
        let (Some(process), Some(name)) = (self.process, &self.process_name) else {
            return Err(reject(
                StatusCode::BAD_GATEWAY,
                "database.server_command_failed",
                "The server has no Process.",
            ));
        };
        if !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !name
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(internal());
        }
        Ok(format!("orbit-process-{process}-{name}"))
    }

    fn password(&self) -> Result<String, Answer> {
        if self.driver == "sqlite" {
            return Ok(String::new());
        }
        self.password
            .as_deref()
            .map(laravel::crypt::decrypt_string)
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(|_| internal())
    }
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    slug: String,
    connection: i64,
    input: Sql,
) -> laravel::Result<Answer> {
    let kind = input.kind();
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
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    let Some(target) = tx
        .query(
            r#"select c.driver,c.node_id as node,s.id as server,s.node_id as server_node,
        s.status as server_status,sn.wireguard_ip as server_host,s.port as server_port,c.host,c.port,c."database",c.username,c.password,c.path,
        c.owner_instance_id as owner_instance,
        p.id as process,p.name as process_name,json_extract(p.runtime_config,'$.image') as image
        from database_connections c left join database_servers s on s.id=c.database_server_id
        left join nodes sn on sn.id=s.node_id
        left join processes p on p.id=s.process_id where c.id=? and c.slug=?"#,
        )
        .bind(connection)
        .bind(&slug)
        .select_one_as::<Target>()
        .await?
    else {
        return Ok(missing());
    };
    if let Some(replay) = &replay
        && let Some(answer) = replay_kind(kind, &mut tx, replay, id).await?
    {
        return Ok(answer);
    }
    let (node, mut public, command) = match &input {
        Sql::Import { file } => {
            let (node, plan) = match import_intent(&mut tx, &target, connection, file).await? {
                Ok(plan) => plan,
                Err(answer) => return Ok(answer),
            };
            let (data, operation) =
                super::import::record(&mut tx, id, replay.as_ref(), connection, node, &plan)
                    .await?;
            tx.commit().await?;
            drop(writer);
            super::import::publish(operation).await;
            return Ok(accepted(data, id));
        }
        Sql::Read { .. } | Sql::Inspect { .. } => {
            let (mode, table, sql) = match &input {
                Sql::Read { sql } => match validate_sql(&target, sql, false) {
                    Ok(sql) => ("query", None, Some(sql)),
                    Err(answer) => return Ok(answer),
                },
                Sql::Inspect { mode, table } => {
                    if !matches!(target.driver.as_str(), "sqlite" | "mysql" | "pgsql")
                        || !matches!(mode.as_str(), "tables" | "schema" | "describe")
                    {
                        return Ok(reject(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "database.driver_unsupported",
                            "The connection does not support this inspection.",
                        ));
                    }
                    (mode.as_str(), table.as_deref(), None)
                }
                _ => unreachable!("a read or an inspection"),
            };
            let (node, plan) =
                match read_intent(&mut tx, &target, connection, &slug, mode, table, sql).await? {
                    Ok(plan) => plan,
                    Err(answer) => return Ok(answer),
                };
            let (data, operation) =
                super::read::record(&mut tx, id, replay.as_ref(), connection, node, &plan).await?;
            tx.commit().await?;
            drop(writer);
            super::read::publish(operation).await;
            return Ok(accepted(data, id));
        }
        Sql::Write { sql } => {
            match query_intent(&mut tx, &target, connection, &slug, sql, true).await? {
                Ok(plan) => plan,
                Err(answer) => return Ok(answer),
            }
        }
    };
    let payload = json!({
        "commands": {"database-apply": command},
        "projection": {},
        "admission": {"kind": kind, "input": public},
    });
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())
        .map_err(|_| std::io::Error::other("database intent encryption failed"))?;
    let now = engine::now();
    let intent = tx.query("insert into database_execution_intents (target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_connection',?,?,?,?,?) returning id")
        .bind(connection).bind(node).bind(sealed).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no database intent id"))?;
    public["intent_id"] = json!(intent);
    let operation = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'database_connection',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id")
        .bind(kind).bind(connection).bind(node).bind(public.to_string()).bind(id)
        .bind(replay.as_ref().map(|value| value.key.as_str()))
        .bind(replay.as_ref().map(|value| value.fingerprint.as_str()))
        .bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no database operation id"))?;
    crate::swamp_start::start(&mut tx, operation, node, Some(input.workflow())).await?;
    if crate::broadcast_stage::enabled() {
        tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
            .bind(operation).statement().await?;
    }
    crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    drop(writer);
    Ok(accepted(data, id))
}

type Intent = Result<(i64, Value, Value), Answer>;

/// The checks a query's SQL passes before anything else, in PHP's order. Answers the trimmed SQL.
fn validate_sql<'a>(target: &Target, sql: &'a str, write: bool) -> Result<&'a str, Answer> {
    let sql = sql_validation::trim(sql);
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    if sql.is_empty() || sql.len() > 16384 {
        return Err(reject(
            status,
            "validation.failed",
            "SQL statement is required and must be at most 16384 characters.",
        ));
    }
    let (multiple, mutating) = sql_validation::classify(sql);
    if multiple {
        return Err(reject(
            status,
            "database.sql_multiple_statements",
            "Database inspection accepts one SQL statement.",
        ));
    }
    if mutating && !write {
        return Err(reject(
            status,
            "database.write_required",
            "Write SQL requires the write flag.",
        ));
    }
    let driver = target.driver.as_str();
    if !matches!(driver, "sqlite" | "mysql" | "pgsql") {
        return Err(reject(
            status,
            "database.driver_unsupported",
            if write {
                "Redis does not support SQL."
            } else {
                "The connection does not support this inspection."
            },
        ));
    }
    if !write && !sql_validation::readable(driver, sql) {
        return Err(reject(
            status,
            "database.query_refused",
            "The read calls a statement, verb or function that a read may not use.",
        ));
    }
    Ok(sql)
}

/// Where a read runs: the executor of a managed PostgreSQL or MySQL server's Node, of the Gateway Node for a registered
/// external database, or of a SQLite file's Node. A query's SQL waits encrypted in an execution intent and reaches only the
/// order's sealed secret.
async fn read_intent(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    connection: i64,
    slug: &str,
    mode: &str,
    table: Option<&str>,
    sql: Option<&str>,
) -> laravel::Result<Result<(i64, Value), Answer>> {
    let driver = target.driver.as_str();
    if driver == "sqlite" {
        return sqlite_read_intent(tx, target, connection, slug, mode, table, sql).await;
    }
    if target.server.is_none() {
        return external_read_intent(tx, target, connection, mode, table, sql).await;
    }
    let container = match target.container() {
        Ok(container) => container,
        Err(answer) => return Ok(Err(answer)),
    };
    let (Some(server), Some(node), Some(process)) =
        (target.server, target.server_node, target.process)
    else {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.node_missing",
            "The database execution Node is missing.",
        )));
    };
    let user = target.username.as_deref().unwrap_or_default();
    let database = target.database.as_deref().unwrap_or_default();
    let (Some(host), Some(port)) = (target.server_host.as_deref(), target.server_port) else {
        return Ok(Err(super::read::executor_unavailable(
            "endpoint_unavailable",
        )));
    };
    if user.is_empty()
        || database.is_empty()
        || target
            .password()
            .map_or(true, |password| password.is_empty())
    {
        return Ok(Err(super::read::executor_unavailable(
            "credentials_unavailable",
        )));
    }
    if super::read::executor_ready(tx, server, node)
        .await?
        .is_none()
    {
        return Ok(Err(super::read::executor_unavailable("missing_capability")));
    }
    let mut plan = json!({"connection_id":connection,"driver":driver,"connection_node_id":target.node,
        "mode":mode,"table":table,"server_id":server,"node_id":node,"process_id":process,"container":container,
        "host":host,"port":port,"container_port":if driver == "pgsql" { 5432 } else { 3306 },
        "user":user,"database":database,"read":uuid::Uuid::new_v4().simple().to_string()});
    if let Some(sql) = sql {
        plan["intent_id"] = json!(seal_sql(tx, connection, node, sql).await?);
    }
    Ok(Ok((node, plan)))
}

/// A SQLite file is read on its Node, by the executor's helper as the file's owner: the owner and path rule of the read before
/// (the production Instance's user, the user whose home holds the path, or the Node's user).
async fn sqlite_read_intent(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    connection: i64,
    slug: &str,
    mode: &str,
    table: Option<&str>,
    sql: Option<&str>,
) -> laravel::Result<Result<(i64, Value), Answer>> {
    let (node, file) = match sqlite_placement(tx, target, slug).await? {
        Ok(placement) => placement,
        Err(answer) => return Ok(Err(answer)),
    };
    if super::read::node_ready(tx, node).await?.is_none() {
        return Ok(Err(super::read::executor_unavailable("missing_capability")));
    }
    let mut plan = json!({"connection_id":connection,"driver":"sqlite","connection_node_id":target.node,
        "mode":mode,"table":table,"node_id":node,"file":file,"database":null,
        "read":uuid::Uuid::new_v4().simple().to_string()});
    if let Some(sql) = sql {
        plan["intent_id"] = json!(seal_sql(tx, connection, node, sql).await?);
    }
    Ok(Ok((node, plan)))
}

/// A registered external database is read from the Gateway Node, as the clients on it read it before: its executor connects
/// to the registered host and port. The Node must hold its database recipient key and report the read action.
async fn external_read_intent(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    connection: i64,
    mode: &str,
    table: Option<&str>,
    sql: Option<&str>,
) -> laravel::Result<Result<(i64, Value), Answer>> {
    let driver = target.driver.as_str();
    let user = target.username.as_deref().unwrap_or_default();
    let database = target.database.as_deref().unwrap_or_default();
    let host = target.host.as_deref().unwrap_or_default();
    if user.is_empty() || database.is_empty() || host.is_empty() {
        return Ok(Err(super::read::executor_unavailable(
            "connection_incomplete",
        )));
    }
    if target
        .password()
        .map_or(true, |password| password.is_empty())
    {
        return Ok(Err(super::read::executor_unavailable(
            "credentials_unavailable",
        )));
    }
    let gateway = tx
        .query("select n.id from nodes n where n.status = 'active' and exists
            (select 1 from node_roles r where r.node_id = n.id and r.role = 'gateway' and r.status = 'active')
            order by n.id limit 1")
        .scalar::<i64>()
        .await?;
    let Some(node) = gateway else {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.node_missing",
            "The database execution Node is missing.",
        )));
    };
    if super::read::node_ready(tx, node).await?.is_none() {
        return Ok(Err(super::read::executor_unavailable("missing_capability")));
    }
    let port = target
        .port
        .unwrap_or(if driver == "pgsql" { 5432 } else { 3306 });
    let mut plan = json!({"connection_id":connection,"driver":driver,"connection_node_id":target.node,
        "mode":mode,"table":table,"node_id":node,"external":true,"host":host,"port":port,
        "user":user,"database":database,"read":uuid::Uuid::new_v4().simple().to_string()});
    if let Some(sql) = sql {
        plan["intent_id"] = json!(seal_sql(tx, connection, node, sql).await?);
    }
    Ok(Ok((node, plan)))
}

/// Stores a query's SQL encrypted in an execution intent; only the order's sealed secret carries it on.
async fn seal_sql(
    tx: &mut AnyTransaction<'_>,
    connection: i64,
    node: i64,
    sql: &str,
) -> laravel::Result<i64> {
    let sealed = laravel::crypt::encrypt_string(&json!({"sql": sql}).to_string())
        .map_err(|_| std::io::Error::other("database read intent encryption failed"))?;
    let now = engine::now();
    Ok(tx.query("insert into database_execution_intents (target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_connection',?,?,?,?,?) returning id")
        .bind(connection).bind(node).bind(sealed).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no database read intent id"))?)
}

async fn query_intent(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    connection: i64,
    slug: &str,
    sql: &str,
    write: bool,
) -> laravel::Result<Intent> {
    let sql = match validate_sql(target, sql, write) {
        Ok(sql) => sql,
        Err(answer) => return Ok(Err(answer)),
    };
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let driver = target.driver.as_str();
    let placement = if driver == "sqlite" {
        match sqlite_placement(tx, target, slug).await? {
            Ok(placement) => placement,
            Err(answer) => return Ok(Err(answer)),
        }
    } else {
        let user = target.username.as_deref().unwrap_or_default();
        let database = target.database.as_deref().unwrap_or_default();
        if target.server.is_some() {
            let container = match target.container() {
                Ok(value) => value,
                Err(answer) => return Ok(Err(answer)),
            };
            let Some(node) = target.server_node else {
                return Ok(Err(reject(
                    status,
                    "database.node_missing",
                    "The database execution Node is missing.",
                )));
            };
            (
                node,
                json!({"container":container,"user":user,"database":database}),
            )
        } else {
            if !crate::swamp_start::valid_identity(
                std::env::var("ORBIT_SWAMP_SSH_PUBLIC_KEY")
                    .unwrap_or_default()
                    .trim(),
            ) {
                return Ok(Err(reject(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "swamp.ssh_identity_unavailable",
                    "Configure the swamp worker SSH public key before starting native SSH work.",
                )));
            }
            let Some(node) = tx.query("select node_id from node_roles where role='swamp' and status in ('active','provisioning') limit 1")
                .scalar::<i64>().await? else {
                return Ok(Err(reject(StatusCode::CONFLICT, "swamp.node_missing", "No Node holds the swamp role.")));
            };
            (
                node,
                json!({"host":target.host.as_deref().unwrap_or_default(),
                "port":target.port.unwrap_or(if driver == "pgsql" { 5432 } else { 3306 }),
                "user":user,"database":database}),
            )
        }
    };
    let password = match target.password() {
        Ok(value) => value,
        Err(answer) => return Ok(Err(answer)),
    };
    let (node, placement) = placement;
    let mut public =
        json!({"connection_id":connection,"driver":driver,"connection_node_id":target.node});
    if !write {
        public["mode"] = json!("query");
        public["table"] = Value::Null;
    }
    let null_marker = uuid::Uuid::new_v4().simple().to_string()[..16].to_owned();
    Ok(Ok((
        node,
        public,
        json!({
            "name": if write { "database.write" } else { "database.read" },
            "input": {"target":placement,"password":password,"sql":sql,"null":null_marker},
            "protected":["password","sql"]
        }),
    )))
}

#[derive(laravel::db::FromRow)]
struct SqliteNode {
    name: String,
    user: String,
    status: String,
    wireguard_ip: Option<String>,
    prod: bool,
    dev: bool,
}

async fn sqlite_placement(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    slug: &str,
) -> laravel::Result<Result<(i64, Value), Answer>> {
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let Some(node) = target.node else {
        return Ok(Err(reject(
            status,
            "database.sqlite_node_required",
            &format!("SQLite connection [{slug}] requires an associated Node."),
        )));
    };
    let Some(host) = tx.query("select n.name,n.user,n.status,n.wireguard_ip,
        exists(select 1 from node_roles where node_id=n.id and role='app-prod') as prod,
        exists(select 1 from node_roles where node_id=n.id and role='app-dev') as dev from nodes n where id=?")
        .bind(node).select_one_as::<SqliteNode>().await? else {
        return Ok(Err(reject(status, "database.node_missing", &format!("Database connection [{slug}] names a Node that is gone."))));
    };
    if host.status != "active" {
        return Ok(Err(reject(
            status,
            "database.sqlite_node_inactive",
            &format!("SQLite connection [{slug}] requires an active Node."),
        )));
    }
    if host.wireguard_ip.as_deref().is_none_or(str::is_empty) {
        return Ok(Err(reject(
            status,
            "database.wireguard_ip_missing",
            &format!("Node [{}] has no WireGuard address.", host.name),
        )));
    }
    let Some(path) = target.path.as_deref().filter(|path| !path.is_empty()) else {
        return Ok(Err(reject(
            StatusCode::BAD_GATEWAY,
            "database.query_failed",
            &format!("Database connection [{slug}] query failed."),
        )));
    };
    let mut owner = host.user;
    if host.prod && !host.dev {
        let configured = tx.query("select production_user from instances where id=? and node_id=? and production_user<>''")
            .bind(target.owner_instance).bind(node).scalar::<String>().await?;
        if let Some(configured) = configured {
            owner = configured;
        } else if !path.split('/').any(|part| part == "..") {
            let candidates = tx
                .query(
                    "select production_home,production_user from instances
                where node_id=? and production_home is not null and production_user<>''",
                )
                .bind(node)
                .select_as::<(String, String)>()
                .await?;
            if let Some((_, user)) = candidates.into_iter().find(|(home, _)| {
                let home = home.trim_end_matches('/');
                !home.is_empty()
                    && path
                        .strip_prefix(home)
                        .is_some_and(|rest| rest.starts_with('/'))
            }) {
                owner = user;
            }
        }
    }
    Ok(Ok((node, json!({"owner":owner,"path":path}))))
}

async fn import_intent(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    connection: i64,
    file: &str,
) -> laravel::Result<Result<(i64, Value), Answer>> {
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let unsupported = || {
        reject(
            status,
            "database.import_unsupported",
            "The connection is not a MySQL or PostgreSQL database on an active Database server.",
        )
    };
    let (Some(server), Some(node), Some(user), Some(database), Some(process)) = (
        target.server,
        target.server_node,
        &target.username,
        &target.database,
        target.process,
    ) else {
        return Ok(Err(unsupported()));
    };
    if !matches!(target.driver.as_str(), "pgsql" | "mysql")
        || target.server_status.as_deref() != Some("active")
    {
        return Ok(Err(unsupported()));
    }
    match target.password() {
        Ok(password) if !password.is_empty() => {}
        Ok(_) => return Ok(Err(unsupported())),
        Err(answer) => return Ok(Err(answer)),
    }
    let name_valid = |value: &str| {
        (1..=64).contains(&value.len())
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    };
    let image = target.image.as_deref().unwrap_or_default();
    if !name_valid(user)
        || !name_valid(database)
        || !image
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !image
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/:@-".contains(&c))
    {
        return Ok(Err(reject(
            status,
            "database.import_unsupported",
            "The connection is not a MySQL or PostgreSQL database on a Database server.",
        )));
    }
    let container = match target.container() {
        Ok(container) => container,
        Err(answer) => return Ok(Err(answer)),
    };
    if !valid_path(file) {
        return Ok(Err(reject(
            status,
            "database.import_path_invalid",
            "The file must be an absolute path ending in .sql or .sql.gz, with only letters, digits, \".\", \"_\", \"-\" and \"/\", and no \".\" or \"..\" part.",
        )));
    }
    // The executor reads the file as the Node's SSH user and logs in at the server's published port.
    let account = tx
        .query("select user from nodes where id=?")
        .bind(node)
        .scalar::<String>()
        .await?
        .filter(|account| valid_account(account));
    let (Some(host), Some(port), Some(account)) =
        (target.server_host.as_deref(), target.server_port, account)
    else {
        return Ok(Err(super::import::executor_unavailable()));
    };
    let Some(recipient) = super::import::executor_ready(tx, server, node).await? else {
        return Ok(Err(super::import::executor_unavailable()));
    };
    if tx
        .query("select id from operations where lock_key=? or (status in ('queued','running','waiting')
            and (lock_key in (?,?) or (target_type='database_server' and target_id=?))) limit 1")
        .bind(format!("database_server:{server}"))
        .bind(format!("database_user:{server}"))
        .bind(format!("process:{process}"))
        .bind(server)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target.")));
    }
    let container_port = if target.driver == "pgsql" { 5432 } else { 3306 };
    Ok(Ok((
        node,
        json!({"connection_id":connection,"driver":target.driver,"file":file,
            "server_id":server,"node_id":node,"process_id":process,"container":container,
            "host":host,"port":port,"container_port":container_port,"owner":user,"database":database,
            "file_account":account,"load":uuid::Uuid::new_v4().simple().to_string(),"recipient":recipient}),
    )))
}

/// A Node's SSH user, as a POSIX account name.
fn valid_account(account: &str) -> bool {
    (1..=32).contains(&account.len())
        && account
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && account
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

fn valid_path(path: &str) -> bool {
    path.len() <= 1024
        && path.strip_prefix('/').is_some_and(|relative| {
            relative.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
            }) && relative.rsplit('/').next().is_some_and(|file| {
                file.strip_suffix(".sql")
                    .or_else(|| file.strip_suffix(".sql.gz"))
                    .is_some_and(|stem| !stem.is_empty())
            })
        })
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("database:import");
crate::firewall_notices::activity_command!("database:query");
crate::firewall_notices::activity_command!("database:tables");
crate::firewall_notices::activity_command!("database:schema");
crate::firewall_notices::activity_command!("database:describe");

#[cfg(test)]
mod tests {
    use super::{Sql, parse, request_fingerprint, valid_path};

    #[test]
    fn retains_raw_admission_fields_and_redacts_sql_from_the_retry_identity() {
        let read = br#"{"sql":" SELECT 1 "}"#;
        let alternate = br#"{"sql":"SELECT 2"}"#;
        assert!(matches!(parse(read, false).unwrap(), Sql::Read { sql } if sql == " SELECT 1 "));
        assert_eq!(
            request_fingerprint(3, read, Some("sql")),
            request_fingerprint(3, alternate, Some("sql"))
        );
        assert_ne!(
            request_fingerprint(3, read, Some("sql")),
            request_fingerprint(4, read, Some("sql"))
        );
        assert!(matches!(
            parse(
                br#"{"sql":"INSERT INTO sample VALUES (1)","write":"1"}"#,
                false
            )
            .unwrap(),
            Sql::Write { .. }
        ));
        assert!(parse(br#"{"sql":"SELECT 1","write":null}"#, false).is_err());
        assert!(parse(br#"{"sql":"SELECT 1","sql":"SELECT 2"}"#, false).is_err());
    }

    #[test]
    fn admits_plain_and_gzip_paths_without_normalizing_them() {
        for path in [
            "/home/orbit/dump-04.sql",
            "/dir/backup.sql.gz",
            "/a/.backup.sql",
        ] {
            assert!(valid_path(path), "{path}");
        }
        for path in [
            "dump.sql",
            "/dump.sql\n",
            "/dir/../dump.sql",
            "/dir/./dump.sql",
            "/dir//dump.sql",
            "/.sql",
            "/bad path.sql",
            "/dump.SQL",
            "/a.sql.gz.tmp",
        ] {
            assert!(!valid_path(path), "{path}");
        }
    }
}
