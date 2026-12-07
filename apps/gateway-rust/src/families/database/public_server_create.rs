use std::net::{Ipv4Addr, SocketAddr};

use laravel::axum::{
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    server_create::{self, Input, PublishedPort, accepted, invalid, reject, server},
    user_public::replay_kind,
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall, firewall_notices,
    public_http::PublicInput,
};

const KIND: &str = "database_server.create";
const COMMAND: &str = "database:server:create";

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
            Err((status, data, _)) => return activity_http::respond(status, &id, data),
        };
        let (status, data, _) = prepare(peer, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(unavailable_error);
        activity_http::respond(status, &id, data)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = unavailable();
        activity_http::respond(status, &response_id, body)
    })
}

crate::firewall_notices::activity_command!("database:server:create");

fn unavailable() -> Answer {
    reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "database_server.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
    )
}

fn unavailable_error(_: laravel::Error) -> Answer {
    unavailable()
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
    let input = match Input::parse(body) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = input.validated(&mut gateway_db()?.begin().await?).await? {
        return Ok(answer);
    }
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseServerCreate { input },
    })
    .await
    .unwrap_or_else(unavailable))
}

#[derive(laravel::db::FromRow)]
struct Node {
    name: String,
    status: String,
    user: String,
    platform: String,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
    instance_bridge: Option<String>,
}

impl Node {
    fn addresses(&self, port: u16) -> Result<Vec<Ipv4Addr>, Answer> {
        if self.platform != "linux" {
            return Err(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.platform_unsupported",
                &format!(
                    "Processes are not supported on [{}] nodes yet.",
                    self.platform
                ),
            ));
        }
        if self.status != "active" || self.wireguard_ip.as_deref().is_none_or(str::is_empty) {
            return Err(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.target_inactive",
                &format!("Node [{}] is not active.", self.name),
            ));
        }
        let mut user = self.user.bytes();
        if self.user.len() > 32
            || !user
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
            || !user
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        {
            return Err(reject(
                StatusCode::CONFLICT,
                "process.target_unavailable",
                &format!("Node [{}] has no valid Process placement.", self.name),
            ));
        }
        let ips = [
            self.wireguard_ip.as_deref(),
            self.lan_ip.as_deref().filter(|v| !v.is_empty()),
        ]
        .into_iter()
        .flatten()
        .map(|value| value.parse::<Ipv4Addr>().ok().filter(Ipv4Addr::is_private))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "Database publication requires private IPv4 addresses.",
            )
        })?;
        let bridge = self.instance_bridge.as_deref().and_then(bridge_gateway);
        if (5173..=5199).contains(&port) && bridge.is_some_and(|bridge| ips.contains(&bridge)) {
            return Err(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "instance.dev_band_reserved",
                "Ports 5173-5199 on every address and on the Instance bridge address are the development band of Instance containers. Publish another port, or bind to the WireGuard address.",
            ));
        }
        Ok(ips)
    }
}

fn bridge_gateway(cidr: &str) -> Option<Ipv4Addr> {
    let (address, prefix) = cidr.split_once('/')?;
    let addr = u32::from(address.parse::<Ipv4Addr>().ok()?);
    let prefix = prefix.parse::<u32>().ok()?;
    let mask = u32::MAX
        .checked_shl(32u32.checked_sub(prefix)?)
        .unwrap_or(0);
    Some(Ipv4Addr::from((addr & mask).checked_add(1)?))
}

#[derive(laravel::db::FromRow)]
struct Process {
    name: String,
    runtime_config: String,
}

#[derive(Serialize)]
struct Mount {
    source: String,
    target: &'static str,
    read_only: bool,
}

#[derive(Serialize)]
struct Runtime {
    image: String,
    command: Vec<&'static str>,
    environment: Value,
    ports: Vec<String>,
    volumes: [Mount; 1],
}

struct Definition {
    runtime: Runtime,
    directory: Option<&'static str>,
    health: [&'static str; 10],
    password_variable: Option<&'static str>,
}

impl Definition {
    fn new(
        input: &server_create::Create,
        addresses: &[Ipv4Addr],
        process: Option<&Process>,
    ) -> laravel::Result<Self> {
        let old: Option<Value> = process
            .map(|p| serde_json::from_str(&p.runtime_config))
            .transpose()?;
        let (repo, command, port, target_path, directory, probe, password_variable) =
            match input.driver.as_str() {
                "redis" => (
                    "valkey/valkey",
                    vec![
                        "valkey-server",
                        "--appendonly",
                        "yes",
                        "--dir",
                        "/data",
                        "--aclfile",
                        "/data/users.acl",
                    ],
                    6379,
                    "/data",
                    Some("/data"),
                    "valkey-cli PING",
                    None,
                ),
                "pgsql" => (
                    "postgres",
                    vec!["postgres"],
                    5432,
                    "/var/lib/postgresql",
                    Some("/var/lib/postgresql"),
                    "pg_isready --host=127.0.0.1 --username=postgres --dbname=postgres",
                    Some("POSTGRES_PASSWORD"),
                ),
                _ => (
                    "mysql",
                    vec!["mysqld"],
                    3306,
                    "/var/lib/mysql",
                    Some("/var/lib/mysql"),
                    "mysqladmin --protocol=TCP --host=127.0.0.1 ping --silent",
                    Some("MYSQL_ROOT_PASSWORD"),
                ),
            };
        let image = old
            .as_ref()
            .and_then(|value| value["image"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{repo}:{}", input.tag));
        let volume = old
            .as_ref()
            .and_then(|value| value["volumes"].as_array())
            .and_then(|volumes| {
                volumes.iter().find_map(|mount| {
                    mount["source"]
                        .as_str()
                        .filter(|source| mount["target"] == target_path && valid_volume(source))
                })
            })
            .map(str::to_owned)
            .unwrap_or_else(|| format!("orbit-{}-data", input.slug));
        let ports = addresses
            .iter()
            .map(|address| format!("{address}:{}:{port}", input.port))
            .collect();
        Ok(Self {
            runtime: Runtime {
                image,
                command,
                environment: json!([]),
                ports,
                volumes: [Mount {
                    source: volume,
                    target: target_path,
                    read_only: false,
                }],
            },
            directory,
            health: [
                "--health-cmd",
                probe,
                "--health-interval",
                "2s",
                "--health-timeout",
                "5s",
                "--health-retries",
                "3",
                "--health-start-period",
                "300s",
            ],
            password_variable,
        })
    }

    fn spec(&self, node: i64, config: &str) -> laravel::Result<String> {
        let directory = serde_json::to_string(&self.directory)?;
        let health = serde_json::to_string(&self.health)?;
        let input = format!(
            r#"{{"runtime_config":{config},"working_directory":{directory},"restart_policy":"unless-stopped","node_id":{node},"healthcheck_arguments":{health}}}"#
        );
        crate::process_admission::digest::spec(input.as_bytes())
    }
}

fn valid_volume(value: &str) -> bool {
    (2..=255).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

async fn reserve(
    tx: &mut laravel::db::AnyTransaction<'_>,
    input: &server_create::Create,
    node: &Node,
    now: &str,
) -> laravel::Result<Result<(i64, Option<i64>, bool, bool), Answer>> {
    if let Some(server) = server(tx, &input.slug).await? {
        if server.status == "removing" {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "database.server_removing",
                "The server has an unfinished removal intent.",
            )));
        }
        if server.node_id != input.node_id
            || server.driver != input.driver
            || server.tag != input.tag
            || server.port != i64::from(input.port)
        {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "database.server_slug_conflict",
                &format!(
                    "Database server [{}] already exists with a different Node, driver, tag or port.",
                    input.slug
                ),
            )));
        }
        if tx.query("select id from operations where kind='database_server.create' and target_type='database_server'
            and target_id=? and json_extract(state,'$.engine.owner')='rust' and status in ('queued','running','waiting')")
            .bind(server.id).scalar::<i64>().await?.is_some()
        {
            return Ok(Err(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target.")));
        }
        return Ok(Ok((
            server.id,
            server.process_id,
            false,
            server.status == "active",
        )));
    }
    let ports = tx.query(r"select p.name, mappings.value as mapping from processes p, json_each(p.runtime_config,'$.ports') mappings
        where p.runtime='docker' and mappings.type='text' and ((p.owner_type='App\Models\Node' and p.owner_id=?)
        or (p.owner_type in ('App\Models\Instance','instance') and p.owner_id in (select id from instances where node_id=?)))")
        .bind(input.node_id).bind(input.node_id).select_as::<PublishedPort>().await?;
    if let Some(owner) = ports
        .into_iter()
        .find(|row| server_create::published_port(&row.mapping) == Some(input.port))
    {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "database.server_port_in_use",
            &format!(
                "Process [{}] on Node [{}] already publishes port {}.",
                owner.name, node.name, input.port
            ),
        )));
    }
    let mut random = [0; 24];
    getrandom::fill(&mut random)
        .map_err(|_| std::io::Error::other("server credential generation failed"))?;
    let sealed = laravel::crypt::encrypt_string(&hex::encode(random))?;
    let id = tx.query("insert into database_servers (slug,node_id,tag,port,root_password,status,driver,private_endpoints_managed,created_at,updated_at)
        values (?,?,?,?,?,'provisioning',?,1,?,?) returning id")
        .bind(&input.slug).bind(input.node_id).bind(&input.tag).bind(i64::from(input.port))
        .bind(sealed).bind(&input.driver).bind(now).bind(now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no database server id"))?;
    Ok(Ok((id, None, true, false)))
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    input: &Input,
) -> laravel::Result<Answer> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update database_servers set id=id where 0")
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
    let input = match input.validated(&mut tx).await? {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let Some(node) = tx.query("select name,status,user,platform,wireguard_ip,lan_ip,instance_bridge from nodes where id=?")
        .bind(input.node_id).select_one_as::<Node>().await?
    else { return Ok(invalid("node_id", "The selected node id is invalid.")); };
    let ips = match node.addresses(input.port) {
        Ok(ips) => ips,
        Err(answer) => return Ok(answer),
    };

    if !server_create::executor_ready(&mut tx, input.node_id, &input.driver).await? {
        return Ok(super::create::executor_unavailable());
    }
    let now = engine::now();
    let (server_id, process_id, created, _) = match reserve(&mut tx, &input, &node, &now).await? {
        Ok(row) => row,
        Err(answer) => return Ok(answer),
    };
    if !created {
        let encrypted = tx
            .query("select root_password from database_servers where id=?")
            .bind(server_id)
            .scalar::<String>()
            .await?;
        if !encrypted.as_deref().is_some_and(|value| {
            laravel::crypt::decrypt_string(value).is_ok_and(|password| {
                !password.is_empty() && password.len() <= 1024 && !password.contains('\0')
            })
        }) {
            return Ok(reject(
                StatusCode::CONFLICT,
                "database.credentials_unavailable",
                "The Gateway could not decrypt the database credentials.",
            ));
        }
    }
    let fence = format!("database_server:{server_id}");
    if tx.query("select id from operations where lock_key=? or (status in ('queued','running','waiting')
        and (lock_key in (?,?) or (target_type='database_server' and target_id=?))) limit 1")
        .bind(&fence).bind(format!("database_user:{server_id}"))
        .bind(process_id.map(|process| format!("process:{process}")))
        .bind(server_id).scalar::<i64>().await?.is_some()
    {
        return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
    }
    let process = if let Some(id) = process_id {
        tx.query(
            r"select name,runtime_config from processes where id=? and runtime='docker'
            and owner_type='App\Models\Node' and owner_id=?",
        )
        .bind(id)
        .bind(input.node_id)
        .select_one_as::<Process>()
        .await?
    } else {
        None
    };
    if process_id.is_some() && process.is_none() {
        return Ok(reject(
            StatusCode::CONFLICT,
            "process.target_unavailable",
            "The Database Server Process is unavailable.",
        ));
    }
    let spec = Definition::new(&input, &ips, process.as_ref())?;
    let runtime = serde_json::to_string(&spec.runtime)?;
    let process_id = if let Some(process_id) = process_id {
        process_id
    } else {
        if tx.query(r"select id from processes where owner_type='App\Models\Node' and owner_id=? and name=?")
            .bind(input.node_id).bind(&input.slug).scalar::<i64>().await?.is_some()
        {
            return Ok(reject(StatusCode::CONFLICT, "process.name_conflict", "A Process already owns this name on the Node."));
        }
        tx.query("insert into processes (owner_type,owner_id,name,runtime,working_directory,runtime_config,restart_policy,
            desired_state,status,keep_alive,restart_on_deploy,created_at,updated_at)
            values (?,?,?,'docker',?,?,'unless-stopped','running','provisioning',0,1,?,?) returning id")
            .bind(r"App\Models\Node").bind(input.node_id).bind(&input.slug).bind(spec.directory).bind(&runtime)
            .bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(server_create::intent_invalid)?
    };
    tx.query("update database_servers set process_id=?,private_endpoints_managed=1,updated_at=? where id=?")
        .bind(process_id).bind(&now).bind(server_id).statement().await?;
    let name = process
        .as_ref()
        .map_or(input.slug.as_str(), |process| process.name.as_str());
    if !super::create::valid_slug(name) {
        return Ok(unavailable());
    }
    let default_open = tx
        .query("select default_open from database_servers where id=?")
        .bind(server_id)
        .scalar::<Option<bool>>()
        .await?
        .flatten();
    if input.driver == "redis" && default_open.is_none() {
        return Ok(reject(
            StatusCode::CONFLICT,
            "database.credentials_unavailable",
            "Verify the Database Server's default access first.",
        ));
    }
    let container = format!("orbit-process-{process_id}-{name}");
    let container_port = match input.driver.as_str() {
        "redis" => 6379,
        "pgsql" => 5432,
        _ => 3306,
    };
    let endpoints = ips
        .iter()
        .map(|ip| SocketAddr::from((*ip, input.port)))
        .collect::<Vec<_>>();
    let volume = json!({"name": spec.runtime.volumes[0].source, "labels": {
        "orbit.database.server.id": server_id.to_string(),
        "orbit.database.volume.token": format!("server-{server_id}-process-{process_id}")
    }});
    let health_command = spec.health[1].split(' ').collect::<Vec<_>>();
    let public = json!({
        "server_id":server_id, "node_id":input.node_id, "driver":input.driver, "process_id":process_id,
        "created":created, "container":container, "endpoint":endpoints.first(), "default_open":default_open,
        "container_port":container_port, "password_variable":spec.password_variable,
        "runtime":serde_json::from_str::<Value>(&runtime)?, "health_arguments":spec.health,
        "profile": {
            "name":container, "image":spec.runtime.image, "command":spec.runtime.command,
            "working_directory":spec.directory, "volume":volume, "volume_target":spec.runtime.volumes[0].target,
            "ports":{(container_port.to_string()):endpoints}, "health_command":health_command,
            "labels":{"orbit.managed":"true","orbit.container.kind":"process",
                "orbit.process.id":process_id.to_string(),"orbit.process.spec":spec.spec(input.node_id, &runtime)?},
            "database":{"driver":input.driver,"owner_labels":["orbit.managed","orbit.container.kind","orbit.process.id"],
                "volume_owner_label":"orbit.database.server.id"}
        }
    });
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id",
        )
        .bind(KIND).bind(server_id).bind(input.node_id).bind(public.to_string()).bind(id)
        .bind(replay.as_ref().map(|value| value.key.as_str()))
        .bind(replay.as_ref().map(|value| value.fingerprint.as_str()))
        .bind(&fence).bind(&now).bind(&now)
        .insert_returning_id().await?.ok_or_else(server_create::intent_invalid)?;
    super::engine::record_start(&mut tx, operation, &server_create::ENGINE).await?;
    let properties = json!({"method":"POST", "path":"api/v1/database-servers",
        "input":{"slug":input.slug,"node_id":input.node_id,"driver":input.driver,"tag":input.tag,"port":input.port}});
    let activity = tx.query(r"insert into activity_log (log_name,description,event,properties,request_id,command,
        caller_node_id,caller_ip,target_node_id,subject_type,subject_id,status,created_at,updated_at)
        values ('commands',?,'command',?,?,?,?,(select wireguard_ip from nodes where id=?),?,'App\Models\DatabaseServer',?,
            'running',?,?) returning id")
        .bind(COMMAND).bind(properties.to_string()).bind(id).bind(COMMAND)
        .bind(caller).bind(caller).bind(input.node_id).bind(server_id).bind(&now).bind(&now)
        .insert_returning_id().await?.ok_or_else(server_create::intent_invalid)?;
    firewall_notices::worker_activity(&mut tx, activity, true).await?;
    tx.query("update activity_log set status='succeeded',duration_ms=0 where id=?")
        .bind(activity)
        .statement()
        .await?;
    firewall_notices::worker_activity(&mut tx, activity, false).await?;
    firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    crate::credential_admission::commit(tx).await?;
    drop(_writer);
    if engine::publish_start(operation).await.is_err() {
        tracing::error!(
            operation,
            "Database Server create start publish was not confirmed"
        );
    }
    Ok(accepted(data, id))
}
