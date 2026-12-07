//! `systemd.unit.ensure`: one unit, enabled or disabled, running or stopped. Lifted from `Site::php_unit` of the route
//! family; the unit name comes from input. `strict` keeps the process family's rules: exact states, one code per phase, a
//! final stop, a reported read-back, and a boot policy alone. A strict order may take `at`: the same calls run inside one
//! running Incus instance on the Node, as root through `incus exec`, and a unit systemd reports with `NeedDaemonReload=yes`
//! there is loaded again with `systemctl daemon-reload` before its first read counts.
//!
//! `reset_failed` clears one unit's failed state and does not start it. The final read is off `failed` whenever it was
//! requested. `try_restart` restarts a loaded active run when the read immediately before the command is still that
//! invocation, and leaves every other unit as it is. The command cannot be conditional on the invocation.
//! [`manager_ensure`] (`systemd.manager.ensure`) converges the one systemd manager on the machine: it reloads once when a
//! unit still needs that, or once for a `files` nonce whose units `show '*'` omits, and it never starts a service.

use std::sync::LazyLock;

use std::time::Duration;

use regex::Regex;
use serde::Deserialize;

use crate::at::At;
use crate::fs;
use crate::{bounded, invalid, parse, strings, Failure, Ids, System};

const SYSTEMCTL: &str = "/usr/bin/systemctl";

static UNIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9@_.:-]{1,200}\.(service|timer|socket)$").expect("a valid pattern"));

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    unit: String,
    /// Omit for a strict guest start or stop that preserves the unit's boot policy.
    enabled: Option<bool>,
    /// Optional only with `strict`, which then converges the boot policy alone.
    #[serde(default)]
    state: Option<State>,
    /// How long the unit may take to leave a transitional state (`activating`, `deactivating`) and settle. With `strict`,
    /// how long each `systemctl` call may take.
    budget_ms: u64,
    #[serde(default)]
    strict: bool,
    /// Only with `strict`: answer the read-back as output.
    #[serde(default)]
    report: Option<bool>,
    /// Only with `strict` and `state: stopped`: one more blocking stop after the converge, on every run.
    #[serde(default)]
    final_stop: Option<bool>,
    /// Clear `ActiveState=failed` with `systemctl reset-failed`. It does not start the unit.
    #[serde(default)]
    reset_failed: Option<bool>,
    /// Restart the pinned run with `systemctl try-restart`, and leave a unit that is not that run as it is.
    #[serde(default)]
    try_restart: Option<bool>,
    /// The `InvocationID` `try_restart` still has to replace. Required with `try_restart`, and only then.
    #[serde(default)]
    from_invocation: Option<String>,
    /// Require this Incus incarnation before changing a strict guest unit.
    #[serde(default)]
    expect_uuid: Option<String>,
    /// Converge activity without changing how the unit is enabled.
    #[serde(default)]
    preserve_enabled: bool,
    /// Pin the fragment and drop-ins of the unit a guarded write is allowed to change.
    #[serde(default)]
    expected_identity: Option<UnitIdentity>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitIdentity {
    fragment_path: String,
    drop_in_paths: String,
}

/// The fields the positional form takes: `unit`, `enabled`, `state` and `budget_ms`.
const POSITIONAL: usize = 4;

/// The longest settle budget an order may give.
const MAX_BUDGET_MS: u64 = 300_000;

/// The shortest: each `systemctl` call is bounded in whole seconds, so a budget under one second cannot be kept.
const MIN_BUDGET_MS: u64 = 1_000;

/// How often a settling unit is read again.
const INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Stopped,
}

/// What `systemd.unit.ensure` answers: its changes, and with `report` the read-back as JSON output.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Ensured {
    /// How many changes it made.
    pub changes: u32,
    /// `{changes, load_state, active_state, unit_file_state, next_elapse}` when the order asked for `report`.
    pub report: Option<String>,
}

/// [`unit_ensure_answer`]'s changes.
///
/// # Errors
///
/// As [`unit_ensure_answer`].
pub fn unit_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    unit_ensure_answer(system, input).map(|ensured| ensured.changes)
}

/// Reads the unit once it has settled, changes only what differs, waits for it to settle again, reads it back, and answers
/// how many changes it made. A transitional state never counts as the terminal one asked for. With `strict`, see
/// [`strict`].
///
/// # Errors
///
/// `host.input_invalid` for a unit name, budget or field outside the admitted shape, and `unit.ensure_failed` for a failed
/// change, a unit still in transition when its budget ends, or a read-back that differs. A strict order answers its own codes.
pub fn unit_ensure_answer(system: &impl System, input: &serde_json::Value) -> Result<Ensured, Failure> {
    if input.get("guarded_stop").is_some() {
        return crate::unit_guarded_stop::apply(system, input).map(|changes| Ensured { changes, report: None });
    }

    // `null` is not absence: only an omitted field takes its default. The positional form keeps its four fields, so a
    // new field is only ever named.
    if ["enabled", "state", "report", "final_stop", "reset_failed", "try_restart", "from_invocation", "preserve_enabled", "expected_identity"]
        .iter()
        .any(|field| input.get(field).is_some_and(serde_json::Value::is_null))
        || input.as_array().is_some_and(|fields| fields.len() > POSITIONAL)
    {
        return Err(invalid("state, report, final_stop, reset_failed, try_restart and from_invocation"));
    }
    let (input, at) = crate::at::take(input)?;
    let input: Input = parse(&input)?;
    if input.expect_uuid.as_ref().is_some_and(|uuid| {
        at.is_none() || !input.strict || input.try_restart == Some(true)
            || uuid.len() != 36 || !uuid.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    }) {
        return Err(invalid("expect_uuid"));
    }
    if input.preserve_enabled && (!input.strict || input.enabled == Some(true) || (input.state.is_none() && input.reset_failed != Some(true))) {
        return Err(invalid("preserve_enabled requires strict activity or reset"));
    }
    if input.enabled.is_none() && !input.preserve_enabled && !(at.is_some() && input.strict && input.state.is_some()
        && input.reset_failed.is_none() && input.try_restart.is_none()) {
        return Err(invalid("enabled: required except for a strict guest start or stop"));
    }
    if at.is_some() && !input.strict && input.try_restart != Some(true) {
        return Err(invalid("at takes strict"));
    }
    let named = UNIT.is_match(&input.unit)
        || input.try_restart == Some(true) && crate::unit_once::concrete_service(&input.unit);
    if !named || input.unit.starts_with('-') || input.budget_ms < MIN_BUDGET_MS || input.budget_ms > MAX_BUDGET_MS {
        return Err(invalid("unit"));
    }
    if input.from_invocation.is_some() != (input.try_restart == Some(true)) {
        return Err(invalid("try_restart"));
    }
    if let Some(identity) = input.expected_identity.as_ref() {
        let activity = input.state.is_some() && input.try_restart.is_none();
        let restart = input.state.is_none() && input.try_restart == Some(true);
        let allowed = match at.as_ref() {
            Some(at) => at.pinned() && input.strict && activity,
            None => !input.strict && (input.state == Some(State::Stopped) || restart),
        };
        if !allowed || input.enabled != Some(false) || input.report.is_some() || input.final_stop.is_some() || input.preserve_enabled
            || !identity.fragment_path.starts_with('/') || !bounded(&identity.fragment_path)
            || identity.drop_in_paths.len() > 4096 || identity.drop_in_paths.contains(['\n', '\r', '\0'])
        {
            return Err(invalid("expected_identity"));
        }
    }
    if input.try_restart == Some(true) {
        if input.strict || input.state.is_some() || input.report.is_some() || input.final_stop.is_some() {
            return Err(invalid("try_restart"));
        }
        let Some(invocation) = input.from_invocation.as_deref() else {
            return Err(invalid("try_restart"));
        };
        if invocation.contains(['\n', '\r', '\0']) || invocation.len() > 128 {
            return Err(invalid("from_invocation"));
        }
        return try_restart(system, &input, invocation, at.as_ref());
    }
    if input.strict {
        return strict(system, &input, at.as_ref());
    }
    let (Some(state), None, None) = (input.state, input.report, input.final_stop) else {
        return Err(invalid("state, report and final_stop"));
    };
    plain(system, &input, state)
}

/// Check the unit source just before taking action. Systemd reads the effective fragment and drop-ins over D-Bus.
fn check_identity(input: &Input, systemctl: &impl Fn(&[&str]) -> Result<String, String>) -> Result<(), String> {
    let Some(expected) = &input.expected_identity else { return Ok(()) };
    let shown = systemctl(&["show", "--property=LoadState,FragmentPath,DropInPaths"])?;
    let value = |key| shown.lines().find_map(|line| {
        let (field, value) = line.split_once('=')?;
        (field == key).then_some(value)
    });
    if value("LoadState") != Some("loaded") || value("FragmentPath") != Some(expected.fragment_path.as_str())
        || value("DropInPaths") != Some(expected.drop_in_paths.as_str())
    {
        return Err(format!("{}: effective unit identity changed", input.unit));
    }
    Ok(())
}

/// The non-strict converge: one deadline, `--no-block` starts and stops, and a poll until the unit has settled.
fn plain(system: &impl System, input: &Input, state: State) -> Result<Ensured, Failure> {
    let failed = |detail: String| Failure::new("unit.ensure_failed", detail);
    let want_enabled = input.enabled.ok_or_else(|| invalid("enabled"))?;
    // The budget bounds the whole action: every call gets at most the time left, and a start or stop does not wait on the
    // unit (`--no-block`); the action polls the unit itself.
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    // Each call goes to the host's systemd over its D-Bus API, within the time left.
    let systemctl = |args: &[&str]| {
        let left = deadline.saturating_duration_since(system.now()).max(Duration::from_millis(1));
        crate::systemd_bus::text(system, &[strings(&["/usr/bin/systemctl"]), strings(args), vec![input.unit.clone()]].concat(), left)
    };
    let settled = || -> Result<(bool, bool, bool, bool), String> {
        loop {
            let (enabled, active, was_failed, loaded) = observe(&systemctl)?;
            match active {
                Active::Running => return Ok((enabled, true, was_failed, loaded)),
                Active::Stopped => return Ok((enabled, false, was_failed, loaded)),
                Active::Transitional(state) if system.now() >= deadline => return Err(format!("{} still {state} after its budget", input.unit)),
                Active::Transitional(_) => system.sleep(INTERVAL.min(deadline.saturating_duration_since(system.now()))),
            }
        }
    };
    let want_running = state == State::Running;
    let mut changes = 0;
    let (enabled, running, was_failed, loaded) = settled().map_err(failed)?;
    check_identity(input, &systemctl).map_err(failed)?;
    if input.reset_failed == Some(true) && was_failed {
        // `reset-failed` clears the failed state and does not start the unit.
        systemctl(&["reset-failed"]).map_err(failed)?;
        changes += 1;
    }
    // A unit systemd has not loaded cannot be started. The removal order clears its failed state and leaves it absent.
    if input.reset_failed == Some(true) && !loaded {
        if want_enabled || want_running {
            return Err(failed(format!("{} is not loaded", input.unit)));
        }
        let (_, running, was_failed, _) = settled().map_err(failed)?;
        if running || was_failed {
            return Err(failed(format!("{} read-back", input.unit)));
        }
        return Ok(Ensured { changes, report: None });
    }
    if enabled != want_enabled {
        systemctl(&[if want_enabled { "enable" } else { "disable" }]).map_err(failed)?;
        changes += 1;
    }
    if running != want_running {
        systemctl(&[if want_running { "start" } else { "stop" }, "--no-block"]).map_err(failed)?;
        changes += 1;
    }
    let (enabled, running, still_failed, _) = settled().map_err(failed)?;
    // A cleared failure must not still be `failed`. `failed` is stopped for the activity check, so it is compared on its own.
    if (enabled, running) != (want_enabled, want_running) || (input.reset_failed == Some(true) && still_failed) {
        return Err(failed(format!("{} read-back", input.unit)));
    }
    Ok(Ensured { changes, report: None })
}

/// The process family's unit rules, as `process.ensure_state` and `schedule.ensure_timer` keep them. Each call is its own
/// `systemctl ... -- <unit>` in the executor's environment, bounded by `budget_ms` alone; no deadline spans the order, and
/// nothing waits for a transition.
/// The first read is taken as found: it must answer `LoadState`, `ActiveState`, `SubState` and `UnitFileState` and, with
/// `report`, `NextElapseUSecRealtime`, and then be `loaded`. Only an exact differing `UnitFileState` (`enabled` or `disabled`)
/// changes the boot policy, and only an exact differing `ActiveState` (`active` or `inactive`) runs a blocking start or stop,
/// so an `activating` unit stops at once. `final_stop` runs one more blocking stop. One read-back must answer the same
/// properties and be `loaded` with the exact `UnitFileState` and, when the order names a state, the exact `ActiveState`.
/// Without a state only the boot policy converges, and the activity is reported as found. When `reset_failed` is set, the
/// final read is still off `failed`.
///
/// # Errors
///
/// `host.input_invalid` for a present `final_stop` without `state: stopped`; `unit.apply_failed` for a failed or incomplete
/// first read, or a change that fails or outlasts `budget_ms`; `unit.missing` for a complete first read that is not `loaded`;
/// `unit.stop_failed` for a final stop that fails or outlasts `budget_ms`; `unit.read_failed` for a failed or incomplete
/// read-back; `unit.state_mismatch` for a read-back that differs.
///
/// With `at`, `incus query` first reads the instance as running, else `unit.apply_failed`; every call then runs inside it
/// through [`At::exec`] with the same limit, and the reads also ask for `NeedDaemonReload`. A first read that answers `yes`
/// runs `systemctl daemon-reload` once, counted as a change, and the read after it is the one taken as found.
fn strict(system: &impl System, input: &Input, at: Option<&At>) -> Result<Ensured, Failure> {
    if input.final_stop.is_some() && input.state != Some(State::Stopped) {
        return Err(invalid("final_stop"));
    }
    let commands = UnitCommands { system, input, at };
    commands.require_running()?;
    if let (Some(at), Some(uuid)) = (at, &input.expect_uuid) {
        let guest = At::query_local(system, Duration::from_millis(input.budget_ms), &at.info())
            .ok().and_then(|output| serde_json::from_str::<serde_json::Value>(&output).ok());
        if !guest.is_some_and(|guest| guest["config"]["volatile.uuid"] == *uuid) {
            return Err(Failure::new("unit.guest_changed", "the Incus guest no longer has the expected UUID"));
        }
    }

    let systemctl = |args: &[&str], code| commands.systemctl(args, code);
    let mut changes = 0;
    let mut before = shown(&systemctl, input, at, "unit.apply_failed")?;
    if input.enabled.is_some() && !input.preserve_enabled && before.reload {
        // `daemon-reload` takes no unit: systemd loads every changed unit file again.
        let exit = commands.run(&strings(&[SYSTEMCTL, "daemon-reload"]), "unit.apply_failed")?;
        if exit.code != Some(0) {
            return Err(Failure::new("unit.apply_failed", format!("{}: daemon-reload exited {:?}", input.unit, exit.code)));
        }
        changes += 1;
        before = shown(&systemctl, input, at, "unit.apply_failed")?;
    }
    check_identity(input, &|args| systemctl(args, "unit.apply_failed").map_err(|error| error.detail))
        .map_err(|detail| Failure::new("unit.apply_failed", detail))?;
    if input.reset_failed == Some(true) && before.active == "failed" {
        // Clears the failed state of this unit and does not start it.
        systemctl(&["reset-failed"], "unit.apply_failed")?;
        changes += 1;
        before = shown(&systemctl, input, at, "unit.apply_failed")?;
    }
    if before.load != "loaded" {
        // A removed unit stays absent: reset its failed state and do not enable, start, or stop it.
        if input.reset_failed == Some(true) && input.enabled == Some(false) && input.state != Some(State::Running) {
            let after = shown(&systemctl, input, at, "unit.read_failed")?;
            let started = matches!(after.active.as_str(), "active" | "activating" | "reloading");
            let stopped = input.state != Some(State::Stopped) || after.active == "inactive";
            if started || after.active == "failed" || !stopped || after.load != before.load {
                return Err(Failure::new("unit.state_mismatch", format!("{}: LoadState={} ActiveState={}", input.unit, after.load, after.active)));
            }
            return Ok(Ensured { changes, report: reported(input, changes, &after) });
        }
        return Err(Failure::new("unit.missing", format!("{} load state {}", input.unit, before.load)));
    }
    let file = input.enabled.filter(|_| !input.preserve_enabled).map(|enabled| if enabled { "enabled" } else { "disabled" });
    let active = input.state.map(|state| if state == State::Running { "active" } else { "inactive" });
    if let Some(file) = file.filter(|file| before.file != *file) {
        systemctl(&[if file == "enabled" { "enable" } else { "disable" }], "unit.apply_failed")?;
        changes += 1;
    }
    if let Some(active) = active.filter(|active| before.active != *active) {
        // Blocking: systemctl answers once the job has finished, and fails when it failed.
        systemctl(&[if active == "active" { "start" } else { "stop" }], "unit.apply_failed")
            .map_err(|error| commands.with_process_readback(error))?;
        changes += 1;
    }
    if input.final_stop == Some(true) {
        // A plain stop after the converge, every time, so a unit that came back stops again. It waits for its job, as the
        // converge's stop does, and counts no change.
        systemctl(&["stop"], "unit.stop_failed").map_err(|error| commands.with_process_readback(error))?;
    }
    let after = shown(&systemctl, input, at, "unit.read_failed")?;
    // With no `state`, the activity check below does not run. A requested reset must leave the failed state.
    let still_failed = input.reset_failed == Some(true) && after.active == "failed";
    // With `at`, convergence also needs systemd to have loaded the unit file as it is now.
    let wrong_policy = file.map_or(after.file != before.file, |file| after.file != file || after.reload);
    if after.load != "loaded" || wrong_policy || active.is_some_and(|active| after.active != active) || still_failed {
        return Err(Failure::new(
            "unit.state_mismatch",
            format!("{}: LoadState={} ActiveState={} SubState={} UnitFileState={}", input.unit, after.load, after.active, after.sub, after.file),
        ).with_runtime_state(Some(&after.active)));
    }
    Ok(Ensured { changes, report: reported(input, changes, &after) })
}

/// The read-back `report` asks for, or nothing.
fn reported(input: &Input, changes: u32, shown: &Shown) -> Option<String> {
    (input.report == Some(true)).then(|| {
        serde_json::json!({
            "changes": changes,
            "load_state": shown.load,
            "active_state": shown.active,
            "unit_file_state": shown.file,
            "next_elapse": shown.next_elapse.clone().unwrap_or_default(),
        })
        .to_string()
    })
}

/// A unit's properties from one strict read. `next_elapse` is required only with `report`.
struct Shown {
    load: String,
    active: String,
    sub: String,
    file: String,
    next_elapse: Option<String>,
    /// `NeedDaemonReload=yes`, read only with `at`.
    reload: bool,
}

/// One strict read, the process family's `systemctl show`. A failed read, or one that leaves out `LoadState`,
/// `ActiveState`, `SubState`, `UnitFileState` or, with `report`, `NextElapseUSecRealtime`, is `code`. With `at`, the read
/// also asks for `NeedDaemonReload`.
fn shown(systemctl: &impl Fn(&[&str], &'static str) -> Result<String, Failure>, input: &Input, at: Option<&At>, code: &'static str) -> Result<Shown, Failure> {
    let mut properties = vec!["show", "--property=LoadState", "--property=ActiveState", "--property=SubState", "--property=UnitFileState", "--property=NextElapseUSecRealtime"];
    if at.is_some() {
        properties.push("--property=NeedDaemonReload");
    }
    let shown = systemctl(&properties, code)?;
    let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(|value| value.trim().to_owned());
    let next_elapse = value("NextElapseUSecRealtime");
    // With `at`, the property is required and must be one systemd's two answers.
    let reload = match (at.is_some(), value("NeedDaemonReload").as_deref()) {
        (false, _) | (true, Some("no")) => false,
        (true, Some("yes")) => true,
        (true, _) => return Err(Failure::new(code, format!("{}: NeedDaemonReload is missing or not yes or no", input.unit))),
    };
    match (value("LoadState"), value("ActiveState"), value("SubState"), value("UnitFileState")) {
        (Some(load), Some(active), Some(sub), Some(file)) if input.report != Some(true) || next_elapse.is_some() => Ok(Shown { load, active, sub, file, next_elapse, reload }),
        _ => Err(Failure::new(code, format!("{}: systemd left a property out", input.unit))),
    }
}

/// A unit's activity as systemd reports it.
enum Active {
    Running,
    Stopped,
    /// `activating`, `deactivating` or any state systemd reports between the two.
    Transitional(String),
}

/// Whether the unit is enabled, and its activity, as systemd reports it. Only a reported state counts, `not-found`
/// included; a unit that cannot be read fails, so an unread state never passes for a stopped one.
fn observe(systemctl: &impl Fn(&[&str]) -> Result<String, String>) -> Result<(bool, Active, bool, bool), String> {
    let shown = systemctl(&["show", "--property=LoadState,UnitFileState,ActiveState"])?;
    let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(str::trim);
    let (Some(load), Some(active)) = (value("LoadState"), value("ActiveState")) else {
        return Err("systemd gave no state".to_owned());
    };
    if !matches!(load, "loaded" | "not-found" | "masked") {
        return Err(format!("unit load state {load}"));
    }
    let enabled = matches!(value("UnitFileState").unwrap_or_default(), "enabled" | "enabled-runtime");
    let failed = active == "failed";
    let loaded = load == "loaded";
    let active = match active {
        "active" | "reloading" => Active::Running,
        "inactive" | "failed" => Active::Stopped,
        other => Active::Transitional(other.to_owned()),
    };
    Ok((enabled, active, failed, loaded))
}

/// Fixed systemctl calls on the Node or inside the selected running guest, with a bound per call.
struct UnitCommands<'a, S> {
    system: &'a S,
    input: &'a Input,
    at: Option<&'a At>,
}

impl<S: System> UnitCommands<'_, S> {
    fn with_process_readback(&self, error: Failure) -> Failure {
        if self.at.is_some() || !self.input.unit.ends_with(".service") {
            return error;
        }
        let answer = self.systemctl(&["show", "--property=ActiveState"], "unit.read_failed").ok();
        error.with_runtime_state(answer.as_deref().and_then(|output| {
            output.lines().find_map(|line| line.strip_prefix("ActiveState="))
        }))
    }

    fn run(&self, argv: &[String], code: &'static str) -> Result<crate::Exit, Failure> {
        let limit = Duration::from_millis(self.input.budget_ms);
        match self.at {
            Some(at) if at.pinned() => at.run_rest(self.system, limit, argv, "/", 8192),
            Some(at) => self.system.run_for(limit, &at.exec(limit, argv)),
            // On the Node the call goes to systemd's D-Bus API; a blocking start, stop or try-restart waits for its job.
            None => self.system.unit_bus().systemctl(argv, limit),
        }
        .map_err(|detail| Failure::new(code, detail))
    }

    fn systemctl(&self, args: &[&str], code: &'static str) -> Result<String, Failure> {
        let unit = &self.input.unit;
        let exit = self.run(&[strings(&[SYSTEMCTL]), strings(args), strings(&["--", unit])].concat(), code)?;
        match exit.code {
            Some(0) => Ok(String::from_utf8_lossy(&exit.stdout).into_owned()),
            Some(124 | 137) => Err(Failure::new(code, format!("{unit}: systemctl {} outlasted {} ms", args[0], self.input.budget_ms))),
            _ => Err(Failure::new(code, String::from_utf8_lossy(&exit.stderr).trim().to_owned())),
        }
    }

    fn require_running(&self) -> Result<(), Failure> {
        let Some(at) = self.at else { return Ok(()); };
        let limit = Duration::from_millis(self.input.budget_ms);
        require_running(self.system, at, limit, "unit.apply_failed")
    }
}

fn require_running(system: &impl System, at: &At, limit: Duration, code: &'static str) -> Result<(), Failure> {
    let state = At::query_local(system, limit, &at.state()).map_err(|detail| Failure::new(code, detail))?;
    at.running(&state).map_err(|detail| Failure::new(code, detail))
}

/// One run as `try_restart` reads it.
struct Run {
    load: String,
    active: String,
    invocation: String,
}

/// Restarts one loaded active run when the read immediately before `try-restart` is still `invocation`, or leaves the unit
/// as it is. `try-restart` takes the unit name only and cannot be conditional on the invocation. A unit that is not that
/// run on that read is not started and not restarted. When the invocation changed before the command, the order fails and
/// does not report success. A repeat reads the new invocation and does not restart again.
///
/// # Errors
///
/// `unit.apply_failed` for a failed read, reset or try-restart, or one that outlasts `budget_ms`. `unit.state_mismatch`
/// when the invocation changed before `try-restart`, when a try-restart does not replace the run, or when a unit that was
/// not that run reads back as started.
fn try_restart(system: &impl System, input: &Input, invocation: &str, at: Option<&At>) -> Result<Ensured, Failure> {
    let commands = UnitCommands { system, input, at };
    commands.require_running()?;
    let systemctl = |args: &[&str], code| commands.systemctl(args, code);
    let read = |code| run_of(&systemctl, input, code);
    let mut changes = 0;
    let mut before = read("unit.apply_failed")?;
    if input.reset_failed == Some(true) && before.active == "failed" {
        systemctl(&["reset-failed"], "unit.apply_failed")?;
        changes += 1;
        before = read("unit.apply_failed")?;
    }
    let matched = before.load == "loaded" && before.active == "active" && before.invocation == invocation;
    if matched {
        // `try-restart` takes the unit name only. It cannot be conditional on the invocation. A run that changed before
        // the command fails the order, and the command does not run.
        let held = read("unit.apply_failed")?;
        if held.load != "loaded" || held.active != "active" || held.invocation != invocation {
            return Err(Failure::new(
                "unit.state_mismatch",
                format!("{}: LoadState={} ActiveState={} InvocationID={}", input.unit, held.load, held.active, held.invocation),
            ));
        }
        check_identity(input, &|args| systemctl(args, "unit.apply_failed").map_err(|error| error.detail))
            .map_err(|detail| Failure::new("unit.apply_failed", detail))?;
        systemctl(&["try-restart"], "unit.apply_failed").map_err(|error| commands.with_process_readback(error))?;
        changes += 1;
    }
    let after = read("unit.read_failed")?;
    let replaced = after.load == "loaded" && after.active == "active" && after.invocation != invocation;
    let unchanged = after.load == before.load && after.active == before.active && after.invocation == before.invocation;
    let was_running = before.load == "loaded" && matches!(before.active.as_str(), "active" | "activating" | "reloading");
    let started = !was_running && after.load == "loaded" && matches!(after.active.as_str(), "active" | "activating" | "reloading");
    if (matched && !replaced) || (!matched && (!unchanged || started)) {
        return Err(Failure::new(
            "unit.state_mismatch",
            format!("{}: LoadState={} ActiveState={} InvocationID={}", input.unit, after.load, after.active, after.invocation),
        ).with_runtime_state(Some(&after.active)));
    }
    Ok(Ensured { changes, report: None })
}

/// `LoadState`, `ActiveState` and `InvocationID` of one unit.
fn run_of(systemctl: &impl Fn(&[&str], &'static str) -> Result<String, Failure>, input: &Input, code: &'static str) -> Result<Run, Failure> {
    let shown = systemctl(&["show", "--property=LoadState", "--property=ActiveState", "--property=InvocationID"], code)?;
    let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(|value| value.trim().to_owned());
    match (value("LoadState"), value("ActiveState"), value("InvocationID")) {
        (Some(load), Some(active), Some(invocation)) => Ok(Run { load, active, invocation }),
        _ => Err(Failure::new(code, format!("{}: systemd left a property out", input.unit))),
    }
}

/// One file change the caller wrote. `show '*'` can omit those units, so `NeedDaemonReload` alone does not ask for a reload.
/// The Gateway sends this explicitly. `nonce` names the change. `marker` is where that nonce is recorded once the reload has
/// converged. `units` are the names the files define.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Files {
    nonce: String,
    marker: String,
    units: Vec<String>,
}

/// The order for [`manager_ensure`]: the manager has reloaded, within `budget_ms`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagerInput {
    reloaded: bool,
    budget_ms: u64,
    /// Present when the caller wrote unit files the manager may not hold yet. Feature `systemd.manager.ensure_files`.
    #[serde(default)]
    files: Option<Files>,
    /// Run one explicit reload without inferring whether it is needed from the loaded units.
    #[serde(default)]
    force: bool,
}

/// One exposed variable in the system manager's environment.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagerVariable {
    name: String,
    value: String,
}

/// Converge one variable of the manager in a bounded guest exec.
fn ensure_manager_variable(
    system: &impl System,
    input: &serde_json::Value,
    at: Option<&At>,
) -> Result<u32, Failure> {
    let details = input.as_object().filter(|fields| fields.len() == 2).ok_or_else(|| invalid("manager environment input"))?;
    let at = at.ok_or_else(|| invalid("manager environment needs a guest"))?;
    let budget = details.get("budget_ms").and_then(serde_json::Value::as_u64)
        .filter(|value| (MIN_BUDGET_MS..=MAX_BUDGET_MS).contains(value))
        .ok_or_else(|| invalid("manager environment budget"))?;
    let value = details.get("environment").filter(|value| value.is_object())
        .ok_or_else(|| invalid("manager environment must be an object"))?;
    let ManagerVariable { name, value } = parse(value)?;
    if !matches!(name.as_str(), "NO_PROXY" | "no_proxy")
        || value.len() > 4096
        || !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.,:/-%+@[]".contains(&byte))
    {
        return Err(invalid("manager environment variable"));
    }
    let limit = Duration::from_millis(budget);
    // The full show-environment output and error text can contain unrelated secret values.
    let execute = |args: &[&str]| {
        let argv = at.exec_local(limit, &strings(args));
        system.run_for(limit, &argv).ok().filter(|exit| exit.code == Some(0))
            .ok_or_else(|| Failure::new("manager.ensure_failed", "guest manager environment call failed"))
    };
    let assignment = format!("{name}={value}");
    let matches = || -> Result<bool, Failure> {
        let answer = execute(&[SYSTEMCTL, "show-environment"])?;
        Ok(answer.stdout.split(|byte| *byte == b'\n').any(|line| line == assignment.as_bytes()))
    };
    if matches()? {
        return Ok(0);
    }
    execute(&[SYSTEMCTL, "set-environment", "--", &assignment])?;
    if !matches()? {
        return Err(Failure::new("manager.state_mismatch", "guest manager environment read-back differs"));
    }
    Ok(1)
}

/// What one `systemctl show '*'` said about a reload.
struct Reload {
    /// Some returned unit answered `NeedDaemonReload=yes`.
    needs: bool,
    /// `Id` values the show returned. A unit the manager has not loaded is absent.
    ids: Vec<String>,
}

/// `systemd.manager.ensure`: the one systemd manager on this machine has loaded its unit files.
///
/// The order `reloaded: true` is the desired state. The read is `systemctl show --property=Id --property=NeedDaemonReload -- '*'`,
/// which lists units the manager already holds. One `NeedDaemonReload=yes` runs `systemctl daemon-reload` once. The read after
/// it must be all `no`. A repeat finds `no` and answers 0.
///
/// `files` is the caller's request to reload for unit files that show can omit. When any named unit is absent and `marker`
/// does not already hold `nonce`, `daemon-reload` runs once. After the read-back is all `no`, the nonce is written to the
/// marker. A repeat with the same nonce answers 0 and does not reload. A different nonce is a new change. Without `files`,
/// an all-`no` show does not reload. With `force: true`, the action instead runs an explicit reload and requires its
/// successful exit, without checking `NeedDaemonReload`. The two options are mutually exclusive. Neither starts or
/// restarts a service. `at` is supported with `force: true` and runs the fixed reload in the running guest.
///
/// # Errors
///
/// `host.input_invalid` when `reloaded` is not `true`, the budget is outside 1 s to 300 s, or `files` is not a nonce, an
/// absolute marker and one to eight unit names. `manager.ensure_failed` when a call fails, outlasts the budget, the show is
/// not `NeedDaemonReload=yes` or `no` for each unit, or the marker cannot be recorded. `manager.state_mismatch` when a unit
/// still needs a reload after the read-back.
pub fn manager_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let (input, at) = crate::at::take(input)?;
    if input.get("environment").is_some() {
        return ensure_manager_variable(system, &input, at.as_ref());
    }
    if let Some(force) = input.get("force") {
        if force != &serde_json::Value::Bool(true) || input.get("files").is_some() {
            return Err(invalid("force: true, without files"));
        }
    } else if input.as_array().is_some_and(|fields| fields.len() > 3) {
        return Err(invalid("force: named input only"));
    }
    if input.get("files").is_some_and(serde_json::Value::is_null) {
        return Err(invalid("files"));
    }
    if input.get("reloaded").is_some_and(serde_json::Value::is_null) || input.get("budget_ms").is_some_and(serde_json::Value::is_null) {
        return Err(invalid("reloaded"));
    }
    let input: ManagerInput = parse(&input)?;
    if !input.reloaded || input.budget_ms < MIN_BUDGET_MS || input.budget_ms > MAX_BUDGET_MS {
        return Err(invalid("reloaded"));
    }
    if input.files.as_ref().is_some_and(|files| !files_ok(files)) {
        return Err(invalid("files"));
    }
    if at.is_some() && !input.force {
        return Err(invalid("at requires force: true"));
    }
    let limit = Duration::from_millis(input.budget_ms);
    let answered = |exit: crate::Exit| match exit.code {
        Some(0) => Ok(String::from_utf8_lossy(&exit.stdout).into_owned()),
        Some(124 | 137) => Err(Failure::new("manager.ensure_failed", format!("manager command outlasted {} ms", input.budget_ms))),
        _ => Err(Failure::new("manager.ensure_failed", String::from_utf8_lossy(&exit.stderr).trim().to_owned())),
    };
    // Inside a guest `systemctl` runs there; on the Node the manager answers over its D-Bus API.
    let execute = |argv: &[String]| answered(system.run_for(limit, argv).map_err(|error| Failure::new("manager.ensure_failed", error))?);
    let run = |argv: &[&str]| {
        answered(system.unit_bus().systemctl(&strings(argv), limit).map_err(|error| Failure::new("manager.ensure_failed", error))?)
    };
    if let Some(at) = at {
        let state = At::query_local(system, limit, &at.state())
            .map_err(|error| Failure::new("manager.ensure_failed", error))?;
        at.running(&state)
            .map_err(|error| Failure::new("manager.ensure_failed", error))?;
        let argv = strings(&[SYSTEMCTL, "daemon-reload"]);
        if at.pinned() {
            answered(
                at.run_rest(system, limit, &argv, "/", 8192)
                    .map_err(|error| Failure::new("manager.ensure_failed", error))?,
            )?;
        } else {
            execute(&at.exec_local(limit, &argv))?;
        }
        return Ok(1);
    }
    if input.force {
        run(&[SYSTEMCTL, "daemon-reload"])?;
        return Ok(1);
    }
    let show = || parse_show(&run(&[SYSTEMCTL, "show", "--property=Id", "--property=NeedDaemonReload", "--", "*"])?);
    let mut changes = 0;
    let before = show()?;
    let recorded = match &input.files {
        Some(files) => nonce_recorded(system, files)?,
        None => false,
    };
    let missing = input.files.as_ref().is_some_and(|files| files.units.iter().any(|unit| !before.ids.iter().any(|id| id == unit)));
    // A recorded nonce already reloaded for this file change. Do not reload only because the show still omits a unit.
    if before.needs || (input.files.is_some() && !recorded && missing) {
        // `daemon-reload` takes no unit. It reloads the manager and does not start a service.
        run(&[SYSTEMCTL, "daemon-reload"])?;
        changes = 1;
    }
    let after = show()?;
    if after.needs {
        return Err(Failure::new("manager.state_mismatch", "a unit still needs a daemon reload".to_owned()));
    }
    if let Some(files) = &input.files {
        if !recorded {
            remember(system, files)?;
        }
    }
    Ok(changes)
}

/// `files` is one nonce, one absolute marker and one to eight distinct unit names.
fn files_ok(files: &Files) -> bool {
    nonce_ok(&files.nonce)
        && bounded(&files.marker)
        && (1..=8).contains(&files.units.len())
        && files.units.iter().enumerate().all(|(index, unit)| UNIT.is_match(unit) && !unit.starts_with('-') && !files.units[..index].contains(unit))
}

/// An order nonce: 32 lowercase hex digits.
fn nonce_ok(nonce: &str) -> bool {
    nonce.len() == 32 && nonce.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Whether `marker` already holds this nonce. A missing file does not. Anything that is not that plain file fails.
fn nonce_recorded(system: &impl System, files: &Files) -> Result<bool, Failure> {
    match fs::read(&system.path(&files.marker)) {
        Ok(Some((bytes, _))) => Ok(bytes == nonce_bytes(&files.nonce)),
        Ok(None) => Ok(false),
        Err(error) => Err(Failure::new("manager.ensure_failed", format!("marker: {error}"))),
    }
}

/// Writes `nonce` to the marker and syncs the file and its folder, so a repeat of this nonce does not reload again.
fn remember(system: &impl System, files: &Files) -> Result<(), Failure> {
    let path = system.path(&files.marker);
    let bytes = nonce_bytes(&files.nonce);
    let failed = |detail: String| Failure::new("manager.ensure_failed", detail);
    let (uid, gid) = system.root_ids();
    fs::replace(&path, &bytes, Ids { uid, gid, mode: 0o600 }).map_err(|error| failed(error.to_string()))?;
    system.sync_dir(&path).map_err(|error| failed(error.to_string()))?;
    let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) else {
        return Err(failed("marker has no folder".to_owned()));
    };
    system.sync_dir(parent).map_err(|error| failed(format!("marker: {error}")))?;
    match fs::read(&path) {
        Ok(Some((held, _))) if held == bytes => Ok(()),
        Ok(_) => Err(failed("marker read-back differs".to_owned())),
        Err(error) => Err(failed(error.to_string())),
    }
}

/// The marker's one line.
fn nonce_bytes(nonce: &str) -> Vec<u8> {
    format!("{nonce}\n").into_bytes()
}

/// `Id` and `NeedDaemonReload` for every unit the show returned. A blank line separates units.
fn parse_show(shown: &str) -> Result<Reload, Failure> {
    let bad = || Failure::new("manager.ensure_failed", "NeedDaemonReload is missing or not yes or no".to_owned());
    let mut units = Vec::new();
    let mut id = None;
    let mut need = None;
    for line in shown.lines() {
        let line = line.trim();
        if line.is_empty() {
            if id.is_some() || need.is_some() {
                units.push((id.take(), need.take()));
            }
            continue;
        }
        if let Some(value) = line.strip_prefix("Id=") {
            if id.is_some() {
                return Err(bad());
            }
            id = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("NeedDaemonReload=") {
            if need.is_some() || (value != "yes" && value != "no") {
                return Err(bad());
            }
            need = Some(value == "yes");
        } else {
            return Err(bad());
        }
    }
    if id.is_some() || need.is_some() {
        units.push((id.take(), need.take()));
    }
    if units.is_empty() {
        return Err(Failure::new("manager.ensure_failed", "systemd gave no reload state".to_owned()));
    }
    let mut needs = false;
    let mut ids = Vec::new();
    for (id, need) in units {
        let Some(need) = need else {
            return Err(bad());
        };
        needs |= need;
        if let Some(id) = id {
            ids.push(id);
        }
    }
    Ok(Reload { needs, ids })
}
