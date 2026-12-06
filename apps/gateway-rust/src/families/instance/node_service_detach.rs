//! Withdraw a local Node service without starting any retained proxy service.
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::engine::StepRow;

use super::Next;

const FAILED: &str = "instance.node_service_apply_failed";
const UNIT_CONFLICT: &str = "instance.node_service_unit_conflict";
const PORT_IN_USE: &str = "instance.node_service_port_in_use";
const INACTIVE: &str = "process.target_inactive";
const MARKER: &str = "# Managed by Orbit: attached Node service.\n";
pub(super) const LXC_DROPIN: &str = "/run/systemd/system/service.d/zzz-lxc-service.conf";
pub(super) const LXC_CONTENT: &str = concat!(
    "[Service]\nProcSubset=all\nProtectProc=default\nProtectControlGroups=no\n",
    "ProtectKernelTunables=no\nNoNewPrivileges=no\nLoadCredential=\n",
    "PrivateNetwork=no\nImportCredential=\n",
);

#[derive(Deserialize)]
struct Container {
    name: String,
    project: String,
    acl: String,
    node_services: Vec<Endpoint>,
    node_service_removed_ports: Vec<u16>,
    node_service_withdraw: bool,
}

#[derive(Deserialize)]
struct Endpoint {
    host: Ipv4Addr,
    port: u16,
    docker: bool,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    units: BTreeSet<String>,
    removed: BTreeSet<u16>,
}

struct Unit {
    name: String,
    port: u16,
    content: Option<String>,
    file: Value,
    effective: Value,
}

impl Unit {
    fn path(&self) -> String {
        format!("/etc/systemd/system/{}", self.name)
    }

    fn socket(&self) -> bool {
        self.name.ends_with(".socket")
    }

    fn present(&self) -> bool {
        self.file["state"] == "present"
    }

    fn changes(&self) -> bool {
        self.content.as_ref().is_some_and(|content| {
            self.file["sha256"] != digest(content.as_bytes())
                || self.file["uid"] != 0
                || self.file["gid"] != 0
                || self.file["mode"] != "0644"
        })
    }
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn units(container: &Container) -> Result<Vec<Unit>, &'static str> {
    let mut listeners = BTreeMap::new();
    for target in &container.node_services {
        if !target.docker
            || target.port == 0
            || listeners
                .insert(target.port, Some(target.host))
                .is_some_and(|host| host != Some(target.host))
        {
            return Err(FAILED);
        }
    }
    for port in &container.node_service_removed_ports {
        if *port == 0 {
            return Err(FAILED);
        }
        listeners.entry(*port).or_insert(None);
    }
    let mut units = Vec::new();
    for (port, host) in listeners {
        let base = format!("orbit-node-service-{port}");
        let socket = host.map(|_| format!(
            "{MARKER}[Unit]\nDescription=Orbit attached Node service {port}\n[Socket]\nListenStream=127.0.0.1:{port}\nNoDelay=true\n[Install]\nWantedBy=sockets.target\n"
        ));
        let service = host.map(|host| format!(
            "{MARKER}[Unit]\nDescription=Orbit attached Node service proxy {port}\nRequires={base}.socket\nAfter=network.target\n[Service]\nExecStart=/usr/lib/systemd/systemd-socket-proxyd --connections-max=256 {host}:{port}\nPrivateTmp=true\nNoNewPrivileges=true\nDynamicUser=yes\n"
        ));
        for (suffix, content) in [("socket", socket), ("service", service)] {
            units.push(Unit {
                name: format!("{base}.{suffix}"),
                port,
                content,
                file: Value::Null,
                effective: Value::Null,
            });
        }
    }
    Ok(units)
}

fn step(name: &str, action: &str, input: Value, observe: bool) -> Next {
    Next::Step {
        name: name.to_owned(),
        spec: json!({"action": action, "input": input, "observe": observe}),
    }
}

fn result<'a>(steps: &'a [StepRow], name: &str) -> Option<&'a str> {
    steps
        .iter()
        .find(|row| row.name == name && row.status == "done")?
        .output
        .as_deref()
}

fn observed(steps: &[StepRow], name: &str) -> Result<Option<Value>, &'static str> {
    result(steps, name)
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| FAILED)
}

fn effective(at: &Value, unit: &Unit) -> Value {
    json!({"at": at, "unit": unit.name, "effective": true, "budget_ms": 2000})
}

fn socket_owns(value: &Value, port: u16) -> bool {
    value["active_state"] == "active" && value["listen"] == format!("127.0.0.1:{port} (Stream)")
}

fn socket_ready(value: &Value, port: u16) -> bool {
    socket_owns(value, port) && value["unit_file_state"] == "enabled"
}

fn revision(file: &Value) -> Value {
    json!({"sha256": file["sha256"], "uid": file["uid"], "gid": file["gid"], "mode": file["mode"]})
}

fn acl_change(container: &Container, acl: &Value) -> Result<Option<Value>, &'static str> {
    if acl["state"] != "present" || acl["project"] != "default" || !acl["etag"].is_string() {
        return Err(FAILED);
    }
    let old = acl["egress"].as_array().ok_or(FAILED)?;
    let owned = |rule: &Value| {
        rule["description"]
            .as_str()
            .is_some_and(|name| name.starts_with("Orbit Node service:"))
    };
    let desired: Vec<Value> = container.node_services.iter().map(|target| (target.host, target.port))
        .collect::<BTreeSet<_>>().into_iter()
        .map(|(host, port)| json!({"action": "allow", "destination": format!("{host}/32"), "protocol": "tcp",
            "destination_port": port.to_string(), "state": "enabled", "description": format!("Orbit Node service:{port}")}))
        .collect();
    let canonical = |rule: &Value| {
        let mut rule = rule.clone();
        if let Some(fields) = rule.as_object_mut() {
            fields.retain(|_, value| value != "");
        }
        rule.to_string()
    };
    if old
        .iter()
        .filter(|rule| owned(rule))
        .map(canonical)
        .collect::<BTreeSet<_>>()
        == desired.iter().map(canonical).collect::<BTreeSet<_>>()
        && old.iter().filter(|rule| owned(rule)).count() == desired.len()
    {
        return Ok(None);
    }
    let egress: Vec<_> = old
        .iter()
        .filter(|rule| !owned(rule))
        .cloned()
        .chain(desired)
        .collect();
    Ok(Some(
        json!({"project": "default", "name": container.acl, "state": "present", "timeout_ms": 3000,
        "etag": acl["etag"], "description": acl["description"], "config": acl["config"], "ingress": acl["ingress"], "egress": egress}),
    ))
}

fn pending_work(file: &Value) -> Result<Pending, &'static str> {
    if file["state"] == "absent" {
        return Ok(Pending::default());
    }
    if file["type"] != "file"
        || file["uid"] != 0
        || file["gid"] != 0
        || file["mode"] != "0600"
        || file["size"].as_u64().is_none_or(|size| size > 4096)
    {
        return Err(FAILED);
    }
    let bytes = STANDARD
        .decode(file["content"]["base64"].as_str().ok_or(FAILED)?)
        .map_err(|_| FAILED)?;
    serde_json::from_slice(&bytes).map_err(|_| FAILED)
}

pub(super) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    Ok(plan(input, steps).unwrap_or_else(Next::Fail))
}

fn plan(input: &Value, steps: &[StepRow]) -> Result<Next, &'static str> {
    let container: Container =
        serde_json::from_value(input["container"].clone()).map_err(|_| FAILED)?;
    if !container.node_service_withdraw
        || container.node_service_removed_ports.len() != 1
        || !valid_name(&container.name)
        || !valid_name(&container.project)
        || !valid_name(&container.acl)
        || container.node_services.len() > 16
        || input["container"]["node_service_removed_hosts"].is_array()
    {
        return Err(FAILED);
    }
    let at = json!({"instance": {"name": container.name, "project": container.project}});
    let mut units = units(&container)?;
    if units.iter().any(|unit| unit.content.is_some())
        && result(steps, "check-proxy-binary").is_none()
    {
        return Ok(Next::Step {
            name: "check-proxy-binary".to_owned(),
            spec: json!({
                "action": "file.read", "input": {"at": at, "path": "/usr/lib/systemd/systemd-socket-proxyd"},
                "expect": {"state": "present", "type": "file", "execute": true},
            }),
        });
    }

    for unit in &mut units {
        let key = format!("file-{}", unit.name);
        let Some(file) = observed(steps, &key)? else {
            return Ok(step(
                &key,
                "file.read",
                json!({"at": at, "path": unit.path(), "prefix": MARKER}),
                true,
            ));
        };
        if file["state"] != "absent" && (file["type"] != "file" || file["prefix_matches"] != true) {
            return Err(UNIT_CONFLICT);
        }
        unit.file = file;
        let key = format!("unit-{}", unit.name);
        let Some(observation) = observed(steps, &key)? else {
            return Ok(step(&key, "systemd.unit.read", effective(&at, unit), true));
        };
        let fragment = observation["fragment_path"].as_str().ok_or(FAILED)?;
        let drop_ins = observation["drop_in_paths"].as_str().ok_or(FAILED)?;
        if (!fragment.is_empty() && fragment != unit.path())
            || drop_ins
                .split_ascii_whitespace()
                .any(|path| path != LXC_DROPIN)
        {
            return Err(UNIT_CONFLICT);
        }
        if !drop_ins.is_empty() {
            let Some(drop_in) = observed(steps, "check-container-dropin")? else {
                return Ok(step(
                    "check-container-dropin",
                    "file.read",
                    json!({"at": at, "path": LXC_DROPIN, "prefix": LXC_CONTENT}),
                    true,
                ));
            };
            if drop_in["type"] != "file"
                || drop_in["uid"] != 0
                || drop_in["sha256"] != digest(LXC_CONTENT.as_bytes())
            {
                return Err(UNIT_CONFLICT);
            }
        }
        unit.effective = observation;
    }

    for unit in units
        .iter()
        .filter(|unit| unit.socket() && unit.content.is_some())
    {
        let key = format!("listeners-{}", unit.port);
        let Some(listeners) = observed(steps, &key)? else {
            return Ok(step(
                &key,
                "tcp.listen.read",
                json!({"at": at, "port": unit.port}),
                true,
            ));
        };
        if listeners["state"] != "idle" && !socket_owns(&unit.effective, unit.port) {
            return Err(PORT_IN_USE);
        }
    }
    let Some(acl) = observed(steps, "read-acl")? else {
        return Ok(step(
            "read-acl",
            "incus.acl.read",
            json!({"project": "default", "name": container.acl, "timeout_ms": 3000}),
            true,
        ));
    };
    let acl_change = acl_change(&container, &acl)?;
    if let Some(input) = acl_change
        .as_ref()
        .filter(|_| result(steps, "update-acl").is_none())
    {
        return Ok(step("update-acl", "incus.acl.ensure", input.clone(), false));
    }

    let directory = format!("/var/lib/orbit/instance-node-services/{}", container.name);
    let path = format!("{directory}/activation.json");
    let Some(marker) = observed(steps, "read-pending")? else {
        return Ok(step(
            "read-pending",
            "file.read",
            json!({"path": path, "content": {"offset": 0, "length": 4096}}),
            true,
        ));
    };
    let mut pending = pending_work(&marker)?;
    pending.units.retain(|name| {
        units
            .iter()
            .any(|unit| unit.content.is_some() && &unit.name == name)
    });
    pending.units.extend(
        units
            .iter()
            .filter(|unit| unit.changes())
            .map(|unit| unit.name.clone()),
    );
    pending.removed.extend(
        units
            .iter()
            .filter(|unit| unit.content.is_none() && unit.present())
            .map(|unit| unit.port),
    );
    let pending_needed = !pending.units.is_empty() || !pending.removed.is_empty();
    let bytes = serde_json::to_vec(&json!({"units": pending.units, "removed": pending.removed}))
        .map_err(|_| FAILED)?;
    let mut marker_revision = marker["sha256"].clone();
    if pending_needed {
        marker_revision = json!(digest(&bytes));
        if marker["sha256"] != marker_revision && result(steps, "save-pending").is_none() {
            if marker["state"] == "absent" && result(steps, "pending-directory").is_none() {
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

    for unit in units.iter().filter(|unit| {
        unit.content.is_none()
            && units
                .iter()
                .any(|other| other.port == unit.port && other.present())
    }) {
        let key = format!("stop-{}", unit.name);
        if result(steps, &key).is_none() {
            return Ok(step(
                &key,
                "systemd.unit.ensure",
                json!({"at": at, "unit": unit.name, "strict": true, "budget_ms": 4000,
                "enabled": false, "preserve_enabled": !unit.socket(), "state": "stopped", "reset_failed": true}),
                false,
            ));
        }
    }
    for unit in &units {
        let key = format!("update-{}", unit.name);
        let mut input = match (unit.content.as_ref(), unit.changes(), unit.present()) {
            (Some(content), true, _) => json!({"state": "file", "at": at, "path": unit.path(),
                "owner": {"uid": 0, "gid": 0, "mode": "0644"}, "content": {"blob": {"base64": STANDARD.encode(content)}}}),
            (None, _, true) => json!({"state": "absent", "at": at, "path": unit.path()}),
            _ => continue,
        };
        if result(steps, &key).is_none() {
            if unit.present() {
                input["from_revision"] = revision(&unit.file);
            } else {
                input["expect_absent"] = json!(true);
            }
            return Ok(step(&key, "file.ensure", input, false));
        }
    }
    let failed = |unit: &&Unit| unit.effective["active_state"] == "failed";
    if (pending_needed || units.iter().any(|unit| failed(&unit)))
        && result(steps, "reload-manager").is_none()
    {
        return Ok(step(
            "reload-manager",
            "systemd.manager.ensure",
            json!({"at": at, "reloaded": true, "force": true, "budget_ms": 4000}),
            false,
        ));
    }
    for unit in units.iter().filter(failed) {
        let key = format!("reset-{}", unit.name);
        if result(steps, &key).is_none() {
            return Ok(step(
                &key,
                "systemd.unit.ensure",
                json!({"at": at, "unit": unit.name, "strict": true, "budget_ms": 4000,
                "enabled": false, "preserve_enabled": true, "reset_failed": true}),
                false,
            ));
        }
    }
    for unit in units
        .iter()
        .filter(|unit| !unit.socket() && pending.units.contains(&unit.name))
    {
        let read = format!("read-running-{}", unit.name);
        let Some(observation) = observed(steps, &read)? else {
            return Ok(step(&read, "systemd.unit.read", effective(&at, unit), true));
        };
        let key = format!("try-restart-{}", unit.name);
        if observation["active_state"] == "active" && result(steps, &key).is_none() {
            let invocation = observation["invocation_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or(FAILED)?;
            return Ok(step(
                &key,
                "systemd.unit.ensure",
                json!({"at": at, "unit": unit.name, "budget_ms": 4000, "enabled": false,
                "try_restart": true, "from_invocation": invocation}),
                false,
            ));
        }
    }
    let mut socket_drift = false;
    for unit in units
        .iter()
        .filter(|unit| unit.socket() && unit.content.is_some())
    {
        if !socket_ready(&unit.effective, unit.port) {
            socket_drift = true;
            let key = format!("enable-{}", unit.name);
            if result(steps, &key).is_none() {
                return Ok(step(
                    &key,
                    "systemd.unit.ensure",
                    json!({"at": at, "unit": unit.name, "budget_ms": 4000,
                    "strict": true, "enabled": true, "state": "running"}),
                    false,
                ));
            }
        }
        let key = format!("verify-{}", unit.name);
        let Some(observation) = observed(steps, &key)? else {
            return Ok(step(&key, "systemd.unit.read", effective(&at, unit), true));
        };
        if !socket_ready(&observation, unit.port) {
            return Err(INACTIVE);
        }
    }
    for unit in units
        .iter()
        .filter(|unit| unit.socket() && unit.content.is_none())
    {
        let key = format!("verify-listeners-{}", unit.port);
        let Some(listeners) = observed(steps, &key)? else {
            return Ok(step(
                &key,
                "tcp.listen.read",
                json!({"at": at, "port": unit.port}),
                true,
            ));
        };
        if listeners["state"] != "idle" {
            return Err(PORT_IN_USE);
        }
    }
    if marker_revision.is_string() && result(steps, "clear-pending").is_none() {
        return Ok(step(
            "clear-pending",
            "file.ensure",
            json!({"state": "absent", "path": path,
            "from_revision": {"sha256": marker_revision, "uid": 0, "gid": 0, "mode": "0600"}}),
            false,
        ));
    }
    let ports: BTreeSet<_> = container
        .node_services
        .iter()
        .map(|endpoint| endpoint.port)
        .collect();
    Ok(Next::Finish(json!({"node_services": {
        "status": if acl_change.is_some() || pending_needed || socket_drift { "applied" } else { "unchanged" }, "ports": ports,
    }})))
}

fn valid_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && name.len() <= 63
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
}

crate::families::engine_handler!(handler!("instance.node_service_detach", self));
crate::families::local_plan!("instance.node_service_detach.r1");

#[cfg(test)]
mod tests {
    use super::*;

    fn container() -> Container {
        serde_json::from_value(json!({
            "name": "instance-1", "project": "copies", "acl": "instance-1", "node_service_withdraw": true,
            "node_service_removed_ports": [8001],
            "node_services": [{"host": "10.0.0.1", "port": 8002, "docker": true}],
        })).unwrap()
    }

    #[test]
    fn selected_port_is_deleted_only_when_no_sibling_uses_it() {
        let mut input = container();
        let observed = units(&input).unwrap();
        assert_eq!(observed.len(), 4);
        assert!(
            observed
                .iter()
                .filter(|unit| unit.port == 8001)
                .all(|unit| unit.content.is_none())
        );
        input.node_service_removed_ports = vec![8002];
        let observed = units(&input).unwrap();
        assert_eq!(observed.len(), 2);
        assert!(observed.iter().all(|unit| unit.content.is_some()));
    }

    #[test]
    fn scoped_acl_update_preserves_unrelated_rules_and_reuses_the_read_revision() {
        let input = container();
        let unrelated =
            json!({"action": "drop", "state": "enabled", "description": "Foreign rule"});
        let held = json!({
            "state": "present", "project": "default", "etag": "revision-1", "description": "description",
            "config": {}, "ingress": [], "egress": [unrelated, {
                "action": "allow", "state": "enabled", "description": "Orbit Node service:8001",
                "destination": "10.0.0.1/32", "protocol": "tcp", "destination_port": "8001",
            }],
        });
        let proposed = acl_change(&input, &held).unwrap().unwrap();
        assert_eq!(proposed["etag"], "revision-1");
        assert_eq!(proposed["egress"][0], unrelated);
        assert_eq!(
            proposed["egress"][1]["description"],
            "Orbit Node service:8002"
        );
        let mut observed = held;
        observed["egress"] = proposed["egress"].clone();
        assert!(acl_change(&input, &observed).unwrap().is_none());
    }
}
