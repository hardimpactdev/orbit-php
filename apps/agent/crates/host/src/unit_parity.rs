//! `systemd.unit.read` and the `parity` mode of `systemd.unit.restart`: the unit branch of the process family's
//! `process.read_instance` and `process.restart`, call for call. Each call is its own `systemctl ... -- <unit>` in the
//! executor's environment with its own limit, as each of the process family's calls had its own `timeout`; no deadline spans
//! the order. The Gateway names the unit, its boot policy, the pinned run and every limit.
//!
//! With `at`, the read runs the same calls inside one Incus instance on the Node, as root through `incus exec`, each with the
//! same limit there too, once `incus query` has read the instance as running ([`crate::at::At::exec`]).

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::at::At;
use crate::{invalid, parse, strings, Failure, System};

const SYSTEMCTL: &str = "/usr/bin/systemctl";

/// The longest limit one call may get.
const MAX_CALL_MS: u64 = 300_000;
/// The shortest.
const MIN_CALL_MS: u64 = 1_000;
/// The longest settle an order may ask for, its polls times its interval.
const MAX_SETTLE_MS: u64 = 300_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    unit: String,
    /// How long each `systemctl show` may take.
    budget_ms: u64,
    #[serde(default)]
    processes: bool,
    #[serde(default)]
    template: bool,
    #[serde(default)]
    diagnostics: bool,
}

/// The input without its `replay`, which only the named field `"replay": "first"` sets: the executor's journal reads it from
/// the order (`Action::replay`), and the read itself is the same. Any other value is refused. A positional input keeps the
/// read's own slots and no more, so an added slot, `"first"` included, is refused as any extra element is.
fn without_replay(input: &Value) -> Result<Value, Failure> {
    let mut input = input.clone();
    match input
        .as_object_mut()
        .and_then(|fields| fields.remove("replay"))
    {
        Some(Value::String(replay)) if replay == "first" => Ok(input),
        Some(_) => Err(invalid("replay")),
        None => Ok(input),
    }
}

/// The parity fields of `systemd.unit.restart`, each required with `parity`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Parity {
    /// The boot policy, applied before the restart only when the unit's `UnitFileState` differs.
    pub(crate) enabled: bool,
    /// The run `systemd.unit.read` pinned: an `InvocationID`, empty while the unit ran none.
    pub(crate) expect_invocation: String,
    /// How long the blocking `systemctl restart` may take.
    pub(crate) call_ms: u64,
    /// How many reads the settle takes at most.
    pub(crate) polls: u32,
    /// How long the settle waits between two reads.
    pub(crate) poll_ms: u64,
}

/// Which execution of its order a parity restart is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Attempt<'note> {
    /// The order's first execution.
    Fresh,
    /// A repeat the journal handed back for crash recovery, with the note an earlier execution journaled, if any.
    Recovered(Option<&'note Value>),
}

/// A unit's properties from the process family's `systemctl show`. A property systemd did not answer fails the read.
struct Shown {
    load: String,
    active: String,
    sub: String,
    file: String,
}

/// One `systemctl <args> -- <unit>` with its own limit, on the Node or with `at` inside the instance. A call that fails, or
/// that `timeout` ended, is `code`.
fn systemctl(
    system: &impl System,
    at: Option<&At>,
    unit: &str,
    limit_ms: u64,
    args: &[&str],
    code: &'static str,
) -> Result<String, Failure> {
    let limit = Duration::from_millis(limit_ms);
    let call = [strings(&[SYSTEMCTL]), strings(args), strings(&["--", unit])].concat();
    // On the host a read goes through systemd's D-Bus API; inside a guest `systemctl` runs there.
    let exit = match at {
        None => system.unit_bus().systemctl(&call, limit),
        Some(at) => system.run_for(limit, &at.exec(limit, &call)),
    }
    .map_err(|error| Failure::new(code, error))?;
    match exit.code {
        Some(0) => Ok(String::from_utf8_lossy(&exit.stdout).into_owned()),
        // `timeout` exits 124 when the limit ended the call, and 137 when it had to kill it.
        Some(124 | 137) => Err(Failure::new(
            code,
            format!("{unit}: systemctl {} outlasted {limit_ms} ms", args[0]),
        )),
        _ => Err(Failure::new(
            code,
            String::from_utf8_lossy(&exit.stderr).trim().to_owned(),
        )),
    }
}

/// The process family's `show`: `LoadState`, `ActiveState`, `SubState` and `UnitFileState` must all be answered.
fn show(
    system: &impl System,
    at: Option<&At>,
    unit: &str,
    limit_ms: u64,
    code: &'static str,
) -> Result<Shown, Failure> {
    let shown = systemctl(
        system,
        at,
        unit,
        limit_ms,
        &[
            "show",
            "--property=LoadState",
            "--property=ActiveState",
            "--property=SubState",
            "--property=UnitFileState",
            "--property=NextElapseUSecRealtime",
        ],
        code,
    )?;
    let value = |name: &str| {
        shown
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('='))
            })
            .map(|value| value.trim().to_owned())
    };
    match (
        value("LoadState"),
        value("ActiveState"),
        value("SubState"),
        value("UnitFileState"),
    ) {
        (Some(load), Some(active), Some(sub), Some(file)) => Ok(Shown {
            load,
            active,
            sub,
            file,
        }),
        _ => Err(Failure::new(
            code,
            format!("{unit}: systemd left a property out"),
        )),
    }
}

/// The unit's properties, then its `InvocationID` by its own call, both `code` when they fail.
fn invocation(
    system: &impl System,
    at: Option<&At>,
    unit: &str,
    limit_ms: u64,
    code: &'static str,
) -> Result<(Shown, String), Failure> {
    let shown = show(system, at, unit, limit_ms, code)?;
    let id = systemctl(
        system,
        at,
        unit,
        limit_ms,
        &["show", "--property=InvocationID", "--value"],
        code,
    )?;
    Ok((shown, id.trim().to_owned()))
}

fn describe(unit: &str, shown: &Shown, invocation: &str) -> String {
    format!("{unit}: InvocationID={invocation} LoadState={} ActiveState={} SubState={} UnitFileState={}", shown.load, shown.active, shown.sub, shown.file)
}

/// Reads one plain unit and changes nothing: the read `process.read_instance` pins. Answers `{"load_state",
/// "active_state", "unit_file_state", "invocation_id"}`, the invocation empty while the unit runs none. With `at`, the unit
/// inside that instance: `incus query` reads its state first, within the budget, and never starts it.
/// With `template: true`, reads one concrete template instance.
/// With `runtime: true`, one `show` returns the load, active, sub and boot states, both PIDs, cgroup and job
/// even for an unloaded unit. Every property must be present.
/// With `stability: true`, one service observation returns `active_state` and `n_restarts`, on the host or, with `at`, in a
/// running guest (`systemd.unit.read_stability_at`).
/// With `effective: true`, reads the loaded properties of one service, socket or timer.
/// With `diagnostics: true`, read the service's guest-side state, result, exit status, and restart count.
///
/// # Errors
///
/// `host.input_invalid` for a unit name, budget or `at` outside the admitted shape, `unit.read_failed` for a failed `show` or
/// one that leaves a property out, or with `at` an instance that is not running or whose state does not read, and
/// `unit.missing` for a unit systemd has not loaded on a read without `runtime`.
pub fn unit_read(system: &impl System, input: &Value) -> Result<String, Failure> {
    if input.as_array().is_some_and(|fields| fields.len() > 2) {
        return Err(invalid("unit read"));
    }
    let (mut input, at) = crate::at::take(&without_replay(input)?)?;
    if input.get("active_services").is_some() {
        return active_services(system, at.as_ref(), &input);
    }
    let runtime = match input.as_object_mut().and_then(|fields| fields.remove("runtime")) {
        None => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return Err(invalid("runtime: true")),
    };
    let effective = match input.as_object_mut().and_then(|fields| fields.remove("effective")) {
        None => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return Err(invalid("effective: true")),
    };
    let wait_idle = match input.as_object_mut().and_then(|fields| fields.remove("wait_idle")) {
        None => false,
        Some(Value::Bool(true)) if effective && at.is_none() => true,
        Some(_) => return Err(invalid("wait_idle requires an effective Node service read")),
    };
    let stability = match input.as_object_mut().and_then(|fields| fields.remove("stability")) {
        None => false,
        Some(Value::Bool(true)) if !runtime => true,
        Some(_) => return Err(invalid("stability: true without runtime")),
    };
    let input: ReadInput = parse(&input)?;
    let valid_name = if input.template {
        !runtime && !input.processes && crate::unit_once::template_instance(&input.unit)
    } else {
        crate::unit_once::plain(&input.unit)
    };
    if !valid_name || !(MIN_CALL_MS..=MAX_CALL_MS).contains(&input.budget_ms) {
        return Err(invalid("unit"));
    }
    if input.diagnostics && (at.is_none() || !input.unit.ends_with(".service") || input.processes || runtime) {
        return Err(invalid("diagnostics requires one guest service"));
    }
    if runtime && input.processes {
        return Err(invalid("runtime and processes cannot combine"));
    }
    if effective {
        let supported = [".service", ".socket", ".timer"].into_iter().any(|suffix| input.unit.ends_with(suffix));
        if runtime || input.processes || !supported {
            return Err(invalid("effective service, socket or timer read"));
        }
        if wait_idle {
            if !input.unit.ends_with(".service") {
                return Err(invalid("wait_idle requires an effective Node service read"));
            }
            return wait_for_idle(system, input);
        }
        return effective_snapshot(system, at.as_ref(), &input);
    }
    if runtime {
        return runtime_snapshot(system, at.as_ref(), &input);
    }
    if stability {
        if !input.unit.ends_with(".service") {
            return Err(invalid("stability requires a service unit"));
        }
        if let Some(at) = &at {
            guest_running(system, at, &input)?;
        }
        return stability_snapshot(system, at.as_ref(), &input);
    }
    if input.processes {
        let at = at.as_ref().ok_or_else(|| invalid("processes requires a local guest"))?;
        return crate::unit_once::guest_processes(system, &input.unit, input.budget_ms, at);
    }
    if let Some(at) = &at {
        guest_running(system, at, &input)?;
    }
    if input.diagnostics {
        return diagnostic_snapshot(system, at.as_ref(), &input);
    }
    let (shown, id) = invocation(
        system,
        at.as_ref(),
        &input.unit,
        input.budget_ms,
        "unit.read_failed",
    )?;
    if shown.load != "loaded" {
        return Err(Failure::new(
            "unit.missing",
            describe(&input.unit, &shown, &id),
        ));
    }
    Ok(serde_json::json!({"load_state": shown.load, "active_state": shown.active, "unit_file_state": shown.file, "invocation_id": id}).to_string())
}

fn diagnostic_snapshot(system: &impl System, at: Option<&At>, input: &ReadInput) -> Result<String, Failure> {
    let code = "unit.read_failed";
    let shown = systemctl(system, at, &input.unit, input.budget_ms, &[
        "show", "--property=ActiveState,SubState,Result,ExecMainStatus,NRestarts",
    ], code)?;
    let property = |name| runtime_property(&shown, &input.unit, name);
    let integer = |name| {
        property(name)?.parse::<i32>().ok().filter(|value| *value >= 0)
            .ok_or_else(|| Failure::new(code, format!("{}: systemd gave an invalid {name}", input.unit)))
    };
    Ok(serde_json::json!({
        "active_state": property("ActiveState")?,
        "sub_state": property("SubState")?,
        "result": property("Result")?,
        "exec_main_status": integer("ExecMainStatus")?,
        "n_restarts": integer("NRestarts")?,
    }).to_string())
}

fn runtime_property<'a>(shown: &'a str, unit: &str, name: &str) -> Result<&'a str, Failure> {
    let mut values = shown.lines().filter_map(|line| {
        let (property, value) = line.split_once('=')?;
        (property == name).then_some(value)
    });
    match (values.next(), values.next()) {
        (Some(value), None) => Ok(value),
        _ => Err(Failure::new("unit.read_failed", format!("{unit}: systemd must answer {name} once"))),
    }
}

/// The Node's own Incus REST API reads the guest's state within the read's budget; a guest that is not running fails the read
/// and is never started.
fn guest_running(system: &impl System, at: &At, input: &ReadInput) -> Result<(), Failure> {
    let limit = Duration::from_millis(input.budget_ms);
    let failed = |detail: String| Failure::new("unit.read_failed", format!("{}: {detail}", input.unit));
    let state = At::query_local(system, limit, &at.state()).map_err(failed)?;
    at.running(&state).map_err(failed)
}

fn stability_snapshot(system: &impl System, at: Option<&At>, input: &ReadInput) -> Result<String, Failure> {
    let code = "unit.read_failed";
    let shown = systemctl(system, at, &input.unit, input.budget_ms,
        &["show", "--property=LoadState,ActiveState,NRestarts"], code)?;
    let get = |name| runtime_property(&shown, &input.unit, name);
    if get("LoadState")? != "loaded" {
        return Err(Failure::new("unit.missing", format!("{}: systemd has not loaded this service", input.unit)));
    }
    let restarts = get("NRestarts")?.parse::<u64>()
        .map_err(|_| Failure::new(code, format!("{}: systemd gave an invalid NRestarts", input.unit)))?;
    Ok(serde_json::json!({"active_state": get("ActiveState")?, "n_restarts": restarts}).to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActiveServicesInput {
    active_services: String,
    budget_ms: u64,
}

fn active_services(system: &impl System, at: Option<&At>, input: &Value) -> Result<String, Failure> {
    let input: ActiveServicesInput = parse(input)?;
    let prefix = input.active_services.strip_suffix("*.service").ok_or_else(|| invalid("active_services pattern"))?;
    if prefix.is_empty() || prefix.len() > 128 || !prefix.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        || !(1000..=10000).contains(&input.budget_ms) {
        return Err(invalid("active_services pattern and budget_ms"));
    }
    let at = at.ok_or_else(|| invalid("active_services requires a local guest"))?;
    let limit = Duration::from_millis(input.budget_ms);
    let argv = strings(&[
        SYSTEMCTL, "--system", "list-units", "--type=service", "--state=active",
        "--plain", "--full", "--no-legend", "--no-pager", "--", &input.active_services,
    ]);
    let failed = || {
        Failure::new(
            "unit.read_failed",
            "cannot read a complete active service listing",
        )
    };
    let exit = system
        .exec_bounded(
            u32::try_from(input.budget_ms.div_ceil(1000)).map_err(|_| failed())?,
            &at.exec_local(limit, &argv),
            16 * 1024,
        )
        .map_err(|_| failed())?;
    if exit.code != Some(0) {
        return Err(failed());
    }
    let units = parse_active_services(&exit.stdout, prefix).ok_or_else(failed)?;
    Ok(serde_json::json!({"units": units}).to_string())
}

fn parse_active_services<'a>(stdout: &'a [u8], prefix: &str) -> Option<Vec<&'a str>> {
    let text = std::str::from_utf8(stdout).ok()?;
    if !text.is_empty() && !text.ends_with('\n') {
        return None;
    }
    let mut units = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut columns = line.split_ascii_whitespace();
        let name = columns.next()?;
        if units.len() == 64 || !name.starts_with(prefix)
            || !crate::unit_once::concrete_service(name)
            || columns.next()? != "loaded" || columns.next()? != "active" || columns.next().is_none() {
            return None;
        }
        units.push(name);
    }
    units.sort_unstable();
    units.dedup();
    Some(units)
}

#[cfg(test)]
#[test]
fn active_services_requires_a_complete_loaded_active_service_listing() {
    let valid = b"app-worker.service loaded active running Worker\napp-web.service loaded active exited Web\n";
    assert_eq!(parse_active_services(valid, "app-").unwrap(), ["app-web.service", "app-worker.service"]);
    assert!(parse_active_services(valid, "other-").is_none());
    assert!(parse_active_services(&valid[..valid.len() - 1], "app-").is_none());
    assert!(parse_active_services(b"app-web.service loaded failed failed Web\n", "app-").is_none());
}

fn wait_for_idle(system: &impl System, mut input: ReadInput) -> Result<String, Failure> {
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    loop {
        let left = deadline.saturating_duration_since(system.now());
        if left.is_zero() {
            return Err(Failure::new("unit.still_running", "the service has an in-flight invocation"));
        }
        input.budget_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX).clamp(1, 2000);
        let snapshot = effective_snapshot(system, None, &input)?;
        let value: Value = serde_json::from_str(&snapshot).map_err(|_| invalid("unit snapshot"))?;
        if value["job"] == "" && matches!(value["active_state"].as_str(), Some("inactive" | "failed")) {
            return Ok(snapshot);
        }
        system.sleep(Duration::from_millis(250).min(left));
    }
}

fn effective_snapshot(system: &impl System, at: Option<&At>, input: &ReadInput) -> Result<String, Failure> {
    let code = "unit.read_failed";
    let limit = Duration::from_millis(input.budget_ms);
    let failed = || Failure::new(code, "cannot read the named unit's effective properties");
    let args = strings(&[
        SYSTEMCTL, "show",
        "--property=LoadState,ActiveState,SubState,UnitFileState,InvocationID,Job,Result,FragmentPath,DropInPaths,Listen",
        "--", &input.unit,
    ]);
    let output = if let Some(at) = at.filter(|at| at.pinned()) {
        at.run_rest(system, limit, &args, "/", 8192)
            .map_err(|_| failed())?
    } else if let Some(at) = at {
        at.running(&At::query_local(system, limit, &at.state()).map_err(|_| failed())?)
            .map_err(|_| failed())?;
        let seconds = u32::try_from(input.budget_ms.div_ceil(1000)).map_err(|_| failed())?;
        system
            .exec_bounded(seconds, &at.exec_local(limit, &args), 8192)
            .map_err(|_| failed())?
    } else {
        let output = system.unit_bus().systemctl(&args, limit).map_err(|_| failed())?;
        if crate::systemd_bus::unreachable(&output) {
            return Err(Failure::new(code, crate::systemd_bus::UNREACHABLE));
        }
        if output.stdout.len() > 8192 {
            return Err(failed());
        }
        output
    };
    if output.code != Some(0) {
        return Err(failed());
    }
    let output = std::str::from_utf8(&output.stdout).map_err(|_| failed())?;
    let properties = [
        ("LoadState", "load_state"), ("ActiveState", "active_state"), ("SubState", "sub_state"),
        ("UnitFileState", "unit_file_state"), ("InvocationID", "invocation_id"),
        ("Job", "job"), ("Result", "result"), ("FragmentPath", "fragment_path"),
        ("DropInPaths", "drop_in_paths"), ("Listen", "listen"),
    ];
    let mut answer = serde_json::Map::new();
    for (property, key) in properties {
        let mut values = output.lines().filter_map(|line| {
            let (field, value) = line.split_once('=')?;
            (field == property).then_some(value)
        });
        let value = match (values.next(), values.next()) {
            (Some(value), None) => value,
            (None, None) if matches!(property, "Listen" | "Result") => "",
            _ => return Err(failed()),
        };
        if property == "DropInPaths" {
            answer.insert("unit_drop_in_paths".to_owned(), unit_drop_in_paths(&input.unit, value).into());
        }
        answer.insert(key.to_owned(), value.into());
    }
    Ok(Value::Object(answer).to_string())
}

/// Keep unit, template and prefix drop-ins. Only the type-wide directory applies to every unit of this type.
fn unit_drop_in_paths(unit: &str, paths: &str) -> String {
    let Some((_, unit_type)) = unit.rsplit_once('.') else {
        return paths.to_owned();
    };
    let type_dir = format!("{unit_type}.d");
    paths.split_ascii_whitespace()
        .filter(|path| {
            let path = Path::new(path);
            !path.is_absolute() || path.parent().and_then(Path::file_name) != Some(OsStr::new(&type_dir))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One fresh read of a unit's runtime properties, including those of a unit systemd no longer loads.
/// The caller binds independent observations to separate steps.
fn runtime_snapshot(system: &impl System, at: Option<&At>, input: &ReadInput) -> Result<String, Failure> {
    let code = "unit.read_failed";
    let shown = systemctl(
        system,
        at,
        &input.unit,
        input.budget_ms,
        &[
            "show",
            "--property=LoadState,ActiveState,SubState,UnitFileState,MainPID,ControlPID,ControlGroup,Job",
        ],
        code,
    )?;
    let get = |name| runtime_property(&shown, &input.unit, name);
    let pid = |name| {
        get(name)?.parse::<u32>().map_err(|_| {
            Failure::new(code, format!("{}: systemd gave an invalid {name}", input.unit))
        })
    };
    Ok(serde_json::json!({
        "load_state": get("LoadState")?,
        "active_state": get("ActiveState")?,
        "sub_state": get("SubState")?,
        "unit_file_state": get("UnitFileState")?,
        "main_pid": pid("MainPID")?,
        "control_pid": pid("ControlPID")?,
        "control_group": get("ControlGroup")?,
        "job": get("Job")?,
    }).to_string())
}

/// Whether the parity fields are in their admitted shape.
pub(crate) fn admitted(parity: &Parity) -> bool {
    (MIN_CALL_MS..=MAX_CALL_MS).contains(&parity.call_ms)
        && parity.polls >= 1
        && parity.poll_ms >= 1
        && u64::from(parity.polls - 1).saturating_mul(parity.poll_ms) <= MAX_SETTLE_MS
}

/// The unit branch of `process.restart`: the first read, the boot policy where it differs, a read of the run, then a
/// restart only while the unit still runs the pinned run and no earlier execution of this order journaled its note; the
/// note is synced before the blocking restart. A settle of at most `polls` reads, `poll_ms` apart, waits while no new run
/// shows or the new run is `activating`, `reloading` or `deactivating`. A new run has a non-empty `InvocationID` other than
/// the pinned one; it is ready when it is loaded, `active` and at the boot policy. Answers `{"invocation_id",
/// "restarted"}`, `restarted` being `now`, `already` (the pinned run had ended, nothing sent) or `recovered` (an earlier
/// execution's note, nothing sent).
///
/// # Errors
///
/// `unit.apply_failed` for the first read, the read of the run, the note or the restart; `unit.missing` for a unit not
/// loaded; `unit.boot_failed` for the `enable` or `disable`; `unit.read_failed` for a read of the settle;
/// `unit.restart_unverified` when no new run shows, `unit.restart_unresolved` when none shows after an earlier attempt; and
/// `unit.state_mismatch` for a new run that settled anywhere but ready.
pub(crate) fn restart(
    system: &impl System,
    unit: &str,
    budget_ms: u64,
    parity: &Parity,
    attempt: Attempt<'_>,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<String, Failure> {
    let before = show(system, None, unit, budget_ms, "unit.apply_failed")?;
    if before.load != "loaded" {
        return Err(Failure::new("unit.missing", describe(unit, &before, "")));
    }
    let file = if parity.enabled {
        "enabled"
    } else {
        "disabled"
    };
    if before.file != file {
        systemctl(
            system,
            None,
            unit,
            budget_ms,
            &[if parity.enabled { "enable" } else { "disable" }],
            "unit.boot_failed",
        )?;
    }
    // The run is read after the boot policy, so a run that changed meanwhile is left alone.
    let (_, current) = invocation(system, None, unit, budget_ms, "unit.apply_failed")?;
    let pinned = parity.expect_invocation.as_str();
    let restarted = if matches!(attempt, Attempt::Recovered(Some(_))) {
        "recovered"
    } else if current != pinned {
        "already"
    } else {
        note(&serde_json::json!({"unit": unit, "invocation_id": pinned})).map_err(|detail| {
            Failure::new("unit.apply_failed", format!("{unit}: note: {detail}"))
        })?;
        // Blocking: systemctl answers once the restart job has finished, and fails when it failed.
        systemctl(
            system,
            None,
            unit,
            parity.call_ms,
            &["restart"],
            "unit.apply_failed",
        )
        .map_err(|error| {
            let readback = show(system, None, unit, budget_ms, "unit.read_failed").ok();
            error.with_runtime_state(readback.as_ref().map(|state| state.active.as_str()))
        })?;
        "now"
    };
    // An empty invocation is no run yet: the wait goes on for it.
    let new = |id: &str| !id.is_empty() && id != pinned;
    let read = || -> Result<(Shown, String, bool, bool), Failure> {
        let (shown, id) = invocation(system, None, unit, budget_ms, "unit.read_failed")?;
        let ready = !id.is_empty()
            && shown.load == "loaded"
            && shown.active == "active"
            && shown.file == file;
        let settling = matches!(
            shown.active.as_str(),
            "activating" | "reloading" | "deactivating"
        );
        Ok((shown, id, ready, settling))
    };
    let mut run = read()?;
    for _ in 1..parity.polls {
        if new(&run.1) && (run.2 || !run.3) {
            break;
        }
        system.sleep(Duration::from_millis(parity.poll_ms));
        run = read()?;
    }
    let (shown, id, ready, _) = run;
    if !new(&id) {
        return Err((if restarted == "recovered" {
            Failure::new(
                "unit.restart_unresolved",
                format!(
                    "after an earlier attempt no new run showed: {}",
                    describe(unit, &shown, &id)
                ),
            )
        } else {
            Failure::new(
                "unit.restart_unverified",
                format!(
                    "the pinned run {pinned} is still in place: {}",
                    describe(unit, &shown, &id)
                ),
            )
        }).with_runtime_state(Some(&shown.active)));
    }
    if !ready {
        return Err(Failure::new(
            "unit.state_mismatch",
            describe(unit, &shown, &id),
        ).with_runtime_state(Some(&shown.active)));
    }
    Ok(serde_json::json!({"invocation_id": id, "restarted": restarted}).to_string())
}
