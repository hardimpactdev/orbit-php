//! `systemd.unit.read` and `systemd.unit.restart` with `parity`, against a scripted systemd that answers each call in turn
//! and records it. Each test holds one row of the parity with the unit branch of `process.read_instance` and
//! `process.restart`: the same calls in the same order, each with its own limit, and one code per phase.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::{unit_read, unit_restart, Attempt, Exit, Failure, System};

const UNIT: &str = "orbit-process-7-web.service";
const SHOW: &[&str] = &[
    "show",
    "--property=LoadState",
    "--property=ActiveState",
    "--property=SubState",
    "--property=UnitFileState",
    "--property=NextElapseUSecRealtime",
];
const ID: &[&str] = &["show", "--property=InvocationID", "--value"];
const A: &str = "0123456789abcdef0123456789abcdef";
const B: &str = "fedcba9876543210fedcba9876543210";

/// What one scripted call answers.
enum Answer {
    Out(String),
    Fails,
    /// `timeout` ended it.
    Late,
}

/// A systemd that answers its script call by call; a call off the script fails the test. It records every call, with its
/// limit, every note and every wait, in one log.
struct Script {
    unit: &'static str,
    root: tempfile::TempDir,
    steps: RefCell<VecDeque<(Vec<String>, Answer)>>,
    log: RefCell<Vec<String>>,
    /// Calls off the script.
    wrong: RefCell<Vec<String>>,
}

impl Drop for Script {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(self.wrong.borrow().is_empty(), "{:?}", self.wrong.borrow());
            assert!(self.steps.borrow().is_empty(), "calls left on the script");
        }
    }
}

impl Script {
    fn new(steps: Vec<(&[&str], Answer)>) -> Self {
        let steps = steps
            .into_iter()
            .map(|(args, answer)| (args.iter().map(|arg| (*arg).to_owned()).collect(), answer))
            .collect();
        Self {
            unit: UNIT,
            root: tempfile::tempdir().expect("a scratch root"),
            steps: RefCell::new(steps),
            log: RefCell::default(),
            wrong: RefCell::default(),
        }
    }

    fn done(&self) -> Vec<String> {
        assert!(self.steps.borrow().is_empty(), "calls left on the script");
        self.log.borrow().clone()
    }
}

#[test]
fn effective_read_reports_the_loaded_timer_identity() {
    let timer = "orbit-zfs-pools.timer";
    let properties = [
        "LoadState=loaded", "ActiveState=active", "SubState=waiting", "UnitFileState=enabled",
        "InvocationID=", "Job=", "Result=success", "FragmentPath=/etc/systemd/system/orbit-zfs-pools.timer", "DropInPaths=",
    ];
    let mut system = Script::new(vec![(
        &["show", "--property=LoadState,ActiveState,SubState,UnitFileState,InvocationID,Job,Result,FragmentPath,DropInPaths,Listen"],
        Answer::Out(properties.join("\n")),
    )]);
    system.unit = timer;
    let answer: Value = serde_json::from_str(&unit_read(&system, &json!({"unit": timer, "budget_ms": 2000, "effective": true})).unwrap()).unwrap();
    assert_eq!(answer["load_state"], "loaded");
    assert_eq!(answer["fragment_path"], "/etc/systemd/system/orbit-zfs-pools.timer");
    assert_eq!(answer["drop_in_paths"], "");
    assert_eq!(answer["listen"], "");
}

impl System for Script {
    fn unit_bus(&self) -> std::boxed::Box<dyn crate::UnitBus + '_> {
        crate::test_units::SystemctlAs::boxed(self, crate::test_units::Via::RunFor)
    }

    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::RunFor)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("not the process family's runner".to_owned())
    }

    fn change(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("not the process family's runner".to_owned())
    }

    fn status(&self, _seconds: u32, _argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err("not the process family's runner".to_owned())
    }

    fn run_clean(&self, _limit: Duration, _argv: &[String]) -> Result<String, String> {
        Err("not the process family's runner".to_owned())
    }

    fn run_for(&self, limit: Duration, argv: &[String]) -> Result<Exit, String> {
        // A call off the script is recorded and fails; the script's drop fails the test on it.
        let tail = argv.len().saturating_sub(2);
        let asked = argv.get(1..tail).unwrap_or_default().to_vec();
        self.log.borrow_mut().push(format!("{} {}ms", asked.join(" "), limit.as_millis()));
        let step = self.steps.borrow_mut().pop_front();
        let fixed = argv.first().map(String::as_str) == Some("/usr/bin/systemctl") && argv.get(tail..) == Some(&["--".to_owned(), self.unit.to_owned()][..]);
        let answer = match step {
            Some((expected, answer)) if fixed && expected == asked => answer,
            other => {
                let wrong = format!("off the script: {argv:?}, expected {:?}", other.map(|(expected, _)| expected));
                self.wrong.borrow_mut().push(wrong.clone());
                return Err(wrong);
            }
        };
        Ok(match answer {
            Answer::Out(stdout) => Exit {
                code: Some(0),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            },
            Answer::Fails => Exit {
                code: Some(1),
                stdout: Vec::new(),
                stderr: b"Job failed".to_vec(),
            },
            Answer::Late => Exit {
                code: Some(124),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        })
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }

    fn sleep(&self, duration: Duration) {
        self.log
            .borrow_mut()
            .push(format!("sleep {}ms", duration.as_millis()));
    }
}

fn shown(load: &str, active: &str, file: &str) -> (&'static [&'static str], Answer) {
    (SHOW, Answer::Out(format!("LoadState={load}\nActiveState={active}\nSubState=running\nUnitFileState={file}\nNextElapseUSecRealtime=\n")))
}

fn id(invocation: &str) -> (&'static [&'static str], Answer) {
    (ID, Answer::Out(format!("{invocation}\n")))
}

fn verb(verb: &'static str, answer: Answer) -> (&'static [&'static str], Answer) {
    let args: &'static [&'static str] = match verb {
        "restart" => &["restart"],
        "enable" => &["enable"],
        _ => &["disable"],
    };
    (args, answer)
}

fn ok() -> Answer {
    Answer::Out(String::new())
}

/// A parity restart of the pinned run `expect`, with main's limits: 20 s per read, 60 s for the restart, 30 reads 1 s apart.
fn order(expect: &str) -> Value {
    json!({"unit": UNIT, "budget_ms": 20_000, "parity": true, "enabled": true, "expect_invocation": expect, "call_ms": 60_000, "polls": 30, "poll_ms": 1000})
}

/// Runs a parity restart, journals its notes into the log, and answers its result.
fn restart(script: &Script, input: &Value, attempt: Attempt<'_>) -> Result<Value, Failure> {
    unit_restart(script, input, attempt, &|note| {
        script.log.borrow_mut().push(format!("note {note}"));
        Ok(())
    })
    .map(|answer| serde_json::from_str(&answer).expect("JSON"))
}

fn read_log(times: usize) -> Vec<String> {
    let mut log = Vec::new();
    for _ in 0..times {
        log.push(format!("{} 20000ms", SHOW.join(" ")));
        log.push(format!("{} 20000ms", ID.join(" ")));
    }
    log
}

/// The calls before a restart's decision with no boot change: the first read, then the run.
fn first_log() -> Vec<String> {
    let mut log = vec![format!("{} 20000ms", SHOW.join(" "))];
    log.extend(read_log(1));
    log
}

#[test]
fn read_pins_the_run_with_two_shows_each_under_its_budget() {
    let script = Script::new(vec![shown("loaded", "active", "enabled"), id(A)]);
    let answer: Value = serde_json::from_str(
        &unit_read(&script, &json!({"unit": UNIT, "budget_ms": 20_000})).expect("read"),
    )
    .expect("JSON");
    assert_eq!(
        answer,
        json!({"load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "invocation_id": A})
    );
    assert_eq!(script.done(), read_log(1));
}

#[test]
fn effective_unit_read_distinguishes_type_wide_and_unit_specific_drop_ins() {
    let type_wide = "/run/systemd/system/service.d/zzz-lxc-service.conf";
    let unit_specific = "/etc/systemd/system/orbit-process-7-web.service.d/override.conf";
    let prefix = "/etc/systemd/system/orbit-process-.service.d/override.conf";
    let show = &[
        "show",
        "--property=LoadState,ActiveState,SubState,UnitFileState,InvocationID,Job,Result,FragmentPath,DropInPaths,Listen",
    ];
    for (drop_ins, expected) in [
        (type_wide.to_owned(), String::new()),
        (format!("{type_wide} {unit_specific} {prefix}"), format!("{unit_specific} {prefix}")),
    ] {
        let output = format!(
            "LoadState=loaded\nActiveState=active\nSubState=running\nUnitFileState=enabled\nInvocationID={A}\nJob=\nResult=success\nFragmentPath=/etc/systemd/system/{UNIT}\nDropInPaths={drop_ins}\n",
        );
        let script = Script::new(vec![(show, Answer::Out(output))]);
        let answer: Value = serde_json::from_str(
            &unit_read(&script, &json!({"unit": UNIT, "budget_ms": 2000, "effective": true})).expect("read"),
        )
        .expect("JSON");
        assert_eq!(answer["drop_in_paths"], drop_ins);
        assert_eq!(answer["unit_drop_in_paths"], expected);
    }
}

#[test]
fn read_with_replay_first_reads_the_same_two_shows_and_answers_the_same() {
    let script = Script::new(vec![shown("loaded", "active", "enabled"), id(A)]);
    let first = unit_read(&script, &json!({"unit": UNIT, "budget_ms": 20_000, "replay": "first"})).expect("read");
    assert_eq!(script.done(), read_log(1));
    let plain = unit_read(&Script::new(vec![shown("loaded", "active", "enabled"), id(A)]), &json!({"unit": UNIT, "budget_ms": 20_000}));
    assert_eq!(Ok(first), plain);
}

#[test]
fn read_refuses_an_added_positional_slot_before_any_call_and_reads_its_own_slots_as_before() {
    // `replay` is a named field only: an array keeps the read's two slots, so any third element is refused.
    for input in [json!([UNIT, 20_000, "first"]), json!([UNIT, 20_000, 1]), json!([UNIT, 20_000, null])] {
        let script = Script::new(vec![]);
        assert_eq!(unit_read(&script, &input).expect_err("refused").code, "host.input_invalid", "{input}");
        assert_eq!(script.done(), Vec::<String>::new(), "{input}: no systemctl call");
    }
    let script = Script::new(vec![shown("loaded", "active", "enabled"), id(A)]);
    let positional = unit_read(&script, &json!([UNIT, 20_000])).expect("read");
    assert_eq!(script.done(), read_log(1));
    let named = unit_read(&Script::new(vec![shown("loaded", "active", "enabled"), id(A)]), &json!({"unit": UNIT, "budget_ms": 20_000}));
    assert_eq!(Ok(positional), named);
}

#[test]
fn read_answers_an_empty_run_for_an_inactive_unit() {
    let script = Script::new(vec![shown("loaded", "inactive", "disabled"), id("")]);
    let answer: Value = serde_json::from_str(
        &unit_read(&script, &json!({"unit": UNIT, "budget_ms": 20_000})).expect("read"),
    )
    .expect("JSON");
    assert_eq!(answer["invocation_id"], "");
    assert_eq!(answer["active_state"], "inactive");
}

#[test]
fn read_answers_one_code_per_failure() {
    let read = |steps| {
        unit_read(
            &Script::new(steps),
            &json!({"unit": UNIT, "budget_ms": 20_000}),
        )
        .expect_err("fails")
        .code
    };
    assert_eq!(read(vec![(SHOW, Answer::Fails)]), "unit.read_failed");
    assert_eq!(read(vec![(SHOW, Answer::Late)]), "unit.read_failed");
    assert_eq!(
        read(vec![(
            SHOW,
            Answer::Out("LoadState=loaded\nActiveState=active\nSubState=running\n".to_owned())
        )]),
        "unit.read_failed"
    );
    assert_eq!(
        read(vec![
            shown("loaded", "active", "enabled"),
            (ID, Answer::Fails)
        ]),
        "unit.read_failed"
    );
    assert_eq!(
        read(vec![shown("not-found", "inactive", ""), id("")]),
        "unit.missing"
    );
}

#[test]
fn read_checks_one_opted_in_host_template_instance() {
    let mut script = Script::new(vec![shown("loaded", "active", "enabled"), id(A)]);
    script.unit = "wg-quick@orbit.service";
    let answer: Value = serde_json::from_str(
        &unit_read(&script, &json!({"unit": script.unit, "budget_ms": 20_000, "template": true}))
            .expect("read the concrete template instance"),
    ).expect("JSON");
    assert_eq!(answer["active_state"], "active");
    assert_eq!(answer["unit_file_state"], "enabled");
    assert_eq!(script.done(), read_log(1));
}

#[test]
fn read_refuses_names_and_budgets_outside_their_shape_before_any_call() {
    for input in [
        json!({"unit": "worker@1.service", "budget_ms": 20_000}),
        json!({"unit": "worker@.service", "budget_ms": 20_000, "template": true}),
        json!({"unit": "worker@1.service", "budget_ms": 20_000, "template": true, "runtime": true}),
        json!({"unit": "worker@.service", "budget_ms": 20_000, "template": true, "at": {"instance": {"project": "default", "name": "guest"}}}),
        json!({"unit": "-x.service", "budget_ms": 20_000}),
        json!({"unit": UNIT, "budget_ms": 999}),
        json!({"unit": UNIT, "budget_ms": 300_001}),
        json!({"unit": UNIT, "budget_ms": 20_000, "argv": ["x"]}),
        json!({"unit": UNIT, "budget_ms": 20_000, "replay": "last"}),
        json!({"unit": UNIT, "budget_ms": 20_000, "replay": "First"}),
        json!({"unit": UNIT, "budget_ms": 20_000, "replay": true}),
        json!({"unit": UNIT, "budget_ms": 20_000, "replay": null}),
        json!({"unit": UNIT, "budget_ms": 20_000, "replay": {"first": null}}),
        json!({"unit": UNIT, "budget_ms": 20_000, "replay": ["first"]}),
        json!({"unit": UNIT, "budget_ms": 20_000, "replay": ["first", 1]}),
    ] {
        assert_eq!(
            unit_read(&Script::new(vec![]), &input)
                .expect_err("refused")
                .code,
            "host.input_invalid",
            "{input}"
        );
    }
}

#[test]
fn restart_notes_before_a_blocking_restart_and_reads_a_new_run_back() {
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(A),
        verb("restart", ok()),
        shown("loaded", "active", "enabled"),
        id(B),
    ]);
    assert_eq!(
        restart(&script, &order(A), Attempt::Fresh).expect("restarted"),
        json!({"invocation_id": B, "restarted": "now"})
    );
    let mut log = first_log();
    log.push(format!(
        "note {}",
        json!({"unit": UNIT, "invocation_id": A})
    ));
    log.push("restart 60000ms".to_owned());
    log.extend(read_log(1));
    assert_eq!(script.done(), log);
}

#[test]
fn restart_applies_a_differing_boot_policy_first_with_its_own_code() {
    let script = Script::new(vec![
        shown("loaded", "active", "disabled"),
        verb("enable", ok()),
        shown("loaded", "active", "enabled"),
        id(A),
        verb("restart", ok()),
        shown("loaded", "active", "enabled"),
        id(B),
    ]);
    assert_eq!(
        restart(&script, &order(A), Attempt::Fresh).expect("restarted")["restarted"],
        "now"
    );
    assert_eq!(script.done()[1], "enable 20000ms");
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        verb("disable", ok()),
        shown("loaded", "active", "disabled"),
        id(A),
        verb("restart", ok()),
        shown("loaded", "active", "disabled"),
        id(B),
    ]);
    assert_eq!(
        restart(&script, &json!({"unit": UNIT, "budget_ms": 20_000, "parity": true, "enabled": false, "expect_invocation": A, "call_ms": 60_000, "polls": 30, "poll_ms": 1000}), Attempt::Fresh).expect("restarted")["restarted"],
        "now"
    );
    assert_eq!(script.done()[1], "disable 20000ms");
    let script = Script::new(vec![
        shown("loaded", "active", "disabled"),
        verb("enable", Answer::Fails),
    ]);
    assert_eq!(
        restart(&script, &order(A), Attempt::Fresh)
            .expect_err("boot")
            .code,
        "unit.boot_failed"
    );
    assert!(!script
        .done()
        .iter()
        .any(|call| call.starts_with("note") || call.starts_with("restart")));
}

#[test]
fn restart_answers_one_code_per_phase_before_the_restart() {
    let code = |steps, attempt| {
        restart(&Script::new(steps), &order(A), attempt)
            .expect_err("fails")
            .code
    };
    assert_eq!(
        code(vec![(SHOW, Answer::Fails)], Attempt::Fresh),
        "unit.apply_failed"
    );
    assert_eq!(
        code(
            vec![(SHOW, Answer::Out("LoadState=loaded\n".to_owned()))],
            Attempt::Fresh
        ),
        "unit.apply_failed"
    );
    assert_eq!(
        code(vec![shown("not-found", "inactive", "")], Attempt::Fresh),
        "unit.missing"
    );
    assert_eq!(
        code(
            vec![
                shown("loaded", "active", "enabled"),
                shown("loaded", "active", "enabled"),
                (ID, Answer::Fails)
            ],
            Attempt::Fresh
        ),
        "unit.apply_failed"
    );
    for (answer, readback, runtime_state) in [
        (Answer::Fails, shown("loaded", "failed", "enabled"), Some("failed")),
        (Answer::Late, (SHOW, Answer::Fails), None),
    ] {
        let script = Script::new(vec![
            shown("loaded", "active", "enabled"),
            shown("loaded", "active", "enabled"),
            id(A),
            verb("restart", answer),
            readback,
        ]);
        let failure = restart(&script, &order(A), Attempt::Fresh).expect_err("restart failed");
        assert_eq!(failure.code, "unit.apply_failed");
        assert_eq!(failure.runtime_state.as_deref(), runtime_state);
    }
}

#[test]
fn restart_refuses_before_it_restarts_when_its_note_cannot_be_journaled() {
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(A),
    ]);
    let failure = unit_restart(&script, &order(A), Attempt::Fresh, &|_| {
        Err("journal gone".to_owned())
    })
    .expect_err("no note");
    assert_eq!(failure.code, "unit.apply_failed");
    assert_eq!(script.done(), first_log());
}

#[test]
fn restart_of_an_ended_run_answers_already_and_sends_nothing() {
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(B),
        shown("loaded", "active", "enabled"),
        id(B),
    ]);
    assert_eq!(
        restart(&script, &order(A), Attempt::Fresh).expect("already"),
        json!({"invocation_id": B, "restarted": "already"})
    );
    let mut log = first_log();
    log.extend(read_log(1));
    assert_eq!(script.done(), log);
}

#[test]
fn restart_compares_any_pin_verbatim_so_a_non_hex_pin_answers_already() {
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(A),
        shown("loaded", "active", "enabled"),
        id(A),
    ]);
    assert_eq!(
        restart(&script, &order("not-an-id"), Attempt::Fresh).expect("already"),
        json!({"invocation_id": A, "restarted": "already"})
    );
    let mut log = first_log();
    log.extend(read_log(1));
    let log_seen = script.done();
    assert_eq!(log_seen, log);
    assert!(!log_seen.iter().any(|call| call.starts_with("note") || call.starts_with("restart")));
}

#[test]
fn restart_of_an_inactive_unit_pins_the_empty_run() {
    let script = Script::new(vec![
        shown("loaded", "inactive", "enabled"),
        shown("loaded", "inactive", "enabled"),
        id(""),
        verb("restart", ok()),
        shown("loaded", "active", "enabled"),
        id(B),
    ]);
    assert_eq!(
        restart(&script, &order(""), Attempt::Fresh).expect("started"),
        json!({"invocation_id": B, "restarted": "now"})
    );
    // A pinned run against an empty one has ended: nothing is sent, and the settle waits for a run.
    let script = Script::new(vec![
        shown("loaded", "inactive", "enabled"),
        shown("loaded", "inactive", "enabled"),
        id(""),
        shown("loaded", "inactive", "enabled"),
        id(""),
        shown("loaded", "active", "enabled"),
        id(B),
    ]);
    let mut input = order(A);
    input["polls"] = json!(2);
    assert_eq!(
        restart(&script, &input, Attempt::Fresh).expect("already"),
        json!({"invocation_id": B, "restarted": "already"})
    );
}

#[test]
fn settle_waits_while_the_new_run_is_settling_then_answers_it() {
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(A),
        verb("restart", ok()),
        shown("loaded", "activating", "enabled"),
        id(B),
        shown("loaded", "reloading", "enabled"),
        id(B),
        shown("loaded", "active", "enabled"),
        id(B),
    ]);
    assert_eq!(
        restart(&script, &order(A), Attempt::Fresh).expect("settled")["restarted"],
        "now"
    );
    assert_eq!(
        script
            .done()
            .iter()
            .filter(|call| *call == "sleep 1000ms")
            .count(),
        2
    );
}

#[test]
fn settle_reads_polls_times_while_the_pinned_run_stays_then_is_unverified() {
    let mut steps = vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(A),
        verb("restart", ok()),
    ];
    for _ in 0..3 {
        steps.extend([shown("loaded", "active", "enabled"), id(A)]);
    }
    let script = Script::new(steps);
    let mut input = order(A);
    input["polls"] = json!(3);
    input["poll_ms"] = json!(250);
    assert_eq!(
        restart(&script, &input, Attempt::Fresh)
            .expect_err("unverified")
            .code,
        "unit.restart_unverified"
    );
    let log = script.done();
    assert_eq!(log.iter().filter(|call| *call == "sleep 250ms").count(), 2);
    assert_eq!(
        log.last().map(String::as_str),
        Some("show --property=InvocationID --value 20000ms")
    );
}

#[test]
fn settle_fails_a_new_run_that_settled_anywhere_but_ready_at_once() {
    for (active, file) in [
        ("inactive", "enabled"),
        ("failed", "enabled"),
        ("active", "disabled"),
    ] {
        let script = Script::new(vec![
            shown("loaded", "active", "enabled"),
            shown("loaded", "active", "enabled"),
            id(A),
            verb("restart", ok()),
            shown("loaded", active, file),
            id(B),
        ]);
        assert_eq!(
            restart(&script, &order(A), Attempt::Fresh)
                .expect_err("not ready")
                .code,
            "unit.state_mismatch",
            "{active} {file}"
        );
        assert!(!script.done().iter().any(|call| call.starts_with("sleep")));
    }
}

#[test]
fn settle_counts_a_failed_read_as_its_own_phase() {
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(A),
        verb("restart", ok()),
        shown("loaded", "active", "enabled"),
        (ID, Answer::Fails),
    ]);
    assert_eq!(
        restart(&script, &order(A), Attempt::Fresh)
            .expect_err("read")
            .code,
        "unit.read_failed"
    );
}

#[test]
fn a_replay_with_its_note_never_restarts_and_waits_for_the_new_run() {
    let note = json!({"unit": UNIT, "invocation_id": A});
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(B),
        shown("loaded", "active", "enabled"),
        id(B),
    ]);
    assert_eq!(
        restart(&script, &order(A), Attempt::Recovered(Some(&note))).expect("recovered"),
        json!({"invocation_id": B, "restarted": "recovered"})
    );
    let mut log = first_log();
    log.extend(read_log(1));
    assert_eq!(script.done(), log);
    let mut steps = vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(A),
    ];
    steps.extend([
        shown("loaded", "active", "enabled"),
        id(A),
        shown("loaded", "active", "enabled"),
        id(A),
    ]);
    let script = Script::new(steps);
    let mut input = order(A);
    input["polls"] = json!(2);
    assert_eq!(
        restart(&script, &input, Attempt::Recovered(Some(&note)))
            .expect_err("unresolved")
            .code,
        "unit.restart_unresolved"
    );
    assert!(!script
        .done()
        .iter()
        .any(|call| call.starts_with("note") || call.starts_with("restart")));
}

#[test]
fn a_replay_without_a_note_runs_as_a_fresh_order() {
    let script = Script::new(vec![
        shown("loaded", "active", "enabled"),
        shown("loaded", "active", "enabled"),
        id(A),
        verb("restart", ok()),
        shown("loaded", "active", "enabled"),
        id(B),
    ]);
    assert_eq!(
        restart(&script, &order(A), Attempt::Recovered(None)).expect("restarted")
            ["restarted"],
        "now"
    );
    assert!(script.done().iter().any(|call| call.starts_with("note")));
}

#[test]
fn parity_refuses_fields_outside_their_shape_before_any_call() {
    let with = |field: &str, value: Value| {
        let mut input = order(A);
        input[field] = value;
        input
    };
    let without = |field: &str| {
        let mut input = order(A);
        input.as_object_mut().expect("an object").remove(field);
        input
    };
    for input in [
        without("enabled"),
        without("expect_invocation"),
        without("call_ms"),
        without("polls"),
        without("poll_ms"),
        with("enabled", json!(null)),
        with("expect_invocation", json!(null)),
        with("expect_invocation", json!(1)),
        with("call_ms", json!(999)),
        with("call_ms", json!(300_001)),
        with("polls", json!(0)),
        with("poll_ms", json!(0)),
        with("polls", json!(302)),
        with("budget_ms", json!(999)),
        with("argv", json!(["x"])),
    ] {
        assert_eq!(
            restart(&Script::new(vec![]), &input, Attempt::Fresh)
                .expect_err("refused")
                .code,
            "host.input_invalid",
            "{input}"
        );
    }
}

#[test]
#[expect(clippy::similar_names, reason = "The stable and stale fixtures exercise distinct invocation pairs")]
fn executable_read_hashes_the_main_process_and_rechecks_its_invocation() {
    let properties = &[
        "show",
        "--property=ActiveState",
        "--property=InvocationID",
        "--property=MainPID",
    ][..];
    // A small running process to hash: the test binary itself can outgrow the 256 MiB an order may read.
    let mut child = std::process::Command::new("/usr/bin/sleep").arg("60").spawn().expect("a child to read");
    let pid = child.id();
    // spawn returns after the fork, before the exec: until then /proc/<pid>/exe is still this binary, and the read would
    // rightly see the executable change under it. Wait for the exec.
    let sleep = std::fs::canonicalize("/usr/bin/sleep").unwrap();
    let started = std::time::Instant::now();
    while std::fs::read_link(format!("/proc/{pid}/exe")).ok().as_ref() != Some(&sleep) {
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "sleep never ran");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let observation = |id| Answer::Out(format!("ActiveState=active\nInvocationID={id}\nMainPID={pid}\n"));
    let input = json!({
        "unit": UNIT, "budget_ms": 10_000, "max_bytes": 268_435_456, "expect_invocation": A
    });
    let stable = Script::new(vec![(properties, observation(A)), (properties, observation(A))]);
    let output: Value = serde_json::from_str(
        &crate::unit_executable_read(&stable, &input).expect("stable executable"),
    ).unwrap();
    let expected = crate::sha256(&std::fs::read(format!("/proc/{pid}/exe")).unwrap());
    assert_eq!(output, json!({"active_state":"active","invocation_id":A,"main_pid":pid,"sha256":expected}));

    let replaced = Script::new(vec![(properties, observation(A)), (properties, observation(B))]);
    assert_eq!(crate::unit_executable_read(&replaced, &input).unwrap_err().code, "unit.executable_unreadable");

    let stale = Script::new(vec![(properties, observation(B))]);
    assert_eq!(crate::unit_executable_read(&stale, &input).unwrap_err().code, "unit.executable_unreadable");
    let _ = child.kill();
    let _ = child.wait();
}
