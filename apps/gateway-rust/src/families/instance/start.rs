//! Receipt plan for the physically stopped, signed boot of a kept-fleet clone.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Next;
use super::stability::{self, Stability};
use crate::engine::{StepRow, fail};

const NETWORK_UNSAFE: &str = "instance.container_network_unsafe";
const START_FAILED: &str = "instance.container_start_failed";
const FLEET_FAILED: &str = "instance.container_fleet_resume_failed";
const BOOT_WANTS: &str = "/etc/systemd/system/multi-user.target.wants";
const TUNNEL_UNIT: &str = "orbit-inner-fleet-tunnel.service";
const FILTERS: [&str; 2] = ["security.ipv4_filtering", "security.mac_filtering"];

pub(super) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    let container = &input["container"];
    let rust = &input["rust_start"];
    let project = field(container, "project")?;
    let instance = field(container, "name")?;
    let pool = field(container, "root_disk_pool")?;
    let at = json!({"instance": {"project": project, "name": instance}});
    let info = json!({"project": project, "name": instance, "timeout_seconds": 5, "devices": true});
    let Some(outer) = output(steps, "outer")? else {
        return read_outer("outer", info, container);
    };
    if outer["status"] != "Stopped" || outer["config"].get("volatile.apply_template").is_some() {
        return Ok(Next::Fail(START_FAILED));
    }
    let Some(driver) = output(steps, "pool")? else {
        return Ok(read(
            "pool",
            "incus.pool.read",
            json!({"pool": pool, "timeout_ms": 5000}),
        ));
    };
    let mut root = container["allowed_devices"]["root"].clone();
    if driver["driver"] == "btrfs" {
        root.as_object_mut().ok_or_else(invalid)?.remove("size");
    }
    let grow = can_grow(&outer["expanded_devices"]["root"], &root);
    if let Err(code) = egress(container, &outer, &root, true) {
        return Ok(Next::Fail(code));
    }
    let volume_input = |kind, name| json!({"type": kind, "pool": pool, "project": project, "name": name, "timeout_ms": 5000});
    let Some(root_volume) = output(steps, "root-volume")? else {
        return Ok(read(
            "root-volume",
            "incus.volume.read",
            volume_input("container", instance),
        ));
    };
    if !safe_volume(&root_volume) {
        return Ok(Next::Fail(NETWORK_UNSAFE));
    }
    if let Some(inner) = container.get("inner_volume") {
        let Some(volume) = output(steps, "inner-volume")? else {
            return Ok(read(
                "inner-volume",
                "incus.volume.read",
                volume_input("custom", field(inner, "name")?),
            ));
        };
        let mut allowed = inner["config"].clone();
        allowed["size"] = inner["size"].clone();
        if !safe_volume(&volume) || !volume_keys_match(&volume["config"], &allowed) {
            return Ok(Next::Fail(NETWORK_UNSAFE));
        }
    }

    if !done(steps, "discard") {
        return Ok(Next::Step {
            name: "discard".into(),
            spec: json!({
                "action": "discard", "target": field(rust, "target")?, "input": {}, "success": "done",
            }),
        });
    }
    for (name, key) in [
        ("autostart", "boot.autostart"),
        ("swap", "limits.memory.swap"),
    ] {
        if let Some(want) = container["config"][key].as_str()
            && outer["expanded_config"][key] != want
            && !done(steps, name)
        {
            return Ok(mutation(
                name,
                "incus.config.ensure",
                json!({
                    "project": project, "instance": instance, "config": {key: want}, "timeout_ms": 5000
                }),
                None,
            ));
        }
    }
    if grow && !done(steps, "grow-root") {
        return Ok(mutation(
            "grow-root",
            "incus.device.ensure",
            json!({
                "project": project, "instance": instance, "device": "root",
                "state": "present", "timeout_ms": 30000, "config": root, "grow_only": true,
            }),
            None,
        ));
    }
    let Some(checked) = output(steps, "check-egress")? else {
        return read_outer("check-egress", info, container);
    };
    if let Err(code) = egress(container, &checked, &root, false) {
        return Ok(Next::Fail(code));
    }
    if checked["status"] != "Stopped" || checked["config"].get("volatile.apply_template").is_some()
    {
        return Ok(Next::Fail(START_FAILED));
    }

    if let Some(step) = preboot_names(container, &at, steps)? {
        return Ok(step);
    }
    if let Some(drop_in) = rust.get("drop_in").filter(|value| value.is_object()) {
        let path = field(drop_in, "path")?;
        let (parent, _) = path.rsplit_once('/').ok_or_else(invalid)?;
        if !done(steps, "server-drop-in-directory") {
            return Ok(mutation(
                "server-drop-in-directory",
                "file.ensure",
                json!({
                    "state": "directory", "path": parent, "at": at, "require_stopped": true,
                    "owner": {"uid": 0, "gid": 0, "mode": "0755"}
                }),
                None,
            ));
        }
        if !done(steps, "server-drop-in") {
            return Ok(mutation(
                "server-drop-in",
                "file.ensure",
                json!({
                    "state": "file", "path": path, "at": at, "require_stopped": true,
                    "owner": {"uid": 0, "gid": 0, "mode": field(drop_in, "mode")?},
                    "content": drop_in.get("content").ok_or_else(invalid)?,
                }),
                None,
            ));
        }
    }
    if !done(steps, "boot") {
        return Ok(mutation(
            "boot",
            "incus.instance.ensure",
            json!({
                "project": project, "name": instance, "state": "running", "timeout_seconds": 150,
            }),
            None,
        ));
    }
    let Some(running) = output(steps, "running")? else {
        return read_outer("running", info, container);
    };
    if running["status"] != "Running" {
        return Ok(Next::Fail(START_FAILED));
    }
    if let Some(step) = poll(
        steps,
        "app-guard",
        11,
        1000,
        "nft.chain.read",
        || {
            json!({
                "at": at, "table": "orbit_agent_guard", "chain": "output",
                "base": "type filter hook output priority 0; policy accept;",
                "first_rule": rust["app_guard"],
            })
        },
        |guard| guard["matched"] == true,
        NETWORK_UNSAFE,
    )? {
        return Ok(step);
    }
    if !done(steps, "app-group-member") {
        return Ok(mutation(
            "app-group-member",
            "account.ensure",
            json!({"at": at, "state": "member", "user": "agent", "uid": 2750, "group": "www-data", "gid": 33}),
            None,
        ));
    }
    if !done(steps, "workspace-group-member") {
        return Ok(mutation(
            "workspace-group-member",
            "account.ensure",
            json!({"at": at, "state": "member", "user": "www-data", "uid": 33, "group": "work", "gid": 2760}),
            None,
        ));
    }
    let Some(club) = output(steps, "club-key")? else {
        let input = rust
            .get("club")
            .filter(|club| club["key"]["blob"]["sha256"].is_string())
            .ok_or_else(invalid)?;
        return Ok(Next::Step {
            name: "club-key".into(),
            spec: json!({
                "action": "instance.club_key", "target": field(rust, "club_target")?, "input": input, "receipt_expect": {}
            }),
        });
    };
    if let Some(step) = postboot_files(container, &at, steps)? {
        return Ok(step);
    }
    if let Some(step) = manager_proxy(container, &at, steps)? {
        return Ok(step);
    }
    if let Some(step) = boot_units(container, &at, steps)? {
        return Ok(step);
    }
    if let Some(step) = proxy_restart(container, rust, &at, steps)? {
        return Ok(step);
    }
    if let Some(step) = stable_units(rust, container, &at, steps)? {
        return Ok(step);
    }
    if !done(steps, "remove-asleep-marker") {
        return Ok(mutation(
            "remove-asleep-marker",
            "file.ensure",
            json!({
                "state": "absent", "path": field(input, "asleep_marker")?
            }),
            None,
        ));
    }
    fleet(input, &at, steps, &club)
}

fn postboot_files(
    container: &Value,
    at: &Value,
    steps: &[StepRow],
) -> laravel::Result<Option<Next>> {
    let php_link = "/usr/local/bin/php";
    let Some(link) = output(steps, "read-php-link")? else {
        return Ok(Some(read(
            "read-php-link",
            "file.read",
            json!({"path": php_link, "at": at}),
        )));
    };
    let wanted = container["php"].as_str().filter(|value| !value.is_empty());
    if (link["type"] == "symlink" || (link["state"] == "absent" && wanted.is_some()))
        && !done(steps, "converge-php-link")
    {
        return Ok(Some(mutation(
            "converge-php-link",
            "file.ensure",
            json!({
                "state": "link", "path": php_link, "at": at, "target": wanted, "uid": 0, "gid": 0,
            }),
            None,
        )));
    }

    let mut cli = String::new();
    for (index, line) in container["php_cli_ini"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .enumerate()
    {
        if let Some(module) = line.strip_prefix("extension=") {
            let step = format!("php-cli-module-{index}");
            let Some(seen) = output(steps, &step)? else {
                return Ok(Some(read(
                    &step,
                    "file.read",
                    json!({"path": module, "at": at}),
                )));
            };
            if seen["type"] != "file" {
                continue;
            }
        }
        cli.push_str(line);
        cli.push('\n');
    }
    let runtime = "memory_limit = 1G\nauto_prepend_file = /opt/orbit-runtime/current/php-data-bridge/bridge/prepend.php\nzend.exception_ignore_args = 1\nsession.upload_progress.enabled = 0\n";
    for (name, path, desired) in [
        (
            "php-runtime",
            "/etc/orbit/php/conf.d/99-orbit-runtime.ini",
            runtime,
        ),
        ("php-cli", "/etc/orbit/php/php-cli.ini", cli.as_str()),
    ] {
        let observe = format!("read-{name}");
        let Some(seen) = output(steps, &observe)? else {
            return Ok(Some(read(
                &observe,
                "file.read",
                json!({"path": path, "at": at}),
            )));
        };
        if seen["state"] == "absent" && !desired.is_empty() {
            for (step, directory) in [
                ("php-config-directory", "/etc/orbit/php"),
                ("php-conf-d-directory", "/etc/orbit/php/conf.d"),
            ] {
                if (name == "php-runtime" || step == "php-config-directory") && !done(steps, step) {
                    return Ok(Some(mutation(
                        step,
                        "file.ensure",
                        json!({
                            "state": "directory", "path": directory, "at": at,
                            "owner": {"uid": 0, "gid": 0, "mode": "0755"},
                        }),
                        None,
                    )));
                }
            }
        }
        if let Some(step) = converge_guest_text(steps, name, path, at, &seen, desired)? {
            return Ok(Some(step));
        }
    }
    if let Some(step) = restart_after_php(at, steps)? {
        return Ok(Some(step));
    }

    let path = "/etc/hosts";
    let Some(seen) = output(steps, "read-private-names")? else {
        return Ok(Some(read(
            "read-private-names",
            "file.read",
            json!({
                "path": path, "at": at, "content": {"offset": 0, "length": 32768},
            }),
        )));
    };
    let current = file_text(&seen)?.unwrap_or_default();
    let desired = render_private_names(&current, &container["private_names"])?;
    if current.lines().eq(desired.lines()) {
        return Ok(None);
    }
    converge_guest_text(steps, "converge-private-names", path, at, &seen, &desired)
}

fn restart_after_php(at: &Value, steps: &[StepRow]) -> laravel::Result<Option<Next>> {
    if !changed(steps, &["php-runtime", "php-cli"])? {
        return Ok(None);
    }
    let Some(listing) = output(steps, "php-active-services")? else {
        return Ok(Some(read(
            "php-active-services",
            "systemd.unit.read",
            json!({"at": at, "active_services": "orbit-*.service", "budget_ms": 5000}),
        )));
    };
    for (index, unit) in listing["units"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .enumerate()
    {
        if let Some(step) = try_restart(at, steps, &format!("php-unit-{index}"), unit)? {
            return Ok(Some(step));
        }
    }
    Ok(None)
}

fn stable_units(
    rust: &Value,
    container: &Value,
    at: &Value,
    steps: &[StepRow],
) -> laravel::Result<Option<Next>> {
    if rust["stability"] != true {
        return Ok(None);
    }
    stable(
        rust,
        steps,
        "stable-unit",
        at,
        &started_units(container, steps)?,
        START_FAILED,
    )
}

/// The next stability read, a failure with `code`, or none once every unit stayed up. Operations admitted before the pair
/// carry no `stability` marker and keep their single reads.
fn stable(
    rust: &Value,
    steps: &[StepRow],
    prefix: &str,
    at: &Value,
    units: &[String],
    code: &'static str,
) -> laravel::Result<Option<Next>> {
    if rust["stability"] != true {
        return Ok(None);
    }
    Ok(match stability::pair(steps, prefix, at, units)? {
        Stability::Read(step) => Some(step),
        Stability::Restarted => Some(Next::Fail(code)),
        Stability::Stable => None,
    })
}

/// The guest units this start booted or restarted: the web units and running Processes `boot_units` waited for, the PHP units
/// `restart_after_php` restarted, and the T3 unit `proxy_restart` restarted.
fn started_units(container: &Value, steps: &[StepRow]) -> laravel::Result<Vec<String>> {
    let links = output(steps, "boot-links")?.ok_or_else(invalid)?;
    let names = match links["state"].as_str() {
        Some("present") => links["names"].as_array().ok_or_else(invalid)?.as_slice(),
        Some("absent") => &[],
        _ => return Err(invalid()),
    };
    let mut units = Vec::new();
    let web = container["units"].as_array().ok_or_else(invalid)?;
    let processes = container["processes"].as_array().ok_or_else(invalid)?;
    for unit in web.iter().chain(
        processes
            .iter()
            .filter(|unit| unit["desired"] == "running" && names.contains(&unit["name"])),
    ) {
        units.push(field(unit, "name")?.to_owned());
    }
    if let Some(listing) = output(steps, "php-active-services")? {
        for (index, unit) in listing["units"]
            .as_array()
            .ok_or_else(invalid)?
            .iter()
            .enumerate()
        {
            if done(steps, &format!("php-unit-{index}")) {
                units.push(unit.as_str().ok_or_else(invalid)?.to_owned());
            }
        }
    }
    if done(steps, "restart-proxy-t3") {
        units.push(field(&container["clone"]["t3"], "unit")?.to_owned());
    }
    let mut seen = std::collections::HashSet::new();
    units.retain(|unit| seen.insert(unit.clone()));
    Ok(units)
}

fn changed(steps: &[StepRow], names: &[&str]) -> laravel::Result<bool> {
    for name in names {
        if done(steps, name)
            && output(steps, name)?
                .and_then(|value| value.as_u64())
                .ok_or_else(invalid)?
                > 0
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn proxy_restart(
    container: &Value,
    rust: &Value,
    at: &Value,
    steps: &[StepRow],
) -> laravel::Result<Option<Next>> {
    if !changed(
        steps,
        &[
            "manager-proxy",
            "login-proxy",
            "manager-no-proxy-upper",
            "manager-no-proxy-lower",
        ],
    )? {
        return Ok(None);
    }
    let Some(boot) = output(steps, "proxy-boot-time")? else {
        return Ok(Some(read(
            "proxy-boot-time",
            "incus.instance.read",
            json!({
                "project": field(container, "project")?, "name": field(container, "name")?,
                "timeout_seconds": 5, "last_used_at": true,
            }),
        )));
    };
    let started = field(&boot, "last_used_at")?;
    let utc = started.ends_with('Z') || started.ends_with("+00:00");
    let seconds = started.get(..19).filter(|_| utc).ok_or_else(invalid)?;
    if boot["status"] != "Running" || seconds < field(rust, "bridge_admitted_at")? {
        return Ok(None);
    }
    let unit = field(&container["clone"]["t3"], "unit")?;
    try_restart(at, steps, "restart-proxy-t3", &json!(unit))
}

fn try_restart(
    at: &Value,
    steps: &[StepRow],
    name: &str,
    unit: &Value,
) -> laravel::Result<Option<Next>> {
    let checkpoint = format!("read-{name}");
    let template = unit.as_str().is_some_and(|name| name.contains('@'));
    let Some(seen) = output(steps, &checkpoint)? else {
        return Ok(Some(read(
            &checkpoint,
            "systemd.unit.read",
            json!({"at": at, "unit": unit, "budget_ms": 5000, "template": template}),
        )));
    };
    if seen["active_state"] != "active" || done(steps, name) {
        return Ok(None);
    }
    Ok(Some(mutation(
        name,
        "systemd.unit.ensure",
        json!({
            "at": at, "unit": unit, "budget_ms": 60000, "enabled": false,
            "try_restart": true, "from_invocation": field(&seen, "invocation_id")?,
        }),
        None,
    )))
}

fn manager_proxy(
    container: &Value,
    at: &Value,
    steps: &[StepRow],
) -> laravel::Result<Option<Next>> {
    let proxy = &container["proxy_environment"];
    if proxy.is_null() {
        return Ok(None);
    }
    let values = [field(proxy, "NO_PROXY")?, field(proxy, "no_proxy")?];
    if values.iter().any(|value| {
        !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".,_:/-%[]".contains(c))
    }) {
        return Err(invalid());
    }
    const MARKER: &str = "# Managed by Orbit: attached Node service.\n";
    let assignments = format!("NO_PROXY={} no_proxy={}", values[0], values[1]);
    for (name, path, desired) in [
        (
            "manager-proxy",
            "/etc/systemd/system.conf.d/99-orbit-node-services.conf",
            format!("{MARKER}[Manager]\nDefaultEnvironment={assignments}\n"),
        ),
        (
            "login-proxy",
            "/etc/profile.d/99-orbit-node-services.sh",
            format!("{MARKER}export {assignments}\n"),
        ),
    ] {
        let observe = format!("read-{name}");
        let Some(seen) = output(steps, &observe)? else {
            return Ok(Some(read(
                &observe,
                "file.read",
                json!({"path": path, "at": at, "prefix": MARKER}),
            )));
        };
        if seen["state"] != "absent" && (seen["type"] != "file" || seen["prefix_matches"] != true) {
            return Ok(Some(Next::Fail("instance.node_service_unit_conflict")));
        }
        let directory = format!("directory-{name}");
        if seen["state"] == "absent" && !done(steps, &directory) {
            let (parent, _) = path.rsplit_once('/').ok_or_else(invalid)?;
            return Ok(Some(mutation(
                &directory,
                "file.ensure",
                json!({
                    "state": "directory", "path": parent, "at": at,
                    "owner": {"uid": 0, "gid": 0, "mode": "0755"},
                }),
                None,
            )));
        }
        if let Some(step) = converge_guest_text(steps, name, path, at, &seen, &desired)? {
            return Ok(Some(step));
        }
    }
    for ((step, key), value) in [
        ("manager-no-proxy-upper", "NO_PROXY"),
        ("manager-no-proxy-lower", "no_proxy"),
    ]
    .into_iter()
    .zip(values)
    {
        if !done(steps, step) {
            return Ok(Some(mutation(
                step,
                "systemd.manager.ensure",
                json!({
                    "at": at, "environment": {"name": key, "value": value}, "budget_ms": 4000,
                }),
                None,
            )));
        }
    }
    Ok(None)
}

fn converge_guest_text(
    steps: &[StepRow],
    name: &str,
    path: &str,
    at: &Value,
    seen: &Value,
    desired: &str,
) -> laravel::Result<Option<Next>> {
    let absent = seen["state"] == "absent";
    if done(steps, name) || (absent && desired.is_empty()) {
        return Ok(None);
    }
    if !absent && seen["type"] != "file" {
        return Err(invalid());
    }
    if !absent
        && seen["sha256"] == hex::encode(Sha256::digest(desired.as_bytes()))
        && !desired.is_empty()
    {
        return Ok(None);
    }
    let mut input = json!({"path": path, "at": at, "state": if desired.is_empty() { "absent" } else { "file" }});
    if absent {
        input["expect_absent"] = json!(true);
    } else {
        input["from_revision"] = json!({
            "sha256": seen["sha256"], "uid": seen["uid"], "gid": seen["gid"], "mode": seen["mode"],
        });
    }
    if !desired.is_empty() {
        input["owner"] = json!({"uid": 0, "gid": 0, "mode": "0644"});
        input["content"] = json!({"blob": {"content": desired}});
    }
    Ok(Some(mutation(name, "file.ensure", input, None)))
}

fn render_private_names(hosts: &str, names: &Value) -> laravel::Result<String> {
    const BEGIN: &str = "# BEGIN Orbit private names";
    const END: &str = "# END Orbit private names";
    let mut inside = false;
    let mut output = String::new();
    for line in hosts.lines() {
        match line {
            BEGIN => inside = true,
            END => inside = false,
            _ if !inside => {
                output.push_str(line);
                output.push('\n');
            }
            _ => {}
        }
    }
    if let Some(names) = names.as_array().filter(|names| !names.is_empty()) {
        output.push_str(BEGIN);
        output.push('\n');
        for item in names {
            let host = field(item, "host")?;
            let name = field(item, "name")?;
            if [host, name]
                .iter()
                .any(|value| value.chars().any(char::is_whitespace))
            {
                return Err(invalid());
            }
            output.push_str(&format!("{host} {name}\n"));
        }
        output.push_str(END);
        output.push('\n');
    }
    Ok(output)
}

fn invalid() -> laravel::Error {
    fail("instance.start_plan_invalid")
}

fn field<'a>(value: &'a Value, key: &str) -> laravel::Result<&'a str> {
    value[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid)
}

fn find<'a>(steps: &'a [StepRow], name: &str) -> Option<&'a StepRow> {
    steps.iter().find(|step| step.name == name)
}

fn done(steps: &[StepRow], name: &str) -> bool {
    find(steps, name).is_some_and(|step| step.status == "done")
}

fn output(steps: &[StepRow], name: &str) -> laravel::Result<Option<Value>> {
    find(steps, name)
        .and_then(|step| step.output.as_deref())
        .map(|text| serde_json::from_str(text).map_err(|_| invalid()))
        .transpose()
}

fn read(name: &str, action: &str, input: Value) -> Next {
    Next::Step {
        name: name.into(),
        spec: json!({"action": action, "input": input, "observe": true}),
    }
}

fn mutation(name: &str, action: &str, input: Value, target: Option<&str>) -> Next {
    let mut spec = json!({"action": action, "input": input});
    if let Some(target) = target {
        spec["target"] = json!(target);
    }
    Next::Step {
        name: name.into(),
        spec,
    }
}

fn gib(value: &Value) -> Option<u64> {
    let number = value.as_str()?.strip_suffix("GiB")?;
    if number.starts_with('0') || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

fn can_grow(current: &Value, desired: &Value) -> bool {
    gib(&current["size"])
        .zip(gib(&desired["size"]))
        .is_some_and(|(own, want)| own < want)
}

fn egress(
    container: &Value,
    outer: &Value,
    root: &Value,
    preconverge: bool,
) -> Result<(), &'static str> {
    let current = outer["expanded_config"].as_object().ok_or(NETWORK_UNSAFE)?;
    let allowed = container["config"].as_object().ok_or(NETWORK_UNSAFE)?;
    let owned = |key: &str| preconverge && ["boot.autostart", "limits.memory.swap"].contains(&key);
    for (key, value) in current {
        if !owned(key)
            && !["volatile.", "image.", "environment."]
                .iter()
                .any(|prefix| key.starts_with(prefix))
            && allowed.get(key) != Some(value)
        {
            return Err(NETWORK_UNSAFE);
        }
    }
    for (key, value) in allowed {
        if !owned(key) && !key.starts_with("environment.") && current.get(key) != Some(value) {
            return Err(NETWORK_UNSAFE);
        }
    }
    let devices = outer["expanded_devices"]
        .as_object()
        .ok_or(NETWORK_UNSAFE)?;
    let wanted = container["allowed_devices"]
        .as_object()
        .ok_or(NETWORK_UNSAFE)?;
    if devices.len() != wanted.len() {
        return Err(NETWORK_UNSAFE);
    }
    for (name, actual) in devices {
        let desired = if name == "root" {
            root
        } else {
            wanted.get(name).ok_or(NETWORK_UNSAFE)?
        };
        let mut actual = actual.as_object().cloned().ok_or(NETWORK_UNSAFE)?;
        let mut desired = desired.as_object().cloned().ok_or(NETWORK_UNSAFE)?;
        for key in FILTERS {
            actual.remove(key);
            desired.remove(key);
        }
        if name == "root" {
            match (actual.remove("size"), desired.remove("size")) {
                (Some(own), Some(want))
                    if gib(&own)
                        .zip(gib(&want))
                        .is_some_and(|(own, want)| preconverge || own >= want) => {}
                (None, None) => {}
                _ => return Err(NETWORK_UNSAFE),
            }
        }
        if actual != desired {
            return Err(NETWORK_UNSAFE);
        }
    }
    let network = container["network"].as_str().ok_or(NETWORK_UNSAFE)?;
    let nic = &devices.get("eth0").ok_or(NETWORK_UNSAFE)?;
    if nic["type"] != "nic"
        || nic["network"] != network
        || nic["security.acls.default.egress.action"] != "reject"
    {
        return Err(NETWORK_UNSAFE);
    }
    let acls: Vec<_> = nic["security.acls"]
        .as_str()
        .ok_or(NETWORK_UNSAFE)?
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    if acls.is_empty() || acls.contains(&format!("{network}-egress").as_str()) {
        return Err(NETWORK_UNSAFE);
    }
    if nic["ipv4.address"]
        .as_str()
        .is_some_and(|value| !value.is_empty())
        && FILTERS.into_iter().any(|key| nic[key] != "true")
    {
        return Err("instance.nic_filters_missing");
    }
    Ok(())
}

fn read_outer(name: &str, input: Value, container: &Value) -> laravel::Result<Next> {
    let owned = container["config"]
        .as_object()
        .ok_or_else(invalid)?
        .keys()
        .filter(|key| !key.starts_with("environment."))
        .collect::<Vec<_>>();
    Ok(Next::Step {
        name: name.into(),
        spec: json!({
            "action": "incus.instance.read", "input": input, "observe": true,
            "observe_keys": {"config": ["volatile.apply_template"], "expanded_config": owned}
        }),
    })
}

fn probe_body(probe: &Value) -> Option<Value> {
    serde_json::from_str(probe["body"].as_str()?).ok()
}

fn safe_volume(volume: &Value) -> bool {
    volume["state"] == "present"
        && volume["config"].is_object()
        && volume["config"]["zfs.delegate"].as_str().unwrap_or("false") == "false"
}

fn volume_keys_match(actual: &Value, desired: &Value) -> bool {
    let Some(actual) = actual.as_object() else {
        return false;
    };
    let Some(desired) = desired.as_object() else {
        return false;
    };
    actual
        .iter()
        .filter(|(key, value)| !key.starts_with("volatile.") && *value != "")
        .collect::<std::collections::BTreeMap<_, _>>()
        == desired.iter().collect()
}

fn preboot_names(
    container: &Value,
    at: &Value,
    steps: &[StepRow],
) -> laravel::Result<Option<Next>> {
    let machine = &container["machine_name"];
    let hostname = field(machine, "hostname")?;
    let pretty = field(machine, "pretty")?;
    let instance = field(container, "name")?;
    for (name, path) in [
        ("hostname", "/etc/hostname"),
        ("machine-info", "/etc/machine-info"),
        ("hosts", "/etc/hosts"),
    ] {
        let step = format!("read-{name}");
        let Some(fact) = output(steps, &step)? else {
            return Ok(Some(read(
                &step,
                "file.read",
                json!({"path": path, "at": at, "content": {"offset": 0, "length": 32768}}),
            )));
        };
        let current = file_text(&fact)?;
        let wanted = match name {
            "hostname" => format!("{hostname}\n"),
            "machine-info" => format!("PRETTY_HOSTNAME={pretty}\n"),
            _ => {
                let Some(current) = current.as_deref() else {
                    continue;
                };
                render_hosts(current, hostname, instance)
            }
        };
        let step = format!("set-{name}");
        if current.as_deref() != Some(wanted.as_str()) && !done(steps, &step) {
            return Ok(Some(mutation(
                &step,
                "file.ensure",
                json!({
                    "state": "file", "path": path, "at": at, "require_stopped": true,
                    "owner": {"uid": 0, "gid": 0, "mode": "0644"},
                    "content": {"blob": {"content": wanted}},
                }),
                None,
            )));
        }
    }
    Ok(None)
}

fn file_text(fact: &Value) -> laravel::Result<Option<String>> {
    if fact["state"] == "absent" {
        return Ok(None);
    }
    if fact["type"] != "file" || fact["size"] != fact["content"]["length"] {
        return Err(invalid());
    }
    let bytes = STANDARD
        .decode(fact["content"]["base64"].as_str().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    String::from_utf8(bytes).map(Some).map_err(|_| invalid())
}

fn render_hosts(current: &str, hostname: &str, instance: &str) -> String {
    let label = hostname.split('.').next().unwrap_or_default();
    let mut names = vec![hostname];
    for name in [label, instance] {
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    let line = format!("127.0.1.1\t{}", names.join(" "));
    let mut lines: Vec<_> = current.lines().collect();
    if let Some(index) = lines
        .iter()
        .position(|line| line.split_whitespace().next() == Some("127.0.1.1"))
    {
        lines[index] = &line;
    } else {
        lines.insert(0, &line);
    }
    format!("{}\n", lines.join("\n"))
}

fn boot_units(container: &Value, at: &Value, steps: &[StepRow]) -> laravel::Result<Option<Next>> {
    let Some(links) = output(steps, "boot-links")? else {
        return Ok(Some(read(
            "boot-links",
            "file.read",
            json!({
                "at": at, "path": BOOT_WANTS, "guest_entries": {"pattern": "orbit-process-*.service"}
            }),
        )));
    };
    let names = match links["state"].as_str() {
        Some("present") => links["names"].as_array().ok_or_else(invalid)?.as_slice(),
        Some("absent") => &[],
        _ => return Err(invalid()),
    };
    let web = container["units"].as_array().ok_or_else(invalid)?;
    let processes = container["processes"].as_array().ok_or_else(invalid)?;
    for (index, unit) in web
        .iter()
        .chain(
            processes
                .iter()
                .filter(|unit| unit["desired"] == "running" && names.contains(&unit["name"])),
        )
        .enumerate()
    {
        let unit = field(unit, "name")?;
        let prefix = format!("boot-unit-{index}");
        if let Some(step) = poll(
            steps,
            &prefix,
            11,
            1000,
            "systemd.unit.read",
            || {
                json!({
                    "at": at, "unit": unit, "budget_ms": 5000, "runtime": true,
                })
            },
            |value| value["active_state"] == "active" && value["job"] == "",
            START_FAILED,
        )? {
            return Ok(Some(step));
        }
    }
    Ok(None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep the poll inputs and timing bounds explicit"
)]
fn poll(
    steps: &[StepRow],
    prefix: &str,
    attempts: usize,
    interval: i64,
    action: &str,
    input: impl FnOnce() -> Value,
    ready: impl Fn(&Value) -> bool,
    code: &'static str,
) -> laravel::Result<Option<Next>> {
    let mut previous = None;
    for attempt in 0..attempts {
        let name = format!("{prefix}-{attempt}");
        let Some(step) = find(steps, &name) else {
            let mut spec =
                json!({"action": action, "input": input(), "observe": true, "optional": true});
            if let Some(at) = previous {
                spec["not_before_ms"] = json!(at + interval);
            }
            return Ok(Some(Next::Step { name, spec }));
        };
        if done(steps, &name) && output(steps, &name)?.as_ref().is_some_and(&ready) {
            return Ok(None);
        }
        previous = step.done_ms;
    }
    Ok(Some(Next::Fail(code)))
}

fn fleet(input: &Value, at: &Value, steps: &[StepRow], club: &Value) -> laravel::Result<Next> {
    let fleet = &input["fleet"];
    let container = &input["container"];
    let project = field(container, "project")?;
    let instance = field(container, "name")?;
    let names = fleet["guests"].as_object().ok_or_else(invalid)?;
    let root = if project == "default" {
        instance.to_owned()
    } else {
        format!("{project}_{instance}")
    };
    let fleet_ms = find(steps, "remove-asleep-marker")
        .and_then(|step| step.done_ms)
        .ok_or_else(invalid)?;
    let elapsed = crate::engine::now_ms().saturating_sub(fleet_ms);
    let remaining = 300_000i64.saturating_sub(elapsed);
    if remaining < 1000 {
        return Ok(Next::Fail(FLEET_FAILED));
    }
    let socket = json!({"project": "default", "socket": "/var/lib/incus/unix.socket",
        "socket_root": format!("/var/lib/incus/containers/{root}/rootfs")});
    let guest = |role: &str| names.get(role).and_then(Value::as_str).ok_or_else(invalid);
    let roles = ["gateway", "app-dev", "app-prod"];
    for role in roles {
        let name = format!("inner-state-{role}");
        let Some(state) = last_observation(steps, &format!("{name}-"))? else {
            let mut query = socket.clone();
            query["name"] = json!(guest(role)?);
            // A signed read has a four-second transport window. Give the inner socket
            // time to appear across bounded attempts rather than overrunning that window.
            query["timeout_seconds"] = json!((remaining / 1000).min(2));
            query["ready"] = json!(true);
            let prefix = format!("{name}-");
            let first = steps
                .iter()
                .find(|step| step.name.starts_with(&prefix))
                .and_then(|step| step.first_sent_ms);
            if first.is_some_and(|at| crate::engine::now_ms().saturating_sub(at) >= 90_000) {
                return Ok(Next::Fail(FLEET_FAILED));
            }
            if let Some(step) = poll(
                steps,
                &name,
                90,
                1000,
                "incus.instance.read",
                || query,
                |_| true,
                FLEET_FAILED,
            )? {
                return Ok(step);
            }
            return Err(invalid());
        };
        if state["state"] != "present"
            || !matches!(state["status"].as_str(), Some("Running" | "Stopped"))
        {
            return Ok(Next::Fail(FLEET_FAILED));
        }
    }
    for role in roles {
        let state =
            last_observation(steps, &format!("inner-state-{role}-"))?.ok_or_else(invalid)?;
        let name = format!("inner-start-{role}");
        if state["status"] == "Stopped" && !done(steps, &name) {
            let mut spec = socket.clone();
            spec["name"] = json!(guest(role)?);
            spec["state"] = json!("running");
            spec["timeout_seconds"] = json!((remaining / 1000).min(120));
            return Ok(mutation(&name, "incus.instance.ensure", spec, None));
        }
    }
    let Some(link) = output(steps, "tunnel-link")? else {
        return Ok(read(
            "tunnel-link",
            "file.read",
            json!({"path": format!("{BOOT_WANTS}/{TUNNEL_UNIT}"), "at": at}),
        ));
    };
    let Some(file) = output(steps, "tunnel-file")? else {
        return Ok(read(
            "tunnel-file",
            "file.read",
            json!({
                "path": format!("/etc/systemd/system/{TUNNEL_UNIT}"), "at": at, "content": {"offset": 0, "length": 32768}
            }),
        ));
    };
    if link["type"] != "symlink"
        || !file_text(&file)?.is_some_and(|content| {
            content
                .lines()
                .any(|line| line.starts_with("# Managed by Orbit: the operator tunnel"))
        })
    {
        return Ok(Next::Fail("instance.fleet_tunnel_failed"));
    }
    let unit_input = || json!({"unit": TUNNEL_UNIT, "budget_ms": remaining.min(5000), "at": at, "runtime": true});
    if let Some(step) = poll(
        steps,
        "tunnel",
        300,
        1000,
        "systemd.unit.read",
        unit_input,
        |status| {
            status["job"] == ""
                && matches!(status["active_state"].as_str(), Some("active" | "failed"))
        },
        "instance.fleet_tunnel_failed",
    )? {
        return Ok(step);
    }
    let tunnel = last_observation(steps, "tunnel-")?.ok_or_else(invalid)?;
    if tunnel["active_state"] == "failed" {
        if !done(steps, "restart-tunnel") {
            return Ok(Next::Step {
                name: "restart-tunnel".into(),
                spec: json!({
                    "action": "systemd.unit.restart", "receipt_expect": {},
                    "input": {"at": at, "unit": TUNNEL_UNIT, "budget_ms": remaining, "reset_failed": true}
                }),
            });
        }
        if let Some(step) = poll(
            steps,
            "retunnel",
            300,
            1000,
            "systemd.unit.read",
            unit_input,
            |status| status["job"] == "" && status["active_state"] == "active",
            "instance.fleet_tunnel_failed",
        )? {
            return Ok(step);
        }
    }
    if let Some(step) = stable(
        &input["rust_start"],
        steps,
        "stable-tunnel",
        at,
        &[TUNNEL_UNIT.to_owned()],
        "instance.fleet_tunnel_failed",
    )? {
        return Ok(step);
    }
    let hub = field(&fleet["operator"], "hub")?;
    if let Some(step) = poll(
        steps,
        "doctor",
        300,
        1000,
        "http.probe",
        || {
            json!({
                "url": format!("https://{hub}/api/v1/doctor"), "budget_ms": remaining.min(5000), "at": at,
                "method": "POST", "body": "{}", "insecure": true, "answer": "body", "prefix": "{\"data\":{\"healthy\":true",
                "headers": [{"name": "Host", "value": "gateway.orbit"}, {"name": "Accept", "value": "application/json"},
                    {"name": "Content-Type", "value": "application/json"}]
            })
        },
        |status| probe_body(status).is_some_and(|body| body["data"]["healthy"] == true),
        FLEET_FAILED,
    )? {
        return Ok(step);
    }
    let Some(nodes) = output(steps, "fleet-nodes")? else {
        return Ok(read(
            "fleet-nodes",
            "http.probe",
            json!({
                "url": format!("https://{hub}/api/v1/nodes"), "budget_ms": remaining.min(5000), "at": at,
                "insecure": true, "answer": "body", "headers": [{"name": "Host", "value": "gateway.orbit"}, {"name": "Accept", "value": "application/json"}]
            }),
        ));
    };
    if !online(&nodes, &roles) {
        return Ok(Next::Fail(FLEET_FAILED));
    }
    let seconds = (elapsed as f64 / 100.0).round() / 10.0;
    Ok(Next::Finish(
        json!({"wake": "started", "club_key": club["club_key"], "fleet_seconds": seconds}),
    ))
}

fn last_observation(steps: &[StepRow], prefix: &str) -> laravel::Result<Option<Value>> {
    let latest = steps
        .iter()
        .filter(|step| step.status == "done" && step.name.starts_with(prefix))
        .max_by_key(|step| step.id);
    latest.map_or(Ok(None), |step| output(steps, &step.name))
}

fn online(probe: &Value, roles: &[&str]) -> bool {
    let body = probe_body(probe);
    let Some(rows) = body.as_ref().and_then(|body| body["data"].as_array()) else {
        return false;
    };
    let named = |name| rows.iter().find(|row| row["name"] == name);
    let mut operators = rows.iter().filter(|row| row["name"] == "operator");
    let operator_key = operators
        .next()
        .is_some_and(|row| !row["wireguard_public_key"].is_null())
        && operators.next().is_none();
    roles
        .iter()
        .all(|role| named(*role).is_some_and(|row| row["agent"]["state"] == "online"))
        && operator_key
}

crate::families::engine_handler!(handler!("instance.start", self));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preboot_allows_only_the_expected_config_and_guarded_devices() {
        let config = json!({"limits.memory.swap": "4GiB", "boot.autostart": "false"});
        let root = json!({"type": "disk", "path": "/", "pool": "outer", "size": "30GiB"});
        let devices = json!({
            "root": root, "eth0": {
                "type": "nic", "network": "instances", "ipv4.address": "10.0.0.42",
                "security.acls": "shared,instance-42", "security.acls.default.egress.action": "reject",
                "security.ipv4_filtering": "true", "security.mac_filtering": "true"
            }
        });
        let container =
            json!({"network": "instances", "allowed_devices": devices, "config": config});
        let mut outer = json!({"expanded_devices": devices, "expanded_config": config});
        outer["expanded_devices"]["root"]["size"] = json!("20GiB");
        outer["expanded_config"]["limits.memory.swap"] = json!("2GiB");
        assert!(can_grow(&outer["expanded_devices"]["root"], &root));
        assert_eq!(egress(&container, &outer, &root, true), Ok(()));
        assert_eq!(
            egress(&container, &outer, &root, false),
            Err(NETWORK_UNSAFE)
        );

        outer["expanded_devices"]["root"]["size"] = json!("40GiB");
        outer["expanded_config"]["limits.memory.swap"] = json!("4GiB");
        assert!(!can_grow(&outer["expanded_devices"]["root"], &root));
        assert_eq!(egress(&container, &outer, &root, false), Ok(()));
        outer["expanded_config"]["security.privileged"] = Value::Null;
        assert_eq!(
            egress(&container, &outer, &root, false),
            Err(NETWORK_UNSAFE)
        );
        outer["expanded_config"]
            .as_object_mut()
            .unwrap()
            .remove("security.privileged");
        outer["expanded_devices"]["eth0"]["security.mac_filtering"] = json!("false");
        assert_eq!(
            egress(&container, &outer, &root, false),
            Err("instance.nic_filters_missing")
        );
    }

    #[test]
    fn existing_guest_settings_write_requires_the_observed_revision() {
        let at = json!({"instance": {"project": "instances", "name": "instance-42"}});
        let before = hex::encode(Sha256::digest(b"before"));
        let seen = json!({"state": "present", "type": "file", "sha256": before, "uid": 0, "gid": 33, "mode": "0640"});
        let path = "/etc/orbit/php/php-cli.ini";
        assert!(
            converge_guest_text(&[], "php-cli", path, &at, &seen, "before")
                .unwrap()
                .is_none()
        );
        let Some(Next::Step { spec, .. }) =
            converge_guest_text(&[], "php-cli", path, &at, &seen, "after").unwrap()
        else {
            panic!("expected a guarded write");
        };
        assert_eq!(
            spec["input"]["from_revision"],
            json!({"sha256": before, "uid": 0, "gid": 33, "mode": "0640"})
        );
        assert_eq!(spec["input"]["content"]["blob"]["content"], "after");
    }

    #[test]
    fn private_names_replace_the_owned_block_and_keep_other_hosts_lines() {
        let old = "127.0.0.1 localhost\n# BEGIN Orbit private names\n10.0.0.2 stale.test\n# END Orbit private names\n# manually kept\n";
        assert_eq!(
            render_private_names(old, &json!([{"host": "10.0.0.3", "name": "current.test"}]))
                .unwrap(),
            "127.0.0.1 localhost\n# manually kept\n# BEGIN Orbit private names\n10.0.0.3 current.test\n# END Orbit private names\n"
        );
        assert_eq!(
            render_private_names(old, &Value::Null).unwrap(),
            "127.0.0.1 localhost\n# manually kept\n"
        );
    }

    #[test]
    fn preboot_hosts_replace_the_first_hostname_and_keep_all_other_lines() {
        assert_eq!(
            render_hosts(
                "127.0.0.1 localhost
127.0.1.1 prior
# private names
",
                "copy.project",
                "instance-42"
            ),
            "127.0.0.1 localhost
127.0.1.1	copy.project copy instance-42
# private names
"
        );
    }

    fn receipt(name: &str, action: &str, output: Value) -> StepRow {
        StepRow {
            id: 1,
            name: name.into(),
            node_id: 7,
            action: action.into(),
            target: "7".into(),
            after: "[]".into(),
            status: "done".into(),
            sends: 1,
            budget_ms: 5000,
            resend_ms: 1000,
            first_sent_ms: Some(1000),
            resend_at_ms: None,
            done_ms: Some(1500),
            output: Some(output.to_string()),
            error_code: None,
            first_order_expires_ms: Some(6000),
            optional: 0,
            on_failure: 0,
            success: Some("output".into()),
        }
    }

    #[test]
    fn preboot_accepts_a_native_btrfs_inner_volume() {
        let devices = json!({
            "root": {"type": "disk", "path": "/", "pool": "outer"},
            "eth0": {"type": "nic", "network": "instances", "security.acls": "shared", "security.acls.default.egress.action": "reject"},
            "inner-pool": {"type": "disk", "pool": "outer", "path": "/srv/inner-pool", "source": "inner-42"},
        });
        let mut input = json!({
            "container": {"project": "nested", "name": "instance-42", "root_disk_pool": "outer", "network": "instances",
                "allowed_devices": devices, "config": {},
                "inner_volume": {"name": "inner-42", "size": "0GiB", "config": {"security.shifted": "true"}}},
            "rust_start": {"target": "7"},
        });
        input["container"]["allowed_devices"]["root"]["size"] = json!("40GiB");
        let steps = [
            receipt(
                "outer",
                "incus.instance.read",
                json!({"status": "Stopped", "config": {}, "expanded_config": {}, "expanded_devices": devices}),
            ),
            receipt("pool", "incus.pool.read", json!({"driver": "btrfs"})),
            receipt(
                "root-volume",
                "incus.volume.read",
                json!({"state": "present", "config": {}}),
            ),
            receipt(
                "inner-volume",
                "incus.volume.read",
                json!({"state": "present", "config": {"security.shifted": "true", "size": "0GiB"}}),
            ),
        ];
        assert!(
            matches!(next(&input, &steps).unwrap(), Next::Step { name, .. } if name == "discard")
        );

        input["container"]["inner_volume"]["config"]["zfs.block_mode"] = json!("true");
        assert!(matches!(
            next(&input, &steps).unwrap(),
            Next::Fail(NETWORK_UNSAFE)
        ));
    }

    #[test]
    fn php_restart_pins_each_active_invocation_only_after_settings_change() {
        let at = json!({"instance": {"project": "instances", "name": "instance-42"}});
        assert!(restart_after_php(&at, &[]).unwrap().is_none());

        assert!(
            restart_after_php(&at, &[receipt("php-runtime", "file.ensure", json!(0))])
                .unwrap()
                .is_none()
        );
        let mut steps = vec![receipt("php-runtime", "file.ensure", json!(1))];
        let Some(Next::Step { spec, .. }) = restart_after_php(&at, &steps).unwrap() else {
            panic!("expected active service enumeration");
        };
        assert_eq!(spec["input"]["active_services"], "orbit-*.service");

        steps.push(receipt(
            "php-active-services",
            "systemd.unit.read",
            json!({
                "units": ["orbit-process-1.service", "orbit-process-2.service"],
            }),
        ));
        steps.push(receipt(
            "read-php-unit-0",
            "systemd.unit.read",
            json!({
                "active_state": "inactive",
            }),
        ));
        steps.push(receipt(
            "read-php-unit-1",
            "systemd.unit.read",
            json!({
                "active_state": "active", "invocation_id": "expected-invocation",
            }),
        ));

        let Some(Next::Step { name, spec }) = restart_after_php(&at, &steps).unwrap() else {
            panic!("expected one pinned active restart");
        };
        assert_eq!(name, "php-unit-1");
        assert_eq!(spec["input"]["unit"], "orbit-process-2.service");
        assert_eq!(spec["input"]["from_invocation"], "expected-invocation");
        assert_eq!(spec["input"]["try_restart"], true);
        steps.push(receipt(&name, "systemd.unit.ensure", Value::Null));
        assert!(restart_after_php(&at, &steps).unwrap().is_none());
    }

    #[test]
    fn proxy_restart_checks_manager_changes_and_the_stock_start_time_gate() {
        let at = json!({"instance": {"project": "instances", "name": "instance-42"}});
        let container = json!({"project": "instances", "name": "instance-42", "clone": {"t3": {"unit": "t3.service"}}});
        let intent = json!({"bridge_admitted_at": "2026-12-03T02:00:00"});
        let mut steps = vec![receipt(
            "manager-no-proxy-upper",
            "systemd.manager.ensure",
            json!(0),
        )];
        assert!(
            proxy_restart(&container, &intent, &at, &steps)
                .unwrap()
                .is_none()
        );
        steps.push(receipt(
            "manager-no-proxy-lower",
            "systemd.manager.ensure",
            json!(1),
        ));
        let Some(Next::Step { name, spec }) =
            proxy_restart(&container, &intent, &at, &steps).unwrap()
        else {
            panic!("expected the last start time to be read");
        };
        assert_eq!(spec["input"]["last_used_at"], true);
        steps.push(receipt(
            &name,
            "incus.instance.read",
            json!({
                "status": "Running", "last_used_at": "2026-12-03T01:59:59.999Z",
            }),
        ));
        assert!(
            proxy_restart(&container, &intent, &at, &steps)
                .unwrap()
                .is_none()
        );
        steps.last_mut().unwrap().output = Some(
            json!({
                "status": "Running", "last_used_at": "2026-12-03T02:00:00.001Z",
            })
            .to_string(),
        );
        let Some(Next::Step { name, spec }) =
            proxy_restart(&container, &intent, &at, &steps).unwrap()
        else {
            panic!("expected T3 ownership read after admitted boot");
        };
        assert_eq!(name, "read-restart-proxy-t3");
        assert_eq!(spec["input"]["unit"], "t3.service");
    }

    #[test]
    fn inner_incus_read_fits_the_signed_read_window_and_waits_for_readiness() {
        let mut marker = receipt("remove-asleep-marker", "file.ensure", json!(1));
        marker.done_ms = Some(crate::engine::now_ms());
        let input = json!({
            "container": {"project": "default", "name": "example"},
            "fleet": {"guests": {"gateway": "inner-gateway", "app-dev": "inner-dev", "app-prod": "inner-prod"}},
        });
        let Next::Step { name, spec } =
            fleet(&input, &Value::Null, &[marker], &Value::Null).unwrap()
        else {
            panic!("expected an inner readiness read");
        };
        assert_eq!(name, "inner-state-gateway-0");
        assert_eq!(spec["input"]["timeout_seconds"], 2);
        assert_eq!(spec["input"]["ready"], true);
        assert_eq!(spec["optional"], true);
    }

    #[test]
    fn doctor_nodes_require_every_agent_and_one_operator_with_key() {
        let rows = |nodes: Value| json!({"body": json!({"data": nodes}).to_string()});
        let agent = json!({"name": "gateway", "agent": {"state": "online"}});
        let operator = json!({"name": "operator", "wireguard_public_key": "fixture-public-key"});
        assert!(online(&rows(json!([agent, operator])), &["gateway"]));
        assert!(!online(
            &rows(json!([agent, operator])),
            &["gateway", "app-dev"]
        ));
        assert!(!online(
            &rows(json!([agent, operator, operator])),
            &["gateway"]
        ));
    }

    #[test]
    fn started_units_are_read_twice_and_a_crash_loop_fails_the_start() {
        let container = json!({
            "units": [{"name": "web.service"}],
            "processes": [
                {"name": "orbit-process-1.service", "desired": "running"},
                {"name": "orbit-process-2.service", "desired": "stopped"}
            ],
            "clone": {"t3": {"unit": "t3-code@instance-42.service"}}
        });
        let at = json!({"instance": {"project": "instances", "name": "instance-42"}});
        let mut steps = vec![
            receipt(
                "boot-links",
                "file.read",
                json!({"state": "present", "names": ["orbit-process-1.service", "orbit-process-2.service"]}),
            ),
            receipt(
                "php-active-services",
                "systemd.unit.read",
                json!({"units": ["orbit-process-1.service", "orbit-php-fpm.service"]}),
            ),
            receipt("php-unit-0", "systemd.unit.ensure", json!({})),
            receipt("php-unit-1", "systemd.unit.ensure", json!({})),
            receipt("restart-proxy-t3", "systemd.unit.ensure", json!({})),
        ];
        assert_eq!(
            started_units(&container, &steps).unwrap(),
            [
                "web.service",
                "orbit-process-1.service",
                "orbit-php-fpm.service",
                "t3-code@instance-42.service",
            ]
        );

        // An Operation admitted before the pair keeps its single reads.
        assert!(
            stable_units(&json!({}), &container, &at, &steps)
                .unwrap()
                .is_none()
        );
        let marked = json!({"stability": true});
        let Some(Next::Step { name, spec }) =
            stable_units(&marked, &container, &at, &steps).unwrap()
        else {
            panic!("expected the first stability read");
        };
        assert_eq!(name, "stable-unit-restarts-0");
        assert_eq!(
            spec["input"],
            json!({"at": at, "unit": "web.service", "budget_ms": 5000, "stability": true})
        );

        let running = json!({"active_state": "active", "n_restarts": 0});
        for index in 0..4 {
            steps.push(receipt(
                &format!("stable-unit-restarts-{index}"),
                "systemd.unit.read",
                running.clone(),
            ));
        }
        let Some(Next::Step { name, spec }) =
            stable_units(&marked, &container, &at, &steps).unwrap()
        else {
            panic!("expected the second stability read");
        };
        assert_eq!(name, "stable-unit-stable-0");
        assert_eq!(spec["not_before_ms"], 1_500 + stability::DELAY_MS);
        for index in 0..3 {
            steps.push(receipt(
                &format!("stable-unit-stable-{index}"),
                "systemd.unit.read",
                running.clone(),
            ));
        }
        let Some(Next::Step { spec, .. }) = stable_units(&marked, &container, &at, &steps).unwrap()
        else {
            panic!("expected the T3 unit's second read");
        };
        assert_eq!(spec["input"]["template"], true);

        let mut looping = steps.clone();
        looping.push(receipt(
            "stable-unit-stable-3",
            "systemd.unit.read",
            json!({"active_state": "active", "n_restarts": 2}),
        ));
        assert!(matches!(
            stable_units(&marked, &container, &at, &looping).unwrap(),
            Some(Next::Fail(START_FAILED))
        ));
        steps.push(receipt(
            "stable-unit-stable-3",
            "systemd.unit.read",
            running,
        ));
        assert!(
            stable_units(&marked, &container, &at, &steps)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn boot_readiness_ignores_disabled_processes_and_waits_for_an_empty_job() {
        let container = json!({
            "units": [{"name": "web.service"}],
            "processes": [
                {"name": "orbit-process-1.service", "desired": "running"},
                {"name": "orbit-process-2.service", "desired": "running"}
            ]
        });
        let at = json!({"instance": {"project": "instances", "name": "instance-42"}});
        let mut steps = vec![
            receipt(
                "boot-links",
                "file.read",
                json!({"state": "present", "names": ["orbit-process-1.service"]}),
            ),
            receipt(
                "boot-unit-0-0",
                "systemd.unit.read",
                json!({"active_state": "active", "job": "21"}),
            ),
        ];
        let Some(Next::Step { name, spec }) = boot_units(&container, &at, &steps).unwrap() else {
            panic!("expected the web unit read to repeat");
        };
        assert_eq!(name, "boot-unit-0-1");
        assert_eq!(spec["input"]["unit"], "web.service");
        assert_eq!(spec["not_before_ms"], 2500);

        let settled = json!({"active_state": "active", "job": ""});
        steps.push(receipt(&name, "systemd.unit.read", settled.clone()));
        let Some(Next::Step { name, spec }) = boot_units(&container, &at, &steps).unwrap() else {
            panic!("expected the enabled Process unit to be read");
        };
        assert_eq!(spec["input"]["unit"], "orbit-process-1.service");
        steps.push(receipt(&name, "systemd.unit.read", settled));
        assert!(boot_units(&container, &at, &steps).unwrap().is_none());
    }
}
