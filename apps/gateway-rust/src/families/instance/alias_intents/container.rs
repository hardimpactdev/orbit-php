//! Container clone intent, native provisioning, and model-route status capture.

use std::{collections::BTreeSet, net::Ipv4Addr, time::Duration};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{Answer, error},
    families::conn_tasks::conn::public::readiness::instance_recipe,
    firewall_desired::{fleet_marker_present, is_fleet_node},
};

const WORKSPACE: &str = "/srv/workspace";
const RUNTIME_FOLDER: &str = "/opt/orbit-runtime";
const AGENT_FOLDER: &str = "/opt/orbit-agent";
const POOL: &str = "orbit-instances";
const NETWORK: &str = "orbitinst0";
const NIC_ACL: &str = "orbitinst0-proxy";
const NESTED_PROJECT: &str = "orbit-instances-nested";
const WEB_PORT: i64 = 8080;
const T3_PORT: i64 = 3773;
const MODEL_FORWARDER_PORT: i64 = 8319;
const AGENT_UID: i64 = 2750;
const APP_UID: i64 = 33;
const APP_GID: i64 = 33;
const ORBIT_UID: i64 = 1000;
const WORK_GID: i64 = 2760;
const DEV_PORT_FIRST: i64 = 1024;
const DEV_PORT_LAST: i64 = 65535;
const DEV_BRIDGE_BAND: &str = "5173-5199";
const FRANKENPHP_UNIT: &str = "orbit-frankenphp.service";
const FRANKENPHP_CONFIG: &str = "/etc/orbit/frankenphp.Caddyfile";
const T3_UNIT: &str = "t3.service";
const T3_DEVICE: &str = "t3";
const INSTANCE_FILE: &str = "/etc/orbit/instance";
const T3_SETTINGS: &str = "/home/agent/.t3/userdata/settings.json";
const MODEL_ENVIRONMENT: &str = "/home/agent/.config/orbit/model.env";
const MODEL_ENVIRONMENT_FRAME: &str = "#orbit-model-environment";
const MODEL_KEY_VALUE: &str = "#orbit-model-key";
const T3_BOOT_DROP_IN: &str = "/etc/systemd/system/t3.service.d/10-orbit-boot.conf";
const SERVER_DROP_IN: &str = "/etc/systemd/system/t3.service.d/20-orbit-server.conf";
const BROWSER_UNIT_FILE: &str = "/etc/systemd/system.conf.d/91-orbit-browsers.conf";
const BROWSER_SHELL_FILE: &str = "/etc/profile.d/91-orbit-browsers.sh";
const NESTED_APP_GUARD: &str =
    "ip daddr { 10.45.0.0/24, 10.232.2.0/24 } meta skuid { 33, 1000 } drop";
const WEBSOCKET_EGRESS_DESCRIPTION: &str = "Orbit websocket app";
const OWN_SITE_DESCRIPTION: &str = "Orbit own site";
const OWN_DEV_DESCRIPTION: &str = "Orbit own development ports";

const FRANKENPHP_TEMPLATE: &str =
    include_str!("../../../../../gateway/resources/instances/frankenphp.Caddyfile");
const APP_USER_SWAP_TEMPLATE: &str =
    include_str!("../../../../../../swamp/ansible/files/instance-app-user.sh");

async fn pool_driver(node: i64) -> Option<String> {
    let read = crate::engine::request_read(
        node,
        node,
        "instance-pool",
        "incus.pool.read",
        json!({"pool": POOL, "timeout_ms": 3000}),
    );
    let line = tokio::time::timeout(Duration::from_secs(4), read)
        .await
        .ok()?
        .ok()??;
    if line["status"] != "output" {
        return None;
    }
    let pool: Value = serde_json::from_str(line["stdout"].as_str()?).ok()?;
    pool["driver"].as_str().map(str::to_owned)
}

fn inner_volume_intent(
    name: &str,
    driver: Option<&str>,
    fleet_node: bool,
) -> Result<Value, Answer> {
    let (size, config) = match driver {
        Some("zfs") => (
            "30GiB",
            json!({
                "zfs.block_mode": "true",
                "block.filesystem": "btrfs",
                "block.mount_options": "user_subvol_rm_allowed,discard",
                "security.shifted": "true",
            }),
        ),
        Some("btrfs") => (
            "0GiB",
            json!({"security.shifted": (!fleet_node).to_string()}),
        ),
        None | Some("") => {
            return Err(error(
                StatusCode::CONFLICT,
                "instance.host_unavailable",
                "The Node's Incus storage pool [orbit-instances] could not be read.",
                json!({}),
            ));
        }
        Some(_) => {
            return Err(error(
                StatusCode::CONFLICT,
                "instance.pool_driver_unsupported",
                "Nested fleet inner volumes require a ZFS or Btrfs Incus pool.",
                json!({}),
            ));
        }
    };
    Ok(json!({
        "name": name,
        "pool": POOL,
        "size": size,
        "config": config,
        "device": "inner-pool",
        "path": "/srv/inner-pool",
        "inner_pool": {"name": "inner", "source": "/srv/inner-pool/pool"},
    }))
}

pub(crate) fn folder_versions(
    unshifted: bool,
    fallback_runtime: &str,
    fallback_agent: &str,
) -> (String, String) {
    let (rt_var, ag_var) = if unshifted {
        (
            "ORBIT_INSTANCE_RUNTIME_VERSION_UNSHIFTED",
            "ORBIT_INSTANCE_AGENT_VERSION_UNSHIFTED",
        )
    } else {
        (
            "ORBIT_INSTANCE_RUNTIME_VERSION_SHIFTED",
            "ORBIT_INSTANCE_AGENT_VERSION_SHIFTED",
        )
    };
    let runtime = std::env::var(rt_var)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| fallback_runtime.to_owned());
    let agent = std::env::var(ag_var)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| fallback_agent.to_owned());
    (runtime, agent)
}

pub(crate) fn checkout_protocols() -> Vec<String> {
    let configured = std::env::var("ORBIT_GIT_CHECKOUT_PROTOCOLS").unwrap_or_default();
    let protocols: Vec<String> = configured
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    if protocols.is_empty() {
        vec!["https".into()]
    } else {
        protocols
    }
}

pub(crate) fn gateway_address(cidr: &str) -> Option<Ipv4Addr> {
    let (address, prefix) = cidr.split_once('/')?;
    let network = u32::from(address.parse::<Ipv4Addr>().ok()?);
    let prefix = prefix.parse::<u32>().ok()?;
    if !(8..=30).contains(&prefix) {
        return None;
    }
    let host_mask = u32::MAX >> prefix;
    (network & host_mask == 0).then(|| Ipv4Addr::from(network + 1))
}

#[derive(Clone, Debug)]
pub(crate) struct MailEndpoint {
    pub(crate) host: String,
    pub(crate) port: i64,
    pub(crate) docker: bool,
}

pub(crate) async fn development_mail_endpoint(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    bridge_cidr: Option<&str>,
) -> laravel::Result<Result<Option<MailEndpoint>, Answer>> {
    let name =
        std::env::var("ORBIT_INSTANCES_MAILPIT_PROCESS").unwrap_or_else(|_| "mailpit".into());
    let port: Option<i64> = std::env::var("ORBIT_INSTANCES_MAILPIT_PORT")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .or(Some(1025));
    let (Some(port), Some(bridge)) = (port.filter(|p| (1..=65535).contains(p)), bridge_cidr) else {
        return Ok(Ok(None));
    };
    if name.is_empty() {
        return Ok(Ok(None));
    }
    if (5173..=5199).contains(&port) {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.dev_band_reserved",
            &format!(
                "The configured Mailpit port {port} lies in the development band {DEV_BRIDGE_BAND} of Instance containers. Configure another port."
            ),
            json!([]),
        )));
    }
    let Some(gateway) = gateway_address(bridge).map(|ip| ip.to_string()) else {
        return Ok(Ok(None));
    };
    let runtime_config = tx
        .query(
            "select runtime_config from processes
             where owner_type in ('node','App\\Models\\Node') and owner_id=? and name=?
               and runtime='docker' and status='active' and desired_state='running'
             order by id limit 1",
        )
        .bind(node_id)
        .bind(&name)
        .scalar::<String>()
        .await?;
    let Some(runtime_config) = runtime_config else {
        return Ok(Ok(None));
    };
    let config: Value = serde_json::from_str(&runtime_config).unwrap_or(Value::Null);
    if let Some(ports) = config["ports"].as_array() {
        for spec in ports.iter().filter_map(Value::as_str) {
            if spec.contains('/') && !spec.ends_with("/tcp") {
                continue;
            }
            if let Some((bind, published)) = parse_docker_published_port(spec)
                && published == port
                && (bind.is_none()
                    || bind.as_deref() == Some("0.0.0.0")
                    || bind.as_deref() == Some(gateway.as_str()))
            {
                return Ok(Ok(Some(MailEndpoint {
                    host: gateway,
                    port,
                    docker: true,
                })));
            }
        }
    }
    Ok(Ok(None))
}

fn parse_docker_published_port(spec: &str) -> Option<(Option<String>, i64)> {
    let base = spec.split('/').next()?;
    let parts: Vec<&str> = base.split(':').collect();
    match parts.as_slice() {
        [host, _container] => Some((None, host.parse::<i64>().ok()?)),
        [bind, host, _container] => Some((Some((*bind).to_owned()), host.parse::<i64>().ok()?)),
        _ => None,
    }
}

pub(crate) async fn lifecycle_digest(
    tx: &mut AnyTransaction<'_>,
    project_id: i64,
    phase: &str,
) -> laravel::Result<(String, Vec<Value>)> {
    #[derive(laravel::db::FromRow)]
    struct StepRow {
        name: String,
        command: String,
        timeout_seconds: i64,
        phase: String,
    }
    let rows = tx
        .query(
            "select name,command,timeout_seconds,phase from project_lifecycle_steps
             where project_id=? and phase=? order by position,id",
        )
        .bind(project_id)
        .bind(phase)
        .select_as::<StepRow>()
        .await?;
    let raw_for_digest: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "phase": row.phase,
                "name": row.name,
                "command": row.command,
                "timeout_seconds": row.timeout_seconds,
            })
        })
        .collect();
    let digest = hex::encode(Sha256::digest(
        crate::php_json::encode(&Value::Array(raw_for_digest)).as_bytes(),
    ));
    let admission_steps = rows
        .into_iter()
        .map(|row| {
            json!({
                "name": row.name,
                "command_digest": hex::encode(Sha256::digest(row.command.as_bytes())),
                "timeout_seconds": row.timeout_seconds,
            })
        })
        .collect();
    Ok((digest, admission_steps))
}

pub(crate) async fn model_route_status(tx: &mut AnyTransaction<'_>) -> laravel::Result<Value> {
    let router = tx
        .query(
            "select id from nodes where id = (
                select cast(value as integer) from settings where scope_type = 'gateway' and scope_id = 0
                    and key = 'ai_router.node_id' and is_secret = 0 and length(value) > 0 and value not glob '*[^0-9]*'
             ) and exists(select 1 from settings where scope_type = 'gateway' and scope_id = 0
                and key = 'ai_router.enabled' and value = '1' and is_secret = 0)",
        )
        .scalar::<i64>()
        .await?;
    let Some(router) = router else {
        return Ok(json!({
            "ready": false,
            "error_code": "ai_router.disabled",
            "message": "Set up the model router and apply its guard in Orbit.",
        }));
    };
    let guard = tx
        .query(
            "select json_extract(input, '$.intent.state') from operations
             where node_id = ? and kind in ('ai_router.task_guard', 'ai_router.model_forwarder')
               and status = 'succeeded' order by id desc limit 1",
        )
        .bind(router)
        .scalar::<String>()
        .await?;
    if guard.as_deref() != Some("present") {
        return Ok(json!({
            "ready": false,
            "error_code": "ai_router.guard_missing",
            "message": "Set up the model router and apply its guard in Orbit.",
        }));
    }
    Ok(json!({"ready": true}))
}

#[derive(laravel::db::FromRow)]
struct CloneRow {
    id: i64,
    project_id: i64,
    node_id: i64,
    name: String,
    status: String,
    checkout_path: String,
    source_prepare_id: Option<String>,
    root: Option<String>,
    starting_commit: Option<String>,
    first_setup_pending: bool,
    vite_port: Option<i64>,
    source_is_laravel: Option<bool>,
    project_slug: String,
    project_name: String,
    project_type: String,
    project_root: Option<String>,
    project_php_version: Option<String>,
    project_default_branch: Option<String>,
    project_repository_url: Option<String>,
    project_nested_fleet: bool,
    node_name: String,
    node_user: String,
    node_platform: String,
    node_architecture: Option<String>,
    node_wireguard_ip: Option<String>,
    node_instance_bridge: Option<String>,
    node_public_ssh_host: Option<String>,
    node_public_ssh_port: i64,
    node_settings: Option<String>,
    runtime_incus_project: String,
    runtime_container_name: String,
    runtime_bridge_address: String,
    runtime_t3_port: i64,
    runtime_inner_volume: Option<String>,
    runtime_idmap_size: Option<i64>,
    runtime_container_server: Option<String>,
    source_container_name: String,
    source_seed_commit: Option<String>,
    source_inner_volume: Option<String>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Assembles the complete native provisioning envelope from captured admission facts"
)]
pub(crate) async fn build_direct_provisioning(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
    source_id: i64,
    primary_connection_id: Option<i64>,
    branch: &str,
    route_domain: Option<&str>,
    processes: &[Value],
    mail: Option<&MailEndpoint>,
    branch_selection: Option<&super::branch::Selection>,
    server_database: Value,
    server_valkey: Value,
    setup_steps: &[Value],
) -> laravel::Result<Result<Value, Answer>> {
    let mismatch = || crate::engine::fail("engine.instance_plan_mismatch");
    let row = tx
        .query(
            "select i.id,i.project_id,i.node_id,i.name,i.status,i.checkout_path,i.source_prepare_id,
                    i.root,i.starting_commit,i.first_setup_pending,i.vite_port,i.source_is_laravel,
                    p.slug as project_slug,p.name as project_name,p.type as project_type,p.root as project_root,
                    p.php_version as project_php_version,p.default_branch as project_default_branch,
                    p.repository_url as project_repository_url,p.nested_fleet as project_nested_fleet,
                    n.name as node_name,n.user as node_user,n.platform as node_platform,
                    n.architecture as node_architecture,n.wireguard_ip as node_wireguard_ip,
                    n.instance_bridge as node_instance_bridge,n.public_ssh_host as node_public_ssh_host,
                    n.public_ssh_port as node_public_ssh_port,
                    n.settings as node_settings,
                    r.incus_project as runtime_incus_project,r.container_name as runtime_container_name,
                    r.bridge_address as runtime_bridge_address,r.t3_port as runtime_t3_port,
                    r.inner_volume as runtime_inner_volume,r.idmap_size as runtime_idmap_size,
                    r.container_server as runtime_container_server,
                    sr.container_name as source_container_name,sr.seed_commit as source_seed_commit,
                    sr.inner_volume as source_inner_volume
             from instances i
             join projects p on p.id=i.project_id
             join nodes n on n.id=i.node_id
             join instance_runtimes r on r.instance_id=i.id
             join instance_runtimes sr on sr.instance_id=?
             where i.id=?",
        )
        .bind(source_id)
        .bind(instance_id)
        .select_one_as::<CloneRow>()
        .await?
        .ok_or_else(mismatch)?;

    let already_active = row.status == "active" && !row.first_setup_pending;
    let arch = normalize_architecture(row.node_architecture.as_deref())
        .ok_or_else(|| laravel::abort_with(503, "operation.kind_unavailable"))?;
    let effective_root = row.root.as_deref().or(row.project_root.as_deref());
    let host_application = application_directory(&row.checkout_path, effective_root);
    let container_application = application_directory(WORKSPACE, effective_root);
    let entry_point = if row.project_type == "symfony-app" {
        "bin/console"
    } else {
        "artisan"
    };
    let protocols = checkout_protocols();
    let retained_source = if matches!(row.status.as_str(), "active" | "source_resolved")
        && let Some(commit) = row.starting_commit.as_deref()
    {
        json!({"commit": commit})
    } else {
        Value::Null
    };

    let container = if already_active {
        Value::Null
    } else {
        match build_container_intent(
            tx,
            &row,
            source_id,
            primary_connection_id,
            branch,
            route_domain,
            &container_application,
            &protocols,
            processes,
            mail,
            branch_selection,
        )
        .await?
        {
            Ok(intent) => intent,
            Err(answer) => return Ok(Err(answer)),
        }
    };

    Ok(Ok(json!({
        "instance_id": row.id,
        "project_id": row.project_id,
        "node_id": row.node_id,
        "node_user": row.node_user,
        "platform": row.node_platform,
        "architecture": arch,
        "environment": "development",
        "user": row.node_user,
        "checkout": row.checkout_path,
        "application": host_application,
        "project_type": row.project_type,
        "entry_point": entry_point,
        "skip_profile": row.project_type == "monorepo",
        "php_versions": ["8.5", "8.4"],
        "source": {
            "repository": row.project_repository_url,
            "checkout": row.checkout_path,
            "root": row.checkout_path,
            "user": row.node_user,
            "prepare_id": row.source_prepare_id,
            "seed_repository": Value::Null,
        },
        "resolve": {
            "default_branch": row.project_default_branch,
            "branch": branch,
            "seed_commit": Value::Null,
            "network": true,
            "protocols": protocols,
        },
        "setup": {
            "instance_id": row.id,
            "list": "setup",
            "project_id": row.project_id,
            "environment": "development",
            "execution": {
                "variant": "checkout",
                "user": row.node_user,
                "directory": row.checkout_path,
                "seed_path": "",
                "seed_commit": "",
            },
            "steps": setup_steps,
        },
        "already_active": already_active,
        "retained_source": retained_source,
        "route": Value::Null,
        "database": Value::Null,
        "server_database": server_database,
        "server_valkey": server_valkey,
        "container": container,
    })))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Assembles the complete container clone intent from captured admission facts"
)]
async fn build_container_intent(
    tx: &mut AnyTransaction<'_>,
    row: &CloneRow,
    source_id: i64,
    primary_connection_id: Option<i64>,
    branch: &str,
    route_domain: Option<&str>,
    application: &str,
    protocols: &[String],
    processes: &[Value],
    mail: Option<&MailEndpoint>,
    branch_selection: Option<&super::branch::Selection>,
) -> laravel::Result<Result<Value, Answer>> {
    let recipe = instance_recipe()?;
    let bridge_cidr = row
        .node_instance_bridge
        .as_deref()
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let gateway = gateway_address(bridge_cidr)
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?
        .to_string();
    let nested_fleet = row.runtime_incus_project == NESTED_PROJECT;
    let wireguard_ip = row
        .node_wireguard_ip
        .as_deref()
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;

    let access = match collect_accesses(tx, row, primary_connection_id, &gateway, mail).await? {
        Ok(access) => access,
        Err(answer) => return Ok(Err(answer)),
    };
    let private_names: Vec<Value> = access
        .iter()
        .filter_map(|t| {
            t.name.as_ref().map(|name| {
                json!({
                    "name": name,
                    "host": t.host,
                    "port": t.port,
                })
            })
        })
        .collect();
    let base_no_proxy = format!("localhost,127.0.0.1,::1,{gateway}");
    let no_proxy = compose_no_proxy(&base_no_proxy, nested_fleet, &private_names);
    let own_proxy = no_proxy != base_no_proxy;
    let proxy_env = json!({"NO_PROXY": no_proxy, "no_proxy": no_proxy});
    let reset_proxy = tx
        .query(
            "select 1 from instance_node_service_targets where instance_id=? and node_id<>?
             union all
             select 1 from websocket_app_targets where instance_id=? and route_id is null
             limit 1",
        )
        .bind(source_id)
        .bind(row.node_id)
        .bind(source_id)
        .scalar::<i64>()
        .await?
        .is_some();

    let server_kind = row.runtime_container_server.as_deref().unwrap_or("t3");
    let headless_chrome = headless_chrome_path(&recipe)?;
    let url = route_domain.map(|domain| format!("https://{domain}"));
    let machine_hostname = machine_hostname(row.id, &row.name, row.project_id, &row.project_slug);
    let machine_pretty = format!("{}.{}", row.name, row.project_slug);
    let serves_dev_ports = route_domain.is_some();
    let excluded_ports = if serves_dev_ports {
        excluded_dev_ports(tx, row).await?
    } else {
        Vec::new()
    };

    let mut clone_obj = Map::new();
    clone_obj.insert("source".into(), json!(row.source_container_name));
    clone_obj.insert(
        "snapshot".into(),
        json!(format!(
            "seed-{}",
            row.source_seed_commit.as_deref().unwrap_or_default()
        )),
    );
    clone_obj.insert("seed_commit".into(), json!(row.source_seed_commit));
    if let Some(source_inner) = &row.source_inner_volume {
        clone_obj.insert("inner_volume".into(), json!(source_inner));
    }
    if nested_fleet && row.project_nested_fleet && node_hosts_nested(row.node_settings.as_deref()) {
        clone_obj.insert("fleet".into(), json!(true));
    }
    let (server_program, server_version_pattern, server_drop_in) =
        container_server_spec(server_kind, &headless_chrome);
    clone_obj.insert(
        "t3".into(),
        json!({
            "port": row.runtime_t3_port,
            "listen": wireguard_ip,
            "device": T3_DEVICE,
            "title": if row.project_name.is_empty() { &row.project_slug } else { &row.project_name },
            "unit": T3_UNIT,
            "internal_port": T3_PORT,
            "ready_seconds": 30,
            "url": format!("http://{wireguard_ip}:{}", row.runtime_t3_port),
            "label": format!("{} / {}", row.project_slug, row.name),
            "t3": server_program,
            "version_pattern": server_version_pattern,
            "project_mark": "/home/agent/.config/orbit/t3-project",
            "condition": INSTANCE_FILE,
        }),
    );
    clone_obj.insert(
        "model_environment".into(),
        json!({
            "path": MODEL_ENVIRONMENT,
            "uid": AGENT_UID,
            "gid": AGENT_UID,
            "mode": "0600",
            "frame": MODEL_ENVIRONMENT_FRAME,
            "key_value": MODEL_KEY_VALUE,
        }),
    );
    if own_proxy || reset_proxy {
        clone_obj.insert("proxy_environment".into(), proxy_env.clone());
    }
    clone_obj.insert(
        "boot_files".into(),
        json!(boot_files(&recipe, &headless_chrome, &machine_pretty)?),
    );

    let mut instance_file = format!(
        "# Managed by Orbit.\nORBIT_INSTANCE_ID={}\nORBIT_INSTANCE={}\nORBIT_PROJECT={}\nORBIT_PROJECT_ID={}\nORBIT_PROJECT_NAME={}\nORBIT_NODE={}\nORBIT_URL={}\n",
        row.id,
        row.name,
        row.project_slug,
        row.project_id,
        quote_env(&row.project_name.replace(['\r', '\n'], " ")),
        row.node_name,
        url.as_deref().unwrap_or(""),
    );
    if row.source_is_laravel == Some(true) {
        instance_file.push_str(&format!("ORBIT_APPLICATION={}\n", quote_env(application)));
    }
    if serves_dev_ports {
        instance_file.push_str(&format!(
            "ORBIT_DEV_PORTS={DEV_PORT_FIRST}-{DEV_PORT_LAST}\nORBIT_DEV_PORTS_TAKEN={}\n",
            excluded_ports.join(",")
        ));
    }
    let codex_config = format!(
        "check_for_update_on_startup = false\nmodel_provider = \"orbit\"\n\n[model_providers.orbit]\nname = \"Orbit\"\nbase_url = \"http://{gateway}:{MODEL_FORWARDER_PORT}/v1\"\nenv_key = \"ORBIT_MODEL_KEY\"\nwire_api = \"responses\"\nsupports_websockets = false\n\n[projects.\"{WORKSPACE}\"]\ntrust_level = \"trusted\"\n"
    );
    let mut t3_settings = json!({"linkedEnvironmentsEnabled": true});
    if server_kind == "conn" {
        t3_settings["providerInstances"] = json!({
            "antigravity": {
                "driver": "antigravity",
                "enabled": true,
                "config": {
                    "authMethod": "gemini-api-key",
                    "apiKey": MODEL_KEY_VALUE,
                }
            }
        });
    }
    clone_obj.insert(
        "files".into(),
        json!([
            {"path": INSTANCE_FILE, "before_start": true, "uid": 0, "gid": 0, "mode": "0644", "content": instance_file},
            {"path": "/home/agent/.codex/config.toml", "before_start": true, "uid": AGENT_UID, "gid": AGENT_UID, "mode": "0600", "content": codex_config},
            {"path": "/home/agent/.claude.json", "before_start": true, "uid": AGENT_UID, "gid": AGENT_UID, "mode": "0600", "json": {"hasCompletedOnboarding": true}},
            {"path": T3_SETTINGS, "before_start": true, "uid": AGENT_UID, "gid": AGENT_UID, "mode": "0600", "json": t3_settings},
            {
                "path": T3_BOOT_DROP_IN,
                "before_start": true,
                "uid": 0,
                "gid": 0,
                "mode": "0644",
                "content": "# Managed by Orbit.\n[Unit]\nDefaultDependencies=no\nAfter=nftables.service local-fs.target systemd-journald.socket systemd-sysctl.service\nConflicts=shutdown.target\nBefore=shutdown.target\n",
            },
            {
                "path": SERVER_DROP_IN,
                "before_start": true,
                "uid": 0,
                "gid": 0,
                "mode": "0644",
                "content": server_drop_in,
            },
        ]),
    );
    clone_obj.insert("links".into(), json!([]));

    let mut config = Map::from_iter([
        ("limits.cpu".into(), json!("4")),
        ("limits.memory".into(), json!("8GiB")),
        ("limits.processes".into(), json!("4096")),
    ]);
    if nested_fleet {
        let idmap = row.runtime_idmap_size.unwrap_or(101_000_000);
        config.insert("security.nesting".into(), json!("true"));
        config.insert("security.syscalls.intercept.mknod".into(), json!("true"));
        config.insert("security.syscalls.intercept.setxattr".into(), json!("true"));
        config.insert("security.idmap.isolated".into(), json!("true"));
        config.insert("security.idmap.size".into(), json!(idmap.to_string()));
        config.insert("limits.memory".into(), json!("12GiB"));
        config.insert("limits.memory.swap".into(), json!("12GiB"));
        config.insert("boot.autostart".into(), json!("false"));
    }
    if own_proxy || reset_proxy {
        config.insert("environment.NO_PROXY".into(), json!(no_proxy));
        config.insert("environment.no_proxy".into(), json!(no_proxy));
    }

    let has_own_site = access
        .iter()
        .any(|t| t.description.as_deref() == Some(OWN_SITE_DESCRIPTION));
    let bridge_endpoints: Vec<Value> = access
        .iter()
        .filter(|t| t.description.as_deref() != Some(OWN_SITE_DESCRIPTION))
        .map(|t| json!({"host": t.host, "port": t.port, "docker": t.docker}))
        .collect();
    let mut egress: Vec<Value> = access
        .iter()
        .map(|t| {
            let mut rule = json!({
                "action": "allow",
                "destination": format!("{}/32", t.host),
                "protocol": "tcp",
                "destination_port": t.port.to_string(),
                "state": "enabled",
            });
            if let Some(desc) = &t.description {
                rule["description"] = json!(desc);
            } else if mail.is_some_and(|m| m.host == t.host && m.port == t.port) {
                rule["description"] = json!("Orbit development SMTP");
            }
            rule
        })
        .collect();
    if has_own_site {
        egress.push(json!({
            "action": "allow",
            "destination": format!("{gateway}/32"),
            "protocol": "tcp",
            "destination_port": DEV_BRIDGE_BAND,
            "state": "enabled",
            "description": OWN_DEV_DESCRIPTION,
        }));
    }
    let mut ingress = vec![json!({
        "action": "allow",
        "source": format!("{gateway}/32"),
        "protocol": "tcp",
        "destination_port": WEB_PORT.to_string(),
        "state": "enabled",
    })];
    if let Some(vite_port) = row.vite_port {
        ingress.push(json!({
            "action": "allow",
            "source": format!("{gateway}/32"),
            "protocol": "tcp",
            "destination_port": vite_port.to_string(),
            "state": "enabled",
        }));
    }
    ingress.push(json!({
        "action": "allow",
        "protocol": "tcp",
        "destination_port": T3_PORT.to_string(),
        "state": "enabled",
    }));
    if serves_dev_ports {
        ingress.push(json!({
            "action": "allow",
            "source": format!("{gateway}/32"),
            "protocol": "tcp",
            "destination_port": format!("{DEV_PORT_FIRST}-{DEV_PORT_LAST}"),
            "state": "enabled",
        }));
    }
    let mut firewall = vec![json!({
        "route": "yes",
        "interface_in": "orbit",
        "interface_out": NETWORK,
        "to_ip": row.runtime_bridge_address,
        "to_port": T3_PORT.to_string(),
        "proto": "tcp",
        "rule": "allow",
        "from_ip": "any",
        "comment": format!("orbit:instance-{}-t3", row.id),
    })];
    for target in &access {
        if let Some(rule) = &target.firewall_rule {
            firewall.push(rule.clone());
        }
    }

    let origin = format!("http://{gateway}:3128");
    let php_path_prefix = row
        .project_php_version
        .as_deref()
        .map_or_else(String::new, |v| {
            format!("{RUNTIME_FOLDER}/current/php/{v}/bin:")
        });
    let container_path =
        format!("{php_path_prefix}{RUNTIME_FOLDER}/current/bin:/usr/local/bin:/usr/bin:/bin");
    let environment = vec![
        "HOME=/home/agent".to_owned(),
        "USER=agent".to_owned(),
        "LOGNAME=agent".to_owned(),
        format!("PATH={container_path}"),
        "VP_HOME=/var/lib/orbit/vite-plus-home".to_owned(),
        "VP_NO_UPDATE_CHECK=1".to_owned(),
        format!("HTTP_PROXY={origin}"),
        format!("HTTPS_PROXY={origin}"),
        format!("NO_PROXY={no_proxy}"),
        format!("http_proxy={origin}"),
        format!("https_proxy={origin}"),
        format!("no_proxy={no_proxy}"),
        "NODE_USE_ENV_PROXY=1".to_owned(),
        "PLAYWRIGHT_BROWSERS_PATH=0".to_owned(),
        format!("AGENT_BROWSER_EXECUTABLE_PATH={headless_chrome}"),
    ];

    let is_web_serving = matches!(row.project_type.as_str(), "laravel-app" | "symfony-app");
    let web_config = if is_web_serving && row.project_php_version.is_some() {
        let root_suffix = row
            .root
            .as_deref()
            .or(row.project_root.as_deref())
            .unwrap_or("public")
            .trim_matches('/');
        let root_dir = format!("{WORKSPACE}/{root_suffix}");
        let escaped_root = root_dir.replace('\\', "\\\\").replace('"', "\\\"");
        let content = FRANKENPHP_TEMPLATE
            .replace("__ORBIT_PROXY__", &gateway)
            .replace("__ORBIT_PORT__", &WEB_PORT.to_string())
            .replace("__ORBIT_ROOT__", &escaped_root);
        Some(json!({"path": FRANKENPHP_CONFIG, "content": content}))
    } else {
        None
    };
    let units = if let Some(php_version) = row
        .project_php_version
        .as_deref()
        .filter(|_| web_config.is_some())
    {
        let dev_server_port = dev_server_port(tx, row.id, row.vite_port).await?;
        let hot_url = dev_server_port.map_or_else(String::new, |p| {
            format!("\nEnvironment=INERTIA_SSR_HOT_URL=http://127.0.0.1:{p}")
        });
        let content = format!(
            "# Managed by Orbit.\n[Unit]\nDescription=FrankenPHP\nAfter=network.target\n\n[Service]\nType=simple\nUser=www-data\nGroup=www-data\nUMask=0007\nWorkingDirectory={application}\nEnvironment=HOME=/var/www\nEnvironment=PATH={container_path}{hot_url}\nExecStart={RUNTIME_FOLDER}/current/php/{php_version}/bin/frankenphp run --config {FRANKENPHP_CONFIG} --adapter caddyfile\nRestart=always\nRestartSec=2\n\n[Install]\nWantedBy=multi-user.target\n"
        );
        vec![json!({"name": FRANKENPHP_UNIT, "content": content})]
    } else {
        vec![]
    };
    let (php_bin, php_cli_ini) = php_runtime_settings(row.project_php_version.as_deref(), &recipe);
    let mail_units: Vec<Value> = mail.map_or_else(Vec::new, mail_units_for);
    let mail_json = mail.map_or(
        Value::Null,
        |m| json!({"host": m.host, "port": m.port, "docker": m.docker}),
    );

    let admitted_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_i64, |d| d.as_micros() as i64);

    let mut intent = json!({
        "instance_id": row.id,
        "project": row.runtime_incus_project,
        "name": row.runtime_container_name,
        "machine_name": {"hostname": machine_hostname, "pretty": machine_pretty},
        "config": Value::Object(config),
        "root_disk_pool": POOL,
        "root_disk_size": "40GiB",
        "image": if nested_fleet { "orbit-instance-nested" } else { "orbit-instance" },
        "address": row.runtime_bridge_address,
        "network": NETWORK,
        "acl": row.runtime_container_name,
        "nic_acl": NIC_ACL,
        "bridge_cidr": bridge_cidr,
        "bridge_admitted_at": admitted_at,
        "bridge_endpoints": bridge_endpoints,
        "acl_rules": {
            "description": format!("Orbit Instance {}", row.id),
            "egress": egress,
            "ingress": ingress,
        },
        "firewall": firewall,
        "mirror": format!("/var/lib/orbit/instance-repositories/{}.git", row.id),
        "repository": row.project_repository_url,
        "protocols": protocols,
        "branch": branch,
        "commit": Value::Null,
        "workspace": WORKSPACE,
        "environment_file": format!("{application}/.env"),
        "workspace_ids": if nested_fleet {
            json!({"group": WORK_GID, "writer": ORBIT_UID})
        } else {
            json!({"group": APP_GID, "writer": APP_UID})
        },
        "app_account": {
            "path": "/usr/local/libexec/orbit-app-user",
            "content": APP_USER_SWAP_TEMPLATE.replace("@nested-app-guard@", NESTED_APP_GUARD),
        },
        "environment": environment,
        "mail": mail_json,
        "mail_units": mail_units,
        "units": units,
        "web_config": web_config.as_ref().cloned().unwrap_or(Value::Null),
        "web_port": web_config.as_ref().map(|_| WEB_PORT),
        "php": php_bin,
        "php_cli_ini": php_cli_ini,
        "clone": Value::Object(clone_obj),
        "processes": processes,
        "steps": [],
    });

    if let Some(fields) = intent.as_object_mut() {
        if !private_names.is_empty() {
            fields.insert("private_names".into(), Value::Array(private_names));
        }
        if own_proxy {
            fields.insert("proxy_environment".into(), proxy_env);
        }
        if nested_fleet {
            let shift = "true";
            let mut devices = json!({
                "root": {"type": "disk", "path": "/", "pool": POOL, "size": "40GiB"},
                "eth0": {
                    "type": "nic",
                    "name": "eth0",
                    "network": NETWORK,
                    "ipv4.address": row.runtime_bridge_address,
                    "security.port_isolation": "true",
                    "security.acls": format!("{NIC_ACL},{}", row.runtime_container_name),
                    "security.acls.default.egress.action": "reject",
                    "security.acls.default.ingress.action": "reject",
                    "security.ipv4_filtering": "true",
                    "security.mac_filtering": "true",
                },
                "orbit-runtime": {"type": "disk", "source": RUNTIME_FOLDER, "path": RUNTIME_FOLDER, "readonly": "true", "shift": shift},
                "orbit-agent": {"type": "disk", "source": AGENT_FOLDER, "path": AGENT_FOLDER, "readonly": "true", "shift": shift},
                "t3": {
                    "type": "proxy",
                    "listen": format!("tcp:{wireguard_ip}:{}", row.runtime_t3_port),
                    "connect": format!("tcp:{}:{T3_PORT}", row.runtime_bridge_address),
                    "nat": "true",
                },
            });
            if let Some(inner) = &row.runtime_inner_volume {
                devices["inner-pool"] = json!({
                    "type": "disk",
                    "pool": POOL,
                    "source": inner,
                    "path": "/srv/inner-pool",
                });
            }
            fields.insert("allowed_devices".into(), devices);
            fields.insert(
                "club_key".into(),
                json!({
                    "directory": "/run/orbit-club",
                    "file": "swamp-club-api-key",
                    "owner": 1000,
                    "group": 1000,
                    "tmpfiles": "/etc/tmpfiles.d/orbit-club.conf",
                    "gateway": "nested-gateway",
                    "serve_unit": "orbit-swamp-serve",
                }),
            );
        }
        if let Some(inner) = &row.runtime_inner_volume {
            let driver = pool_driver(row.node_id).await;
            let fleet_node =
                is_fleet_node(fleet_marker_present(), row.node_public_ssh_host.as_deref());
            let intent = match inner_volume_intent(inner, driver.as_deref(), fleet_node) {
                Ok(intent) => intent,
                Err(answer) => return Ok(Err(answer)),
            };
            fields.insert("inner_volume".into(), intent);
        }
        if let Some(selection) = branch_selection {
            fields.insert("branch_selection".into(), serde_json::to_value(selection)?);
        }
    }

    Ok(Ok(intent))
}

struct AccessTarget {
    host: String,
    port: i64,
    docker: bool,
    name: Option<String>,
    description: Option<String>,
    firewall_rule: Option<Value>,
}

async fn collect_accesses(
    tx: &mut AnyTransaction<'_>,
    row: &CloneRow,
    primary_connection_id: Option<i64>,
    gateway: &str,
    mail: Option<&MailEndpoint>,
) -> laravel::Result<Result<Vec<AccessTarget>, Answer>> {
    #[derive(laravel::db::FromRow)]
    struct DbConn {
        id: i64,
        driver: String,
        host: Option<String>,
        port: Option<i64>,
        server_node_id: Option<i64>,
        server_process_runtime: Option<String>,
    }
    let mut connections: Vec<DbConn> = Vec::new();
    let mut seen_ids = BTreeSet::new();
    if let Some(primary_id) = primary_connection_id
        && let Some(conn) = tx
            .query(
                "select c.id,c.driver,c.host,c.port,s.node_id as server_node_id,p.runtime as server_process_runtime
                 from database_connections c
                 left join database_servers s on s.id=c.database_server_id
                 left join processes p on p.id=s.process_id
                 where c.id=?",
            )
            .bind(primary_id)
            .select_one_as::<DbConn>()
            .await?
    {
        seen_ids.insert(conn.id);
        connections.push(conn);
    }
    let attached = tx
        .query(
            "select c.id,c.driver,c.host,c.port,s.node_id as server_node_id,p.runtime as server_process_runtime
             from database_connection_targets t
             join database_connections c on c.id=t.database_connection_id
             left join database_servers s on s.id=c.database_server_id
             left join processes p on p.id=s.process_id
             where t.instance_id=?
             order by (t.prefix = 'DB') desc, t.id",
        )
        .bind(row.id)
        .select_as::<DbConn>()
        .await?;
    for conn in attached {
        if conn.driver != "sqlite" && seen_ids.insert(conn.id) {
            connections.push(conn);
        }
    }

    let mut targets: Vec<AccessTarget> = Vec::new();
    let mut seen_endpoints: BTreeSet<String> = BTreeSet::new();
    for conn in connections {
        let (Some(host), Some(port)) = (
            conn.host
                .as_deref()
                .filter(|h| h.parse::<Ipv4Addr>().is_ok()),
            conn.port,
        ) else {
            return Ok(Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "instance.database_clone_unsupported",
                "A container reaches only a database server with an IPv4 address and a port.",
                json!([]),
            )));
        };
        let key = format!("{host}:{port}");
        if !seen_endpoints.insert(key) {
            continue;
        }
        let local = conn.server_node_id == Some(row.node_id);
        let docker = local && conn.server_process_runtime.as_deref() == Some("docker");
        let name = if targets.is_empty() {
            "database".to_owned()
        } else {
            format!("database-{}", conn.id)
        };
        targets.push(AccessTarget {
            host: host.to_owned(),
            port,
            docker,
            name: None,
            description: None,
            firewall_rule: Some(tcp_rule(
                row.id,
                &row.runtime_bridge_address,
                host,
                port,
                local,
                &name,
            )),
        });
    }

    // WebSocket target if attached directly to the clone (rare on fresh clone, possible on retry)
    if let Some((ws_host, ws_port, ws_name)) = websocket_endpoint(tx, row.id).await? {
        targets.push(AccessTarget {
            host: ws_host.clone(),
            port: ws_port,
            docker: false,
            name: Some(ws_name),
            description: Some(WEBSOCKET_EGRESS_DESCRIPTION.into()),
            firewall_rule: Some(tcp_rule(
                row.id,
                &row.runtime_bridge_address,
                &ws_host,
                ws_port,
                false,
                "websocket",
            )),
        });
    }

    if let Some(mail) = mail
        && !targets
            .iter()
            .any(|t| t.host == mail.host && t.port == mail.port && t.docker == mail.docker)
    {
        targets.push(AccessTarget {
            host: mail.host.clone(),
            port: mail.port,
            docker: mail.docker,
            name: None,
            description: None,
            firewall_rule: None,
        });
    }

    // Own-site accesses (private routes on this clone)
    #[derive(laravel::db::FromRow)]
    struct OwnRoute {
        domain: String,
    }
    let own_routes = tx
        .query(
            "select r.domain from routes r join route_targets t on t.route_id=r.id
             where t.instance_id=? and r.publication <> 'public' order by r.id",
        )
        .bind(row.id)
        .select_as::<OwnRoute>()
        .await?;
    let mut seen_domains = BTreeSet::new();
    for route in own_routes {
        if seen_domains.insert(route.domain.clone()) {
            targets.push(AccessTarget {
                host: gateway.to_owned(),
                port: 443,
                docker: false,
                name: Some(route.domain),
                description: Some(OWN_SITE_DESCRIPTION.into()),
                firewall_rule: None,
            });
        }
    }

    Ok(Ok(targets))
}

async fn websocket_endpoint(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
) -> laravel::Result<Option<(String, i64, String)>> {
    let attached = tx
        .query(
            "select id from websocket_app_targets where instance_id=? and route_id is null limit 1",
        )
        .bind(instance_id)
        .scalar::<i64>()
        .await?
        .is_some();
    if !attached {
        return Ok(None);
    }
    let host = tx
        .query(
            "select n.wireguard_ip from nodes n join node_roles r on r.node_id=n.id
             where r.role='websocket' and r.status='active' and n.status='active' order by r.id limit 1",
        )
        .scalar::<String>()
        .await?;
    Ok(host.map(|ip| (ip, 443, "reverb.orbit".into())))
}

fn tcp_rule(
    instance_id: i64,
    bridge_address: &str,
    host: &str,
    port: i64,
    local: bool,
    name: &str,
) -> Value {
    let mut rule = json!({
        "rule": "allow",
        "interface_in": NETWORK,
        "from_ip": bridge_address,
        "to_ip": host,
        "to_port": port.to_string(),
        "proto": "tcp",
        "comment": format!("orbit:instance-{instance_id}-{name}"),
    });
    if !local {
        rule["route"] = json!("yes");
        rule["interface_out"] = json!("orbit");
    }
    rule
}

fn compose_no_proxy(base: &str, nested_fleet: bool, private_names: &[Value]) -> String {
    let mut parts: Vec<&str> = vec![base];
    if nested_fleet {
        parts.extend(["10.45.0.1", "10.45.0.0/24", "10.253.1.0/24"]);
    }
    let mut seen = BTreeSet::new();
    for entry in private_names {
        if let Some(name) = entry["name"].as_str()
            && seen.insert(name)
        {
            parts.push(name);
        }
    }
    parts.join(",")
}

async fn dev_server_port(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
    vite_port: Option<i64>,
) -> laravel::Result<Option<i64>> {
    let preset = tx
        .query(
            "select json_extract(runtime_config,'$.preset') from processes
             where owner_type in ('instance','App\\Models\\Instance') and owner_id=?
               and status <> 'removing'
               and json_extract(runtime_config,'$.preset') in ('vite','vp-dev')
             order by id limit 1",
        )
        .bind(instance_id)
        .scalar::<String>()
        .await?;
    Ok(match preset.as_deref() {
        Some("vite") => Some(5173),
        Some("vp-dev") => vite_port,
        _ => None,
    })
}

fn php_runtime_settings(version: Option<&str>, recipe: &Value) -> (Value, Value) {
    let Some(version) = version else {
        return (Value::Null, Value::Null);
    };
    let entry = &recipe["php"]["versions"][version];
    if entry["url"].as_str().is_none() {
        return (Value::Null, Value::Null);
    }
    let bin = json!(format!("{RUNTIME_FOLDER}/current/php/{version}/bin/php"));
    let cli_ini = recipe["php"]["cli_extensions"]
        .as_array()
        .filter(|ext| !ext.is_empty())
        .map(|ext| {
            let mut text = String::new();
            for name in ext.iter().filter_map(Value::as_str) {
                text.push_str(&format!(
                    "extension={RUNTIME_FOLDER}/current/php/{version}/modules/{name}.so\n"
                ));
            }
            json!(text)
        })
        .unwrap_or(Value::Null);
    (bin, cli_ini)
}

fn headless_chrome_path(recipe: &Value) -> laravel::Result<String> {
    let bin = recipe["agent"]["chrome-headless-shell"]["bin"]["chrome-headless-shell"]
        .as_str()
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    Ok(format!(
        "{AGENT_FOLDER}/current/agent/chrome-headless-shell/{bin}"
    ))
}

fn container_server_spec(server: &str, headless_chrome: &str) -> (String, &'static str, String) {
    if server == "conn" {
        let program = format!("{AGENT_FOLDER}/current/agent/bin/conn-server");
        let drop_in = format!(
            "# Managed by Orbit.\n[Service]\nExecStart=\nExecStart={program} serve --host=0.0.0.0 --port={T3_PORT} --no-browser\nEnvironment=CONN_SERVER_BROWSER_PATH={headless_chrome}\nEnvironment=T3CODE_SERVER_BROWSER_SANDBOX=0\nEnvironment=AGY_CLI_DISABLE_AUTO_UPDATE=true\n"
        );
        (
            program,
            r"^conn-server \S+ \(T3 server (\d+\.\d+\.\d+) contract\b",
            drop_in,
        )
    } else {
        let program = format!("{AGENT_FOLDER}/current/agent/bin/t3");
        let drop_in = format!(
            "# Managed by Orbit.\n[Service]\nExecStart=\nExecStart={program} serve --host=0.0.0.0 --port={T3_PORT} --no-browser\n"
        );
        (program, r"^t3 v?(\d+\.\d+\.\d+)\b", drop_in)
    }
}

fn boot_files(
    recipe: &Value,
    headless_chrome: &str,
    machine_pretty: &str,
) -> laravel::Result<Vec<Value>> {
    let browser =
        format!("PLAYWRIGHT_BROWSERS_PATH=0 AGENT_BROWSER_EXECUTABLE_PATH={headless_chrome}");
    let trust = trust_module_entry(recipe)?;
    let runtime = format!("{RUNTIME_FOLDER}/current");
    let fonts = format!(
        "<?xml version=\"1.0\"?>\n<!DOCTYPE fontconfig SYSTEM \"urn:fontconfig:fonts.dtd\">\n<!-- Managed by Orbit. -->\n<fontconfig>\n  <dir>{runtime}/fonts</dir>\n  <cachedir prefix=\"xdg\">fontconfig</cachedir>\n  <alias><family>sans-serif</family><prefer><family>DejaVu Sans</family><family>Noto Color Emoji</family></prefer></alias>\n  <alias><family>serif</family><prefer><family>DejaVu Serif</family><family>Noto Color Emoji</family></prefer></alias>\n  <alias><family>monospace</family><prefer><family>DejaVu Sans Mono</family><family>Noto Color Emoji</family></prefer></alias>\n  <alias><family>emoji</family><prefer><family>Noto Color Emoji</family></prefer></alias>\n  <alias binding=\"same\"><family>Arial</family><accept><family>Liberation Sans</family></accept></alias>\n  <alias binding=\"same\"><family>Helvetica</family><accept><family>Liberation Sans</family></accept></alias>\n  <alias binding=\"same\"><family>Times New Roman</family><accept><family>Liberation Serif</family></accept></alias>\n  <alias binding=\"same\"><family>Courier New</family><accept><family>Liberation Mono</family></accept></alias>\n</fontconfig>\n"
    );
    Ok(vec![
        json!({"path": "/etc/ld.so.conf.d/zz-orbit-browser.conf", "content": format!("# Managed by Orbit.\n{runtime}/lib\n"), "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"path": "/etc/fonts/fonts.conf", "content": fonts, "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"path": "/etc/gitconfig", "content": format!("# Managed by Orbit.\n[safe]\n\tdirectory = {WORKSPACE}\n"), "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"path": "/etc/sudoers.d/orbit-agent", "content": "agent ALL=(ALL:ALL) NOPASSWD: ALL\n", "uid": 0, "gid": 0, "mode": "0440"}),
        json!({"path": "/usr/local/libexec/orbit-app-user", "content": APP_USER_SWAP_TEMPLATE.replace("@nested-app-guard@", NESTED_APP_GUARD), "uid": 0, "gid": 0, "mode": "0755"}),
        json!({"path": "/etc/systemd/system/orbit-github-token.service", "content": "# Managed by Orbit.\n[Unit]\nDescription=Orbit public GitHub read token for Composer\nAfter=network-online.target\nConditionPathExists=/usr/local/libexec/orbit-github-token\n\n[Service]\nType=oneshot\nUser=agent\nGroup=agent\nExecStart=/usr/bin/python3 -I /usr/local/libexec/orbit-github-token\n", "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"path": "/etc/systemd/system/orbit-github-token.timer", "content": "# Managed by Orbit.\n[Unit]\nDescription=Refresh Orbit's public GitHub read token\n\n[Timer]\nOnBootSec=5s\nOnUnitActiveSec=40min\n", "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"path": "/etc/systemd/system/timers.target.d/90-orbit-github-token.conf", "content": "# Managed by Orbit.\n[Unit]\nWants=orbit-github-token.timer\n", "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"path": "/etc/ld.so.cache", "content": "", "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"source": "/etc/orbit/agent/ca.pem", "path": "/usr/local/share/ca-certificates/orbit-managed-root-ca.crt", "hash_directory": "/etc/ssl/certs", "uid": 0, "gid": 0, "mode": "0644"}),
        trust,
        json!({"path": BROWSER_UNIT_FILE, "content": format!("# Managed by Orbit.\n[Manager]\nDefaultEnvironment={browser}\n"), "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"path": BROWSER_SHELL_FILE, "content": format!("# Managed by Orbit.\nexport {browser}\n"), "uid": 0, "gid": 0, "mode": "0644"}),
        json!({"path": "/etc/machine-info", "content": format!("PRETTY_HOSTNAME={machine_pretty}\n"), "uid": 0, "gid": 0, "mode": "0644"}),
    ])
}

fn trust_module_entry(recipe: &Value) -> laravel::Result<Value> {
    let runtime = recipe["runtime"]
        .as_object()
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    for entry in runtime.values() {
        if let Some(library) = entry["trust_module"]["library"].as_str()
            && let Some(version) = entry["version"].as_str()
        {
            return Ok(json!({
                "home": "/home/agent",
                "directories": ["/home/agent/.pki", "/home/agent/.pki/nssdb"],
                "path": "/home/agent/.pki/nssdb/pkcs11.txt",
                "entry": format!("library={RUNTIME_FOLDER}/current/pkcs11/p11-kit-trust.so\nname=Orbit system trust\n\n"),
                "uid": AGENT_UID,
                "gid": AGENT_UID,
                "mode": "0600",
                "directory_mode": "0700",
                "library": library,
                "version": version,
            }));
        }
    }
    Err(crate::engine::fail("engine.instance_plan_mismatch"))
}

pub(crate) fn mail_intent(
    name: &str,
    project: &str,
    bridge: &str,
    endpoint: &MailEndpoint,
    root: Option<&str>,
    version: Option<&str>,
    units: Vec<String>,
) -> laravel::Result<Value> {
    let (php, _) = php_runtime_settings(version, &instance_recipe()?);
    let admitted_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_micros() as u64);
    Ok(json!({"container":{
        "name":name,"project":project,"acl":name,"network":NETWORK,"bridge_cidr":bridge,
        "bridge_admitted_at":admitted_at,"mail":{"host":endpoint.host,"port":endpoint.port,"docker":endpoint.docker},
        "mail_units":mail_units_for(endpoint),"nested_fleet":project == NESTED_PROJECT,
        "app_account":{"path":"/usr/local/libexec/orbit-app-user",
            "content":APP_USER_SWAP_TEMPLATE.replace("@nested-app-guard@", NESTED_APP_GUARD)},
    }, "mail_refresh":{"application":application_directory(WORKSPACE,root),"php":php,"units":units}}))
}

fn mail_units_for(endpoint: &MailEndpoint) -> Vec<Value> {
    let mut files = Vec::with_capacity(4);
    for port in [1025_i64, 2525] {
        let name = format!("orbit-mail-{port}");
        files.push(json!({
            "name": format!("{name}.socket"),
            "content": format!("# Managed by Orbit: development mail.\n[Unit]\nDescription=Orbit development SMTP {port}\n[Socket]\nListenStream=127.0.0.1:{port}\n[Install]\nWantedBy=sockets.target\n"),
        }));
        files.push(json!({
            "name": format!("{name}.service"),
            "content": format!("# Managed by Orbit: development mail.\n[Unit]\nDescription=Orbit development SMTP proxy {port}\nAfter=network.target\n[Service]\nExecStart=/usr/lib/systemd/systemd-socket-proxyd {}:{}\nRestart=on-failure\nNoNewPrivileges=yes\n", endpoint.host, endpoint.port),
        }));
    }
    files
}

async fn excluded_dev_ports(
    tx: &mut AnyTransaction<'_>,
    row: &CloneRow,
) -> laravel::Result<Vec<String>> {
    let vpn_port = tx
        .query("select value from settings where scope_type='gateway' and scope_id=0 and key='vpn.port' and is_secret=0")
        .scalar::<String>()
        .await?
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "51820".into());
    let has_ws = tx
        .query("select 1 from node_roles where node_id=? and role='websocket' limit 1")
        .bind(row.node_id)
        .scalar::<i64>()
        .await?
        .is_some();
    let mut ports = vec![
        row.node_public_ssh_port.to_string(),
        "3128".into(),
        "3800-3999".into(),
        format!("{}-{}", MODEL_FORWARDER_PORT - 1, MODEL_FORWARDER_PORT),
        vpn_port,
    ];
    if has_ws {
        ports.push("8081".into());
    }
    let db_ports = tx
        .query("select port from database_servers where node_id=?")
        .bind(row.node_id)
        .select_as::<(i64,)>()
        .await?;
    for (port,) in db_ports {
        ports.push(port.to_string());
    }
    let configs = tx
        .query(
            "select runtime_config from processes
             where (owner_type in ('node','App\\Models\\Node') and owner_id=?)
                or (owner_type in ('instance','App\\Models\\Instance') and owner_id in (select id from instances where node_id=?))",
        )
        .bind(row.node_id)
        .bind(row.node_id)
        .select_as::<(Option<String>,)>()
        .await?;
    for (config,) in configs {
        let Some(config) = config else { continue };
        let parsed: Value = serde_json::from_str(&config).unwrap_or(Value::Null);
        if let Some(specs) = parsed["ports"].as_array() {
            for spec in specs.iter().filter_map(Value::as_str) {
                let base = spec.split('/').next().unwrap_or_default();
                let parts: Vec<&str> = base.split(':').collect();
                if parts.len() >= 2 {
                    ports.push(parts[parts.len() - 2].to_owned());
                }
            }
        }
    }
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    for spec in ports {
        let (first, last) = match spec.split_once('-') {
            Some((a, b)) => match (a.parse::<i64>(), b.parse::<i64>()) {
                (Ok(a), Ok(b)) => (a, b),
                _ => continue,
            },
            None => match spec.parse::<i64>() {
                Ok(a) => (a, a),
                Err(_) => continue,
            },
        };
        let first = first.max(DEV_PORT_FIRST);
        let last = last.min(DEV_PORT_LAST);
        if first <= last {
            ranges.push((first, last));
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (first, last) in ranges {
        if let Some(prev) = merged.last_mut()
            && first <= prev.1 + 1
        {
            prev.1 = prev.1.max(last);
        } else {
            merged.push((first, last));
        }
    }
    Ok(merged
        .into_iter()
        .map(|(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect())
}

fn node_hosts_nested(settings: Option<&str>) -> bool {
    settings
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .is_some_and(|v| v["nested_fleet"] == true)
}

fn application_directory(checkout: &str, root: Option<&str>) -> String {
    let checkout = checkout.trim_end_matches('/');
    let root = root.unwrap_or_default();
    let root = if root == "public" {
        ""
    } else {
        root.strip_suffix("/public").unwrap_or(root)
    };
    if root.is_empty() || root == "." {
        checkout.to_owned()
    } else {
        format!("{checkout}/{root}")
    }
}

fn normalize_architecture(raw: Option<&str>) -> Option<&'static str> {
    match raw? {
        "x86_64" | "amd64" => Some("x86_64"),
        "aarch64" | "arm64" => Some("aarch64"),
        _ => None,
    }
}

fn machine_hostname(instance_id: i64, instance: &str, project_id: i64, slug: &str) -> String {
    let label: String = slug
        .replace('_', "-")
        .to_ascii_lowercase()
        .trim_matches('-')
        .to_owned();
    let label = if label.is_empty() {
        format!("project-{project_id}")
    } else {
        label
    };
    let presented = format!("{instance}.{label}");
    if label == slug && presented.len() < 64 {
        return presented;
    }
    let project = label[..label.len().min(31)].trim_end_matches('-');
    let instance_part = 64 - 1 - project.len();
    let id = instance_id.to_string();
    let max_prefix = instance_part.saturating_sub(1 + id.len());
    let prefix = &instance[..instance.len().min(max_prefix)];
    let pad_width = instance_part.saturating_sub(prefix.len() + 1);
    format!("{prefix}-{id:0>pad_width$}.{project}")
}

fn quote_env(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    )
}

#[cfg(test)]
mod inner_volume_tests {
    use super::*;

    #[test]
    fn clone_inner_volume_uses_the_target_pool_driver() {
        let zfs = inner_volume_intent("inner-42", Some("zfs"), true).unwrap();
        assert_eq!(zfs["size"], "30GiB");
        assert_eq!(
            zfs["config"],
            json!({
                "zfs.block_mode": "true", "block.filesystem": "btrfs",
                "block.mount_options": "user_subvol_rm_allowed,discard", "security.shifted": "true",
            })
        );

        let btrfs = inner_volume_intent("inner-42", Some("btrfs"), false).unwrap();
        assert_eq!(btrfs["size"], "0GiB");
        assert_eq!(btrfs["config"], json!({"security.shifted": "true"}));
        assert_eq!(btrfs["inner_pool"]["source"], "/srv/inner-pool/pool");
        assert_eq!(
            inner_volume_intent("inner-42", Some("dir"), false)
                .unwrap_err()
                .2,
            Some("instance.pool_driver_unsupported")
        );
        assert_eq!(
            inner_volume_intent("inner-42", None, false).unwrap_err().2,
            Some("instance.host_unavailable")
        );
    }

    #[test]
    fn btrfs_copy_shifts_on_disk_only_on_the_nested_app_dev_node() {
        for (marker, address, shifted) in [
            (true, Some("10.232.2.12"), "false"),
            (false, Some("10.232.2.12"), "true"),
            (true, Some("10.232.2.13"), "true"),
            (true, None, "true"),
        ] {
            let fleet_node = is_fleet_node(marker, address);
            let volume = inner_volume_intent("inner-42", Some("btrfs"), fleet_node).unwrap();
            assert_eq!(volume["config"]["security.shifted"], shifted);
        }
    }
}
