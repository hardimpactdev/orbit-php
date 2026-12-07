//! `systemd.unit.restart` and `systemd.unit.signal`: one run of one unit, restarted or signalled at most once per order.
//! A restart or a signal is not a desired state, so the executor binds it to its order instead: the journal answers a
//! repeat of the order with its recorded result and never runs a recovered one again (`Action::at_most_once`).
//!
//! With `at`, a restart or a signal runs the same calls inside one Incus instance on the Node, as root through `incus exec`, once `incus
//! query` has read the instance as running ([`crate::at::At::exec`]). With `reset_failed`, a unit the first read finds
//! `failed` is reset before its restart. With `at: {instance, socket_root, socket}`, a restart runs the same calls inside an
//! instance of an inner Incus, through that Incus's exec API at `socket` under the Node folder `socket_root`, once that Incus
//! reads the instance as running ([`crate::at::Nested`]).

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Deserialize;

use crate::at::{At, Nested};
use crate::unit_parity::{self, Attempt, Parity};
use crate::{invalid, parse, strings, Failure, System};

const SYSTEMCTL: &str = "/usr/bin/systemctl";

/// A unit name with no template instance: systemd's name characters and a unit type that can run or carry processes.
static PLAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.:\\-]+\.(service|socket|target|timer|path|mount|swap|scope)$").expect("a valid pattern"));
/// A template instance, `<prefix>@<instance>.<type>`, both parts non-empty.
static INSTANCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.:\\-]+@[A-Za-z0-9_.:\\-]+\.(service|socket|target|timer|path|mount|swap|scope)$").expect("a valid pattern"));

/// systemd's longest unit name.
const MAX_UNIT: usize = 255;
/// The longest budget an order may give.
const MAX_BUDGET_MS: u64 = 300_000;
/// The shortest: each `systemctl` call is bounded in whole seconds.
const MIN_BUDGET_MS: u64 = 1_000;
/// The fields a restart takes only with `parity: true`.
const PARITY_FIELDS: [&str; 5] = ["parity", "enabled", "call_ms", "polls", "poll_ms"];
/// The fields the positional form of a restart takes: `unit`, `template` and `budget_ms`.
const POSITIONAL: usize = 3;
/// How often a restarting unit is read again.
pub(crate) const INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestartInput {
    unit: String,
    /// Admits a template instance such as `worker@1.service`.
    #[serde(default)]
    template: bool,
    /// How long the restart and the read-back of the new run may take, from the order's start. With `parity`, how long each
    /// read and the boot policy's call may take.
    budget_ms: u64,
    /// The process family's unit restart, call for call ([`crate::unit_parity`]); each field below comes with it.
    #[serde(default)]
    parity: bool,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    expect_invocation: Option<String>,
    /// Exact process IDs from the caller's guest cgroup observation.
    #[serde(default)]
    expect_members: Option<Vec<u32>>,
    #[serde(default)]
    call_ms: Option<u64>,
    #[serde(default)]
    polls: Option<u32>,
    #[serde(default)]
    poll_ms: Option<u64>,
    /// Runs `systemctl reset-failed` first when the first read finds the unit `failed`.
    #[serde(default)]
    reset_failed: bool,
}

impl RestartInput {
    /// The parity fields: all of them with `parity`, none without.
    fn parity(&self) -> Result<Option<Parity>, Failure> {
        match (self.parity, self.enabled, &self.expect_invocation, self.call_ms, self.polls, self.poll_ms) {
            (false, None, _, None, None, None) => Ok(None),
            (true, Some(enabled), Some(expect_invocation), Some(call_ms), Some(polls), Some(poll_ms)) => {
                let parity = Parity { enabled, expect_invocation: expect_invocation.clone(), call_ms, polls, poll_ms };
                if unit_parity::admitted(&parity) {
                    Ok(Some(parity))
                } else {
                    Err(invalid("parity"))
                }
            }
            _ => Err(invalid("parity")),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalInput {
    unit: String,
    #[serde(default)]
    template: bool,
    signal: Signal,
    budget_ms: u64,
}

/// The signals an order may send, to the unit's main process only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum Signal {
    #[serde(rename = "SIGHUP")]
    Hup,
    #[serde(rename = "SIGINT")]
    Int,
    #[serde(rename = "SIGQUIT")]
    Quit,
    #[serde(rename = "SIGTERM")]
    Term,
    #[serde(rename = "SIGKILL")]
    Kill,
    #[serde(rename = "SIGUSR1")]
    Usr1,
    #[serde(rename = "SIGUSR2")]
    Usr2,
}

impl Signal {
    fn name(self) -> &'static str {
        match self {
            Self::Hup => "SIGHUP",
            Self::Int => "SIGINT",
            Self::Quit => "SIGQUIT",
            Self::Term => "SIGTERM",
            Self::Kill => "SIGKILL",
            Self::Usr1 => "SIGUSR1",
            Self::Usr2 => "SIGUSR2",
        }
    }
}

/// The run a unit is in, as `systemctl show` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Run {
    load: String,
    pub(crate) active: String,
    pub(crate) invocation: String,
    pub(crate) entered_us: u64,
    pub(crate) main_pid: u64,
}

/// Why a `systemctl` call gave no answer in time to count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Call {
    /// The budget ended before the call could start, or before its answer came back: a late answer is not used.
    Late,
    /// The call failed within the budget.
    Failed(String),
}

impl Call {
    /// The failure for this call: `late` when the budget ended, else `failed` with the call's error.
    pub(crate) fn into_failure(self, failed: &'static str, late: &'static str, unit: &str) -> Failure {
        match self {
            Self::Late => Failure::new(late, format!("{unit}: budget ended")),
            Self::Failed(detail) => Failure::new(failed, detail),
        }
    }
}

/// One unit's `systemctl` calls, each bounded by what is left of the order's budget and run with a clean environment.
pub(crate) struct Unit<'a, S: System> {
    pub(crate) system: &'a S,
    pub(crate) name: &'a str,
    pub(crate) deadline: Instant,
    /// The instance whose unit it is; `None` for the Node's own.
    pub(crate) at: Option<&'a At>,
    /// A locally verified guest reads and executes through the same local Incus remote.
    local_guest: bool,
    /// The instance of an inner Incus whose unit it is, reached through that Incus's exec API.
    pub(crate) nested: Option<(&'a Nested, &'a dyn crate::InnerIncus)>,
}

impl<S: System> Unit<'_, S> {
    pub(crate) fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(self.system.now())
    }

    /// `systemctl <args> -- <unit>`: the `--` ends the options, so the unit is only ever a unit. The call may take exactly
    /// what is left of the budget, in whole milliseconds rounded down, and an answer that comes back at or after the deadline is
    /// [`Call::Late`], never a result.
    pub(crate) fn systemctl(&self, args: &[&str]) -> Result<String, Call> {
        let left = Duration::from_millis(u64::try_from(self.left().as_millis()).unwrap_or(u64::MAX));
        if left.is_zero() {
            return Err(Call::Late);
        }
        let call = [strings(&[SYSTEMCTL]), strings(args), strings(&["--", self.name])].concat();
        let answer = match self.nested {
            Some((nested, inner)) => nested.run(inner, left, &call),
            None => match self.at {
                Some(at) if self.local_guest => self.system.run_clean(left, &at.exec_local(left, &call)),
                Some(at) => self.system.run_clean(left, &at.exec(left, &call)),
                None => crate::systemd_bus::text(self.system, &call, left),
            },
        };
        // `timeout` ends a call at the deadline; an answer at or past it came too late to count.
        if self.system.now() >= self.deadline {
            return Err(Call::Late);
        }
        answer.map_err(Call::Failed)
    }

    /// `incus query` of the instance's state within what is left of the budget: a running instance, else
    /// [`Call::Failed`]. It never starts the instance.
    fn running(&self, at: &At) -> Result<(), Call> {
        let left = Duration::from_millis(u64::try_from(self.left().as_millis()).unwrap_or(u64::MAX));
        if left.is_zero() {
            return Err(Call::Late);
        }
        let answer = At::query_local(self.system, left, &at.state());
        if self.system.now() >= self.deadline {
            return Err(Call::Late);
        }
        at.running(&answer.map_err(Call::Failed)?).map_err(Call::Failed)
    }

    /// The inner Incus's status of the nested instance within what is left of the budget: `Running`, else
    /// [`Call::Failed`]. It never starts the instance.
    fn nested_running(&self, nested: &Nested, inner: &dyn crate::InnerIncus) -> Result<(), Call> {
        let left = Duration::from_millis(u64::try_from(self.left().as_millis()).unwrap_or(u64::MAX));
        if left.is_zero() {
            return Err(Call::Late);
        }
        let status = nested.status(inner, left);
        if self.system.now() >= self.deadline {
            return Err(Call::Late);
        }
        match status.map_err(Call::Failed)?.as_str() {
            "Running" => Ok(()),
            other => Err(Call::Failed(format!("the nested instance is not running: {other}"))),
        }
    }

    fn read(&self) -> Result<Run, Call> {
        let shown = self.systemctl(&["show", "--property=LoadState,ActiveState,InvocationID,ActiveEnterTimestampMonotonic,MainPID"])?;
        let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(str::trim);
        let (Some(load), Some(active)) = (value("LoadState"), value("ActiveState")) else {
            return Err(Call::Failed("systemd gave no state".to_owned()));
        };
        Ok(Run {
            load: load.to_owned(),
            active: active.to_owned(),
            invocation: value("InvocationID").unwrap_or_default().to_owned(),
            entered_us: value("ActiveEnterTimestampMonotonic").and_then(|us| us.parse().ok()).unwrap_or_default(),
            main_pid: value("MainPID").and_then(|pid| pid.parse().ok()).unwrap_or_default(),
        })
    }

    /// The unit's run, refused with `unit.not_loaded` unless systemd has loaded it.
    pub(crate) fn loaded(&self, failed: &'static str, late: &'static str) -> Result<Run, Failure> {
        let run = self.read().map_err(|call| call.into_failure(failed, late, self.name))?;
        if run.load != "loaded" {
            return Err(Failure::new("unit.not_loaded", format!("{} load state {}", self.name, run.load)));
        }
        Ok(run)
    }
}

/// Which unit names an order admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Names {
    Plain,
    /// Plain names and template instances.
    Templates,
}

/// Whether `name` is a plain unit name: no template instance.
pub(crate) fn plain(name: &str) -> bool {
    PLAIN.is_match(name) && name.len() <= MAX_UNIT && !name.starts_with(['-', '.'])
}

/// Whether `name` names one concrete instance of a systemd template.
pub(crate) fn template_instance(name: &str) -> bool {
    INSTANCE.is_match(name) && name.len() <= MAX_UNIT && !name.starts_with(['-', '.'])
}

pub(crate) fn concrete_service(name: &str) -> bool {
    name.ends_with(".service") && (plain(name)
        || template_instance(name))
}

/// The unit, checked, and the order's absolute deadline.
fn unit<'a, S: System>(system: &'a S, name: &'a str, names: Names, budget_ms: u64, at: Option<&'a At>) -> Result<Unit<'a, S>, Failure> {
    let deadline = system.now() + Duration::from_millis(budget_ms);
    let shaped = plain(name) || (names == Names::Templates && template_instance(name));
    if !shaped || !(MIN_BUDGET_MS..=MAX_BUDGET_MS).contains(&budget_ms) {
        return Err(invalid("unit"));
    }
    Ok(Unit { system, name, deadline, at, local_guest: false, nested: None })
}

pub(crate) fn guest_processes(system: &impl System, name: &str, budget_ms: u64, at: &At) -> Result<String, Failure> {
    let mut unit = unit(system, name, Names::Plain, budget_ms, Some(at))?;
    unit.local_guest = true;
    crate::guest_task::processes(&unit, at)
}

/// Restarts the unit once and reads back a new run: `active`, with an `InvocationID` other than the one before, or a later
/// `ActiveEnterTimestampMonotonic` when either run has none. Answers `{"state": "restarted", "invocation_id",
/// "active_enter_timestamp_monotonic"}`. With `parity`, [`unit_parity::restart`] instead, which journals its `note` before it
/// restarts and reads an earlier execution's note from `attempt`. A local guest restart with `expect_invocation` also journals its attempt. With `at`, the unit inside that
/// instance, read running first; with `reset_failed`, a unit the first read finds `failed` is reset before the restart.
///
/// # Errors
///
/// `host.input_invalid` for a unit name, budget or `at` outside the admitted shape, a parity field without `parity` or outside
/// its shape, or `at` or `reset_failed` with `parity`; `unit.not_loaded` for a unit systemd has not loaded,
/// `unit.restart_failed` for a failed read, reset or restart, a new run that failed, or with `at` an instance that is not
/// running, and `unit.restart_timeout` when no new active run shows within the budget, a read answers only after it, or the
/// budget ends before a call answers. A parity order answers the codes of [`unit_parity::restart`].
pub fn unit_restart(system: &impl System, input: &serde_json::Value, attempt: Attempt<'_>, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Result<String, Failure> {
    // Without `parity: true` an order takes only the fields it took before: a parity field, `null` and `parity: false`
    // included, is refused as an unknown field was, and the positional form keeps its three fields.
    let parity = input.get("parity") == Some(&serde_json::Value::Bool(true));
    if (!parity && PARITY_FIELDS.iter().any(|field| input.get(field).is_some())) || input.as_array().is_some_and(|fields| fields.len() > POSITIONAL) {
        return Err(invalid("parity"));
    }
    // The parity restart runs on the Node alone, as `process.restart` did.
    if parity && (input.get("at").is_some() || input.get("reset_failed").is_some()) {
        return Err(invalid("at and reset_failed take no parity"));
    }
    if !parity && input.get("expect_invocation").is_some_and(|id| !id.as_str().is_some_and(crate::guest_task::invocation_id)) {
        return Err(invalid("expect_invocation"));
    }
    let (input, nested) = crate::at::take_nested(input)?;
    let (input, at) = crate::at::take(&input)?;
    let input: RestartInput = parse(&input)?;
    if input.expect_members.as_ref().is_some_and(|members| {
        parity || input.expect_invocation.is_none() || members.is_empty() || members.len() > 256
            || members.contains(&0) || members.windows(2).any(|pair| pair[0] >= pair[1])
    }) {
        return Err(invalid("expect_members"));
    }
    let mut unit = unit(system, &input.unit, if input.template { Names::Templates } else { Names::Plain }, input.budget_ms, at.as_ref())?;
    if !parity {
        if let Some(expected) = &input.expect_invocation {
            let at = at.as_ref().filter(|_| nested.is_none() && !input.reset_failed).ok_or_else(|| invalid("a guarded restart requires a local guest"))?;
            unit.local_guest = true;
            return crate::guest_task::restart(&unit, at, expected, input.expect_members.as_deref(), attempt, note);
        }
    }
    // The inner Incus's root is opened once and kept for the status, the restart and every read-back.
    let inner = match &nested {
        Some(nested) => Some(nested.open(system).map_err(|detail| Failure::new("unit.restart_failed", detail))?),
        None => None,
    };
    unit.nested = nested.as_ref().zip(inner.as_deref());
    if let Some(parity) = input.parity()? {
        return unit_parity::restart(system, &input.unit, input.budget_ms, &parity, attempt, note);
    }
    let failed = |detail: String| Failure::new("unit.restart_failed", detail);
    let call = |call: Call| call.into_failure("unit.restart_failed", "unit.restart_timeout", &input.unit);
    if let Some(at) = &at {
        unit.running(at).map_err(call)?;
    }
    if let Some((nested, inner)) = unit.nested {
        unit.nested_running(nested, inner).map_err(call)?;
    }
    let before = unit.loaded("unit.restart_failed", "unit.restart_timeout")?;
    if input.reset_failed && before.active == "failed" {
        unit.systemctl(&["reset-failed"]).map_err(call)?;
    }
    // `--no-block` queues the restart, so the budget, not systemctl, bounds the wait for the new run.
    unit.systemctl(&["restart", "--no-block"]).map_err(call)?;
    loop {
        let now = match unit.read() {
            Ok(now) => now,
            Err(Call::Late) => break,
            Err(other) => return Err(call(other)),
        };
        let new = if before.invocation.is_empty() || now.invocation.is_empty() {
            now.entered_us > before.entered_us
        } else {
            now.invocation != before.invocation
        };
        if new && now.active == "active" {
            return Ok(serde_json::json!({
                "state": "restarted",
                "invocation_id": now.invocation,
                "active_enter_timestamp_monotonic": now.entered_us,
            })
            .to_string());
        }
        if new && now.active == "failed" {
            return Err(failed(format!("{} failed after its restart", input.unit)).with_runtime_state(Some(&now.active)));
        }
        if unit.left().is_zero() {
            break;
        }
        system.sleep(INTERVAL.min(unit.left()));
    }
    Err(Failure::new("unit.restart_timeout", format!("{} showed no new active run within its budget", input.unit)))
}

/// Sends one signal from the fixed set to the unit's main process, once. Answers `{"state": "delivered", "signal",
/// "main_pid"}`. With `at`, the unit inside that instance, read running first, with the same calls as root through `incus
/// exec`; the `main_pid` is the instance's own.
///
/// # Errors
///
/// `host.input_invalid` for a unit name, signal, budget or `at` outside the admitted shape, `unit.not_loaded` for a unit
/// systemd has not loaded, `unit.not_running` for a unit with no main process, `unit.signal_failed` for a failed read, a
/// signal systemd did not deliver or with `at` an instance that is not running, and `unit.signal_timeout` when the budget ends before a call answers.
pub fn unit_signal(system: &impl System, input: &serde_json::Value) -> Result<String, Failure> {
    let (input, at) = crate::at::take(input)?;
    let input: SignalInput = parse(&input)?;
    let unit = unit(system, &input.unit, if input.template { Names::Templates } else { Names::Plain }, input.budget_ms, at.as_ref())?;
    let call = |call: Call| call.into_failure("unit.signal_failed", "unit.signal_timeout", &input.unit);
    if let Some(at) = &at {
        unit.running(at).map_err(call)?;
    }
    let before = unit.loaded("unit.signal_failed", "unit.signal_timeout")?;
    if before.main_pid == 0 {
        return Err(Failure::new("unit.not_running", format!("{} has no main process", input.unit)));
    }
    let signal = format!("--signal={}", input.signal.name());
    unit.systemctl(&["kill", "--kill-who=main", &signal]).map_err(call)?;
    Ok(serde_json::json!({"state": "delivered", "signal": input.signal.name(), "main_pid": before.main_pid}).to_string())
}
