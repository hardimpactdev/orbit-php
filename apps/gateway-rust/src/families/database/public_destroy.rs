use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
};
use serde_json::{Map, Value, json};

use super::{
    create::{problem, reserved_role, system_database, system_database_error, valid_slug},
    destroy::{self, Connection, KIND},
    notices, public_create,
    server_create::{accepted, reject},
    user_public::{fingerprint_for, replay_kind},
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    public_http::{CommandAudit, PublicInput},
};

const COMMAND: &str = "database:destroy";

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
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
                    &laravel::axum::http::Method::DELETE,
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
            &laravel::axum::http::Method::DELETE,
            &uri,
            &input.fields,
        )
        .await
        {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let (status, data, _) = prepare(peer, &headers, &input.bytes, slug, &id)
            .await
            .unwrap_or_else(|_| unavailable());
        if audit.finish(None, status.as_u16(), &data).await.is_err() {
            tracing::error!("Database removal Activity completion failed");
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
    slug: String,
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
        Ok(replay) => replay.map(|mut key| {
            key.fingerprint = fingerprint_for("database_connection", slug.as_str(), body, None);
            key
        }),
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseDestroy { slug },
    })
    .await
    .unwrap_or_else(unavailable))
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    slug: &str,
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
    if let Some(replay) = &replay
        && let Some(answer) = replay_kind(KIND, &mut tx, replay, id).await?
    {
        return Ok(answer);
    }
    let Some(target) = destroy::connection(&mut tx, slug).await? else {
        return Ok(destroy::connection_missing());
    };
    if super::write::pending(&mut tx, target.id).await? {
        return Ok(super::write::busy());
    }
    if let Some(answer) = dependency_guard(&mut tx, slug, &target).await? {
        return Ok(answer);
    }
    let Some(server) = target.server_id else {
        let row = tx
            .query(
                r#"select json_object('id',id,'slug',slug,'driver',driver,'node_id',node_id,
            'host',host,'port',port,'database',"database",'path',path,'username',username,
            'has_password',json(iif(password is null,'false','true')),'server',null,
            'owner_instance_id',owner_instance_id,'test_database',test_database,
            'lan_host',null,'locale',locale,'test_processes',test_processes)
            from database_connections where id=?"#,
            )
            .bind(target.id)
            .scalar::<String>()
            .await?
            .ok_or_else(|| {
                std::io::Error::other("database connection disappeared during removal")
            })?;
        let data = serde_json::from_str::<Value>(&row)?;
        notices::connection(&mut tx, "database.deleted", target.id).await?;
        tx.query("delete from database_connections where id=?")
            .bind(target.id)
            .statement()
            .await?;
        crate::credential_admission::commit(tx).await?;
        return Ok((
            StatusCode::OK,
            json!({"data":data,"meta":{"request_id":id}}),
            None,
        ));
    };
    match admit_managed(&mut tx, id, replay.as_ref(), &target, server).await? {
        Ok((data, operation)) => {
            crate::credential_admission::commit(tx).await?;
            destroy::worker::publish(operation).await;
            Ok(accepted(data, id))
        }
        Err(answer) => Ok(answer),
    }
}

#[derive(laravel::db::FromRow)]
struct Host {
    node: i64,
    driver: String,
    port: i64,
    address: Option<String>,
    process: Option<i64>,
    name: Option<String>,
    default_open: i64,
}

/// The executor cannot run this removal: a Valkey server (no removal action yet), or any gap the shared executor check
/// finds. Nothing is recorded.
fn executor_unavailable() -> Answer {
    problem(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot run this database removal on its executor.",
    )
}

/// Admits a managed removal as one engine run under the server fence. The read classifies the connection's owner, its
/// recorded users and its databases; the drop list holds only the users no other connection on the server records, so a
/// shared Instance owner stays.
async fn admit_managed(
    tx: &mut AnyTransaction<'_>,
    id: &str,
    replay: Option<&Replay>,
    target: &Connection,
    server: i64,
) -> laravel::Result<Result<(Value, i64), Answer>> {
    let fence = format!("database_server:{server}");
    let host = tx
        .query(
            "select s.node_id as node,s.driver,s.port,n.wireguard_ip as address,
        p.id as process,p.name,s.default_open from database_servers s join nodes n on n.id=s.node_id
        left join processes p on p.id=s.process_id where s.id=?",
        )
        .bind(server)
        .select_one_as::<Host>()
        .await?
        .ok_or_else(|| std::io::Error::other("database server disappeared during removal"))?;
    if tx
        .query(
            "select id from operations where lock_key=? or (status in ('queued','running','waiting')
            and (lock_key in (?,?,?) or (target_type='database_server' and target_id=?))) limit 1",
        )
        .bind(&fence)
        .bind(format!("database_user:{server}"))
        .bind(host.process.map(|process| format!("process:{process}")))
        .bind(format!("database_connection:{}", target.id))
        .bind(server)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
        )));
    }
    let databases = match database_names(
        target.database.as_deref(),
        target.test_database.as_deref(),
        target.test_processes,
        &host.driver,
    ) {
        Ok(names) => names,
        Err(answer) => return Ok(Err(answer)),
    };
    if host.driver == "redis" {
        return Ok(Err(executor_unavailable()));
    }
    let owner = target.username.clone().unwrap_or_default();
    let users = tx
        .query(
            "select username,coalesce(replication,0) from database_users where database_connection_id=? and username<>?
            order by id",
        )
        .bind(target.id)
        .bind(&owner)
        .select_as::<(String, i64)>()
        .await?;
    let mut drop = tx.query("select username from database_connections where id=? and username is not null
        union select username from database_users where database_connection_id=?
        except select username from database_connections where database_server_id=? and id<>? and username is not null
        except select u.username from database_users u join database_connections c on c.id=u.database_connection_id
            where c.database_server_id=? and c.id<>?")
        .bind(target.id).bind(target.id).bind(server).bind(target.id).bind(server).bind(target.id)
        .select_as::<(String,)>().await?;
    drop.retain(|(user,)| !user.is_empty() && user != "default" && !reserved(&host.driver, user));
    let drop: Vec<String> = drop.into_iter().map(|(user,)| user).collect();
    if !plain_names(&host.driver, &owner, &users, &databases) {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.server_admin_invalid",
            "A database or user name is not a plain identifier.",
        )));
    }
    let Some((process, name)) = host
        .process
        .zip(host.name.as_deref())
        .filter(|(_, name)| valid_slug(name))
    else {
        return Ok(Err(executor_unavailable()));
    };
    let Some(executor) = public_create::executor_target_for(
        tx,
        (server, host.node, &host.driver),
        destroy::worker::REQUIRED,
        destroy::worker::FEATURES,
    )
    .await?
    else {
        return Ok(Err(executor_unavailable()));
    };
    let creates = tx
        .query(
            "select status,json_extract(input,'$.create_attempt'),coalesce(json_extract(input,'$.adopt_owner'),0),
            json_extract(state,'$.engine.owner') from operations
            where kind='database.create' and json_extract(input,'$.connection_id')=? order by id",
        )
        .bind(target.id)
        .select_as::<(String, Option<String>, i64, Option<String>)>()
        .await?;
    let identity = Identity::of(&creates);
    let input = json!({
        "connection_id": target.id, "server_id": server, "node_id": host.node, "driver": host.driver,
        "process_id": process, "container": format!("orbit-process-{process}-{name}"),
        "host": host.address, "port": host.port, "container_port": executor.container_port, "user": executor.admin,
        "owner": owner,
        "users": users.iter().map(|(name, replication)| json!({"name": name, "replication": *replication != 0}))
            .collect::<Vec<_>>(),
        "drop": drop, "databases": databases,
        "test_prefix": target.test_database.as_deref().filter(|_| host.driver == "mysql"),
        "attempts": identity.attempts, "adopt_owner": identity.adopt, "strict": identity.strict,
        "recorded": {"database": target.database, "username": target.username,
            "test_database": target.test_database, "test_processes": target.test_processes},
        "default_open": host.default_open != 0,
        "recipient": executor.recipient, "server_revision": executor.server_revision,
        "process_revision": executor.process_revision,
    });
    let now = engine::now();
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(server)
        .bind(host.node)
        .bind(input.to_string())
        .bind(id)
        .bind(replay.map(|value| value.key.as_str()))
        .bind(replay.map(|value| value.fingerprint.as_str()))
        .bind(&fence)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database removal Operation"))?;
    destroy::worker::admit(tx, operation).await?;
    let data = firewall::operation_data(tx, operation, false).await?;
    Ok(Ok((data, operation)))
}

/// How the removal proves the owner is Orbit's, from the connection's create Operations.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    /// The attempts of this connection's own creates that made the owner (none adopted it).
    attempts: Vec<String>,
    /// The Gateway recorded the owner before any create of this connection made it: an Instance's shared owner, a repair,
    /// or a connection the Swamp path made (no Rust create). Any plain role of the name is then Orbit's.
    adopt: bool,
    /// The connection was created once: a succeeded create of either path, or a row with no failed Rust create. A foreign
    /// name then refuses the removal; only a connection whose Rust create failed keeps foreign names and goes.
    strict: bool,
}

impl Identity {
    fn of(creates: &[(String, Option<String>, i64, Option<String>)]) -> Self {
        let rust: Vec<_> = creates
            .iter()
            .filter(|(_, attempt, _, owner)| owner.as_deref() == Some("rust") && attempt.is_some())
            .collect();
        let attempts = rust
            .iter()
            .filter_map(|(_, attempt, ..)| attempt.clone())
            .fold(Vec::new(), |mut list, attempt| {
                if !list.contains(&attempt) {
                    list.push(attempt);
                }
                list
            });
        let adopt = rust.is_empty() || rust.iter().any(|(_, _, adopt, _)| *adopt != 0);
        let succeeded = creates.iter().any(|(status, ..)| status == "succeeded");
        let failed_rust = rust.iter().any(|(status, ..)| status != "succeeded");
        Self {
            attempts,
            adopt,
            strict: succeeded || !failed_rust,
        }
    }
}

/// Every name the removal sends is one plain identifier the drivers accept unquoted.
fn plain_names(driver: &str, owner: &str, users: &[(String, i64)], databases: &[String]) -> bool {
    let user_max = if driver == "mysql" { 32 } else { 63 };
    let plain = |name: &str, max: usize| {
        (1..=max).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    plain(owner, user_max)
        && users.iter().all(|(name, _)| plain(name, user_max))
        && databases.iter().all(|name| plain(name, 64))
}

fn database_names(
    database: Option<&str>,
    test_database: Option<&str>,
    test_processes: Option<i64>,
    driver: &str,
) -> Result<Vec<String>, Answer> {
    if driver == "redis" {
        return Ok(Vec::new());
    }
    let mut names: Vec<_> = database.map(str::to_owned).into_iter().collect();
    if let Some(prefix) = test_database {
        let lower = prefix.to_ascii_lowercase();
        if lower.starts_with("template")
            || [
                "mysql",
                "sys",
                "performance_schema",
                "information_schema",
                "postgres",
                "template",
            ]
            .iter()
            .any(|system| system.starts_with(&lower))
        {
            return Err(system_database_error());
        }
        if !names.iter().any(|name| name == prefix) {
            names.push(prefix.to_owned());
        }
        if let Some(count) = test_processes {
            if !(1..=32).contains(&count) {
                return Err(reject(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "Test processes must be an integer from 1 through 32.",
                ));
            }
            names.extend((1..=count).map(|token| format!("{prefix}_test_{token}")));
        }
    }
    if names.iter().any(|name| system_database(name)) {
        return Err(system_database_error());
    }
    Ok(names)
}

pub(super) fn reserved(driver: &str, user: &str) -> bool {
    match driver {
        "pgsql" => reserved_role(user),
        "mysql" => matches!(
            user.to_ascii_lowercase().as_str(),
            "root" | "mysql" | "sys" | "public" | "mariadb"
        ),
        _ => false,
    }
}

pub(super) async fn dependency_guard(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
    target: &Connection,
) -> laravel::Result<Option<Answer>> {
    if target.attached != 0 {
        return Ok(Some(problem(
            StatusCode::CONFLICT,
            "database.connection_attached",
            &format!("Detach Database connection [{slug}] from every Instance before removing it."),
        )));
    }
    if tx.query("select cache.scope_id from settings cache join settings enabled
             on cache.scope_type=enabled.scope_type and cache.scope_id=enabled.scope_id
             where cache.scope_type='gateway' and cache.scope_id=0 and cache.key='ai_router.cache_connection'
             and cache.is_secret=0 and cache.value=? and enabled.key='ai_router.enabled'
             and enabled.is_secret=0 and enabled.value='1'")
            .bind(slug).scalar::<i64>().await?.is_some() {
            return Ok(Some(problem(StatusCode::CONFLICT, "database_connection.required_by_ai_router",
                &format!("Database connection [{slug}] is used by the AI router collector. Tear down ai-router before removing it."))));
        }
    let Some(server) = target.server_id else {
        return Ok(None);
    };
    if target.database.as_deref() == Some("plausible_db")
            && tx.query("select nr.node_id from node_roles nr join settings pg on pg.scope_type='node' and pg.scope_id=nr.node_id
                join settings ch on ch.scope_type='node' and ch.scope_id=nr.node_id
                join database_servers s on s.id=? and pg.value=cast(s.process_id as text)
                where nr.role='analytics' and pg.key='analytics.postgres_process_id' and pg.is_secret=0
                and ch.key='analytics.clickhouse_process_id' and ch.is_secret=0
                and cast(cast(ch.value as integer) as text)=ch.value and cast(ch.value as integer)>0 limit 1")
                .bind(server).scalar::<i64>().await?.is_some() {
            return Ok(Some(problem(StatusCode::CONFLICT, "database.required_by_analytics",
                "Move or remove the analytics role before destroying its database connection.")));
        }
    if tx
        .query(
            "select id from operations where target_type='database_server' and target_id=?
            and kind in ('database.create','database_user.create')
            and status not in ('succeeded','failed','cancelled','interrupted') limit 1",
        )
        .bind(server)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(problem(
            StatusCode::CONFLICT,
            "database.server_in_use",
            "Database creation is unfinished on this server.",
        )));
    }
    Ok(None)
}

/// Mirror `PrepareOwnedDatabaseDestructionAction::snapshot` + `DropOwnedDatabasesAction::snapshot`
/// for a single container Instance removal.
pub(crate) async fn snapshot_owned(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
    node_id: i64,
    checkout_path: &str,
) -> laravel::Result<Result<Value, Answer>> {
    #[derive(laravel::db::FromRow)]
    struct OwnedConn {
        id: i64,
        driver: String,
        node_id: Option<i64>,
        database_server_id: Option<i64>,
        database: Option<String>,
        path: Option<String>,
        username: Option<String>,
        test_database: Option<String>,
        test_processes: Option<i64>,
    }

    let connections = tx
        .query(
            "select id,driver,node_id,database_server_id,\"database\",path,username,test_database,test_processes
             from database_connections where owner_instance_id=? order by id",
        )
        .bind(instance_id)
        .select_as::<OwnedConn>()
        .await?;
    if connections.len() > 1000 {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "database.removal_conflict",
            "The owned database set exceeds the native bound.",
        )));
    }

    struct ServerGroup {
        server_id: i64,
        host: Host,
        names: Vec<String>,
        users: Vec<String>,
        owners: Map<String, Value>,
    }

    let conn_ids: Vec<i64> = connections.iter().map(|c| c.id).collect();
    let conn_ids_json = serde_json::to_string(&conn_ids)?;
    let mut groups: Vec<ServerGroup> = Vec::new();
    let mut sqlite: Vec<Value> = Vec::new();

    for conn in &connections {
        let attached_outside = tx
            .query(
                "select 1 from database_connection_targets where database_connection_id=? and instance_id<>? limit 1",
            )
            .bind(conn.id)
            .bind(instance_id)
            .scalar::<i64>()
            .await?
            .is_some();
        if attached_outside {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "database.connection_attached",
                "Detach the connection before removal.",
            )));
        }

        if let Some(server_id) = conn.database_server_id {
            if tx
                .query(
                    "select id from operations where kind in ('database.create','database.destroy','database.import')
                     and lock_key=? and json_extract(state,'$.engine.owner')='rust'
                     and (status in ('queued','running','waiting') or json_extract(state,'$.engine.hold_resource')=1) limit 1",
                )
                .bind(format!("database_server:{server_id}"))
                .scalar::<i64>()
                .await?
                .is_some()
            {
                return Ok(Err(reject(
                    StatusCode::CONFLICT,
                    "operation.target_busy",
                    "Another Operation owns this target.",
                )));
            }
            if tx
                .query(
                    "select id from operations where target_type='database_server' and target_id=?
                     and kind in ('database.create','database_user.create')
                     and status not in ('succeeded','failed','cancelled','interrupted') limit 1",
                )
                .bind(server_id)
                .scalar::<i64>()
                .await?
                .is_some()
            {
                return Ok(Err(reject(
                    StatusCode::CONFLICT,
                    "database.server_in_use",
                    "Database creation is unfinished on this server.",
                )));
            }
            if tx
                .query(
                    "select id from operations where kind='database.create' and target_type='database_server' and target_id=?
                     and status='failed' and error_code='database.name_conflict' and json_extract(state,'$.engine.owner')='rust'
                     and json_extract(input,'$.connection_id')=? limit 1",
                )
                .bind(server_id)
                .bind(conn.id)
                .scalar::<i64>()
                .await?
                .is_some()
            {
                return Ok(Err(reject(
                    StatusCode::CONFLICT,
                    "database.ownership_unproven",
                    "The Database connection has no exclusive recorded owner.",
                )));
            }

            let group_idx = if let Some(idx) = groups.iter().position(|g| g.server_id == server_id)
            {
                idx
            } else {
                let host = tx
                    .query(
                        "select s.node_id as node,s.driver,s.port,n.wireguard_ip as address,
                                p.id as process,p.name,s.default_open
                         from database_servers s join nodes n on n.id=s.node_id
                         left join processes p on p.id=s.process_id where s.id=?",
                    )
                    .bind(server_id)
                    .select_one_as::<Host>()
                    .await?
                    .ok_or_else(|| {
                        std::io::Error::other("database server disappeared during removal")
                    })?;
                groups.push(ServerGroup {
                    server_id,
                    host,
                    names: Vec::new(),
                    users: Vec::new(),
                    owners: Map::new(),
                });
                groups.len() - 1
            };

            let driver = groups[group_idx].host.driver.clone();
            let names = match database_names(
                conn.database.as_deref(),
                conn.test_database.as_deref(),
                conn.test_processes,
                &driver,
            ) {
                Ok(names) => names,
                Err(answer) => return Ok(Err(answer)),
            };
            let mut users = tx
                .query(
                    "select username from database_connections where id=? and username is not null
                     union select username from database_users where database_connection_id=?
                     except select username from database_connections
                         where database_server_id=? and id not in (select value from json_each(?)) and username is not null
                     except select u.username from database_users u
                         join database_connections c on c.id=u.database_connection_id
                         where c.database_server_id=? and c.id not in (select value from json_each(?))",
                )
                .bind(conn.id)
                .bind(conn.id)
                .bind(server_id)
                .bind(&conn_ids_json)
                .bind(server_id)
                .bind(&conn_ids_json)
                .select_as::<(String,)>()
                .await?;
            users.retain(|(u,)| !u.is_empty() && u != "default" && !reserved(&driver, u));

            let group = &mut groups[group_idx];
            let owner = conn.username.as_deref().unwrap_or_default();
            for name in names {
                if let Some(existing) = group.owners.get(&name).and_then(Value::as_str)
                    && existing != owner
                {
                    return Ok(Err(reject(
                        StatusCode::CONFLICT,
                        "database.ownership_unproven",
                        "The database has conflicting recorded owners.",
                    )));
                }
                group.owners.insert(name.clone(), json!(owner));
                if !group.names.contains(&name) {
                    group.names.push(name);
                }
            }
            for (u,) in users {
                if !group.users.contains(&u) {
                    group.users.push(u);
                }
            }
        } else if conn.driver == "sqlite" {
            let Some(path) = conn.path.as_deref() else {
                return Ok(Err(reject(
                    StatusCode::CONFLICT,
                    "database.removal_conflict",
                    "Owned SQLite must stay inside its recorded checkout and Node.",
                )));
            };
            let prefix = format!("{checkout_path}/");
            let unsafe_path = conn.node_id != Some(node_id)
                || !path.starts_with(&prefix)
                || path.bytes().any(|b| b < 0x20 || b == 0x7f)
                || path.contains("//")
                || path.split('/').any(|part| matches!(part, "." | ".."));
            if unsafe_path {
                return Ok(Err(reject(
                    StatusCode::CONFLICT,
                    "database.removal_conflict",
                    "Owned SQLite must stay inside its recorded checkout and Node.",
                )));
            }
            sqlite.push(json!({
                "connection_id": conn.id,
                "node_id": node_id,
                "checkout": checkout_path,
                "path": path,
            }));
        }
    }

    let servers: Vec<Value> = groups
        .into_iter()
        .map(|g| {
            let container = g
                .host
                .process
                .zip(g.host.name)
                .filter(|(_, name)| valid_slug(name))
                .map(|(process, name)| format!("orbit-process-{process}-{name}"));
            json!({
                "server_id": g.server_id,
                "node_id": g.host.node,
                "intent": {
                    "driver": g.host.driver,
                    "container": container,
                    "host": g.host.address,
                    "port": g.host.port,
                    "default_open": g.host.default_open != 0,
                    "databases": g.names,
                    "users": g.users,
                    "owners": Value::Object(g.owners),
                }
            })
        })
        .collect();

    Ok(Ok(json!({
        "connection_ids": conn_ids,
        "servers": servers,
        "sqlite": sqlite,
    })))
}

/// Insert the encrypted `database_execution_intents` row for an `instance.destroy` operation
/// and return the `direct_destroy.database` object.
pub(crate) async fn seal_owned_destroy(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
    node_id: i64,
    snapshot: &Value,
) -> laravel::Result<Value> {
    let now = engine::now();
    let payload = json!({
        "commands": [],
        "projection": [],
        "admission": {"kind": "instance.destroy", "input": snapshot},
    });
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())?;
    let intent_id = tx
        .query(
            "insert into database_execution_intents(target_type,target_id,node_id,payload,created_at,updated_at)
             values ('instance',?,?,?,?,?) returning id",
        )
        .bind(instance_id)
        .bind(node_id)
        .bind(sealed)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no owned database removal intent id"))?;
    Ok(json!({
        "owner_instance_id": instance_id,
        "intent_id": intent_id,
        "connection_ids": snapshot["connection_ids"],
        "servers": snapshot["servers"],
        "sqlite": snapshot["sqlite"],
    }))
}

// Rust broadcasts the Activity of these commands (firewall_notices::activity_hooks).
crate::firewall_notices::activity_command!("database:destroy");
