//! Converge the shared mail endpoint, guest sockets and exact mailer assignment.
pub(crate) mod admit;
mod refresh;

use std::collections::BTreeSet;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::engine::StepRow;

use super::{
    Next,
    connection_environment::{bridge_endpoint, refresh_units},
    node_service_detach::{LXC_CONTENT, LXC_DROPIN},
};

const FAILED: &str = "instance.mail_update_failed";
const MARKER: &str = "# Managed by Orbit: development mail.\n";
const PORTS: [u16; 2] = [1025, 2525];

#[derive(Deserialize)]
struct Container {
    name: String,
    project: String,
    network: String,
    acl: String,
    bridge_cidr: String,
    bridge_admitted_at: u64,
    mail: Endpoint,
    mail_units: Vec<Unit>,
    identity: Value,
    nested_fleet: bool,
    app_account: AccountScript,
}

#[derive(Deserialize)]
struct AccountScript {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct Endpoint {
    host: std::net::Ipv4Addr,
    port: u16,
    docker: bool,
}

#[derive(Deserialize)]
struct Unit {
    name: String,
    content: String,
}

struct Resource<'a> {
    unit: &'a Unit,
    file: Value,
    changed: bool,
}

fn step(name: &str, action: &str, input: Value, observe: bool) -> Next {
    Next::Step {
        name: name.to_owned(),
        spec: json!({"action": action, "input": input, "observe": observe}),
    }
}

fn output_step(name: &str, action: &str, input: Value) -> Next {
    Next::Step {
        name: name.to_owned(),
        spec: json!({"action": action, "input": input, "receipt_expect": {}}),
    }
}

fn done(steps: &[StepRow], name: &str) -> bool {
    steps
        .iter()
        .any(|row| row.name == name && row.status == "done")
}

fn observe(steps: &[StepRow], name: &str) -> Result<Option<Value>, &'static str> {
    steps
        .iter()
        .find(|row| row.name == name && row.status == "done")
        .map(|row| serde_json::from_str(row.output.as_deref().ok_or(FAILED)?).map_err(|_| FAILED))
        .transpose()
}

fn effective(at: &Value, name: &str) -> Value {
    json!({"at": at, "unit": name, "effective": true, "budget_ms": 2000})
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn owns(unit: &Value, port: u16) -> bool {
    unit["active_state"] == "active" && unit["listen"] == format!("127.0.0.1:{port} (Stream)")
}

fn ready(unit: &Value, port: u16) -> bool {
    owns(unit, port) && unit["unit_file_state"] == "enabled"
}

fn skipped(reason: &str) -> Next {
    Next::Finish(json!({"mail": {"status": "skipped", "reason": reason, "ports": PORTS}}))
}

fn owned_fragment(row: &Value, path: &str, stock_lxc_drop_in: bool) -> bool {
    row["fragment_path"]
        .as_str()
        .is_some_and(|fragment| fragment.is_empty() || fragment == path)
        && (row["drop_in_paths"] == ""
            || (stock_lxc_drop_in
                && path.ends_with(".service")
                && row["drop_in_paths"] == LXC_DROPIN))
}

fn listeners_available(listeners: &Value, unit: &Value, port: u16) -> bool {
    if listeners["state"] == "idle" {
        return true;
    }
    let Some([listener]) = listeners["listeners"].as_array().map(Vec::as_slice) else {
        return false;
    };
    listeners["state"] == "listening"
        && owns(unit, port)
        && listener["address"] == "127.0.0.1"
        && listener["port"] == port
        && listener["init_owned"] == true
}

fn safe_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && name.len() <= 63
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
}

pub(super) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    Ok(plan(input, steps).unwrap_or_else(Next::Fail))
}

fn plan(input: &Value, steps: &[StepRow]) -> Result<Next, &'static str> {
    let container: Container =
        serde_json::from_value(input["container"].clone()).map_err(|_| FAILED)?;
    let names: BTreeSet<_> = PORTS
        .into_iter()
        .flat_map(|port| ["socket", "service"].map(|suffix| format!("orbit-mail-{port}.{suffix}")))
        .collect();
    if !safe_name(&container.name)
        || !safe_name(&container.project)
        || container.mail_units.len() != names.len()
        || container
            .mail_units
            .iter()
            .map(|unit| unit.name.clone())
            .collect::<BTreeSet<_>>()
            != names
        || container
            .mail_units
            .iter()
            .any(|unit| !unit.content.starts_with(MARKER))
    {
        return Err(FAILED);
    }
    let at = json!({"instance": {"name": container.name, "project": container.project}, "identity": container.identity});
    if input["rollback_stopping"] == true {
        return Ok(refresh::recovery(&at, steps).unwrap_or(Next::Fail(FAILED)));
    }
    let Some(proxy) = observe(steps, "check-proxy-binary")? else {
        return Ok(step(
            "check-proxy-binary",
            "file.read",
            json!({"at": at, "path": "/usr/lib/systemd/systemd-socket-proxyd", "prefix": "\u{7f}ELF"}),
            true,
        ));
    };
    if proxy["type"] != "file"
        || proxy["prefix_matches"] != true
        || proxy["mode"]
            .as_str()
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .is_none_or(|mode| mode & 0o111 == 0)
    {
        return Err("instance.host_unavailable");
    }

    let Some(drop_in) = observe(steps, "check-container-dropin")? else {
        return Ok(step(
            "check-container-dropin",
            "file.read",
            json!({"at":at,"path":LXC_DROPIN,"prefix":LXC_CONTENT}),
            true,
        ));
    };
    let stock_lxc_drop_in = drop_in["type"] == "file"
        && drop_in["uid"] == 0
        && drop_in["sha256"] == digest(LXC_CONTENT.as_bytes());
    if drop_in["state"] != "absent" && !stock_lxc_drop_in {
        return Ok(skipped("mail_unit_conflict"));
    }

    let mut resources = Vec::new();
    for unit in &container.mail_units {
        let path = format!("/etc/systemd/system/{}", unit.name);
        let key = format!("file-{}", unit.name);
        let Some(file) = observe(steps, &key)? else {
            return Ok(step(
                &key,
                "file.read",
                json!({"at": at, "path": path, "prefix": MARKER}),
                true,
            ));
        };
        if file["state"] != "absent" && (file["type"] != "file" || file["prefix_matches"] != true) {
            return Ok(skipped("mail_unit_conflict"));
        }
        if unit.name.ends_with(".service") {
            let key = format!("effective-{}", unit.name);
            let Some(service) = observe(steps, &key)? else {
                return Ok(step(
                    &key,
                    "systemd.unit.read",
                    effective(&at, &unit.name),
                    true,
                ));
            };
            if !owned_fragment(&service, &path, stock_lxc_drop_in) {
                return Ok(skipped("mail_unit_conflict"));
            }
        }
        let changed = file["sha256"] != digest(unit.content.as_bytes())
            || file["uid"] != 0
            || file["gid"] != 0
            || file["mode"] != "0644";
        resources.push(Resource {
            unit,
            file,
            changed,
        });
    }

    let mut sockets = Vec::new();
    for port in PORTS {
        let unit = format!("orbit-mail-{port}.socket");
        let key = format!("socket-{port}");
        let Some(row) = observe(steps, &key)? else {
            return Ok(step(&key, "systemd.unit.read", effective(&at, &unit), true));
        };
        let path = format!("/etc/systemd/system/{unit}");
        if !owned_fragment(&row, &path, stock_lxc_drop_in) {
            return Ok(skipped("mail_unit_conflict"));
        }
        let key = format!("listener-{port}");
        let Some(listeners) = observe(steps, &key)? else {
            return Ok(step(
                &key,
                "tcp.listen.read",
                json!({"at": at, "port": port}),
                true,
            ));
        };
        if !listeners_available(&listeners, &row, port) {
            return Ok(skipped("mail_port_in_use"));
        }

        let key = format!("link-{port}");
        let Some(link) = observe(steps, &key)? else {
            return Ok(step(
                &key,
                "file.read",
                json!({"at": at, "path": format!("/etc/systemd/system/sockets.target.wants/{unit}"), "prefix": MARKER}),
                true,
            ));
        };
        let linked = link["type"] == "symlink"
            && [path, format!("../{unit}")]
                .iter()
                .any(|target| link["link_sha256"] == digest(target.as_bytes()));
        if link["state"] != "absent" && !linked {
            return Ok(skipped("mail_unit_conflict"));
        }
        sockets.push((port, unit, linked, row));
    }

    let Some(bridge) = observe(steps, "bridge-endpoint")? else {
        let endpoint = json!({"host": container.mail.host, "port": container.mail.port, "docker": container.mail.docker});
        let mut order = bridge_endpoint(
            &container.network,
            &container.bridge_cidr,
            container.bridge_admitted_at,
            &endpoint,
        );
        order["interface"] = json!(container.network);
        return Ok(output_step(
            "bridge-endpoint",
            "incus.bridge_endpoint.ensure",
            order,
        ));
    };
    let allowed = bridge["egress_added"].as_bool().ok_or(FAILED)?;
    let Some(acl) = observe(steps, "container-acl")? else {
        return Ok(step(
            "container-acl",
            "incus.acl.read",
            json!({"project": "default", "name": container.acl, "timeout_ms": 3000}),
            true,
        ));
    };
    if acl["state"] != "present" || acl["project"] != "default" || !acl["etag"].is_string() {
        return Err(FAILED);
    }
    let wanted = json!({"action": "allow", "destination": format!("{}/32", container.mail.host), "protocol": "tcp",
        "destination_port": container.mail.port.to_string(), "state": "enabled", "description": "Orbit development SMTP"});
    let rules = acl["egress"].as_array().ok_or(FAILED)?;
    let owned = |rule: &Value| {
        rule["description"] == wanted["description"]
            && rule["action"] == "allow"
            && rule["protocol"] == "tcp"
            && rule["state"] == "enabled"
            && rule["destination"]
                .as_str()
                .and_then(|value| value.strip_suffix("/32"))
                .is_some_and(|host| host.parse::<std::net::Ipv4Addr>().is_ok())
            && rule["destination_port"]
                .as_str()
                .is_some_and(|port| port.parse::<u16>().is_ok_and(|port| port != 0))
            && ["source", "source_port", "icmp_type", "icmp_code"]
                .iter()
                .all(|key| rule[*key].is_null() || rule[*key] == "")
    };
    let mut previous: Vec<_> = rules.iter().filter(|rule| owned(rule)).cloned().collect();
    for rule in &mut previous {
        rule.as_object_mut()
            .ok_or(FAILED)?
            .retain(|_, value| value != "");
    }
    let acl_changed = previous.as_slice() != [wanted.clone()];
    if acl_changed && !done(steps, "update-container-acl") {
        let mut rules: Vec<_> = rules.iter().filter(|rule| !owned(rule)).cloned().collect();
        rules.push(wanted);
        return Ok(step(
            "update-container-acl",
            "incus.acl.ensure",
            json!({
                "project": "default", "name": container.acl, "state": "present", "timeout_ms": 3000, "etag": acl["etag"],
                "description": acl["description"], "config": acl["config"], "ingress": acl["ingress"], "egress": rules,
            }),
            false,
        ));
    }

    let directory = format!("/var/lib/orbit/instance-mail/{}", container.name);
    let path = format!("{directory}/activation.json");
    let Some(marker) = observe(steps, "read-pending")? else {
        return Ok(step(
            "read-pending",
            "file.read",
            json!({"path": path, "content": {"offset": 0, "length": 4096}}),
            true,
        ));
    };
    let mut pending = BTreeSet::<String>::new();
    if marker["state"] != "absent" {
        if marker["type"] != "file"
            || marker["uid"] != 0
            || marker["gid"] != 0
            || marker["mode"] != "0600"
            || marker["size"].as_u64().is_none_or(|size| size > 4096)
        {
            return Err(FAILED);
        }
        let bytes = STANDARD
            .decode(marker["content"]["base64"].as_str().ok_or(FAILED)?)
            .map_err(|_| FAILED)?;
        pending = serde_json::from_slice(&bytes).map_err(|_| FAILED)?;
        if !pending.is_subset(&names) {
            return Err(FAILED);
        }
    }
    pending.extend(
        resources
            .iter()
            .filter(|resource| resource.changed)
            .map(|resource| resource.unit.name.clone()),
    );
    let mut marker_revision = marker["sha256"].clone();
    if !pending.is_empty() {
        let bytes = serde_json::to_vec(&pending).map_err(|_| FAILED)?;
        marker_revision = json!(digest(&bytes));
        if marker["sha256"] != marker_revision && !done(steps, "save-pending") {
            if marker["state"] == "absent" && !done(steps, "pending-directory") {
                return Ok(step(
                    "pending-directory",
                    "file.ensure",
                    json!({"state": "directory", "path": directory,
                    "owner": {"user": "root", "group": "root", "mode": "0700"}}),
                    false,
                ));
            }
            let mut input = json!({"state": "file", "path": path, "content": {"blob": {"base64": STANDARD.encode(&bytes)}},
                "owner": {"user": "root", "group": "root", "mode": "0600"}});
            if marker["state"] == "absent" {
                input["expect_absent"] = json!(true);
            } else {
                input["from_sha256"] = marker["sha256"].clone();
            }
            return Ok(step("save-pending", "file.ensure", input, false));
        }
    }

    for resource in resources.iter().filter(|resource| resource.changed) {
        let name = &resource.unit.name;
        let key = format!("install-{name}");
        if !done(steps, &key) {
            let mut spec = json!({"state": "file", "at": at, "path": format!("/etc/systemd/system/{name}"),
                "owner": {"uid": 0, "gid": 0, "mode": "0644"}, "content": {"blob": {"base64": STANDARD.encode(&resource.unit.content)}}});
            let current = &resource.file;
            if current["state"] == "absent" {
                spec["expect_absent"] = true.into();
            } else {
                spec["from_revision"] = json!({"sha256": current["sha256"], "uid": current["uid"], "gid": current["gid"], "mode": current["mode"]});
            }
            return Ok(step(&key, "file.ensure", spec, false));
        }
    }
    if !pending.is_empty() && !done(steps, "reload-manager") {
        return Ok(step(
            "reload-manager",
            "systemd.manager.ensure",
            json!({"at": at, "reloaded": true, "force": true, "budget_ms": 4000}),
            false,
        ));
    }
    let restarts: Vec<_> = pending
        .iter()
        .filter(|name| name.ends_with(".service"))
        .collect();
    if let Some(step) = refresh_units("proxy", &at, &json!({"units": restarts}), steps)? {
        return Ok(step);
    }

    let mut enabled = false;
    for (port, name, linked, before) in &sockets {
        enabled |= !linked;
        if !linked || !ready(before, *port) {
            let key = format!("start-{port}");
            if !done(steps, &key) {
                return Ok(step(
                    &key,
                    "systemd.unit.ensure",
                    json!({"at": at, "unit": name, "strict": true, "budget_ms": 4000,
                    "enabled": !linked, "preserve_enabled": linked, "state": "running"}),
                    false,
                ));
            }
        }
        let key = format!("verify-{port}");
        let Some(after) = observe(steps, &key)? else {
            return Ok(step(&key, "systemd.unit.read", effective(&at, name), true));
        };
        if !ready(&after, *port) {
            return Err("process.target_inactive");
        }
    }
    if marker_revision.is_string() && !done(steps, "clear-pending") {
        return Ok(step(
            "clear-pending",
            "file.ensure",
            json!({"state": "absent", "path": path,
            "from_revision": {"sha256": marker_revision, "uid": 0, "gid": 0, "mode": "0600"}}),
            false,
        ));
    }

    let stage = "/srv/workspace/.env.orbit-mail";
    let Some(old) = observe(steps, "read-old-mail-stage")? else {
        return Ok(step(
            "read-old-mail-stage",
            "file.read",
            json!({"at":at,"path":stage,"prefix":"MAIL_MAILER="}),
            true,
        ));
    };
    if old["type"] == "file" && !done(steps, "clear-old-mail-stage") {
        return Ok(step(
            "clear-old-mail-stage",
            "file.ensure",
            json!({"state":"absent","at":at,"path":stage,"from_revision":refresh::revision(&old)}),
            false,
        ));
    }
    let mailer = match refresh::plan(
        &container,
        &at,
        &directory,
        &input["mail_refresh"],
        stock_lxc_drop_in,
        steps,
    )? {
        refresh::Refresh::Step(next) => return Ok(next),
        refresh::Refresh::Result(mailer) => mailer,
    };

    let applied = allowed || acl_changed || !pending.is_empty() || enabled;
    Ok(Next::Finish(
        json!({"mail": {"status": if applied { "applied" } else { "unchanged" }, "ports": PORTS},
        "mailer": mailer}),
    ))
}

crate::families::engine_handler!(handler!("instance.mail_update", self));
crate::families::local_plan!("instance.mail_update.r1");

crate::firewall_notices::activity_command!("instance:mail:update");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_accepts_only_the_verified_stock_lxc_drop_in() {
        let path = "/etc/systemd/system/orbit-mail-1025.service";
        let mut service = json!({"fragment_path":path,"drop_in_paths":LXC_DROPIN});
        assert!(owned_fragment(&service, path, true));
        assert!(!owned_fragment(&service, path, false));

        service["drop_in_paths"] = json!(format!(
            "{LXC_DROPIN} /etc/systemd/system/orbit-mail-1025.service.d/override.conf"
        ));
        assert!(!owned_fragment(&service, path, true));
    }

    #[test]
    fn catches_an_additional_foreign_socket_even_when_the_approved_socket_is_active() {
        let unit = json!({"active_state":"active","listen":"127.0.0.1:1025 (Stream)"});
        let own = json!({"address":"127.0.0.1","port":1025,"init_owned":true});
        assert!(listeners_available(
            &json!({"state":"listening","listeners":[own.clone()]}),
            &unit,
            1025
        ));
        for foreign in [
            json!({"address":"::1","port":1025,"init_owned":false}),
            json!({"address":"127.0.0.1","port":1025,"init_owned":false}),
        ] {
            assert!(!listeners_available(
                &json!({"state":"listening","listeners":[own.clone(),foreign.clone()]}),
                &unit,
                1025
            ));
            assert!(!listeners_available(
                &json!({"state":"listening","listeners":[foreign]}),
                &unit,
                1025
            ));
        }
    }
}
