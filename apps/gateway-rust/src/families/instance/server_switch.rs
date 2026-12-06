//! Receipt plan for the T3-to-Conn switch of an admitted development Instance.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Next;
use crate::engine::{StepRow, fail, now_ms};

const BUSY: &str = "instance.container_server_busy";
const FAILED: &str = "instance.container_server_switch_failed";
const VERSION: &str = "instance.container_server_version_mismatch";
const UNIT: &str = "t3.service";

pub(super) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    let container = &input["container"];
    let project = text(container, "project")?;
    let instance = text(container, "name")?;
    let at = json!({"instance": {"project": project, "name": instance}});
    let Some(state) = output(steps, "container")? else {
        return Ok(step(
            "container",
            "incus.instance.read",
            json!({
                "project": project, "name": instance, "timeout_seconds": 5,
            }),
            json!({"observe": true, "observe_keys": {"config": []}}),
        ));
    };
    let stopped = state["status"] == "Stopped";
    if !stopped && state["status"] != "Running" {
        return Ok(Next::Fail("instance.container_not_running"));
    }
    let mut version = None;
    let mut guard = None;
    if !stopped {
        let Some(processes) = output(steps, "server-processes")? else {
            return Ok(if find(steps, "server-processes").is_some() {
                Next::Fail(BUSY)
            } else {
                step(
                    "server-processes",
                    "systemd.unit.read",
                    json!({
                        "at": at, "unit": UNIT, "budget_ms": 15000, "processes": true,
                    }),
                    json!({"observe": true, "optional": true}),
                )
            });
        };
        let Some(observation) = idle(&processes) else {
            return Ok(Next::Fail(BUSY));
        };
        guard = Some(observation);
        let Some(agent) = output(steps, "server-account")? else {
            return Ok(step(
                "server-account",
                "account.read",
                json!({"at": at, "user": "agent"}),
                json!({"observe": true}),
            ));
        };
        if agent["state"] != "present"
            || agent["user"] != "agent"
            || agent["home"] != "/home/agent"
            || agent["uid"].as_u64().is_none_or(|uid| uid == 0)
            || agent["gid"].as_u64().is_none_or(|gid| gid == 0)
        {
            return Ok(Next::Fail(FAILED));
        }
        let Some(program) = output(steps, "server-version")? else {
            return Ok(step(
                "server-version",
                "program.version.read",
                json!({
                    "at": at, "path": text(input, "program")?, "trusted_root": "/opt/orbit-agent",
                    "uid": agent["uid"], "gid": agent["gid"], "home": agent["home"], "budget_seconds": 5,
                }),
                json!({"observe": true}),
            ));
        };
        version = contract_version(text(input, "version_pattern")?, text(&program, "version")?);
        if version.is_none() {
            return Ok(Next::Fail(VERSION));
        }
    }

    let drop_in = &input["drop_in"];
    let path = text(drop_in, "path")?;
    let (parent, _) = path.rsplit_once('/').ok_or_else(invalid)?;
    let ensure = |name, mut body: Value| {
        if stopped {
            body["require_stopped"] = json!(true);
        }
        step(name, "file.ensure", body, json!({}))
    };
    if !done(steps, "switch-directory") {
        return Ok(ensure(
            "switch-directory",
            json!({
                "state": "directory", "path": parent, "at": at,
                "owner": {"uid": 0, "gid": 0, "mode": "0755"},
            }),
        ));
    }
    if !done(steps, "switch-drop-in") {
        return Ok(ensure(
            "switch-drop-in",
            json!({
                "state": "file", "path": path, "at": at, "owner": {"uid": 0, "gid": 0, "mode": text(drop_in, "mode")?},
                "content": {"blob": {"content": text(drop_in, "content")?}},
            }),
        ));
    }
    if stopped {
        return Ok(Next::Finish(
            json!({"container_server": "conn", "switch": "deferred"}),
        ));
    }
    if !done(steps, "reload-server-manager") {
        return Ok(step(
            "reload-server-manager",
            "systemd.manager.ensure",
            json!({
                "at": at, "reloaded": true, "force": true, "budget_ms": 10000,
            }),
            json!({}),
        ));
    }
    let Some((invocation, members)) = guard else {
        return Ok(Next::Fail(BUSY));
    };
    let Some(restarted) = find(steps, "restart-server") else {
        return Ok(step(
            "restart-server",
            "systemd.unit.restart",
            json!({"at": at, "unit": UNIT, "budget_ms": 100000,
                "expect_invocation": invocation, "expect_members": members,
            }),
            json!({"receipt_expect": {}, "optional": true}),
        ));
    };
    if restarted.status != "done" {
        return Ok(Next::Fail(FAILED));
    }
    let started = restarted.done_ms.ok_or_else(invalid)?;
    let timeout = input["import_seconds"]
        .as_i64()
        .filter(|seconds| (1..=600).contains(seconds))
        .ok_or_else(invalid)?;
    let deadline = started.saturating_add(timeout * 1000);
    let version = version.ok_or_else(invalid)?;
    for attempt in 0..=timeout {
        let name = format!("descriptor-{attempt}");
        let Some(known) = find(steps, &name) else {
            let at_now = now_ms();
            if deadline <= at_now {
                break;
            }
            let port = input["t3_port"]
                .as_u64()
                .filter(|port| (1..=65535).contains(port))
                .ok_or_else(invalid)?;
            let previous =
                find(steps, &format!("descriptor-{}", attempt - 1)).and_then(|step| step.done_ms);
            return Ok(step(
                &name,
                "http.probe",
                json!({
                    "at": at, "url": format!("http://127.0.0.1:{port}/.well-known/t3/environment"),
                    "budget_ms": (deadline - at_now).clamp(1000, 2000), "answer": "body",
                }),
                json!({"observe": true, "optional": true, "not_before_ms": previous.map(|at| at + 1000)}),
            ));
        };
        if known.status == "done" {
            let matched = output(steps, &name)?
                .and_then(|output| serde_json::from_str::<Value>(output["body"].as_str()?).ok())
                .is_some_and(|body| body["serverVersion"] == version);
            return Ok(if matched {
                Next::Finish(
                    json!({"container_server": "conn", "switch": "switched", "server_version": version}),
                )
            } else {
                Next::Fail(VERSION)
            });
        }
    }
    Ok(Next::Fail("instance.t3_unready"))
}

#[derive(Deserialize)]
struct Process {
    pid: u32,
    ppid: u32,
    sid: u32,
    tty: String,
    comm: String,
}

fn idle(value: &Value) -> Option<(String, Vec<u32>)> {
    let invocation = value["invocation_id"].as_str()?.to_owned();
    if invocation.len() != 32
        || !invocation
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        || invocation.bytes().all(|byte| byte == b'0')
    {
        return None;
    }
    let main = u32::try_from(value["main_pid"].as_u64()?)
        .ok()
        .filter(|id| *id != 0)?;
    let members: Vec<Process> = serde_json::from_value(value["processes"].clone()).ok()?;
    let processes: BTreeMap<_, _> = members
        .iter()
        .map(|process| (process.pid, process))
        .collect();
    if members.len() != processes.len() || members.len() > 256 || processes.contains_key(&0) {
        return None;
    }
    let server = processes.get(&main)?;
    let hosts: BTreeSet<_> = members
        .iter()
        .filter(|process| {
            server.comm == "conn-server"
                && process.ppid == main
                && process.tty == "?"
                && process.comm == "MainThread"
        })
        .map(|process| process.pid)
        .collect();
    let providers: BTreeSet<_> = members
        .iter()
        .filter(|process| {
            (process.ppid == main || hosts.contains(&process.ppid))
                && process.tty == "?"
                && matches!(process.comm.as_str(), "claude" | "codex")
        })
        .map(|process| process.pid)
        .collect();
    let sessions: BTreeSet<_> = providers
        .iter()
        .filter(|pid| processes[pid].comm == "claude")
        .copied()
        .collect();
    members
        .iter()
        .all(|process| {
            process.pid == main
                || (process.tty == "?"
                    && (providers.contains(&process.pid)
                        || (process.ppid == main
                            && (hosts.contains(&process.pid)
                                || matches!(process.comm.as_str(), "t3-resource-mon" | "git")))
                        || (sessions.contains(&process.sid)
                            && processes.contains_key(&process.ppid))))
        })
        .then(|| (invocation, processes.keys().copied().collect()))
}

fn contract_version(pattern: &str, version: &str) -> Option<String> {
    let regex = pcre2::bytes::Regex::new(pattern).ok()?;
    let captures = regex.captures(version.as_bytes()).ok()??;
    let version = std::str::from_utf8(captures.get(1)?.as_bytes()).ok()?;
    (!version.is_empty()).then(|| version.to_owned())
}

fn invalid() -> laravel::Error {
    fail("instance.server_switch_plan_invalid")
}

fn text<'a>(value: &'a Value, key: &str) -> laravel::Result<&'a str> {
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

fn step(name: &str, action: &str, input: Value, mut spec: Value) -> Next {
    spec["action"] = json!(action);
    spec["input"] = input;
    Next::Step {
        name: name.into(),
        spec,
    }
}

crate::families::engine_handler!(handler!("instance.server_switch", self));
crate::families::local_plan!("instance.server_switch.r1");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_headless_providers_and_expected_children_allow_a_switch() {
        let row = |pid, ppid, sid, tty, comm| json!({"pid": pid, "ppid": ppid, "sid": sid, "tty": tty, "comm": comm});
        let mut observation = json!({
            "main_pid": 8, "invocation_id": "0123456789abcdef0123456789abcdef",
            "processes": [
                row(8, 1, 8, "?", "t3"), row(10, 8, 10, "?", "claude"),
                row(12, 10, 10, "?", "node"), row(11, 8, 8, "?", "git"),
            ],
        });
        assert_eq!(idle(&observation).unwrap().1, [8, 10, 11, 12]);
        observation["processes"][2]["tty"] = json!("pts/0");
        assert!(idle(&observation).is_none());
        observation["processes"][2]["tty"] = json!("?");
        observation["processes"][1]["comm"] = json!("codex");
        assert!(idle(&observation).is_none());
        observation["processes"][2]["ppid"] = json!(999);
        assert!(idle(&observation).is_none());
    }

    #[test]
    fn captures_the_t3_contract_version_from_the_pinned_program_output() {
        let pattern = r"^conn-server \S+ \(T3 server (\d+\.\d+\.\d+) contract\b";
        assert_eq!(
            contract_version(pattern, "conn-server 0.7.0 (T3 server 0.4.4 contract)"),
            Some("0.4.4".into())
        );
        assert!(contract_version(pattern, "t3 v0.4.4").is_none());
    }
}
