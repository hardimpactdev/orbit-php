//! `systemd.unit.ensure` with and without `strict`, against a fake systemd that answers both runners. The strict tests hold
//! one row each of the parity with the process family's `process.ensure_state` and `schedule.ensure_timer`.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::{manager_ensure, unit_ensure, unit_ensure_answer, unit_read, Exit, System};

/// One unit as `systemctl show` reports it, the verbs that fail, every `systemctl` argv it was given with its time limit, and
/// a clock that each call moves by its cost, up to the call's time limit.
struct Units {
    root: tempfile::TempDir,
    load: RefCell<&'static str>,
    active: RefCell<&'static str>,
    file: RefCell<&'static str>,
    /// What `NextElapseUSecRealtime` answers when it is asked for; `None` leaves it out.
    next_elapse: RefCell<Option<&'static str>>,
    /// Properties a read leaves out, each once more than the given count of reads has run.
    omit: RefCell<Vec<(&'static str, usize)>>,
    /// The state a start leaves the unit in.
    starts_as: Cell<&'static str>,
    /// Verbs whose call fails.
    fail: RefCell<Vec<&'static str>>,
    /// Reads after which every read fails.
    fail_reads_after: Cell<Option<usize>>,
    reads: Cell<usize>,
    /// How long each call takes on the clock, and how long one verb's calls take instead.
    cost: Cell<Duration>,
    costs: RefCell<Vec<(&'static str, Duration)>>,
    calls: RefCell<Vec<Vec<String>>>,
    /// The time limit each strict call was given.
    limits: RefCell<Vec<Duration>>,
    /// How much later than its exit a call's parent wakes, on the clock.
    late: Cell<Duration>,
    /// Properties every read after the first answers instead.
    back: RefCell<Vec<(&'static str, &'static str)>>,
    clock: RefCell<std::time::Instant>,
    /// `NeedDaemonReload` for the manager show, `yes` or `no`.
    need_reload: RefCell<&'static str>,
    /// `daemon-reload` fails, or leaves `NeedDaemonReload` as it was.
    reload_fails: Cell<bool>,
    reload_sticks: Cell<bool>,
    /// `InvocationID` of the one unit. `try-restart` of an active unit replaces it.
    invocation: RefCell<String>,
    /// After this many `InvocationID` reads, the invocation becomes the new value. The read that hits the count still
    /// answers the previous one.
    replace_invocation: Cell<Option<(&'static str, usize)>>,
    /// `reset-failed` exits 0 and leaves `ActiveState=failed`.
    reset_sticks: Cell<bool>,
    /// Unit ids `show '*'` returns, when set. `None` keeps the single unnamed block.
    star: RefCell<Option<Vec<String>>>,
    /// Ids `daemon-reload` adds to [`Self::star`].
    learn: RefCell<Vec<String>>,
    /// Each `show '*'` answer, in order.
    shown: RefCell<Vec<String>>,
}

impl Units {
    fn new(load: &'static str, active: &'static str, file: &'static str) -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            load: RefCell::new(load),
            active: RefCell::new(active),
            file: RefCell::new(file),
            next_elapse: RefCell::default(),
            omit: RefCell::default(),
            starts_as: Cell::new("active"),
            fail: RefCell::default(),
            fail_reads_after: Cell::default(),
            reads: Cell::default(),
            cost: Cell::default(),
            costs: RefCell::default(),
            calls: RefCell::default(),
            limits: RefCell::default(),
            late: Cell::default(),
            back: RefCell::default(),
            clock: RefCell::new(std::time::Instant::now()),
            need_reload: RefCell::new("no"),
            reload_fails: Cell::new(false),
            reload_sticks: Cell::new(false),
            invocation: RefCell::new("before".to_owned()),
            replace_invocation: Cell::new(None),
            reset_sticks: Cell::new(false),
            star: RefCell::new(None),
            learn: RefCell::new(Vec::new()),
            shown: RefCell::new(Vec::new()),
        }
    }

    /// The verbs that change the unit, in order.
    fn changes(&self) -> Vec<String> {
        self.calls.borrow().iter().map(|argv| argv[1].clone()).filter(|verb| verb != "show").collect()
    }

    fn omitted(&self, property: &str) -> bool {
        self.omit.borrow().iter().any(|(name, after)| *name == property && self.reads.get() > *after)
    }

    /// `show '*'` when the test names the units already in memory. `None` keeps the single-unit show.
    fn star_show(&self, argv: &[String]) -> Option<String> {
        if !argv.iter().any(|arg| arg == "*") {
            return None;
        }
        let ids = self.star.borrow().clone()?;
        let need = *self.need_reload.borrow();
        let mut text = String::new();
        for id in ids {
            text.push_str("Id=");
            text.push_str(&id);
            text.push('\n');
            text.push_str("NeedDaemonReload=");
            text.push_str(need);
            text.push_str("\n\n");
        }
        self.shown.borrow_mut().push(text.clone());
        Some(text)
    }

    /// Units `daemon-reload` makes visible to the next `show '*'`.
    fn loaded_units(&self) {
        if let Some(ids) = self.star.borrow_mut().as_mut() {
            for id in self.learn.borrow().iter() {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
        }
    }

#[expect(clippy::too_many_lines, reason = "The fake covers each systemctl verb used by the tests")]
    fn answer(&self, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        if argv[0] != "/usr/bin/systemctl" {
            return Err(format!("not systemctl: {argv:?}"));
        }
        let verb = argv[1].as_str();
        if self.fail.borrow().contains(&verb) {
            return Err(format!("{verb} failed"));
        }
        match verb {
            "show" => {
                self.reads.set(self.reads.get() + 1);
                if self.fail_reads_after.get().is_some_and(|after| self.reads.get() > after) {
                    return Err("Failed to connect to bus".to_owned());
                }
                if let Some(text) = self.star_show(argv) {
                    return Ok(text);
                }
                let active = *self.active.borrow();
                let sub = match active {
                    "active" => "running",
                    "inactive" => "dead",
                    "activating" => "start",
                    other => other,
                };
                // Both argv forms: one `--property=A,B` or one `--property=A` per property.
                let asked = |name: &str| argv.iter().filter_map(|arg| arg.strip_prefix("--property=")).any(|list| list.split(',').any(|part| part == name));
                let next = self.next_elapse.borrow().map(|next| ("NextElapseUSecRealtime", next));
                let properties = [
                    ("LoadState", *self.load.borrow()), ("ActiveState", active), ("SubState", sub),
                    ("UnitFileState", *self.file.borrow()), ("MainPID", "0"), ("ControlPID", "0"),
                    ("ControlGroup", ""), ("Job", ""), ("NRestarts", "0"),
                ];
                let back = |(name, value): (&'static str, &'static str)| {
                    let changed = self.back.borrow().iter().find(|(changed, _)| *changed == name).map(|(_, value)| *value);
                    (name, changed.filter(|_| self.reads.get() > 1).unwrap_or(value))
                };
                let mut text = properties
                    .into_iter()
                    .chain(next)
                    .map(back)
                    .filter(|(name, _)| asked(name) && !self.omitted(name))
                    .map(|(name, value)| [name, "=", value, "\n"].concat())
                    .collect::<String>();
                if asked("InvocationID") && !self.omitted("InvocationID") {
                    text.push_str("InvocationID=");
                    text.push_str(&self.invocation.borrow());
                    text.push('\n');
                    if let Some((next, after)) = self.replace_invocation.get() {
                        if self.reads.get() >= after {
                            *self.invocation.borrow_mut() = next.to_owned();
                        }
                    }
                }
                if asked("NeedDaemonReload") {
                    text.push_str("NeedDaemonReload=");
                    text.push_str(&self.need_reload.borrow());
                    text.push('\n');
                }
                Ok(text)
            }
            "daemon-reload" => {
                if self.reload_fails.get() {
                    return Err("Failed to reload daemon".to_owned());
                }
                if !self.reload_sticks.get() {
                    *self.need_reload.borrow_mut() = "no";
                }
                self.loaded_units();
                Ok(String::new())
            }
            "reset-failed" => {
                if *self.active.borrow() == "failed" && !self.reset_sticks.get() {
                    *self.active.borrow_mut() = "inactive";
                }
                Ok(String::new())
            }
            "try-restart" => {
                // A running unit gets a new run. A stopped unit is left stopped.
                if *self.active.borrow() == "active" {
                    *self.invocation.borrow_mut() = "after".to_owned();
                }
                Ok(String::new())
            }
            "enable" => {
                *self.file.borrow_mut() = "enabled";
                Ok(String::new())
            }
            "disable" => {
                *self.file.borrow_mut() = "disabled";
                Ok(String::new())
            }
            "start" => {
                *self.active.borrow_mut() = self.starts_as.get();
                Ok(String::new())
            }
            // systemd keeps a failed unit failed through a stop.
            "stop" => {
                if *self.active.borrow() != "failed" {
                    *self.active.borrow_mut() = "inactive";
                }
                Ok(String::new())
            }
            other => Err(format!("unexpected verb {other}")),
        }
    }
}

impl System for Units {
    fn unit_bus(&self) -> std::boxed::Box<dyn crate::UnitBus + '_> {
        crate::test_units::SystemctlAs::boxed(self, crate::test_units::Via::RunForOrRun)
    }

    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::RunFor)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.answer(argv)
    }

    fn change(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("the changing runner".to_owned())
    }

    fn status(&self, _seconds: u32, _argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err("no status".to_owned())
    }

    fn run_clean(&self, _limit: Duration, _argv: &[String]) -> Result<String, String> {
        Err("the clean runner".to_owned())
    }

    /// As `timeout`: exit 124 when the call's cost outlasts its limit, else the answer's exit; the parent wakes `late` after.
    fn run_for(&self, limit: Duration, argv: &[String]) -> Result<Exit, String> {
        // `daemon-reload` is the manager's command: it takes no unit.
        let manager_reload = argv.len() == 2 && argv[1] == "daemon-reload";
        if !manager_reload && argv.iter().position(|arg| arg == "--") != Some(argv.len() - 2) {
            return Err(format!("the unit is not the one operand after --: {argv:?}"));
        }
        self.limits.borrow_mut().push(limit);
        let cost = self.costs.borrow().iter().find(|(verb, _)| *verb == argv[1]).map_or(self.cost.get(), |(_, cost)| *cost);
        *self.clock.borrow_mut() += cost.min(limit) + self.late.get();
        if cost > limit {
            self.calls.borrow_mut().push(argv.to_vec());
            return Ok(Exit { code: Some(124), stdout: Vec::new(), stderr: Vec::new() });
        }
        Ok(match self.answer(argv) {
            Ok(stdout) => Exit { code: Some(0), stdout: stdout.into_bytes(), stderr: Vec::new() },
            Err(stderr) => Exit { code: Some(1), stdout: Vec::new(), stderr: stderr.into_bytes() },
        })
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }

    fn root_ids(&self) -> (u32, u32) {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata("/proc/self").expect("proc");
        (meta.uid(), meta.gid())
    }

    fn now(&self) -> std::time::Instant {
        *self.clock.borrow()
    }

    fn sleep(&self, duration: Duration) {
        *self.clock.borrow_mut() += duration;
    }
}

/// The strict read: the process family's `systemctl show`, one `--property` per property.
fn show() -> Vec<String> {
    [
        "/usr/bin/systemctl",
        "show",
        "--property=LoadState",
        "--property=ActiveState",
        "--property=SubState",
        "--property=UnitFileState",
        "--property=NextElapseUSecRealtime",
        "--",
        "web.service",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// A blocking `systemctl <verb> -- web.service`.
fn argv(verb: &str) -> Vec<String> {
    ["/usr/bin/systemctl", verb, "--", "web.service"].map(str::to_owned).to_vec()
}

fn strict(fields: &Value) -> Value {
    let mut input = json!({"unit": "web.service", "enabled": true, "budget_ms": 20000, "strict": true});
    input.as_object_mut().expect("object").extend(fields.as_object().expect("object").clone());
    input
}

fn code(units: &Units, input: &Value) -> &'static str {
    unit_ensure(units, input).expect_err("a failure").code
}

fn report(units: &Units, input: &Value) -> Value {
    serde_json::from_str(&unit_ensure_answer(units, input).expect("an answer").report.expect("a report")).expect("json")
}

#[test]
fn strict_runs_the_process_family_sequence() {
    // `process.ensure_state` with `state: running`: show, enable, a blocking start, show.
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(unit_ensure(&units, &strict(&json!({"state": "running"}))), Ok(2));
    assert_eq!(*units.calls.borrow(), [show(), argv("enable"), argv("start"), show()]);
    // With `state: stopped` and `final_stop`: show, disable, a blocking stop, the plain stop, which blocks too, show.
    let units = Units::new("loaded", "active", "enabled");
    assert_eq!(unit_ensure(&units, &strict(&json!({"enabled": false, "state": "stopped", "final_stop": true}))), Ok(2));
    assert_eq!(*units.calls.borrow(), [show(), argv("disable"), argv("stop"), argv("stop"), show()]);
    // A unit already in its state: only the reads and the final stop run.
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(unit_ensure(&units, &strict(&json!({"enabled": false, "state": "stopped", "final_stop": true}))), Ok(0));
    assert_eq!(*units.calls.borrow(), [show(), argv("stop"), show()]);
}

#[test]
fn strict_stops_an_activating_unit_at_once() {
    let units = Units::new("loaded", "activating", "enabled");
    let before = units.now();
    assert_eq!(unit_ensure(&units, &strict(&json!({"enabled": false, "state": "stopped", "final_stop": true}))), Ok(2));
    assert_eq!(*units.calls.borrow(), [show(), argv("disable"), argv("stop"), argv("stop"), show()]);
    assert_eq!((units.reads.get(), units.now()), (2, before), "one read before the change, one after, and no wait");
    // A start that leaves the unit `activating` is not waited for: the one read-back differs.
    let units = Units::new("loaded", "inactive", "enabled");
    units.starts_as.set("activating");
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.state_mismatch");
    assert_eq!(units.reads.get(), 2);
}

#[test]
fn strict_gives_each_call_its_own_limit() {
    // Every call gets the order's whole `budget_ms` to itself, as each process family call got `timeout 20`: five 15 s
    // calls pass.
    let units = Units::new("loaded", "active", "disabled");
    units.cost.set(Duration::from_secs(15));
    assert_eq!(unit_ensure(&units, &strict(&json!({"enabled": true, "state": "stopped", "final_stop": true}))), Ok(2));
    assert_eq!(*units.limits.borrow(), [Duration::from_secs(20); 5]);
    // A 23 s graceful stop outlasts its 20 s limit: the converge's stop fails as a change, and no final stop follows.
    let units = Units::new("loaded", "active", "enabled");
    units.costs.borrow_mut().push(("stop", Duration::from_secs(23)));
    assert_eq!(code(&units, &strict(&json!({"state": "stopped", "final_stop": true}))), "unit.apply_failed");
    assert_eq!(units.changes(), ["stop"]);
    // The same stop as the final stop fails as the final stop.
    let units = Units::new("loaded", "inactive", "enabled");
    units.costs.borrow_mut().push(("stop", Duration::from_secs(23)));
    assert_eq!(code(&units, &strict(&json!({"state": "stopped", "final_stop": true}))), "unit.stop_failed");
}

#[test]
fn strict_counts_an_answer_that_its_parent_saw_late() {
    // Each call exits within its limit, but the parent wakes 30 s later each time: the exit decides, not the clock.
    let units = Units::new("loaded", "active", "disabled");
    units.late.set(Duration::from_secs(30));
    assert_eq!(unit_ensure(&units, &strict(&json!({"enabled": true, "state": "stopped", "final_stop": true}))), Ok(2));
    assert_eq!(units.changes(), ["enable", "stop", "stop"]);
}

#[test]
fn strict_answers_one_code_per_phase() {
    let units = Units::new("loaded", "inactive", "disabled");
    units.fail_reads_after.set(Some(0));
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed", "the first read");
    for load in ["not-found", "masked"] {
        let units = Units::new(load, "inactive", "");
        assert_eq!(code(&units, &strict(&json!({"state": "stopped"}))), "unit.missing", "{load}");
        assert_eq!(units.changes(), Vec::<String>::new(), "no systemctl verb runs for a {load} unit");
    }
    for verb in ["enable", "start"] {
        let units = Units::new("loaded", "inactive", "disabled");
        units.fail.borrow_mut().push(verb);
        assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed", "{verb}");
    }
    let units = Units::new("loaded", "active", "enabled");
    units.fail.borrow_mut().push("disable");
    assert_eq!(code(&units, &strict(&json!({"enabled": false}))), "unit.apply_failed", "disable");
    let units = Units::new("loaded", "active", "enabled");
    units.fail.borrow_mut().push("stop");
    assert_eq!(code(&units, &strict(&json!({"state": "stopped", "final_stop": true}))), "unit.apply_failed", "a failed stop job");
    let units = Units::new("loaded", "inactive", "enabled");
    units.fail.borrow_mut().push("stop");
    assert_eq!(code(&units, &strict(&json!({"state": "stopped", "final_stop": true}))), "unit.stop_failed");
    let units = Units::new("loaded", "inactive", "disabled");
    units.fail_reads_after.set(Some(1));
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.read_failed");
    let units = Units::new("loaded", "failed", "enabled");
    assert_eq!(code(&units, &strict(&json!({"state": "stopped"}))), "unit.state_mismatch");
    // A read-back that differs only in its load state, or only in its boot policy.
    for (property, value) in [("LoadState", "error"), ("UnitFileState", "enabled-runtime")] {
        let units = Units::new("loaded", "active", "enabled");
        units.back.borrow_mut().push((property, value));
        assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.state_mismatch", "{property}");
        assert_eq!(units.changes(), Vec::<String>::new());
    }
    // Without strict every phase stays `unit.ensure_failed`.
    let units = Units::new("loaded", "inactive", "disabled");
    units.fail.borrow_mut().push("start");
    assert_eq!(code(&units, &json!({"unit": "web.service", "enabled": false, "state": "running", "budget_ms": 1000})), "unit.ensure_failed");
}

#[test]
fn failed_process_start_returns_its_readback_when_available() {
    let order = strict(&json!({"unit": "orbit-process-7-web.service", "state": "running"}));
    for (state, expected) in [(Some("failed"), Some("failed")), (None, None)] {
        let units = Units::new("loaded", "inactive", "enabled");
        units.fail.borrow_mut().push("start");
        if let Some(state) = state {
            units.back.borrow_mut().push(("ActiveState", state));
        } else {
            units.fail_reads_after.set(Some(1));
        }
        let error = unit_ensure_answer(&units, &order).expect_err("the start failed");
        assert_eq!(error.code, "unit.apply_failed");
        assert_eq!(error.runtime_state.as_deref(), expected);
    }
}

#[test]
fn strict_requires_every_property_on_both_reads() {
    for property in ["LoadState", "ActiveState", "SubState", "UnitFileState"] {
        // A first read that leaves one out fails before the load state counts, as the process family's read did.
        for load in ["loaded", "not-found"] {
            let units = Units::new(load, "inactive", "disabled");
            units.omit.borrow_mut().push((property, 0));
            assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed", "{property} {load}");
            assert_eq!(units.changes(), Vec::<String>::new());
        }
        let units = Units::new("loaded", "inactive", "disabled");
        units.omit.borrow_mut().push((property, 1));
        assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.read_failed", "{property} back");
    }
}

#[test]
fn strict_requires_the_exact_states() {
    // A failed unit is not stopped: the stop runs, and the read-back still differs.
    let units = Units::new("loaded", "failed", "enabled");
    assert_eq!(code(&units, &strict(&json!({"state": "stopped"}))), "unit.state_mismatch");
    assert_eq!(units.changes(), ["stop"]);
    // `enabled-runtime` is not `enabled`.
    let units = Units::new("loaded", "inactive", "enabled-runtime");
    assert_eq!(unit_ensure(&units, &strict(&json!({"state": "running"}))), Ok(2));
    assert_eq!(units.changes(), ["enable", "start"]);
    // Without strict, a failed unit counts as stopped and nothing runs.
    let units = Units::new("loaded", "failed", "enabled");
    assert_eq!(unit_ensure(&units, &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000})), Ok(0));
    assert_eq!(units.changes(), Vec::<String>::new());
    let units = Units::new("loaded", "inactive", "enabled-runtime");
    assert_eq!(unit_ensure(&units, &json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000})), Ok(1));
    assert_eq!(units.changes(), ["start"]);
    // Without strict, a stop of a unit systemd does not know stays a stopped unit.
    let units = Units::new("not-found", "inactive", "");
    assert_eq!(unit_ensure(&units, &json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 1000})), Ok(0));
}

/// `schedule.ensure_timer`'s order: enabled and running, with the read-back reported.
fn timer() -> Value {
    json!({"unit": "nightly.timer", "enabled": true, "state": "running", "budget_ms": 20000, "strict": true, "report": true})
}

#[test]
fn strict_report_answers_the_timer_read_back() {
    let units = Units::new("loaded", "inactive", "disabled");
    *units.next_elapse.borrow_mut() = Some("Sat 2026-11-28 17:00:00 UTC");
    assert_eq!(report(&units, &timer()), json!({"changes": 2, "load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "next_elapse": "Sat 2026-11-28 17:00:00 UTC"}));
    assert_eq!(units.changes(), ["enable", "start"]);
    // An empty next elapse is answered empty.
    *units.next_elapse.borrow_mut() = Some("");
    assert_eq!(report(&units, &timer()), json!({"changes": 0, "load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "next_elapse": ""}));
    // A next elapse that moves between the reads is answered as the read-back found it.
    let units = Units::new("loaded", "active", "enabled");
    *units.next_elapse.borrow_mut() = Some("Sat 2026-11-28 17:00:00 UTC");
    units.back.borrow_mut().push(("NextElapseUSecRealtime", "Sun 2026-11-29 17:00:00 UTC"));
    assert_eq!(report(&units, &timer()), json!({"changes": 0, "load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "next_elapse": "Sun 2026-11-29 17:00:00 UTC"}));
    // Without report the answer stays the count, and the next elapse is read but not required, as for a process unit.
    let units = Units::new("loaded", "active", "enabled");
    let input = json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 20000, "strict": true});
    assert_eq!(unit_ensure_answer(&units, &input).map(|ensured| (ensured.changes, ensured.report)), Ok((0, None)));
}

#[test]
fn strict_report_requires_the_next_elapse_on_both_reads() {
    // A timer without a next elapse is refused on the first read, before any change, as `schedule.ensure_timer` did.
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(code(&units, &timer()), "unit.apply_failed");
    assert_eq!((units.changes(), units.reads.get()), (Vec::<String>::new(), 1));
    // A timer systemd does not know is refused the same way, before its load state counts.
    let units = Units::new("not-found", "inactive", "");
    assert_eq!(code(&units, &timer()), "unit.apply_failed");
    // A read-back without it.
    let units = Units::new("loaded", "inactive", "disabled");
    *units.next_elapse.borrow_mut() = Some("");
    units.omit.borrow_mut().push(("NextElapseUSecRealtime", 1));
    assert_eq!(code(&units, &timer()), "unit.read_failed");
    assert_eq!(units.changes(), ["enable", "start"]);
}

#[test]
fn strict_without_a_state_converges_the_boot_policy_alone() {
    let units = Units::new("loaded", "active", "enabled");
    *units.next_elapse.borrow_mut() = Some("");
    assert_eq!(report(&units, &strict(&json!({"unit": "nightly.timer", "enabled": false, "report": true}))), json!({"changes": 1, "load_state": "loaded", "active_state": "active", "unit_file_state": "disabled", "next_elapse": ""}));
    assert_eq!(units.changes(), ["disable"]);
    // An activating unit is enabled at once: its activity is reported as found.
    let units = Units::new("loaded", "activating", "disabled");
    *units.next_elapse.borrow_mut() = Some("");
    let before = units.now();
    assert_eq!(report(&units, &strict(&json!({"unit": "nightly.timer", "enabled": true, "report": true}))), json!({"changes": 1, "load_state": "loaded", "active_state": "activating", "unit_file_state": "enabled", "next_elapse": ""}));
    assert_eq!((units.changes(), units.reads.get(), units.now()), (vec!["enable".to_owned()], 2, before));
}

#[test]
fn strict_refuses_fields_outside_their_shape_before_any_call() {
    for input in [
        strict(&json!({"state": "running", "final_stop": true})),
        strict(&json!({"state": "running", "final_stop": false})),
        strict(&json!({"final_stop": true})),
        strict(&json!({"final_stop": false})),
        strict(&json!({"state": null})),
        strict(&json!({"state": "running", "report": null})),
        strict(&json!({"state": "stopped", "final_stop": null})),
        strict(&json!({"state": "stopped", "other": 1})),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "final_stop": true}),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "report": true}),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "final_stop": false}),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "report": null}),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "final_stop": null}),
        json!({"unit": "web.service", "enabled": true, "state": null, "budget_ms": 1000}),
        json!({"unit": "web.service", "enabled": true, "budget_ms": 1000}),
        // The positional form keeps base's four fields: no new field, and no null, comes in by position.
        json!(["web.service", false, "running", 2000, true, null, null]),
        json!(["web.service", false, "running", 2000, true]),
        json!(["web.service", true, "stopped", 2000, false, null, null]),
        json!(["web.service", true, "stopped", 2000, false]),
        json!(["web.service", true, null, 2000]),
    ] {
        let units = Units::new("loaded", "inactive", "enabled");
        assert_eq!(code(&units, &input), "host.input_invalid", "{input}");
        assert_eq!(units.calls.borrow().len(), 0);
    }
}

#[test]
fn the_positional_form_keeps_its_four_fields() {
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(unit_ensure(&units, &json!(["web.service", true, "running", 1000])), Ok(2));
}

#[test]
fn non_strict_keeps_its_argv_and_answer() {
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(unit_ensure_answer(&units, &json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000})).map(|ensured| (ensured.changes, ensured.report)), Ok((2, None)));
    let calls: Vec<Vec<String>> = units.calls.borrow().clone();
    let expected: Vec<Vec<&str>> = vec![
        vec!["/usr/bin/systemctl", "show", "--property=LoadState,UnitFileState,ActiveState", "web.service"],
        vec!["/usr/bin/systemctl", "enable", "web.service"],
        vec!["/usr/bin/systemctl", "start", "--no-block", "web.service"],
        vec!["/usr/bin/systemctl", "show", "--property=LoadState,UnitFileState,ActiveState", "web.service"],
    ];
    assert_eq!(calls, expected);
}

/// Verbs that would start or restart a service.
fn starts(units: &Units) -> Vec<String> {
    let banned = ["start", "restart", "reload", "try-restart", "reload-or-restart", "try-reload-or-restart"];
    units.calls.borrow().iter().map(|argv| argv[1].clone()).filter(|verb| banned.contains(&verb.as_str())).collect()
}

#[test]
fn removal_clears_a_failed_unit_and_does_not_start_it() {
    // Strict: a removed unit is `not-found` and `failed`. reset-failed clears it. Nothing starts it.
    let units = Units::new("not-found", "failed", "");
    let input = strict(&json!({"enabled": false, "state": "stopped", "reset_failed": true}));
    assert_eq!(unit_ensure(&units, &input), Ok(1));
    assert_eq!(units.changes(), ["reset-failed"]);
    assert_eq!(starts(&units), Vec::<String>::new());
    // The failed state is gone. A second delivery resets nothing and starts nothing.
    assert_eq!(unit_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), ["reset-failed"]);
    assert_eq!(starts(&units), Vec::<String>::new());
    // The same removal outside strict.
    let units = Units::new("not-found", "failed", "");
    let input = json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 5000, "reset_failed": true});
    assert_eq!(unit_ensure(&units, &input), Ok(1));
    assert_eq!(units.changes(), ["reset-failed"]);
    assert_eq!(unit_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), ["reset-failed"]);
    assert_eq!(starts(&units), Vec::<String>::new());
}

#[test]
fn an_inactive_unit_and_a_missing_unit_are_not_started() {
    let units = Units::new("loaded", "inactive", "disabled");
    let input = strict(&json!({"enabled": false, "state": "stopped", "reset_failed": true}));
    assert_eq!(unit_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), Vec::<String>::new(), "an inactive unit is not reset and not started");
    assert_eq!(starts(&units), Vec::<String>::new());
    let units = Units::new("not-found", "inactive", "");
    assert_eq!(unit_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), Vec::<String>::new());
    assert_eq!(starts(&units), Vec::<String>::new());
    // try-restart of a stopped or missing unit does not start it, and a repeat does not either.
    for (load, active) in [("loaded", "inactive"), ("not-found", "inactive"), ("not-found", "failed")] {
        let units = Units::new(load, active, "disabled");
        let input = json!({"unit": "web.service", "enabled": false, "budget_ms": 5000, "try_restart": true, "from_invocation": "before", "reset_failed": true});
        assert_eq!(unit_ensure(&units, &input), Ok(u32::from(active == "failed")), "{load} {active}");
        assert_eq!(starts(&units), Vec::<String>::new(), "{load} {active}");
        assert_eq!(unit_ensure(&units, &input), Ok(0), "{load} {active}");
        assert_eq!(starts(&units), Vec::<String>::new(), "{load} {active}");
    }
}

#[test]
fn try_restart_restarts_the_pinned_run_once() {
    let units = Units::new("loaded", "active", "enabled");
    let input = json!({"unit": "web.service", "enabled": true, "budget_ms": 5000, "try_restart": true, "from_invocation": "before"});
    assert_eq!(unit_ensure(&units, &input), Ok(1));
    assert_eq!(units.changes(), ["try-restart"]);
    // The new run is already in place. A duplicate delivery does not restart it.
    assert_eq!(unit_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), ["try-restart"]);
    assert!(!units.changes().contains(&"start".to_owned()));
    assert!(!units.changes().contains(&"restart".to_owned()));
}

#[test]
fn try_restart_fails_when_the_invocation_changes_before_the_command() {
    let units = Units::new("loaded", "active", "enabled");
    // The first read still sees `before`. The run is replaced before `try-restart`.
    units.replace_invocation.set(Some(("replaced", 1)));
    let input = json!({"unit": "web.service", "enabled": true, "budget_ms": 5000, "try_restart": true, "from_invocation": "before"});
    assert_eq!(code(&units, &input), "unit.state_mismatch");
    assert_eq!(units.changes(), Vec::<String>::new(), "the replacement is not restarted");
    assert_eq!(*units.invocation.borrow(), "replaced");
}

#[test]
fn the_manager_reloads_once_and_a_repeat_does_not() {
    let units = Units::new("loaded", "active", "enabled");
    *units.need_reload.borrow_mut() = "yes";
    let input = json!({"reloaded": true, "budget_ms": 5000});
    assert_eq!(manager_ensure(&units, &input), Ok(1));
    assert_eq!(units.changes(), ["daemon-reload"]);
    assert_eq!(starts(&units), Vec::<String>::new());
    // The manager has loaded its unit files. A repeat answers 0 and does not reload again.
    assert_eq!(manager_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), ["daemon-reload"]);
    assert_eq!(starts(&units), Vec::<String>::new());
    // Already loaded: nothing to reload, and still no service is started.
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(manager_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), Vec::<String>::new());
    assert_eq!(starts(&units), Vec::<String>::new());
}

#[test]
fn forced_manager_reload_runs_on_a_clean_manager_and_reports_failure() {
    let units = Units::new("loaded", "inactive", "disabled");
    let input = json!({"reloaded": true, "budget_ms": 5000, "force": true});
    assert_eq!(manager_ensure(&units, &input), Ok(1));
    assert_eq!(*units.calls.borrow(), [["/usr/bin/systemctl", "daemon-reload"]]);
    assert_eq!(*units.limits.borrow(), [Duration::from_secs(5)]);
    units.reload_fails.set(true);
    assert_eq!(manager_ensure(&units, &input).unwrap_err().code, "manager.ensure_failed");
    assert_eq!(units.calls.borrow().len(), 2);
}

#[test]
fn forced_manager_reload_refuses_non_explicit_and_combined_requests() {
    let units = Units::new("loaded", "inactive", "disabled");
    for input in [
        json!({"reloaded": true, "budget_ms": 5000, "force": false}),
        json!({"reloaded": true, "budget_ms": 5000, "force": null}),
        json!({"reloaded": true, "budget_ms": 5000, "force": "true"}),
        json!({"reloaded": true, "budget_ms": 5000, "force": true, "files": {"nonce": NONCE, "marker": "/run/reload-nonce", "units": ["web.service"]}}),
        json!([true, 5000, null, true]),
    ] {
        assert_eq!(manager_ensure(&units, &input).unwrap_err().code, "host.input_invalid", "{input}");
    }
    assert!(units.calls.borrow().is_empty());
}

#[test]
fn runtime_read_observes_unloaded_cache_and_then_reads_again() {
    let units = Units::new("not-found", "failed", "");
    let input = json!({"unit": "web.service", "budget_ms": 5000, "runtime": true});
    let read = || serde_json::from_str::<Value>(&unit_read(&units, &input).unwrap()).unwrap();
    assert_eq!(read(), json!({
        "load_state": "not-found", "active_state": "failed", "sub_state": "failed",
        "unit_file_state": "", "main_pid": 0, "control_pid": 0, "control_group": "", "job": "",
    }));
    *units.active.borrow_mut() = "inactive";
    assert_eq!(read(), json!({
        "load_state": "not-found", "active_state": "inactive", "sub_state": "dead",
        "unit_file_state": "", "main_pid": 0, "control_pid": 0, "control_group": "", "job": "",
    }));
    assert_eq!(
        *units.calls.borrow(),
        [["/usr/bin/systemctl", "show", "--property=LoadState,ActiveState,SubState,UnitFileState,MainPID,ControlPID,ControlGroup,Job", "--", "web.service"]; 2],
    );
    assert_eq!(*units.limits.borrow(), [Duration::from_secs(5); 2]);
}

#[test]
fn runtime_read_requires_every_property_and_a_successful_call() {
    let input = json!({"unit": "web.service", "budget_ms": 5000, "runtime": true});
    for property in ["LoadState", "ActiveState", "SubState", "UnitFileState", "MainPID", "ControlPID", "ControlGroup", "Job"] {
        let units = Units::new("not-found", "inactive", "");
        units.omit.borrow_mut().push((property, 0));
        assert_eq!(unit_read(&units, &input).unwrap_err().code, "unit.read_failed", "{property}");
    }
    let units = Units::new("not-found", "inactive", "");
    units.fail_reads_after.set(Some(1));
    assert!(unit_read(&units, &input).is_ok());
    assert_eq!(unit_read(&units, &input).unwrap_err().code, "unit.read_failed");
    let units = Units::new("not-found", "inactive", "");
    for input in [
        json!({"unit": "web.service", "budget_ms": 5000, "runtime": false}),
        json!({"unit": "web.service", "budget_ms": 5000, "runtime": null}),
        json!(["web.service", 5000, true]),
    ] {
        assert_eq!(unit_read(&units, &input).unwrap_err().code, "host.input_invalid", "{input}");
    }
    assert!(units.calls.borrow().is_empty());
}

#[test]
fn runtime_read_preserves_live_pids_cgroup_and_job() {
    let units = Units::new("not-found", "failed", "");
    let input = json!({"unit": "web.service", "budget_ms": 5000, "runtime": true});
    assert!(unit_read(&units, &input).is_ok());
    units.back.borrow_mut().extend([
        ("MainPID", "341"),
        ("ControlPID", "342"),
        ("ControlGroup", "/system.slice/web.service"),
        ("Job", "82"),
    ]);
    let observed: Value = serde_json::from_str(&unit_read(&units, &input).unwrap()).unwrap();
    assert_eq!(observed["main_pid"], 341);
    assert_eq!(observed["control_pid"], 342);
    assert_eq!(observed["control_group"], "/system.slice/web.service");
    assert_eq!(observed["job"], "82");

    units.back.borrow_mut().insert(0, ("MainPID", "-1"));
    assert_eq!(unit_read(&units, &input).unwrap_err().code, "unit.read_failed");
}

#[test]
fn stability_reads_are_independent_and_require_a_complete_host_service_answer() {
    let input = json!({"unit": "web.service", "budget_ms": 5000, "stability": true});
    let units = Units::new("loaded", "active", "enabled");
    units.back.borrow_mut().extend([("NRestarts", "1"), ("ActiveState", "inactive")]);
    assert_eq!(serde_json::from_str::<Value>(&unit_read(&units, &input).unwrap()).unwrap(),
        json!({"active_state":"active", "n_restarts":0}));
    assert_eq!(serde_json::from_str::<Value>(&unit_read(&units, &input).unwrap()).unwrap(),
        json!({"active_state":"inactive", "n_restarts":1}));
    assert_eq!(*units.calls.borrow(),
        [["/usr/bin/systemctl", "show", "--property=LoadState,ActiveState,NRestarts", "--", "web.service"]; 2]);
    for property in ["LoadState", "ActiveState", "NRestarts"] {
        let incomplete = Units::new("loaded", "active", "enabled");
        incomplete.omit.borrow_mut().push((property, 0));
        assert_eq!(unit_read(&incomplete, &input).unwrap_err().code, "unit.read_failed");
    }
    let missing = Units::new("not-found", "inactive", "");
    assert_eq!(unit_read(&missing, &input).unwrap_err().code, "unit.missing");
    for input in [
        json!({"unit": "web.timer", "budget_ms": 5000, "stability": true}),
        json!({"unit": "web.service", "budget_ms": 5000, "stability": true, "runtime": true}),
        json!({"unit": "web.service", "budget_ms": 5000, "stability": null}),
        json!({"unit": "web.service", "budget_ms": 5000, "stability": false}),
    ] {
        let units = Units::new("loaded", "active", "enabled");
        assert_eq!(unit_read(&units, &input).unwrap_err().code, "host.input_invalid");
        assert!(units.calls.borrow().is_empty());
    }
}

#[test]
fn the_manager_refuses_a_reload_that_does_not_converge_and_a_bad_order() {
    let units = Units::new("loaded", "active", "enabled");
    *units.need_reload.borrow_mut() = "yes";
    units.reload_sticks.set(true);
    assert_eq!(manager_ensure(&units, &json!({"reloaded": true, "budget_ms": 5000})).expect_err("still needed").code, "manager.state_mismatch");
    assert_eq!(units.changes(), ["daemon-reload"]);
    for input in [
        json!({"reloaded": false, "budget_ms": 5000}),
        json!({"reloaded": true, "budget_ms": 999}),
        json!({"budget_ms": 5000}),
        json!({"reloaded": null, "budget_ms": 5000}),
        json!({"reloaded": true, "budget_ms": 5000, "files": null}),
        json!({"reloaded": true, "budget_ms": 5000, "files": {"nonce": "short", "marker": "/run/reload-nonce", "units": ["web.service"]}}),
        json!({"reloaded": true, "budget_ms": 5000, "files": {"nonce": "0123456789abcdef0123456789abcdef", "marker": "run/reload-nonce", "units": ["web.service"]}}),
        json!({"reloaded": true, "budget_ms": 5000, "files": {"nonce": "0123456789abcdef0123456789abcdef", "marker": "/run/reload-nonce", "units": []}}),
    ] {
        let units = Units::new("loaded", "active", "enabled");
        assert_eq!(manager_ensure(&units, &input).expect_err("refused").code, "host.input_invalid", "{input}");
        assert_eq!(units.calls.borrow().len(), 0, "{input}");
    }
}

const NONCE: &str = "0123456789abcdef0123456789abcdef";
const OTHER_NONCE: &str = "fedcba9876543210fedcba9876543210";

fn files_order(nonce: &str, units: &[&str]) -> Value {
    json!({"reloaded": true, "budget_ms": 5000, "files": {"nonce": nonce, "marker": "/run/reload-nonce", "units": units}})
}

fn with_marker(units: &Units) {
    std::fs::create_dir_all(units.root.path().join("run")).expect("marker folder");
}

#[test]
fn the_manager_reloads_once_for_a_new_unit_the_show_omits() {
    let units = Units::new("loaded", "inactive", "disabled");
    with_marker(&units);
    // `other.service` is already in memory and answers `no`. The new service and timer are not in the show.
    *units.star.borrow_mut() = Some(vec!["other.service".to_owned()]);
    *units.learn.borrow_mut() = vec!["web.service".to_owned(), "web.timer".to_owned()];
    let input = files_order(NONCE, &["web.service", "web.timer"]);
    assert_eq!(manager_ensure(&units, &input), Ok(1));
    assert_eq!(units.changes(), ["daemon-reload"]);
    assert!(units.shown.borrow()[0].contains("Id=other.service"), "the initial show lists only units in memory");
    assert!(!units.shown.borrow()[0].contains("web.service") && !units.shown.borrow()[0].contains("web.timer"));
    assert_eq!(std::fs::read(units.root.path().join("run/reload-nonce")).expect("marker"), format!("{NONCE}\n").into_bytes());
    // The same nonce is recorded. A repeat answers 0 and does not reload again.
    assert_eq!(manager_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), ["daemon-reload"]);
    assert_eq!(starts(&units), Vec::<String>::new());
}

#[test]
fn the_manager_does_not_reload_again_when_the_new_unit_stays_absent() {
    let units = Units::new("loaded", "inactive", "disabled");
    with_marker(&units);
    *units.star.borrow_mut() = Some(vec!["other.service".to_owned()]);
    let input = files_order(NONCE, &["web.service", "web.timer"]);
    assert_eq!(manager_ensure(&units, &input), Ok(1));
    assert!(!units.shown.borrow()[0].contains("web.service"));
    // The show still omits the new units. The recorded nonce answers 0.
    assert_eq!(manager_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), ["daemon-reload"]);
    // A different nonce is a new file change, so the reload runs again.
    assert_eq!(manager_ensure(&units, &files_order(OTHER_NONCE, &["web.service", "web.timer"])), Ok(1));
    assert_eq!(units.changes(), ["daemon-reload", "daemon-reload"]);
    // Without `files`, the same gap answers 0 and does not reload.
    let units = Units::new("loaded", "inactive", "disabled");
    *units.star.borrow_mut() = Some(vec!["other.service".to_owned()]);
    assert_eq!(manager_ensure(&units, &json!({"reloaded": true, "budget_ms": 5000})), Ok(0));
    assert_eq!(units.changes(), Vec::<String>::new());
}

#[test]
fn the_manager_does_not_reload_when_the_named_units_are_already_loaded() {
    let units = Units::new("loaded", "inactive", "disabled");
    with_marker(&units);
    *units.star.borrow_mut() = Some(vec!["web.service".to_owned(), "web.timer".to_owned()]);
    let input = files_order(NONCE, &["web.service", "web.timer"]);
    assert_eq!(manager_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), Vec::<String>::new());
    assert_eq!(manager_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), Vec::<String>::new());
}

#[test]
fn strict_reset_failed_refuses_a_unit_that_stays_failed() {
    // Boot policy only: `state` is omitted. The reset command exits 0 and the unit is still `failed`.
    let units = Units::new("loaded", "failed", "disabled");
    units.reset_sticks.set(true);
    let input = strict(&json!({"enabled": false, "reset_failed": true}));
    assert_eq!(code(&units, &input), "unit.state_mismatch");
    assert_eq!(units.changes(), ["reset-failed"]);
    assert_eq!(starts(&units), Vec::<String>::new());
    // The same order, when the reset does clear `failed`, answers 1 and a repeat answers 0.
    let units = Units::new("loaded", "failed", "disabled");
    assert_eq!(unit_ensure(&units, &input), Ok(1));
    assert_eq!(units.changes(), ["reset-failed"]);
    assert_eq!(unit_ensure(&units, &input), Ok(0));
    assert_eq!(units.changes(), ["reset-failed"]);
}
