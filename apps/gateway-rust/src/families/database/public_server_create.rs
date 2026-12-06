use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
};

use laravel::axum::{
    Extension,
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
    engine, firewall,
    firewall_ingress::PhpIngress,
    firewall_notices,
    public_http::{CommandAudit, PublicInput},
    swamp_start,
};

const KIND: &str = "database_server.create";
const COMMAND: &str = "database:server:create";

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    legacy: Option<Extension<PhpIngress>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(legacy) = legacy {
        return server_create::admit(ConnectInfo(peer), legacy, headers, body).await;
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
            .unwrap_or_else(unavailable_error);
        if audit.finish(None, status.as_u16(), &data).await.is_err() {
            tracing::error!("Database Server creation Activity completion failed");
        }
        activity_http::respond(status, &id, data)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = unavailable();
        activity_http::respond(status, &response_id, body)
    })
}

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
        let (repo, command, port, mount, directory, probe, password_variable) =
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
                    None,
                    "pg_isready --host=127.0.0.1 --username=postgres --dbname=postgres",
                    Some("POSTGRES_PASSWORD"),
                ),
                _ => (
                    "mysql",
                    vec!["mysqld"],
                    3306,
                    "/var/lib/mysql",
                    None,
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
            .filter(|_| input.driver == "redis")
            .and_then(|value| value["volumes"].as_array())
            .and_then(|volumes| {
                volumes.iter().find_map(|mount| {
                    mount["source"]
                        .as_str()
                        .filter(|source| mount["target"] == "/data" && valid_volume(source))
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
                    target: mount,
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
    if let Err(answer) = swamp_start::ssh_input(&mut tx, input.node_id).await? {
        return Ok(answer);
    }
    let now = engine::now();
    let (server_id, process_id, created, active) =
        match reserve(&mut tx, &input, &node, &now).await? {
            Ok(row) => row,
            Err(answer) => return Ok(answer),
        };
    let process = if let Some(id) = process_id {
        tx.query("select name,runtime_config from processes where id=?")
            .bind(id)
            .select_one_as::<Process>()
            .await?
    } else {
        None
    };
    let mut spec = Definition::new(&input, &ips, process.as_ref())?;
    let runtime = serde_json::to_string(&spec.runtime)?;
    let process_id = if let Some(id) = process_id.filter(|_| process.is_some()) {
        id
    } else {
        tx.query("insert into processes (owner_type,owner_id,name,runtime,working_directory,runtime_config,restart_policy,
            desired_state,status,keep_alive,restart_on_deploy,created_at,updated_at)
            values (?,?,?,'docker',?,?,'unless-stopped','running','provisioning',0,1,?,?) returning id")
            .bind(r"App\Models\Node").bind(input.node_id).bind(&input.slug).bind(spec.directory).bind(&runtime)
            .bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(|| std::io::Error::other("no database server Process id"))?
    };
    tx.query("update database_servers set process_id=?,private_endpoints_managed=1,updated_at=? where id=?")
        .bind(process_id).bind(&now).bind(server_id).statement().await?;
    let old_has_password = process.as_ref().is_some_and(|process| {
        serde_json::from_str::<Value>(&process.runtime_config).is_ok_and(|config| {
            config["environment"].as_object().is_some_and(|env| {
                env.contains_key("POSTGRES_PASSWORD") || env.contains_key("MYSQL_ROOT_PASSWORD")
            })
        })
    });
    let initialize =
        spec.password_variable.is_some() && (!active || process.is_none() || old_has_password);
    let scrub = spec.spec(input.node_id, &runtime)?;
    let initial = if let Some(variable) = spec.password_variable.filter(|_| initialize) {
        let sealed = tx
            .query("select root_password from database_servers where id=?")
            .bind(server_id)
            .scalar::<String>()
            .await?
            .ok_or_else(|| std::io::Error::other("no protected database server credential"))?;
        let mut environment = BTreeMap::new();
        environment.insert(variable, laravel::crypt::decrypt_string(&sealed)?);
        if input.driver == "pgsql" {
            environment.insert(
                "POSTGRES_INITDB_ARGS",
                "--auth-local=peer --auth-host=scram-sha-256".to_owned(),
            );
        }
        spec.runtime.environment = json!(environment);
        spec.spec(input.node_id, &serde_json::to_string(&spec.runtime)?)?
    } else {
        scrub.clone()
    };
    let name = process
        .as_ref()
        .map_or(input.slug.as_str(), |process| process.name.as_str());
    if !super::create::valid_slug(name) {
        return Ok(unavailable());
    }
    let container = format!("orbit-process-{process_id}-{name}");
    let volume = (input.driver == "redis").then_some(&spec.runtime.volumes[0].source);
    let public = json!({"server_id":server_id,"driver":input.driver,"created":created,"process_id":process_id,
        "container":container,"container_input":{"image":spec.runtime.image,"command":spec.runtime.command,"restart":"unless-stopped",
        "working_directory":spec.directory,"ports":spec.runtime.ports,"mounts":spec.runtime.volumes,"healthcheck_arguments":spec.health},
        "spec":initial,"scrub_spec":scrub,"initialize":initialize,"password_variable":spec.password_variable,"volume":volume});
    let payload = json!({"commands":[],"admission":{"kind":KIND,"input":public},
        "projection":{"server":{"status":"active","failed_step":null,"error_code":null},"process":{
            "runtime_config":serde_json::from_str::<Value>(&runtime)?,"working_directory":spec.directory,"restart_policy":"unless-stopped"}}});
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())?;
    let intent = tx.query("insert into database_execution_intents(target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_server',?,?,?,?,?) returning id").bind(server_id).bind(input.node_id).bind(sealed)
        .bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(|| std::io::Error::other("no server intent id"))?;
    let mut public = public;
    public["intent_id"] = json!(intent);
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(server_id)
        .bind(input.node_id)
        .bind(public.to_string())
        .bind(id)
        .bind(replay.as_ref().map(|value| value.key.as_str()))
        .bind(replay.as_ref().map(|value| value.fingerprint.as_str()))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database server create Operation"))?;
    swamp_start::start(
        &mut tx,
        operation,
        input.node_id,
        Some("operation-database-server-create"),
    )
    .await?;
    firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(accepted(data, id))
}
