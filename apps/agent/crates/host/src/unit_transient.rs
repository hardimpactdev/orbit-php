//! Reports one exact transient service invocation and its manager evidence.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{invalid, parse, strings, unit_once, Failure, System};

const SYSTEMCTL: &str = "/usr/bin/systemctl";
const PROPERTIES: &str = "LoadState,ActiveState,SubState,Transient,Description,InvocationID,Job,Result,ExecMainCode,ExecMainStatus,ExecMainExitTimestampMonotonic";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    unit: String,
    boot_id: String,
    launch_id: String,
    invocation_id: Option<String>,
    budget_ms: u64,
}

/// Reads one transient service using the expected boot, launch marker and optional invocation ID.
/// A missing unit answers `absent` as an observation only. The caller needs its own durable start evidence to determine
/// whether the execution never started or completed before the manager lost its state.
///
/// # Errors
///
/// Invalid input, a changed launch or invocation identity, or a failed or incomplete manager observation.
pub fn transient_exec_read(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let input: Read = parse(input)?;
    if !(1000..=300_000).contains(&input.budget_ms) {
        return Err(invalid("transient service identity"));
    }
    let budget = Duration::from_millis(input.budget_ms);
    read(system, &input, budget)
}

pub(crate) fn transient_exec_read_with_budget(
    system: &impl System,
    input: &Value,
    budget: Duration,
) -> Result<Value, Failure> {
    read(system, &parse(input)?, budget)
}

fn read(system: &impl System, input: &Read, budget: Duration) -> Result<Value, Failure> {
    if !unit_once::plain(&input.unit)
        || !input.unit.ends_with(".service")
        || !identity(&input.boot_id)
        || !identity(&input.launch_id)
        || input
            .invocation_id
            .as_deref()
            .is_some_and(|id| !identity(id))
    {
        return Err(invalid("transient service identity"));
    }

    let boot = boot_id(system)?;
    if boot != input.boot_id {
        return Ok(json!({"state": "boot_changed", "boot_id": boot}));
    }
    let properties = format!("--property={PROPERTIES}");
    let command = strings(&[SYSTEMCTL, "show", "--all", &properties, "--", &input.unit]);
    let shown = system.unit_bus().systemctl(&command, budget).map_err(|_| failed())?;
    if crate::systemd_bus::unreachable(&shown) {
        return Err(Failure { detail: crate::systemd_bus::UNREACHABLE.to_owned(), ..failed() });
    }
    if shown.code != Some(0) {
        return Err(failed());
    }
    let result = String::from_utf8(shown.stdout).map_err(|_| failed())?;
    if result.len() > 8192 {
        return Err(failed());
    }
    let fields = parse_properties(&result)?;
    let get = |key| fields.get(key).copied().ok_or_else(failed);
    let load = get("LoadState")?;
    let active = get("ActiveState")?;
    let job = get("Job")?;
    if load == "not-found" && active == "inactive" && job.is_empty() {
        return Ok(json!({"state": "absent", "boot_id": boot}));
    }
    if load != "loaded"
        || get("Transient")? != "yes"
        || get("Description")? != format!("transient execution {}", input.launch_id)
    {
        return Err(changed());
    }
    let invocation = match get("InvocationID")? {
        "00000000000000000000000000000000" => "",
        id => id,
    };
    if (!invocation.is_empty() && !identity(invocation))
        || input
            .invocation_id
            .as_deref()
            .is_some_and(|expected| expected != invocation)
    {
        return Err(changed());
    }
    let mut observation = json!({"boot_id": boot, "launch_id": input.launch_id, "invocation_id": invocation, "active_state": active});
    let sub = get("SubState")?;
    if !job.is_empty() || matches!(active, "activating" | "deactivating" | "reloading") {
        observation["state"] = json!("pending");
    } else if active == "active" && sub == "running" && !invocation.is_empty() {
        observation["state"] = json!("running");
    } else if active == "inactive" && invocation.is_empty() {
        observation["state"] = json!("quiescent");
    } else if matches!(active, "inactive" | "failed") || (active == "active" && sub == "exited") {
        terminal(
            &mut observation,
            get("Result")?,
            get("ExecMainCode")?,
            get("ExecMainStatus")?,
            get("ExecMainExitTimestampMonotonic")?,
        )?;
    } else {
        return Err(failed());
    }

    Ok(observation)
}

/// Stop the currently matched transient invocation, then observe manager quiescence. The service name must be exclusive
/// to the launch. The signed target fence serializes all executor writes to that name.
///
/// # Errors
///
/// Missing exact invocation identity, a pending or mismatched invocation, or an unconfirmed stop or read-back.
pub fn transient_exec_stop(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let stop: Read = parse(input)?;
    let Some(invocation) = stop.invocation_id.as_deref().filter(|id| identity(id)) else {
        return Err(invalid("expected exact invocation"));
    };
    if !(3000..=300_000).contains(&stop.budget_ms) {
        return Err(invalid("transient stop budget"));
    }
    let deadline = Instant::now() + Duration::from_millis(stop.budget_ms);
    let before = transient_exec_read(system, input)?;
    if matches!(before["state"].as_str(), Some("absent" | "boot_changed")) {
        return Ok(before);
    }
    if before["state"] == "pending" {
        return Err(stop_unconfirmed());
    }
    let left = deadline
        .checked_duration_since(Instant::now())
        .filter(|left| *left >= Duration::from_millis(1001))
        .ok_or_else(stop_unconfirmed)?;
    // The stop job waits to its end, as `systemctl stop` does, through systemd's D-Bus API.
    crate::systemd_bus::text(system, &strings(&[SYSTEMCTL, "stop", "--job-mode=fail", "--", &stop.unit]), left)
        .map_err(|_| stop_unconfirmed())?;
    let left = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(stop_unconfirmed)?;
    let remaining_ms = u64::try_from(left.as_millis()).map_err(|_| stop_unconfirmed())?;
    let after = transient_exec_read(system, &json!({
        "unit":stop.unit, "boot_id":stop.boot_id, "launch_id":stop.launch_id, "budget_ms":remaining_ms,
    })).map_err(|_| stop_unconfirmed())?;
    let state = after["state"].as_str();
    if matches!(state, Some("absent" | "boot_changed" | "quiescent"))
        || (matches!(after["active_state"].as_str(), Some("inactive" | "failed"))
            && matches!(state, Some("exited" | "signalled" | "timed_out"))
            && after["invocation_id"] == invocation)
    {
        return Ok(
            json!({"state":"stopped", "boot_id":stop.boot_id, "launch_id":stop.launch_id, "invocation_id":invocation}),
        );
    }
    Err(stop_unconfirmed())
}

fn stop_unconfirmed() -> Failure {
    Failure::new(
        "transient.stop_unconfirmed",
        "the transient stop was not confirmed".to_owned(),
    )
}

pub(crate) fn boot_id(system: &impl System) -> Result<String, Failure> {
    let boot = crate::boot_read(system, &json!({}))
        .map_err(|_| failed())?
        .boot_id
        .replace('-', "");
    if !identity(&boot) {
        return Err(failed());
    }
    Ok(boot)
}

pub(crate) fn identity(value: &str) -> bool {
    value.len() == 32
        && !value.bytes().all(|byte| byte == b'0')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn parse_properties(text: &str) -> Result<BTreeMap<&str, &str>, Failure> {
    let mut fields = BTreeMap::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (key, value) = line.split_once('=').ok_or_else(failed)?;
        if fields.insert(key, value).is_some() {
            return Err(failed());
        }
    }
    Ok(fields)
}

fn terminal(
    observation: &mut Value,
    result: &str,
    code: &str,
    status: &str,
    exit_at: &str,
) -> Result<(), Failure> {
    let exit_monotonic_us = exit_at.parse::<u64>().map_err(|_| failed())?;
    if exit_monotonic_us == 0 || observation["invocation_id"] == "" {
        return Err(failed());
    }
    let main_status = status.parse::<u8>().map_err(|_| failed())?;
    observation["exit_monotonic_us"] = json!(exit_monotonic_us);
    match (result, code, main_status) {
        ("timeout", _, _) => observation["state"] = json!("timed_out"),
        ("success" | "exit-code", "1", status) => {
            observation["state"] = json!("exited");
            observation["exit_code"] = json!(status);
        }
        ("signal" | "core-dump" | "success", "2" | "3", signal @ 1..=64) => {
            observation["state"] = json!("signalled");
            observation["signal"] = json!(signal);
        }
        _ => return Err(failed()),
    }
    Ok(())
}

fn changed() -> Failure {
    Failure::new(
        "transient.identity_mismatch",
        "the manager does not hold the expected transient service".to_owned(),
    )
}

fn failed() -> Failure {
    Failure::new(
        "transient.read_failed",
        "the transient service observation was incomplete".to_owned(),
    )
}
