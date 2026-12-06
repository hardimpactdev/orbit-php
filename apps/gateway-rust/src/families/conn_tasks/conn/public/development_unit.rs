//! Capture development systemd units for Conn clone creation and launch.
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use super::readiness::instance_recipe;

const WORKSPACE: &str = "/srv/workspace";
const RUNTIME: &str = "/opt/orbit-runtime/current";

#[derive(laravel::db::FromRow)]
struct Unit {
    name: String,
    spec: String,
    checkout_path: String,
    root: Option<String>,
    php_version: Option<String>,
    vite_port: Option<i64>,
    ssr_port: Option<i64>,
    desired: String,
    domain: Option<String>,
    routes: String,
    first_setup_pending: bool,
    preparing: bool,
}

pub(crate) async fn render(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    process: i64,
    definition: &str,
) -> laravel::Result<Option<Value>> {
    render_with_status(tx, instance, process, definition, false).await
}

async fn render_with_status(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    process: i64,
    definition: &str,
    allow_reserved: bool,
) -> laravel::Result<Option<Value>> {
    let Some(row) = tx.query("select d.name, d.spec, i.checkout_path, coalesce(i.root, project.root) as root,
            project.php_version, i.vite_port, i.ssr_port,
            case when exists(select 1 from processes source
                where source.owner_type = 'instance' and source.owner_id = runtime.clone_source_instance_id
                    and source.source_definition_id = d.id and source.status <> 'removing'
                    and source.desired_state = 'stopped') then 'stopped' else 'running' end as desired,
            case when exists(select 1 from node_roles r where r.node_id = i.node_id and r.role = 'app-dev')
                and not exists(select 1 from node_roles r where r.node_id = i.node_id and r.role = 'app-prod')
            then (select routes.domain from routes join route_targets target on target.route_id = routes.id
                where target.instance_id = i.id order by
                    case when routes.status in ('active','activating') and routes.web_root is null then 0
                        when routes.status in ('active','activating') then 1 else 2 end,
                    routes.id limit 1) end as domain,
            (select json_group_array(json_object('domain', listed.domain, 'status', listed.status,
                'root', listed.web_root, 'replaces', listed.replaces_route_id)) from (
                    select routes.* from routes join route_targets target on target.route_id = routes.id
                    where target.instance_id = i.id order by routes.id
                ) listed) as routes, i.first_setup_pending,
            n.platform = 'linux' and (n.status = 'active' or (n.status = 'provisioning' and i.task_workspace_owner_id is not null))
                and not exists(select 1 from node_roles r where r.node_id = i.node_id and r.role = 'app-prod') as preparing
            from instances i join projects project on project.id = i.project_id join nodes n on n.id = i.node_id
            join instance_runtimes runtime on runtime.instance_id = i.id
            join process_definitions d on d.id = ? and d.project_id = i.project_id
            join processes p on p.id = ? and p.owner_type = 'instance' and p.owner_id = i.id and p.source_definition_id = d.id
            where i.id = ? and (i.status = 'source_resolved' or (? and i.status = 'reserved'))")
        .bind(definition).bind(process).bind(instance).bind(allow_reserved).select_one_as::<Unit>().await?
    else {
        return Ok(None);
    };
    let spec: Value = serde_json::from_str(&row.spec)?;
    if !row.preparing || spec["runtime"] != "systemd" {
        return Ok(None);
    }
    let recipe = instance_recipe()?;
    Ok(render_unit(process, &row, &spec, &recipe))
}

#[derive(laravel::db::FromRow)]
struct RetryDefinition {
    id: String,
    name: String,
    spec: String,
    desired: String,
}

#[derive(laravel::db::FromRow)]
struct RetryPlacement {
    project: i64,
    root: Option<String>,
    captured: bool,
    runs_t3: bool,
}

/// Capture the development Process records while admitting a container clone.
pub(crate) async fn capture_for_development(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
) -> laravel::Result<Vec<Value>> {
    let mismatch = || crate::engine::fail("engine.instance_plan_mismatch");
    let placement = tx
        .query(
            "select i.project_id as project, coalesce(i.root,p.root) as root,
            i.runtime_definitions_captured_at is not null as captured,
            r.t3_port is not null as runs_t3 from instances i
            join instance_runtimes r on r.instance_id=i.id
            join projects p on p.id=i.project_id
            where i.id=? and i.status in ('source_resolved','reserved')
              and r.clone_source_instance_id is not null",
        )
        .bind(instance)
        .select_one_as::<RetryPlacement>()
        .await?
        .ok_or_else(mismatch)?;
    let directory = application_directory(placement.root.as_deref());
    let definitions = tx
        .query(
            "select d.id, d.name, d.spec, case when exists (
                select 1 from processes source
                where source.owner_type='instance' and source.owner_id=r.clone_source_instance_id
                and source.source_definition_id=d.id and source.status <> 'removing'
                and source.desired_state='stopped'
            ) then 'stopped' else 'running' end as desired
            from process_definitions d join instance_runtimes r on r.instance_id=?
            where d.project_id=? and exists (
                select 1 from json_each(d.environments) where value='development'
            ) and (? or json_extract(d.spec,'$.preset') is not 'vite') order by d.name,d.id",
        )
        .bind(instance)
        .bind(placement.project)
        .bind(placement.runs_t3)
        .select_as::<RetryDefinition>()
        .await?;
    if placement.captured {
        let ids = definitions
            .iter()
            .map(|definition| &definition.id)
            .collect::<Vec<_>>();
        tx.query("delete from processes where owner_type='instance' and owner_id=?
            and (source_definition_id is null or source_definition_id not in (select value from json_each(?)))")
            .bind(instance).bind(serde_json::to_string(&ids)?).statement().await?;
    }

    let at = crate::engine::now();
    for definition in definitions {
        let spec: Value = serde_json::from_str(&definition.spec)?;
        let config = retry_config(&spec, &directory)?;
        let cwd = spec["working_directory"].as_str().unwrap_or(&directory);
        let restart = spec["restart_policy"].as_str().unwrap_or("never");
        let keep_alive = spec["keep_alive"] == true;
        let restart_on_deploy = spec
            .get("restart_on_deploy")
            .is_none_or(|value| *value == true);
        let existing = tx
            .query(
                "select id from processes where owner_type='instance' and owner_id=?
            and source_definition_id=? order by id limit 1",
            )
            .bind(instance)
            .bind(&definition.id)
            .scalar::<i64>()
            .await?;
        if let Some(id) = existing.filter(|_| placement.captured) {
            tx.query("update processes set name=?,runtime='systemd',working_directory=?,runtime_config=?,
                restart_policy=?,keep_alive=?,restart_on_deploy=?,desired_state=?,status='provisioning',
                failed_step=null,error_code=null,updated_at=? where id=?")
                .bind(&definition.name).bind(cwd).bind(config.to_string()).bind(restart)
                .bind(keep_alive).bind(restart_on_deploy).bind(&definition.desired).bind(&at).bind(id)
                .statement().await?;
        } else {
            tx.query("delete from processes where owner_type='instance' and owner_id=? and name=? and status='removing'")
                .bind(instance).bind(&definition.name).statement().await?;
            tx.query("insert into processes (owner_type,owner_id,source_definition_id,name,runtime,working_directory,
                runtime_config,restart_policy,keep_alive,restart_on_deploy,desired_state,status,created_at,updated_at)
                values ('instance',?,?,?,'systemd',?,?,?,?,?,?,'provisioning',?,?)")
                .bind(instance).bind(&definition.id).bind(&definition.name).bind(cwd).bind(config.to_string())
                .bind(restart).bind(keep_alive).bind(restart_on_deploy).bind(&definition.desired).bind(&at).bind(&at)
                .statement().await?;
        }
    }

    tx.query(
        "update instances set vite_port=coalesce(vite_port,case when exists (
        select 1 from processes where owner_type='instance' and owner_id=?
        and json_extract(runtime_config,'$.preset')='vp-dev'
    ) then 5173 end), runtime_definitions_captured_at=coalesce(runtime_definitions_captured_at,?)
    where id=?",
    )
    .bind(instance)
    .bind(&at)
    .bind(instance)
    .statement()
    .await?;
    let records = tx
        .query(
            "select id, source_definition_id from processes
        where owner_type='instance' and owner_id=? and status <> 'removing' order by id",
        )
        .bind(instance)
        .select_as::<RetryRecord>()
        .await?;
    let mut units = Vec::with_capacity(records.len());
    for record in records {
        let definition = record
            .source_definition_id
            .as_deref()
            .ok_or_else(mismatch)?;
        units.push(
            render_with_status(tx, instance, record.id, definition, true)
                .await?
                .ok_or_else(mismatch)?,
        );
    }
    Ok(units)
}

#[derive(laravel::db::FromRow)]
struct RetryRecord {
    id: i64,
    source_definition_id: Option<String>,
}

fn retry_config(spec: &Value, application: &str) -> laravel::Result<Value> {
    let invalid = || crate::engine::fail("process.container_command_unsupported");
    if spec["runtime"] != "systemd" {
        return Err(crate::engine::fail("process.target_unsupported"));
    }
    let command = match spec["preset"].as_str() {
        Some("vite")
            if spec["command"]
                == json!(["vite", "--host=0.0.0.0", "--port=5173", "--strictPort"]) =>
        {
            json!([
                format!("{application}/node_modules/.bin/vite"),
                "--host=0.0.0.0",
                "--port=5173",
                "--strictPort"
            ])
        }
        Some("vp-dev")
            if spec["command"]
                == json!([
                    "vp",
                    "dev",
                    "--host=0.0.0.0",
                    "--port=${ORBIT_DEV_SERVER_PORT}",
                    "--strictPort",
                    "--base=/__orbit/vite/"
                ]) =>
        {
            json!([
                "/usr/local/bin/vp",
                "dev",
                "--host=127.0.0.1",
                "--port=${ORBIT_DEV_SERVER_PORT}",
                "--strictPort",
                "--base=/__orbit/vite/"
            ])
        }
        None if spec.get("preset").is_none() => spec["command"].clone(),
        _ => return Err(invalid()),
    };
    let mut config = json!({"command": command, "environment_file": format!("{application}/.env")});
    if spec["environment"]
        .as_object()
        .is_some_and(|environment| !environment.is_empty())
    {
        config["environment"] = spec["environment"].clone();
    }
    for field in [
        "environment_file",
        "required_mount_paths",
        "preset",
        "preset_version",
    ] {
        if let Some(value) = spec.get(field) {
            config[field] = value.clone();
        }
    }
    Ok(config)
}

fn application_directory(root: Option<&str>) -> String {
    let root = root.unwrap_or_default();
    let root = if root == "public" {
        ""
    } else {
        root.strip_suffix("/public").unwrap_or(root)
    };
    if root.is_empty() || root == "." {
        WORKSPACE.to_owned()
    } else {
        format!("{WORKSPACE}/{root}")
    }
}

fn render_unit(id: i64, row: &Unit, spec: &Value, recipe: &Value) -> Option<Value> {
    let application = application_directory(row.root.as_deref());
    let place = |text: &str| text.replace(row.checkout_path.trim_end_matches('/'), WORKSPACE);
    let cwd = place(spec["working_directory"].as_str().unwrap_or(&application));
    let default_env_file = format!("{application}/.env");
    let environment_file = spec.get("environment_file").unwrap_or(&Value::Null);
    let env_file = if spec.get("environment_file").is_none() {
        Some(default_env_file)
    } else {
        environment_file.as_str().map(place)
    };
    let mut command = spec["command"]
        .as_array()?
        .iter()
        .map(|arg| arg.as_str().map(place))
        .collect::<Option<Vec<_>>>()?;
    let preset = spec.get("preset").map(Value::as_str);
    let registered_preset = match preset {
        Some(Some("vite"))
            if command == ["vite", "--host=0.0.0.0", "--port=5173", "--strictPort"] =>
        {
            command[0] = format!("{application}/node_modules/.bin/vite");
            Some("vite")
        }
        Some(Some("vp-dev"))
            if command
                == [
                    "vp",
                    "dev",
                    "--host=0.0.0.0",
                    "--port=${ORBIT_DEV_SERVER_PORT}",
                    "--strictPort",
                    "--base=/__orbit/vite/",
                ] =>
        {
            command[0] = format!("{RUNTIME}/bin/vp");
            command[3] = format!("--port={}", row.vite_port?);
            Some("vp-dev")
        }
        Some(_) => return None,
        None => None,
    };
    if registered_preset.is_some()
        && (spec
            .get("preset_version")
            .is_some_and(|version| version.as_i64() != Some(1))
            || spec.get("required_mount_paths").is_some())
    {
        return None;
    }
    qualify_command(&mut command, row.php_version.as_deref(), recipe)?;
    if !command.first()?.starts_with('/') {
        return None;
    }
    let php_path = row
        .php_version
        .as_ref()
        .map_or_else(String::new, |version| {
            format!("{RUNTIME}/php/{version}/bin:")
        });
    let restart = match spec["restart_policy"].as_str().unwrap_or("never") {
        "never" => "no",
        "on-failure" => "on-failure",
        "always" | "unless-stopped" => "always",
        _ => return None,
    };
    let managed = managed_environment(id, &spec["environment"], row.ssr_port.is_some(), place)?;
    let mut lines = vec![
        "[Unit]".into(),
        format!("Description=Orbit process {}", row.name),
        format!("X-Orbit-Process-ID={id}"),
        "After=network.target".into(),
    ];
    if let Some(paths) = spec["required_mount_paths"]
        .as_array()
        .filter(|paths| !paths.is_empty())
    {
        let paths = paths
            .iter()
            .map(|path| path.as_str().map(|path| escape(&place(path))))
            .collect::<Option<Vec<_>>>()?;
        lines.push(format!("RequiresMountsFor={}", paths.join(" ")));
    }
    lines.extend([
        "".into(),
        "[Service]".into(),
        "Type=simple".into(),
        "User=www-data".into(),
        "Group=www-data".into(),
        "UMask=0007".into(),
        format!("WorkingDirectory={}", escape(&cwd)),
        "Environment=HOME=/var/www".into(),
        format!("Environment=PATH={php_path}{RUNTIME}/bin:/usr/local/bin:/usr/bin:/bin"),
        "Environment=NODE_USE_SYSTEM_CA=1".into(),
    ]);
    if let Some(file) = env_file.filter(|file| registered_preset.is_none() && !file.is_empty()) {
        lines.push(format!("EnvironmentFile=-{}", escape(&file)));
    }
    if let Some(file) = &managed {
        lines.push(format!("EnvironmentFile={file}"));
    }

    let mut values = Vec::new();
    if let Some(domain) = row.domain.as_deref().filter(|domain| !domain.is_empty()) {
        if registered_preset == Some("vp-dev")
            && spec["environment"].get("DEV_SERVER_ORIGIN").is_none()
        {
            values.push(format!("DEV_SERVER_ORIGIN=https://{domain}/__orbit/vite"));
        }
        if registered_preset == Some("vite") && spec["environment"].get("VITE_APP_URL").is_none() {
            values.push(format!("VITE_APP_URL=https://{domain}"));
        }
        values.extend([
            format!("ORBIT_DEV_SERVER_ORIGIN=https://{domain}/__orbit/vite"),
            format!("ORBIT_DEV_SERVER_HOST={domain}"),
            "ORBIT_DEV_SERVER_PATH=/__orbit/vite".into(),
        ]);
        if registered_preset.is_some() {
            let routes: Vec<Value> = serde_json::from_str(&row.routes).ok()?;
            let mut active = routes
                .iter()
                .filter(|route| matches!(route["status"].as_str(), Some("active" | "activating")))
                .collect::<Vec<_>>();
            if active.is_empty()
                && row.first_setup_pending
                && let Some(reserved) = routes.iter().find(|route| route["domain"] == domain)
                && reserved["status"] == "pending"
                && reserved["root"].is_null()
                && reserved["replaces"].is_null()
            {
                active.push(reserved);
            }
            if let Some(primary) = active
                .iter()
                .find(|route| route["domain"] == domain)
                .or(active.first())
            {
                let mut hosts = vec![primary["domain"].as_str()?];
                for route in active {
                    let host = route["domain"].as_str()?;
                    if !hosts.contains(&host) {
                        hosts.push(host);
                    }
                }
                values.push(format!(
                    "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS={}",
                    hosts.join(",")
                ));
            }
        }
        if let Some(port) = row.vite_port.filter(|_| registered_preset != Some("vite")) {
            values.push(format!("ORBIT_DEV_SERVER_PORT={port}"));
        }
    }
    if let Some(port) = row.ssr_port {
        values.extend([
            format!("ORBIT_SSR_PORT={port}"),
            format!("INERTIA_SSR_URL=http://127.0.0.1:{port}"),
        ]);
    }
    lines.extend(values.iter().map(|assignment| {
        let (key, value) = assignment
            .split_once('=')
            .expect("a rendered assignment contains '='");
        format!("Environment={key}={}", escape(value))
    }));
    if registered_preset == Some("vp-dev") && row.domain.as_deref().is_none_or(str::is_empty) {
        let assignment = format!("ORBIT_DEV_SERVER_PORT={}", row.vite_port?);
        lines.push(format!("Environment={assignment}"));
        values.push(assignment);
    }
    if registered_preset.is_some() {
        lines.push("UnsetEnvironment=VITE_DEV_SERVER_CERT VITE_DEV_SERVER_KEY".into());
    }
    if !values.is_empty() {
        values.insert(0, "/usr/bin/env".into());
    }
    values.append(&mut command);
    let arguments = values
        .iter()
        .map(|arg| {
            format!(
                "\"{}\"",
                arg.replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('$', "$$")
                    .replace('%', "%%")
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    lines.extend([
        format!("ExecStart={arguments}"),
        format!("Restart={restart}"),
        "RestartSec=2".into(),
        "".into(),
        "[Install]".into(),
        "WantedBy=multi-user.target".into(),
        "".into(),
    ]);
    Some(
        json!({"id": id, "name": format!("orbit-process-{id}-{}.service", row.name),
        "content": lines.join("\n"), "environment": managed, "desired": row.desired}),
    )
}

fn qualify_command(command: &mut [String], version: Option<&str>, recipe: &Value) -> Option<()> {
    let mut index = 0;
    if command.first()? == "/usr/bin/env" {
        index = 1;
        let mut options = true;
        while let Some(arg) = command.get(index) {
            match arg.as_str() {
                "--" if options => options = false,
                "-u" if options && index + 1 < command.len() => index += 1,
                "-i" if options => (),
                arg if options && arg.starts_with("--unset=") => (),
                arg if arg.split_once('=').is_some_and(|(key, _)| env_name(key)) => (),
                arg if options && arg.starts_with('-') => return Some(()),
                _ => break,
            }
            index += 1;
        }
    }
    if let Some(executable) = command.get_mut(index).filter(|exe| !exe.contains('/')) {
        let php = executable.strip_prefix("php").and_then(|suffix| {
            if suffix.is_empty() {
                Some(version)
            } else if suffix.split_once('.').is_some_and(|(a, b)| {
                !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().chain(b.bytes()).all(|byte| byte.is_ascii_digit())
            }) {
                Some(Some(suffix))
            } else {
                None
            }
        });
        if let Some(php) = php {
            let php = php?;
            recipe["php"]["versions"][php]["url"].as_str()?;
            *executable = format!("{RUNTIME}/php/{php}/bin/php");
        } else if recipe["runtime"]
            .as_object()?
            .values()
            .any(|entry| entry["bin"].get(executable.as_str()).is_some())
        {
            *executable = format!("{RUNTIME}/bin/{executable}");
        }
    }
    Some(())
}

fn managed_environment(
    id: i64,
    raw: &Value,
    ssr: bool,
    place: impl Fn(&str) -> String,
) -> Option<Option<String>> {
    let fields = match raw.as_object() {
        Some(fields) => fields,
        None if raw.is_null() || raw.as_array().is_some_and(Vec::is_empty) => return Some(None),
        None => return None,
    };
    let mut content = format!("# Orbit Process {id}\n");
    for (name, value) in fields {
        let value = place(value.as_str()?);
        if !env_name(name) || value.contains(['\0', '\n', '\r']) {
            return None;
        }
        if matches!(
            name.as_str(),
            "PATH"
                | "NODE_USE_SYSTEM_CA"
                | "VITE_DEV_SERVER_CERT"
                | "VITE_DEV_SERVER_KEY"
                | "ORBIT_DEV_SERVER_ORIGIN"
                | "ORBIT_DEV_SERVER_HOST"
                | "ORBIT_DEV_SERVER_PATH"
                | "ORBIT_DEV_SERVER_PORT"
                | "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"
        ) || (ssr && matches!(name.as_str(), "ORBIT_SSR_PORT" | "INERTIA_SSR_URL"))
        {
            continue;
        }
        content.push_str(&format!(
            "{name}=\"{}\"\n",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        ));
    }
    if content.lines().count() > 1 {
        Some(Some(
            crate::process_admission::digest::environment_path(id, content.as_bytes()).ok()?,
        ))
    } else {
        Some(None)
    }
}

fn env_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn escape(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for ch in value.chars() {
        match ch {
            '%' => out.push_str("%%"),
            '\0'..=' ' | '"' | '\'' | '$' | '\\' | '\u{7f}' => {
                let _ = write!(out, "\\x{:02x}", ch as u32);
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ordinary_unit_matches_gateway_systemd_layout() -> laravel::Result<()> {
        let app = laravel::Application::configure()
            .with_config(|config, _| {
                config.app.key = Some("base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into());
            })
            .create();
        app.scope(async || {
        let row = Unit {
            name: "fixture-worker".into(),
            spec: String::new(),
            checkout_path: "/host/clone".into(),
            root: Some("apps/web/public".into()),
            php_version: Some("8.5".into()),
            vite_port: None,
            ssr_port: Some(3010),
            desired: "stopped".into(),
            domain: Some("fixture.orbit".into()),
            routes: "[]".into(),
            first_setup_pending: false,
            preparing: true,
        };
        let spec = json!({"command": ["php", "/host/clone/apps/web/artisan", "queue:work", "%name$"],
            "environment": {"PATH": "ignored", "WORKER": "enabled", "ORBIT_SSR_PORT": "ignored"}});
        let unit = render_unit(17, &row, &spec, &instance_recipe()?).unwrap();
        let digest = "999a4e07349cd2ce4d0e0458961a902aab27f6e33f896939f3a148ac533953ef";
        let environment = format!("/etc/orbit/processes/17/{digest}.env");
        assert_eq!(unit["name"], "orbit-process-17-fixture-worker.service");
        assert_eq!(unit["desired"], "stopped");
        assert_eq!(unit["environment"], environment);
        assert_eq!(
            unit["content"],
            format!(
                concat!(
                    "[Unit]\nDescription=Orbit process fixture-worker\nX-Orbit-Process-ID=17\nAfter=network.target\n\n",
                    "[Service]\nType=simple\nUser=www-data\nGroup=www-data\nUMask=0007\n",
                    "WorkingDirectory=/srv/workspace/apps/web\nEnvironment=HOME=/var/www\n",
                    "Environment=PATH=/opt/orbit-runtime/current/php/8.5/bin:/opt/orbit-runtime/current/bin:/usr/local/bin:/usr/bin:/bin\n",
                    "Environment=NODE_USE_SYSTEM_CA=1\nEnvironmentFile=-/srv/workspace/apps/web/.env\nEnvironmentFile={}\n",
                    "Environment=ORBIT_DEV_SERVER_ORIGIN=https://fixture.orbit/__orbit/vite\n",
                    "Environment=ORBIT_DEV_SERVER_HOST=fixture.orbit\nEnvironment=ORBIT_DEV_SERVER_PATH=/__orbit/vite\n",
                    "Environment=ORBIT_SSR_PORT=3010\nEnvironment=INERTIA_SSR_URL=http://127.0.0.1:3010\n",
                    "ExecStart=\"/usr/bin/env\" \"ORBIT_DEV_SERVER_ORIGIN=https://fixture.orbit/__orbit/vite\" ",
                    "\"ORBIT_DEV_SERVER_HOST=fixture.orbit\" \"ORBIT_DEV_SERVER_PATH=/__orbit/vite\" \"ORBIT_SSR_PORT=3010\" ",
                    "\"INERTIA_SSR_URL=http://127.0.0.1:3010\" \"/opt/orbit-runtime/current/php/8.5/bin/php\" ",
                    "\"/srv/workspace/apps/web/artisan\" \"queue:work\" \"%%name$$\"\n",
                    "Restart=no\nRestartSec=2\n\n[Install]\nWantedBy=multi-user.target\n"
                ),
                environment
            )
        );
        Ok(())
        }).await
    }

    #[tokio::test]
    async fn live_definition_renders_with_the_clone_and_its_source_desired_state()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for statement in [
                "create table projects (id integer primary key, root text, php_version text)",
                "insert into projects values (1,'public','8.5')",
                "create table nodes (id integer primary key, status text, platform text)",
                "insert into nodes values (2,'active','linux')",
                "create table node_roles (node_id integer, role text)",
                "insert into node_roles values (2,'app-dev')",
                "create table instances (id integer primary key, project_id integer, node_id integer, checkout_path text,
                    root text, vite_port integer, ssr_port integer, first_setup_pending integer,
                    task_workspace_owner_id integer, status text,runtime_definitions_captured_at text)",
                "insert into instances values (3,1,2,'/srv/workspace',null,5173,null,1,null,'source_resolved','captured')",
                "create table instance_runtimes (instance_id integer, clone_source_instance_id integer,t3_port integer)",
                "insert into instance_runtimes values (3,4,30001)",
                "create table process_definitions (id text primary key, project_id integer, name text, spec text,environments text)",
                r#"insert into process_definitions values ('unit-uuid',1,'frontend',
                    '{"runtime":"systemd","preset":"vite","command":["vite","--host=0.0.0.0","--port=5173","--strictPort"]}','["development"]')"#,
                "create table processes (id integer primary key, owner_type text, owner_id integer,
                    source_definition_id text, status text, desired_state text,
                    name text,runtime text,working_directory text,runtime_config text,restart_policy text,
                    keep_alive integer,restart_on_deploy integer,failed_step text,error_code text,
                    created_at text,updated_at text)",
                "insert into processes (id,owner_type,owner_id,source_definition_id,status,desired_state)
                    values (5,'instance',3,'unit-uuid','failed','running'),
                    (6,'instance',4,'unit-uuid','active','stopped'),
                    (8,'instance',3,'retired-definition','failed','running')",
                r#"insert into process_definitions values ('second-uuid',1,'worker',
                    '{"runtime":"systemd","command":["php","artisan","queue:work"]}','["development"]')"#,
                "create table routes (id integer primary key, domain text, status text, web_root text, replaces_route_id integer)",
                "insert into routes values (7,'fixture.orbit','pending',null,null)",
                "create table route_targets (route_id integer, instance_id integer)",
                "insert into route_targets values (7,3)",
            ] {
                db.query(statement).statement().await?;
            }
            let mut tx = db.begin().await?;
            let unit = render(&mut tx, 3, 5, "unit-uuid").await?.expect("the clone has a live Vite definition");
            assert_eq!(unit["desired"], "stopped");
            assert_eq!(unit["environment"], Value::Null);
            let content = unit["content"].as_str().unwrap();
            assert!(content.contains("Environment=VITE_APP_URL=https://fixture.orbit\n"));
            assert!(content.contains("Environment=__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS=fixture.orbit\n"));
            assert!(content.contains("UnsetEnvironment=VITE_DEV_SERVER_CERT VITE_DEV_SERVER_KEY\n"));
            assert!(!content.contains("Environment=ORBIT_DEV_SERVER_PORT"));
            assert!(content.contains("\"/srv/workspace/node_modules/.bin/vite\""));
            let refreshed = capture_for_development(&mut tx, 3).await?;
            assert_eq!(refreshed.len(), 2);
            assert_eq!(refreshed[0], unit);
            assert_eq!(refreshed[1]["desired"], "running");
            assert_eq!(tx.query("select status from processes where id=5").scalar::<String>().await?.as_deref(), Some("provisioning"));
            assert!(tx.query("select id from processes where source_definition_id='retired-definition'").scalar::<i64>().await?.is_none());

            Ok(())
        }).await
    }
}
