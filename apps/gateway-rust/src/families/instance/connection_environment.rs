//! Sync admitted connection keys on a running development container.
use serde_json::{Value, json};

use crate::engine::StepRow;

use super::Next;

const FAILED: &str = "env.configuration_invalid";

fn step(name: &str, action: &str, input: Value, observe: bool) -> Next {
    Next::Step {
        name: name.to_owned(),
        spec: json!({"action": action, "input": input, "observe": observe}),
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

pub(super) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    Ok(plan(input, steps).unwrap_or_else(Next::Fail))
}

fn plan(input: &Value, steps: &[StepRow]) -> Result<Next, &'static str> {
    let container = &input["container"];
    let intent = &input["connection_environment"];
    let Some((project, name, acl, bridge, path)) = container["project"]
        .as_str()
        .zip(container["name"].as_str())
        .zip(container["acl"].as_str())
        .zip(container["network"].as_str())
        .zip(container["environment_file"].as_str())
        .map(|((((project, name), acl), bridge), path)| (project, name, acl, bridge, path))
    else {
        return Err(FAILED);
    };
    if !intent["proxy_environment"].is_null() {
        return Err(FAILED);
    }
    let at = json!({"instance": {"name": name, "project": project}});

    let Some(read) = observe(steps, "container-acl")? else {
        return Ok(step(
            "container-acl",
            "incus.acl.read",
            json!({"project": "default", "name": acl, "timeout_ms": 3000}),
            true,
        ));
    };
    if read["state"] != "present" || read["project"] != "default" || !read["etag"].is_string() {
        return Err("instance.container_bridge_write_failed");
    }
    let existing = read["egress"].as_array().ok_or(FAILED)?;
    let descriptions = intent["reconciled"]["descriptions"]
        .as_array()
        .ok_or(FAILED)?;
    let desired = intent["reconciled"]["egress"].as_array().ok_or(FAILED)?;
    let missing: Vec<_> = intent["egress"]
        .as_array()
        .ok_or(FAILED)?
        .iter()
        .filter(|wanted| {
            !existing.iter().any(|rule| {
                rule["action"] == "allow"
                    && rule["protocol"] == "tcp"
                    && rule["destination"] == wanted["destination"]
                    && rule["destination_port"] == wanted["destination_port"]
            })
        })
        .cloned()
        .collect();
    let owns = |rule: &Value| descriptions.contains(&rule["description"]);
    let normalize = |rules: &[Value]| -> Vec<Value> {
        rules
            .iter()
            .map(|rule| {
                let mut rule = rule.clone();
                if let Some(fields) = rule.as_object_mut() {
                    fields.retain(|_, value| value != "");
                }
                rule
            })
            .collect()
    };
    let owned: Vec<_> = existing.iter().filter(|rule| owns(rule)).cloned().collect();
    if (!missing.is_empty() || normalize(&owned) != normalize(desired))
        && !done(steps, "update-container-acl")
    {
        let rules: Vec<_> = existing
            .iter()
            .filter(|rule| !owns(rule))
            .cloned()
            .chain(missing.iter().cloned())
            .chain(desired.iter().cloned())
            .collect();
        return Ok(step(
            "update-container-acl",
            "incus.acl.ensure",
            json!({
                "project": "default", "name": acl, "state": "present", "timeout_ms": 3000, "etag": read["etag"],
                "description": read["description"], "config": read["config"], "ingress": read["ingress"], "egress": rules,
            }),
            false,
        ));
    }
    let endpoints = intent["bridge_endpoints"].as_array().ok_or(FAILED)?;
    let websocket = &intent["websocket"];
    if endpoints.is_empty() && websocket.is_null() {
        let Some(shared) = observe(steps, "bridge-acl")? else {
            return Ok(step(
                "bridge-acl",
                "incus.acl.read",
                json!({"project": "default", "name": format!("{bridge}-egress"), "timeout_ms": 3000}),
                true,
            ));
        };
        if shared["state"] != "present" || shared["project"] != "default" {
            return Err("instance.container_bridge_write_failed");
        }
    } else {
        let cidr = container["bridge_cidr"].as_str().ok_or(FAILED)?;
        let admitted_at = container["bridge_admitted_at"].as_u64().ok_or(FAILED)?;
        for (index, endpoint) in endpoints
            .iter()
            .chain(websocket.get("bridge_endpoint"))
            .enumerate()
        {
            let key = format!("bridge-endpoint-{index}");
            if !done(steps, &key) {
                return Ok(Next::Step {
                    name: key,
                    spec: json!({"action": "incus.bridge_endpoint.ensure",
                        "input": bridge_endpoint(bridge, cidr, admitted_at, endpoint), "receipt_expect": {},
                    }),
                });
            }
        }
    }

    let firewall_rules = intent["firewall"].as_array().ok_or(FAILED)?;
    for (index, rule) in firewall_rules
        .iter()
        .chain(websocket.get("firewall"))
        .enumerate()
    {
        let key = format!("allow-endpoint-{index}");
        if !done(steps, &key) {
            let mut input = json!({"action": rule["rule"], "route": rule["route"] == true || rule["route"] == "yes",
                "interface_in": rule["interface_in"], "source": rule["from_ip"], "destination": rule["to_ip"],
                "port": rule["to_port"].as_i64().map(|port| port.to_string()).map_or_else(|| rule["to_port"].clone(), |port| json!(port)),
                "protocol": rule["proto"], "comment": rule["comment"], "ensure": "present"});
            if let Some(output_interface) = rule.get("interface_out") {
                input["interface_out"] = output_interface.clone();
            }
            return Ok(step(&key, "ufw.ensure_rule", input, false));
        }
    }

    let comment = intent["websocket_comment"].as_str().ok_or(FAILED)?;
    let Some(firewall) = observe(steps, "websocket-firewall")? else {
        return Ok(step(
            "websocket-firewall",
            "ufw.rule.list",
            json!({"comment_prefix": comment}),
            true,
        ));
    };
    for (index, rule) in firewall["rules"]
        .as_array()
        .ok_or(FAILED)?
        .iter()
        .enumerate()
    {
        if rule["comment"] != comment {
            continue;
        }
        let keep = &websocket["firewall"];
        if !keep.is_null()
            && rule["source"] == keep["from_ip"]
            && rule["destination"] == keep["to_ip"]
            && rule["port"].as_str().is_some_and(|port| {
                keep["to_port"].as_str() == Some(port)
                    || port.parse::<u64>().ok() == keep["to_port"].as_u64()
            })
        {
            continue;
        }
        if rule["unaddressable"] == true {
            return Err("instance.container_bridge_write_failed");
        }
        let key = format!("withdraw-websocket-{index}");
        if !done(steps, &key) {
            let mut rule = rule.clone();
            rule["ensure"] = json!("absent");
            return Ok(step(&key, "ufw.ensure_rule", rule, false));
        }
    }

    if !done(steps, "private-host-names") {
        let names = intent["private_names"].as_array().ok_or(FAILED)?;
        let mut block =
            json!({"begin": "# BEGIN Orbit private names", "end": "# END Orbit private names"});
        if !names.is_empty() {
            let lines = names
                .iter()
                .map(|row| {
                    let host = row["host"].as_str().ok_or(FAILED)?;
                    let name = row["name"].as_str().ok_or(FAILED)?;
                    Ok(format!("{host} {name}"))
                })
                .collect::<Result<Vec<_>, &'static str>>()?;
            block["lines"] = json!(lines);
        }
        return Ok(step(
            "private-host-names",
            "file.line.ensure",
            json!({
                "path": "/etc/hosts", "at": at, "state": if names.is_empty() { "absent" } else { "present" }, "block": block,
            }),
            false,
        ));
    }

    let keys = intent["keys"].as_array().ok_or(FAILED)?;
    let mut environment =
        json!({"status": "unchanged", "written": [], "added": [], "kept": [], "unchanged": []});
    if !keys.is_empty() {
        let Some(report) = observe(steps, "edit-environment")? else {
            let digest = intent["lines_sha256"].as_str().ok_or(FAILED)?;
            return Ok(Next::Step {
                name: "edit-environment".to_owned(),
                spec: json!({
                    "action": "dotenv.ensure", "input": {"at": at, "path": path, "content": {"blob": {"sha256": digest}}},
                    "receipt_expect": {},
                }),
            });
        };
        if !matches!(report["status"].as_str(), Some("changed" | "unchanged"))
            || !["written", "added", "kept", "unchanged"]
                .iter()
                .all(|key| report[*key].is_array())
        {
            return Err(FAILED);
        }
        environment = report;
    }
    let mut restarted = json!([]);
    if environment["status"] == "changed" {
        let refresh = &intent["refresh"];
        if let Some(pending) = refresh_units("environment", &at, refresh, steps)? {
            return Ok(pending);
        }
        restarted = refresh["units"].clone();
    }
    Ok(Next::Finish(json!({"environment": environment,
        "network": {"egress_added": missing.len(), "firewall": firewall_rules.len()}, "restarted": restarted})))
}

pub(super) fn bridge_endpoint(
    network: &str,
    cidr: &str,
    admitted_at: u64,
    endpoint: &Value,
) -> Value {
    json!({
        "project": "default", "acl": format!("{network}-egress"), "source": cidr,
        "generation_prefix": "orbit:endpoint:", "lock_path": "/var/lib/orbit/instance-bridge/writer.lock",
        "record_directory": "/var/lib/orbit/instance-bridge/endpoints",
        "endpoint": {"host": endpoint["host"], "port": endpoint["port"], "docker": endpoint["docker"], "admitted_at": admitted_at},
    })
}

/// The public refresh result retains every admitted unit name even if try-restart leaves a stopped unit stopped.
pub(super) fn refresh_units(
    label: &str,
    at: &Value,
    refresh: &Value,
    steps: &[StepRow],
) -> Result<Option<Next>, &'static str> {
    let cache = format!("{label}-clear-cache");
    if let Some(php) = refresh["php"].as_str().filter(|_| !done(steps, &cache)) {
        let application = refresh["application"].as_str().ok_or(FAILED)?;
        return Ok(Some(step(
            &cache,
            "laravel.config.clear",
            json!({"at": at, "application": application, "php": php, "user": "www-data", "timeout_seconds": 10}),
            false,
        )));
    }
    for (index, unit) in refresh["units"]
        .as_array()
        .ok_or(FAILED)?
        .iter()
        .enumerate()
    {
        let unit = unit.as_str().ok_or(FAILED)?;
        let key = format!("{label}-read-{index}");
        let Some(before) = observe(steps, &key)? else {
            return Ok(Some(step(
                &key,
                "systemd.unit.read",
                json!({"at": at, "unit": unit, "effective": true, "budget_ms": 2000}),
                true,
            )));
        };
        let key = format!("{label}-restart-{index}");
        if before["active_state"] == "active" && !done(steps, &key) {
            let invocation = before["invocation_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or(FAILED)?;
            return Ok(Some(step(
                &key,
                "systemd.unit.ensure",
                json!({"at": at, "unit": unit,
                "enabled": false, "budget_ms": 4000, "try_restart": true, "from_invocation": invocation}),
                false,
            )));
        }
    }
    Ok(None)
}

crate::families::engine_handler!(handler!("instance.connection_environment", self));
crate::families::local_plan!("instance.connection_environment.r1");
