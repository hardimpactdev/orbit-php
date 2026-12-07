//! A clone may install disabled, stopped host Processes and Node timers after its environment is ready.

use orbit_executor_core::action::Action;
use serde_json::{Value, json};

use crate::route_engine::{self, Outputs, Step, observation, owner, text};

const OWNERSHIP: &str = "member-ownership-check";
const RELOAD: &str = "member-manager-reload";
const VERIFIED: &str = "member-install-check";
const UNIT_BUDGET: i64 = 10_000;

pub(super) const CONFLICT: &str = "instance.clone_member_conflict";
pub(super) const STATE_MISMATCH: &str = "instance.clone_member_state_mismatch";

struct Member<'a> {
    key: &'a str,
    id: &'a str,
    value: &'a Value,
    process: bool,
}

impl<'a> Member<'a> {
    fn parse(key: &'a str, value: &'a Value) -> laravel::Result<Self> {
        let (kind, id) = key.split_once('-').ok_or_else(super::invalid)?;
        let process = match kind {
            "process" if id.parse::<u64>().is_ok_and(|id| id > 0) => true,
            "schedule" if valid_uuid(id) => false,
            _ => return Err(super::invalid()),
        };
        let member = Self {
            key,
            id,
            value,
            process,
        };
        let units = value["units"].as_object().ok_or_else(super::invalid)?;
        if units.len() != if process { 1 } else { 2 } {
            return Err(super::invalid());
        }
        for part in member.parts() {
            let name = text(member.unit(part), "name")?;
            let valid = if process {
                name.strip_prefix(&format!("orbit-process-{id}-"))
                    .and_then(|name| name.strip_suffix(".service"))
                    .is_some_and(|name| {
                        !name.is_empty()
                            && name.bytes().all(|byte| {
                                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                            })
                    })
            } else {
                name == format!("orbit-schedule-{id}.{part}")
            };
            if !valid || name.len() > 200 {
                return Err(super::invalid());
            }
        }
        Ok(member)
    }

    fn parts(&self) -> &'static [&'static str] {
        if self.process {
            &["service"]
        } else {
            &["service", "timer"]
        }
    }

    fn unit(&self, part: &str) -> &Value {
        &self.value["units"][part]
    }

    fn marker(&self) -> String {
        let kind = if self.process { "Process" } else { "Schedule" };
        format!("X-Orbit-{kind}-ID={}", self.id)
    }

    fn folder(&self) -> String {
        format!("/etc/orbit/processes/{}", self.id)
    }

    fn environment(&self) -> laravel::Result<Option<(&str, &str)>> {
        let env = &self.value["environment"];
        if env.is_null() {
            return Ok(None);
        }
        let path = text(env, "path")?;
        let prefix = format!("{}/", self.folder());
        if !self.process || !path.strip_prefix(&prefix).is_some_and(env_name) {
            return Err(super::invalid());
        }
        Ok(Some((path, digest(env)?)))
    }

    fn step(&self, what: &str) -> String {
        format!("member-{}-{what}", self.key)
    }

    fn static_unit(&self, part: &str) -> bool {
        !self.process && part == "service"
    }
}

fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                hex_digit(byte)
            }
        })
}

fn hex_digit(byte: u8) -> bool {
    byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
}

fn env_name(name: &str) -> bool {
    name.strip_suffix(".env")
        .is_some_and(|name| name.len() == 64 && name.bytes().all(hex_digit))
}

fn digest(value: &Value) -> laravel::Result<&str> {
    let digest = text(value, "sha256")?;
    if digest.len() != 64 || !digest.bytes().all(hex_digit) {
        return Err(super::invalid());
    }
    Ok(digest)
}

fn members(input: &Value) -> laravel::Result<Vec<Member<'_>>> {
    match input["rust_clone"].get("members") {
        None => Ok(Vec::new()),
        Some(value) => value
            .as_object()
            .ok_or_else(super::invalid)?
            .iter()
            .map(|(key, value)| Member::parse(key, value))
            .collect(),
    }
}

pub(super) fn build(input: &Value, node: i64, steps: &mut Vec<Step>) -> laravel::Result<()> {
    let members = members(input)?;
    if members.is_empty() {
        return Ok(());
    }
    let mut before = Vec::new();
    for member in &members {
        if member.process {
            let directory = member.step("environment-directory-read");
            let file = member.step("environment-file-read");
            steps.push(host(&directory, node, Action::FileRead, "clone-env-check"));
            steps.push(host(&file, node, Action::FileRead, &directory));
            before.extend([directory, file]);
        }
        for part in member.parts() {
            let file = member.step(&format!("{part}-file-read"));
            let unit = member.step(&format!("{part}-state-read"));
            steps.push(host(&file, node, Action::FileRead, "clone-env-check"));
            steps.push(host(
                &unit,
                node,
                Action::SystemdUnitRead,
                "clone-env-check",
            ));
            before.extend([file, unit]);
        }
    }
    steps.push(Step::local(
        OWNERSHIP,
        "clone.member.ownership",
        before,
        60_000,
    ));

    let mut written = Vec::new();
    for member in &members {
        let mut ready = OWNERSHIP.to_owned();
        if member.process {
            let directory = member.step("environment-directory-write");
            let file = member.step("environment-file-write");
            steps.push(host(&directory, node, Action::FileEnsure, &ready));
            steps.push(host(&file, node, Action::FileEnsure, &directory));
            ready = file;
        }
        for part in member.parts() {
            let unit = member.step(&format!("{part}-file-write"));
            steps.push(host(&unit, node, Action::FileEnsure, &ready));
            written.push(unit);
        }
    }
    steps.push(Step::host(
        RELOAD,
        node,
        Action::SystemdManagerEnsure,
        written,
        60_000,
        UNIT_BUDGET,
    ));

    let mut verified = Vec::new();
    for member in &members {
        for part in member.parts() {
            let applied = member.step(&format!("{part}-stop"));
            let read = member.step(&format!("{part}-verify"));
            steps.push(host(&applied, node, Action::SystemdUnitEnsure, RELOAD));
            steps.push(host(&read, node, Action::SystemdUnitRead, &applied));
            verified.push(read);
        }
    }
    steps.push(Step::local(
        VERIFIED,
        "clone.member.verify",
        verified,
        60_000,
    ));
    Ok(())
}

fn host(name: &str, node: i64, action: Action, after: &str) -> Step {
    Step::host(name, node, action, vec![after.into()], 60_000, UNIT_BUDGET)
}

pub(super) fn features(step: &Step) -> &'static [&'static str] {
    match step.action.parse::<Action>() {
        Ok(Action::FileRead) if step.name.ends_with("-environment-directory-read") => {
            &["file.read_entries"]
        }
        Ok(Action::FileRead)
            if step.name.ends_with("-file-read")
                && !step.name.ends_with("-environment-file-read") =>
        {
            &["file.read.owner_line"]
        }
        Ok(Action::FileEnsure) if step.name.ends_with("-environment-file-write") => {
            &["file.ensure.path_guard"]
        }
        Ok(Action::FileEnsure) if step.name.ends_with("-file-write") => &["file.ensure.owner_line"],
        Ok(Action::SystemdManagerEnsure) if step.after.len() > 8 => {
            &["systemd.manager.ensure_force"]
        }
        Ok(Action::SystemdManagerEnsure) => &["systemd.manager.ensure_files"],
        Ok(Action::SystemdUnitRead) if step.name.ends_with("-timer-state-read") => {
            &["systemd.unit.read_effective_timer"]
        }
        Ok(Action::SystemdUnitRead) if step.name.ends_with("-state-read") => {
            &["systemd.unit.read_effective"]
        }
        Ok(Action::SystemdUnitEnsure)
            if step.name.starts_with("member-schedule-")
                && step.name.ends_with("-service-stop") =>
        {
            &[
                "systemd.unit.strict",
                "systemd.unit.strict_parity",
                "systemd.unit.ensure_preserve_enabled",
            ]
        }
        Ok(Action::SystemdUnitEnsure) => &["systemd.unit.strict", "systemd.unit.strict_parity"],
        _ => &[],
    }
}

pub(super) fn order(
    input: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    if step.name == RELOAD {
        return reload(input).map(Some);
    }
    let name = step
        .name
        .strip_prefix("member-")
        .ok_or_else(super::invalid)?;
    let (key, part, action) = ["environment", "service", "timer"]
        .iter()
        .find_map(|part| {
            name.split_once(&format!("-{part}-"))
                .map(|(key, action)| (key, *part, action))
        })
        .ok_or_else(super::invalid)?;
    let member = Member::parse(key, &input["rust_clone"]["members"][key])?;
    if part == "environment" {
        return environment_order(&member, action, outputs);
    }
    let unit = member.unit(part);
    let name = text(unit, "name")?;
    let path = unit_path(name);
    let order = match action {
        "file-read" => json!({"path":path,"owner_line":member.marker()}),
        "state-read" => json!({"unit":name,"budget_ms":UNIT_BUDGET,"effective":true}),
        "file-write" => json!({"path":path,"state":"file","owner":owner("root","root","0644"),
            "owner_line":member.marker(),"content":{"blob":{"sha256":digest(unit)?}}}),
        "stop" if member.static_unit(part) => {
            json!({"unit":name,"state":"stopped","budget_ms":UNIT_BUDGET,"strict":true,"preserve_enabled":true})
        }
        "stop" => {
            json!({"unit":name,"state":"stopped","budget_ms":UNIT_BUDGET,"strict":true,"enabled":false})
        }
        "verify" => json!({"unit":name,"budget_ms":UNIT_BUDGET}),
        _ => return Err(super::invalid()),
    };
    Ok(Some(order))
}

fn unit_path(name: &str) -> String {
    format!("/etc/systemd/system/{name}")
}

fn reload(input: &Value) -> laravel::Result<Value> {
    let members = members(input)?;
    let units = members
        .iter()
        .flat_map(|member| member.parts().iter().map(|part| &member.unit(part)["name"]))
        .collect::<Vec<_>>();
    // The marker-aware form accepts eight names. A larger clone still needs only one global reload.
    if units.len() > 8 {
        return Ok(json!({"reloaded":true,"budget_ms":UNIT_BUDGET,"force":true}));
    }
    let state = text(&input["direct_provisioning"]["home"], "state")?;
    let nonce = text(&input["rust_clone"], "member_reload_nonce")?;
    Ok(
        json!({"reloaded":true,"budget_ms":UNIT_BUDGET,"files":{"units":units,"nonce":nonce,"marker":format!("{state}/member-reload")}}),
    )
}

fn environment_order(
    member: &Member<'_>,
    action: &str,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    let folder = member.folder();
    if action == "directory-read" {
        return Ok(Some(json!({"path":folder,"entries":{"limit":64}})));
    }
    let Some((path, hash)) = member.environment()? else {
        return Ok(None);
    };
    let directory = observation(outputs, &member.step("environment-directory-read"))?;
    let order = match action {
        // Observe the child only after proving the directory is safe. The directory read never follows its final link.
        "file-read" if owned_directory(&directory) => json!({"path":path}),
        "directory-write" if directory["state"] == "absent" => {
            json!({"path":folder,"state":"directory","owner":owner("root","root","0700")})
        }
        "file-write" => json!({"path":path,"state":"file","owner":owner("root","root","0600"),
            "expect_absent":true,"content":{"blob":{"sha256":hash}}}),
        _ => return Ok(None),
    };
    Ok(Some(order))
}

fn owned_directory(found: &Value) -> bool {
    found["state"] == "present"
        && found["type"] == "directory"
        && found["uid"] == 0
        && found["gid"] == 0
        && found["mode"] == "0700"
        && found["listing"]["state"] == "names"
        && found["listing"]["truncated"] == false
        && found["listing"]["names"]
            .as_array()
            .is_some_and(|names| names.iter().all(|name| name.as_str().is_some_and(env_name)))
}

fn permitted_unit(file: &Value, unit: &Value, path: &str, static_unit: bool) -> bool {
    if unit["active_state"] != "inactive" || unit["unit_drop_in_paths"] != "" {
        return false;
    }
    let not_loaded = unit["load_state"] == "not-found"
        && unit["unit_file_state"] == ""
        && unit["fragment_path"] == "";
    let disabled = unit["load_state"] == "loaded"
        && unit["fragment_path"] == path
        && (unit["unit_file_state"] == "disabled"
            || (static_unit && unit["unit_file_state"] == "static"));
    match file["state"].as_str() {
        Some("absent") => not_loaded,
        Some("present") => {
            file["owner_matches"] == true && file["uid"] == 0 && (not_loaded || disabled)
        }
        _ => false,
    }
}

pub(super) fn check(
    input: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<String>> {
    for member in members(input)? {
        if step.name == OWNERSHIP && member.process {
            let folder = observation(outputs, &member.step("environment-directory-read"))?;
            if folder["state"] != "absent" {
                if !owned_directory(&folder) {
                    return Err(route_engine::invalid(CONFLICT));
                }
                if let Some((_, hash)) = member.environment()? {
                    let file = observation(outputs, &member.step("environment-file-read"))?;
                    if file["state"] != "absent"
                        && !(file["state"] == "present"
                            && file["type"] == "file"
                            && file["sha256"] == hash
                            && file["uid"] == 0
                            && file["gid"] == 0
                            && file["mode"] == "0600")
                    {
                        return Err(route_engine::invalid(CONFLICT));
                    }
                }
            }
        }
        for part in member.parts() {
            if step.name == OWNERSHIP {
                let file = observation(outputs, &member.step(&format!("{part}-file-read")))?;
                let unit = observation(outputs, &member.step(&format!("{part}-state-read")))?;
                let path = unit_path(text(member.unit(part), "name")?);
                if !permitted_unit(&file, &unit, &path, member.static_unit(part)) {
                    return Err(route_engine::invalid(CONFLICT));
                }
            } else if step.name == VERIFIED {
                let unit = observation(outputs, &member.step(&format!("{part}-verify")))?;
                let policy = if member.static_unit(part) {
                    "static"
                } else {
                    "disabled"
                };
                if unit["load_state"] != "loaded"
                    || unit["active_state"] != "inactive"
                    || unit["unit_file_state"] != policy
                {
                    return Err(route_engine::invalid(STATE_MISMATCH));
                }
            }
        }
    }
    Ok(None)
}

/// The executor reports an unowned symlink, hard link, or other unsuitable entry as a failed guarded read.
pub(super) fn read_failure(step: &str, code: &str) -> String {
    if (step.ends_with("-file-read") && code == "file.read_guard_unmet")
        || (step.ends_with("-environment-directory-read") && code == "file.read_failed")
    {
        CONFLICT.into()
    } else {
        code.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_engine::StepOutput;

    const PROCESS: &str = "process-17";
    const SCHEDULE: &str = "schedule-abcd1234-1234-1234-1234-123456789abc";

    fn input() -> Value {
        json!({"direct_provisioning":{"home":{"state":"/var/lib/orbit/app-instance-sources/41"}},"rust_clone":{
            "member_reload_nonce":"a".repeat(32), "members":{
                (PROCESS): {"units":{"service":{"name":"orbit-process-17-worker.service","sha256":"b".repeat(64)}},
                    "environment":{"path":format!("/etc/orbit/processes/17/{}.env", "c".repeat(64)),"sha256":"d".repeat(64)}},
                (SCHEDULE): {"units":{"service":{"name":"orbit-schedule-abcd1234-1234-1234-1234-123456789abc.service","sha256":"e".repeat(64)},
                    "timer":{"name":"orbit-schedule-abcd1234-1234-1234-1234-123456789abc.timer","sha256":"f".repeat(64)}}}
            }
        }})
    }

    fn find<'a>(graph: &'a [Step], name: &str) -> &'a Step {
        graph
            .iter()
            .find(|step| step.name == name)
            .expect("member step")
    }

    fn seen(value: Value) -> StepOutput {
        StepOutput {
            output: Some(value.to_string()),
            done_ms: None,
        }
    }

    fn graph(input: &Value) -> Vec<Step> {
        let mut steps = vec![Step::local(
            "clone-env-check",
            "clone.environment.check",
            vec![],
            60_000,
        )];
        build(input, 2, &mut steps).expect("member graph");
        route_engine::validate(&steps).expect("valid graph");
        steps
    }

    fn owned_env_directory() -> Value {
        json!({"state":"present","type":"directory","uid":0,"gid":0,"mode":"0700",
            "listing":{"state":"names","truncated":false,"names":[format!("{}.env", "c".repeat(64)), format!("{}.env", "d".repeat(64))]}})
    }

    #[test]
    fn graph_checks_all_members_before_writes_and_all_writes_before_the_single_reload() {
        let input = input();
        let graph = graph(&input);
        assert_eq!(find(&graph, OWNERSHIP).after.len(), 8);
        assert_eq!(
            find(&graph, "member-process-17-environment-directory-write").after,
            [OWNERSHIP]
        );
        assert_eq!(
            find(&graph, &format!("member-{SCHEDULE}-timer-file-write")).after,
            [OWNERSHIP]
        );
        assert_eq!(
            find(&graph, "member-process-17-service-file-write").after,
            ["member-process-17-environment-file-write"]
        );
        let reload = find(&graph, RELOAD);
        assert_eq!(reload.after.len(), 3);
        assert!(
            reload
                .after
                .iter()
                .all(|step| step.ends_with("-file-write"))
        );
        assert_eq!(
            graph
                .iter()
                .filter(|step| step.action == Action::SystemdManagerEnsure.name())
                .count(),
            1
        );
        assert_eq!(
            order(&input, reload, &Outputs::new()).unwrap().unwrap()["files"]["units"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            find(&graph, "member-process-17-service-stop").after,
            [RELOAD]
        );
        assert_eq!(find(&graph, VERIFIED).after.len(), 3);
        let stop = order(
            &input,
            find(&graph, "member-process-17-service-stop"),
            &Outputs::new(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(stop["enabled"], false);
        assert_eq!(stop["state"], "stopped");
        let static_service = order(
            &input,
            find(&graph, &format!("member-{SCHEDULE}-service-stop")),
            &Outputs::new(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(static_service["preserve_enabled"], true);
        assert!(static_service.get("enabled").is_none());
    }

    #[test]
    fn unsafe_environment_directory_blocks_child_reads_and_fails_before_member_writes() {
        let input = input();
        let graph = graph(&input);
        let read = find(&graph, "member-process-17-environment-file-read");
        for (field, value) in [
            ("type", json!("symlink")),
            ("mode", json!("0755")),
            ("uid", json!(1000)),
            ("gid", json!(1000)),
        ] {
            let mut folder = owned_env_directory();
            folder[field] = value;
            let outputs = Outputs::from([(
                "member-process-17-environment-directory-read".into(),
                seen(folder),
            )]);
            assert!(order(&input, read, &outputs).unwrap().is_none());
            assert!(
                check(&input, find(&graph, OWNERSHIP), &outputs)
                    .unwrap_err()
                    .to_string()
                    .contains(CONFLICT)
            );
        }
        // Both keyed and old SHA-256 revision names are valid in the root-owned directory. Only the bound path is read.
        let outputs = Outputs::from([(
            "member-process-17-environment-directory-read".into(),
            seen(owned_env_directory()),
        )]);
        let read = order(&input, read, &outputs).unwrap().unwrap();
        assert_eq!(
            read["path"],
            format!("/etc/orbit/processes/17/{}.env", "c".repeat(64))
        );
        let write = order(
            &input,
            find(&graph, "member-process-17-environment-file-write"),
            &outputs,
        )
        .unwrap()
        .unwrap();
        assert_eq!(write["content"]["blob"]["sha256"], "d".repeat(64));
        assert_eq!(write["owner"], owner("root", "root", "0600"));
    }

    #[test]
    fn ownership_requires_the_marker_and_an_inactive_unit_without_enablement() {
        let path = "/etc/systemd/system/orbit-process-17-worker.service";
        let file = json!({"state":"present","owner_matches":true,"uid":0,"sha256":"older-render"});
        let unit = json!({"active_state":"inactive","load_state":"loaded","fragment_path":path,
            "unit_file_state":"disabled","unit_drop_in_paths":""});
        assert!(permitted_unit(&file, &unit, path, false));
        for (field, value) in [
            ("active_state", "active"),
            ("unit_file_state", "enabled"),
            ("fragment_path", "/usr/lib/systemd/system/foreign.service"),
        ] {
            let mut foreign_unit = unit.clone();
            foreign_unit[field] = json!(value);
            assert!(!permitted_unit(&file, &foreign_unit, path, false));
        }
        assert!(!permitted_unit(
            &json!({"state":"present","owner_matches":false,"uid":0}),
            &unit,
            path,
            false
        ));
        assert!(!permitted_unit(
            &json!({"state":"absent"}),
            &unit,
            path,
            false
        ));
        let missing = json!({"active_state":"inactive","load_state":"not-found","fragment_path":"","unit_file_state":"","unit_drop_in_paths":""});
        assert!(permitted_unit(
            &json!({"state":"absent"}),
            &missing,
            path,
            false
        ));
    }

    #[test]
    fn verification_fails_if_the_executor_reads_back_an_unexpected_unit_state() {
        let input = input();
        let graph = graph(&input);
        let verify = find(&graph, VERIFIED);
        let state = |policy, active| {
            seen(json!({"load_state":"loaded","active_state":active,"unit_file_state":policy}))
        };
        let mut outputs = Outputs::from([
            (
                "member-process-17-service-verify".into(),
                state("disabled", "inactive"),
            ),
            (
                format!("member-{SCHEDULE}-service-verify"),
                state("static", "inactive"),
            ),
            (
                format!("member-{SCHEDULE}-timer-verify"),
                state("disabled", "inactive"),
            ),
        ]);
        assert!(check(&input, verify, &outputs).is_ok());
        outputs.insert(
            format!("member-{SCHEDULE}-timer-verify"),
            state("disabled", "active"),
        );
        assert!(
            check(&input, verify, &outputs)
                .unwrap_err()
                .to_string()
                .contains(STATE_MISMATCH)
        );
    }
}
