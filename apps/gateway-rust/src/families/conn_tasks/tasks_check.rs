//! `tasks.check` on the executor. A baseline is a static receipt plan that PHP binds (`tasks.check.r1`). A handoff check is a
//! dynamic plan (`tasks.check.r2`): PHP admits it, waits for its child `tasks.sync` and binds it with the check's intent, and
//! this planner appends one step at a time from the answers so far. It owns the check's decision: the tree did not move, the
//! Project command and every command deliverable passed, and every file deliverable is in the diff from the start. Only a
//! passed check is committed and pinned, as Swamp does. The decision, with its reasons, is the run's result; PHP projects it.
use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::StepRow;
use crate::families::{EngineHandler, receipt_plan};
use receipt_plan::Next;

const KIND: &str = "tasks.check";
pub(crate) const PLAN: &str = "tasks.check.r1";
/// The handoff plan, driven by [`next`].
pub(crate) const HANDOFF_PLAN: &str = "tasks.check.r2";
const UNKNOWN: &str = "tasks.repository_execution_unknown";
/// How long the engine keeps observing one command beyond its own limit.
const OBSERVE_SLACK_MS: u64 = 120_000;
/// How long a `guest.dir.stage` may take: Swamp gave the staging of a base run 600 s.
const STAGE_BUDGET_MS: u64 = 600_000;

pub(super) const ENGINE_HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| {
        Box::pin(async move {
            if dynamic(id).await? {
                receipt_plan::advance_plan(id, deadline, Some(next)).await
            } else {
                receipt_plan::advance(id, deadline).await
            }
        })
    },
    on_receipt: |node, line| {
        Box::pin(async move {
            let id = line["operation"]
                .as_str()
                .and_then(|operation| operation.split(':').next())
                .and_then(|id| id.parse::<i64>().ok());
            match id {
                Some(id) if dynamic(id).await? => {
                    receipt_plan::on_receipt_plan(node, line, Some(next)).await
                }
                _ => receipt_plan::on_receipt(node, line).await,
            }
        })
    },
};

crate::families::engine_handler!(ENGINE_HANDLER);

crate::families::local_plan!(PLAN);

crate::families::local_plan!(HANDOFF_PLAN);

/// Whether the check's bound plan is the dynamic handoff plan.
async fn dynamic(id: i64) -> laravel::Result<bool> {
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    let row = crate::engine::operation(&mut tx, id).await?;
    Ok(row.is_some_and(|row| {
        crate::engine::state_of(&row)["engine"]["receipt_plan"]["dynamic"] == true
    }))
}

#[derive(Debug, Deserialize)]
struct Plan {
    at: Value,
    git_at: Value,
    uid: u32,
    gid: u32,
    root: String,
    scratch: String,
    receipt: String,
    service: Value,
    units: BTreeMap<String, Unit>,
    environment: Value,
    seconds: u64,
    command: Option<String>,
    deliverables: Vec<Deliverable>,
    identity: Value,
    message: String,
    merge_message: String,
    default_ref: String,
    start: String,
    recorded_prefix: String,
    pin_ref: String,
    handoff_gate: bool,
    merge: bool,
    /// The longest a `fails_on_base` run on the start tree takes.
    #[serde(default = "base_seconds")]
    base_seconds: u64,
}

const fn base_seconds() -> u64 {
    600
}

/// A command that fits one argument: at most 1,024 bytes and one line. Longer commands run from a script file.
fn short(source: &str) -> bool {
    source.len() <= 1024 && !source.contains(['\n', '\r', '\0'])
}

#[derive(Debug, Deserialize)]
struct Unit {
    token: String,
    unit: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Deliverable {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    change: Option<String>,
    /// The command must fail on the start tree too.
    #[serde(default)]
    fails_on_base: bool,
    /// The paths copied over the start tree before that run.
    #[serde(default)]
    paths: Vec<String>,
}

pub(super) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    Ok(
        match serde_json::from_value::<Plan>(input["plan"].clone()) {
            Ok(plan) if input["rollback_stopping"] == true => stopping(&plan, steps),
            Ok(plan) => planned(&plan, steps).unwrap_or_else(|code| Next::FailObserved {
                code,
                result: json!({"error_code": code}),
            }),
            Err(_) => Next::Fail(UNKNOWN),
        },
    )
}

fn row<'a>(steps: &'a [StepRow], name: &str) -> Option<&'a StepRow> {
    steps.iter().rev().find(|step| step.name == name)
}

fn done(steps: &[StepRow], name: &str) -> bool {
    row(steps, name).is_some_and(|step| step.status == "done")
}

fn answer(steps: &[StepRow], name: &str) -> Result<Value, &'static str> {
    let step = row(steps, name)
        .filter(|step| step.status == "done")
        .ok_or(UNKNOWN)?;
    serde_json::from_str(step.output.as_deref().unwrap_or("null")).map_err(|_| UNKNOWN)
}

/// A deliverable's `directory` as the executor takes it: the API stores it as entered, so `./web` and `web/` become `web`,
/// and an empty or `.` folder becomes `.`. An absolute path stays as it is, so the head run refuses it.
fn canonical(directory: Option<&str>) -> String {
    let directory = directory.unwrap_or(".");
    if directory.starts_with('/') {
        return directory.to_owned();
    }
    let parts: Vec<&str> = directory
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

fn step(name: &str, spec: Value) -> Next {
    Next::Step {
        name: name.to_owned(),
        spec,
    }
}

impl Plan {
    fn clear(&self, path: &str, directory: bool) -> Value {
        let mut input = json!({"at": self.at, "uid": self.uid, "gid": self.gid, "path": path});
        if directory {
            input["then"] = json!("directory");
        }
        json!({"action": "guest.path.clear", "input": input, "receipt_expect": {}})
    }

    fn snapshot(&self, diff_from: Option<&str>) -> Value {
        let mut input = json!({"worktree": self.root, "at": self.git_at});
        if let Some(from) = diff_from {
            input["diff_from"] = json!(from);
        }
        json!({"action": "git.worktree.snapshot", "input": input, "observe": true})
    }

    fn service(&self, unit: &str) -> Result<Value, &'static str> {
        let unit = self.units.get(unit).ok_or(UNKNOWN)?;
        let mut service = self.service.clone();
        service["token"] = json!(unit.token);
        service["unit"] = json!(unit.unit);
        Ok(service)
    }

    fn read(&self, action: &str, path: &str) -> Value {
        json!({"action": action, "input": {"at": self.at, "uid": self.uid, "gid": self.gid, "path": path}, "observe": true})
    }

    fn output(&self, unit: &str) -> String {
        format!("{}/{unit}.out", self.scratch)
    }
}

/// One command in its own unit: launched once, observed until it ends, stopped, and its output read. `None` once it is done.
fn command(
    plan: &Plan,
    steps: &[StepRow],
    unit: &str,
    source: &str,
    directory: &str,
    seconds: u64,
) -> Result<Option<Next>, &'static str> {
    let script = format!("script-{unit}");
    let launch = format!("launch-{unit}");
    let observe = format!("observe-{unit}");
    let stop = format!("stop-{unit}");
    let output = format!("output-{unit}");
    let service = plan.service(unit)?;
    // A long or multi-line command runs from a file the account writes in the scratch.
    let file = (!short(source)).then(|| format!("{unit}.sh"));
    if let Some(name) = &file
        && !done(steps, &script)
    {
        return Ok(Some(step(
            &script,
            json!({"action": "guest.file.write", "receipt_expect": {}, "input": {
                "at": plan.at, "uid": plan.uid, "gid": plan.gid, "folder": plan.scratch, "name": name,
                "content": {"blob": {"content": source}},
            }}),
        )));
    }
    if !done(steps, &launch) {
        // The agent's own shell opens the output file, never systemd as root; stdin is empty. The output path and the
        // command, or its file, are positional arguments: nothing is interpolated into the constant script.
        let argv = match &file {
            None => json!([
                "/bin/bash",
                "-c",
                "exec >\"$0\" 2>&1 </dev/null; exec /bin/bash -lc \"$1\"",
                plan.output(unit),
                source
            ]),
            Some(name) => json!([
                "/bin/bash",
                "-c",
                "exec >\"$0\" 2>&1 </dev/null; exec /bin/bash -l \"$1\"",
                plan.output(unit),
                format!("{}/{name}", plan.scratch)
            ]),
        };
        return Ok(Some(step(
            &launch,
            json!({"action": "systemd.guest_service.start", "receipt_expect": {}, "input": {
                "service": service, "uid": plan.uid, "gid": plan.gid, "directory": directory,
                "argv": argv, "seconds": seconds, "environment": plan.environment,
            }}),
        )));
    }
    let invocation = answer(steps, &launch)?["invocation"]
        .as_str()
        .ok_or(UNKNOWN)?
        .to_owned();
    if !done(steps, &observe) {
        return Ok(Some(step(
            &observe,
            json!({
                "action": "systemd.guest_service.observe", "input": {"service": service, "invocation": invocation, "wait_seconds": 0},
                "observe": true, "poll_while": {"expect": {}, "expect_one_of": {"state": ["running"]}},
                "budget_ms": seconds * 1000 + OBSERVE_SLACK_MS,
            }),
        )));
    }
    if !done(steps, &stop) {
        return Ok(Some(step(
            &stop,
            json!({"action": "systemd.guest_service.stop", "receipt_expect": {},
            "input": {"service": service, "invocation": invocation}}),
        )));
    }
    if !done(steps, &output) {
        return Ok(Some(step(
            &output,
            plan.read("guest.output.read", &plan.output(unit)),
        )));
    }
    Ok(None)
}

/// The exit code of a finished command; `None` when it ended without one (a timeout, a signal, an out-of-memory kill).
fn exit(steps: &[StepRow], unit: &str) -> Result<Option<i64>, &'static str> {
    let observed = answer(steps, &format!("observe-{unit}"))?;
    let launched = answer(steps, &format!("launch-{unit}"))?;
    if observed["invocation"] != launched["invocation"]
        || !matches!(observed["state"].as_str(), Some("finished" | "failed"))
    {
        return Err(UNKNOWN);
    }
    if answer(steps, &format!("output-{unit}"))?["state"] != "present" {
        return Err(UNKNOWN);
    }
    Ok(observed["exit_code"].as_i64())
}

fn snapshot_of(steps: &[StepRow], name: &str, root: &str) -> Result<Value, &'static str> {
    let snapshot = answer(steps, name)?;
    let oid = |value: &Value| {
        value.as_str().is_some_and(|text| {
            matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
        })
    };
    if !oid(&snapshot["head"])
        || !oid(&snapshot["tree"])
        || snapshot["git_dir"] != format!("{root}/.git")
    {
        return Err(UNKNOWN);
    }
    Ok(snapshot)
}

fn planned(plan: &Plan, steps: &[StepRow]) -> Result<Next, &'static str> {
    if !done(steps, "scratch-reset") {
        return Ok(step("scratch-reset", plan.clear(&plan.scratch, true)));
    }
    // The base: the default head the child sync brought in, merged when clean; without it the tree as it is.
    let (handed, start) = if plan.merge {
        if !done(steps, "merge") {
            let mut input = json!({"worktree": plan.root, "at": plan.git_at, "default_ref": plan.default_ref, "identity": plan.identity,
                "message": plan.message, "merge_message": plan.merge_message});
            if !plan.start.is_empty() {
                input["start"] = json!(plan.start);
            }
            return Ok(step(
                "merge",
                json!({"action": "git.merge", "input": input, "receipt_expect": {}}),
            ));
        }
        let merged = answer(steps, "merge")?;
        if merged["state"] == "conflict" {
            return finish(
                plan,
                steps,
                json!({"error_code": "tasks.check_conflict", "conflicting_paths": merged["conflicting_paths"],
                "conflicting_more": merged["conflicting_more"], "default_commit": merged["default_commit"],
                "handed_off_head": merged["handed_head"], "handed_off_tree": merged["handed_tree"]}),
                true,
            );
        }
        let start = merged["start_tree"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| (!plan.start.is_empty()).then(|| plan.start.clone()));
        // The work as the implementer handed it off, before the merge: only the result's `handed_off_*` name it.
        (
            json!({"head": merged["handed_head"], "tree": merged["handed_tree"], "default_commit": merged["default_commit"]}),
            start,
        )
    } else {
        (
            Value::Null,
            (!plan.start.is_empty()).then(|| plan.start.clone()),
        )
    };
    // The work as the check starts, after any merge: what the delivery gate compares with, as Swamp's check phase records it.
    if !done(steps, "handed") {
        return Ok(step("handed", plan.snapshot(None)));
    }
    let started = snapshot_of(steps, "handed", &plan.root)?;
    let handed = if handed.is_null() {
        json!({"head": started["head"], "tree": started["tree"], "default_commit": null})
    } else {
        handed
    };
    if !done(steps, "receipt-before") {
        return Ok(step("receipt-before", plan.clear(&plan.receipt, false)));
    }
    if let Some(source) = &plan.command
        && let Some(next) = command(plan, steps, "project", source, &plan.root, plan.seconds)?
    {
        return Ok(next);
    }
    let project = match &plan.command {
        Some(_) => match exit(steps, "project")? {
            Some(code) => code,
            None => {
                return finish(
                    plan,
                    steps,
                    json!({"error_code": "tasks.workspace_phase_failed"}),
                    true,
                );
            }
        },
        None => 0,
    };
    if !done(steps, "receipt") {
        return Ok(step(
            "receipt",
            plan.read("guest.receipt.read", &plan.receipt),
        ));
    }
    if !done(steps, "receipt-after") {
        return Ok(step("receipt-after", plan.clear(&plan.receipt, false)));
    }
    if !done(steps, "before") {
        return Ok(step("before", plan.snapshot(start.as_deref())));
    }
    let before = snapshot_of(steps, "before", &plan.root)?;
    // Command deliverables run only after a passing Project command, each in its own unit and folder.
    let mut commands = serde_json::Map::new();
    if project == 0 {
        for (index, item) in plan
            .deliverables
            .iter()
            .enumerate()
            .filter(|(_, item)| item.kind == "command")
        {
            let unit = format!("d{index}");
            let directory = match canonical(item.directory.as_deref()).as_str() {
                "." => plan.root.clone(),
                relative
                    if !relative.starts_with('/')
                        && !relative.split('/').any(|part| part == "..") =>
                {
                    format!("{}/{relative}", plan.root)
                }
                _ => {
                    return finish(
                        plan,
                        steps,
                        json!({"error_code": "tasks.deliverable_invalid"}),
                        true,
                    );
                }
            };
            let source = item.command.as_deref().ok_or(UNKNOWN)?;
            // `fails_on_base`: first the same command on the start tree, staged with the copy's installed dependencies and the
            // deliverable's paths; then the head run.
            let mut base = None;
            if item.fails_on_base {
                match base_run(plan, steps, index, item, source, start.as_deref())? {
                    BaseRun::Next(next) => return Ok(next),
                    BaseRun::Finish(code) => {
                        return finish(plan, steps, json!({"error_code": code}), true);
                    }
                    BaseRun::Ended(code) => base = Some(code),
                }
            }
            if let Some(next) = command(plan, steps, &unit, source, &directory, plan.seconds)? {
                return Ok(next);
            }
            match exit(steps, &unit)? {
                Some(code) => {
                    let mut run = json!({"exit_code": code, "unit": unit});
                    if item.fails_on_base {
                        run["base_started"] = json!(true);
                        run["base_exit_code"] = json!(base);
                        run["base_unit"] = json!(format!("b{index}"));
                    }
                    commands.insert(item.id.clone(), run)
                }
                None => {
                    return finish(
                        plan,
                        steps,
                        json!({"error_code": "tasks.workspace_phase_failed"}),
                        true,
                    );
                }
            };
        }
        if !commands.is_empty() && !done(steps, "receipt-final") {
            return Ok(step("receipt-final", plan.clear(&plan.receipt, false)));
        }
    }
    if !done(steps, "after") {
        return Ok(step("after", plan.snapshot(before["tree"].as_str())));
    }
    let after = snapshot_of(steps, "after", &plan.root)?;
    let moved = plan.handoff_gate
        && (started["head"] != before["head"] || started["tree"] != before["tree"]);
    let changed = before["head"] != after["head"] || before["tree"] != after["tree"] || moved;
    let local = if changed {
        "changed"
    } else if project == 0 {
        "passed"
    } else {
        "failed"
    };
    let diff = before["changed"].clone();
    let deliverables = deliverables(plan, project, &commands, &diff);
    let failed: Vec<&str> = if local == "passed" {
        deliverables
            .iter()
            .filter(|item| matches!(item["outcome"].as_str(), Some("failed" | "not_run")))
            .filter_map(|item| item["id"].as_str())
            .collect()
    } else {
        Vec::new()
    };
    let outcome = if failed.is_empty() { local } else { "failed" };
    let mut decision = json!({
        "outcome": outcome, "exit_code": project, "deliverables": deliverables, "failed_deliverables": failed,
        "head_before": before["head"], "tree_before": before["tree"], "head": after["head"], "tree": after["tree"],
        "changed_paths": after["changed"].as_array().map(|rows| rows.iter().filter_map(|row| row["path"].as_str()).collect::<Vec<_>>()).unwrap_or_default(),
        "evidence": if plan.deliverables.is_empty() { Value::Null } else { json!({"start": start, "diff": diff, "commands": commands}) },
        "handed_off_head": handed["head"], "handed_off_tree": handed["tree"], "default_commit": handed["default_commit"],
    });
    // Only a passed check is committed and pinned, as Swamp does.
    if outcome != "passed" {
        return finish(plan, steps, decision, false);
    }
    if !done(steps, "commit") {
        let mut input = json!({"worktree": plan.root, "at": plan.git_at, "identity": plan.identity, "message": plan.message,
            "recorded_prefix": plan.recorded_prefix});
        if let Some(default) = handed["default_commit"].as_str() {
            input["default_commit"] = json!(default);
        }
        return Ok(step(
            "commit",
            json!({"action": "git.commit", "input": input, "receipt_expect": {}}),
        ));
    }
    let committed = answer(steps, "commit")?;
    let recorded = committed["committed"] == false;
    // The commit must be the checked tree on the checked head; otherwise the work moved, and the check is `changed`.
    if committed["tree"] != after["tree"]
        || (!recorded && committed["parent"] != after["head"])
        || (recorded && committed["commit"] != after["head"])
    {
        decision["outcome"] = json!("changed");
        return finish(plan, steps, decision, false);
    }
    decision["commit"] = committed["commit"].clone();
    decision["merge"] = committed["merge_facts"].clone();
    if !done(steps, "pin") {
        return Ok(step(
            "pin",
            json!({"action": "git.ref.ensure", "receipt_expect": {}, "input": {
                "repository": plan.root, "at": plan.git_at, "ref": plan.pin_ref, "state": "present", "commit": committed["commit"], "expect": null,
            }}),
        ));
    }
    finish(plan, steps, decision, false)
}

enum BaseRun {
    Next(Next),
    Finish(&'static str),
    Ended(i64),
}

/// The `fails_on_base` run of deliverable `index`: the start tree exported once, a folder staged for this deliverable, the
/// command run there in its own unit, and the folder removed. A missing start, an overlay that fails or a missing folder is
/// `tasks.deliverable_invalid`; a dependency outside the copy, too many links, or a run without an exit code is
/// `tasks.workspace_phase_failed`. Swamp failed a timeout the same way, but counted a signal as a reproduced failure.
fn base_run(
    plan: &Plan,
    steps: &[StepRow],
    index: usize,
    item: &Deliverable,
    source: &str,
    start: Option<&str>,
) -> Result<BaseRun, &'static str> {
    let Some(start) = start.filter(|start| !start.is_empty()) else {
        return Ok(BaseRun::Finish("tasks.deliverable_invalid"));
    };
    let base = format!("{}/base", plan.scratch);
    if !done(steps, "export") {
        return Ok(BaseRun::Next(step(
            "export",
            json!({"action": "git.tree.export", "receipt_expect": {}, "input": {
                "worktree": plan.root, "at": plan.git_at, "tree": start, "archive": format!("{}/base.tar", plan.scratch), "target": base,
            }}),
        )));
    }
    let unit = format!("b{index}");
    let target = format!("{}/base-{index}", plan.scratch);
    let stage = format!("stage-{unit}");
    let directory = canonical(item.directory.as_deref());
    if !done(steps, &stage) {
        // A large `node_modules` copies in full across filesystems, so the stage may take as long as Swamp allowed.
        return Ok(BaseRun::Next(step(
            &stage,
            json!({"action": "guest.dir.stage", "receipt_expect": {}, "budget_ms": STAGE_BUDGET_MS, "input": {
                "at": plan.at, "uid": plan.uid, "gid": plan.gid, "root": plan.root, "base": base, "target": target,
                "directory": directory, "paths": item.paths,
            }}),
        )));
    }
    let staged = answer(steps, &stage)?;
    if staged["refused"].is_string() {
        return Ok(BaseRun::Finish("tasks.workspace_phase_failed"));
    }
    if staged["overlay"] != "ok" || staged["directory"] != true {
        return Ok(BaseRun::Finish("tasks.deliverable_invalid"));
    }
    let folder = if directory == "." {
        target.clone()
    } else {
        format!("{target}/{directory}")
    };
    if let Some(next) = command(plan, steps, &unit, source, &folder, plan.base_seconds)? {
        return Ok(BaseRun::Next(next));
    }
    let Some(code) = exit(steps, &unit)? else {
        return Ok(BaseRun::Finish("tasks.workspace_phase_failed"));
    };
    let clear = format!("clear-{unit}");
    if !done(steps, &clear) {
        return Ok(BaseRun::Next(step(&clear, plan.clear(&target, false))));
    }
    Ok(BaseRun::Ended(code))
}

/// The scratch goes, then the decision is the run's result: an `error_code` fails the run, anything else succeeds.
fn finish(
    plan: &Plan,
    steps: &[StepRow],
    decision: Value,
    failed: bool,
) -> Result<Next, &'static str> {
    if !done(steps, "scratch-clear") {
        return Ok(step("scratch-clear", plan.clear(&plan.scratch, false)));
    }
    Ok(match decision["error_code"].as_str() {
        Some("tasks.check_conflict") => Next::FailObserved {
            code: "tasks.check_conflict",
            result: decision,
        },
        Some("tasks.workspace_phase_failed") => Next::FailObserved {
            code: "tasks.workspace_phase_failed",
            result: decision,
        },
        Some("tasks.deliverable_invalid") => Next::FailObserved {
            code: "tasks.deliverable_invalid",
            result: decision,
        },
        Some(_) => Next::FailObserved {
            code: UNKNOWN,
            result: decision,
        },
        None if failed => Next::FailObserved {
            code: UNKNOWN,
            result: decision,
        },
        None => Next::Finish(decision),
    })
}

/// After a cancel or a failed step: every unit that may run is stopped, then the scratch goes.
fn stopping(plan: &Plan, steps: &[StepRow]) -> Next {
    for unit in plan.units.keys() {
        let launch = format!("launch-{unit}");
        let stop = format!("recover-stop-{unit}");
        if row(steps, &launch).is_some()
            && !done(steps, &format!("stop-{unit}"))
            && row(steps, &stop).is_none()
            && let Ok(service) = plan.service(unit)
            && let Some(invocation) = answer(steps, &launch)
                .ok()
                .and_then(|launched| launched["invocation"].as_str().map(str::to_owned))
        {
            let input = json!({"service": service, "invocation": invocation});
            return step(
                &stop,
                json!({"action": "systemd.guest_service.stop", "receipt_expect": {}, "input": input}),
            );
        }
    }
    if row(steps, "recover-scratch-clear").is_none() && !done(steps, "scratch-clear") {
        return step("recover-scratch-clear", plan.clear(&plan.scratch, false));
    }
    Next::Fail(UNKNOWN)
}

/// Each deliverable's outcome against the check (`check.ts` `deliverableResults`): a command deliverable without a run is
/// `not_run`, a file deliverable needs a matching change in the diff from the start, a review is not checked here.
fn deliverables(
    plan: &Plan,
    project: i64,
    commands: &serde_json::Map<String, Value>,
    diff: &Value,
) -> Vec<Value> {
    let not_run = if project != 0 {
        "the Project check failed first"
    } else {
        "no evidence was recorded"
    };
    plan.deliverables
        .iter()
        .map(|item| {
            let mut failures = Vec::new();
            let checked = item.kind != "review";
            if checked && item.kind == "command" {
                let Some(run) = commands.get(&item.id) else {
                    return json!({"id": item.id, "outcome": "not_run", "failures": [format!("{}: the command did not run: {not_run}.", item.id)]});
                };
                if run["exit_code"] != 0 {
                    failures.push(format!("{}: the required command did not pass.", item.id));
                }
                // Swamp's rule: the command must have started on the start tree and failed there with a real exit code.
                if item.fails_on_base
                    && (run["base_started"] != true
                        || run["base_exit_code"].as_i64().is_none_or(|code| [0, 126, 127].contains(&code)))
                {
                    failures.push(format!("{}: the command did not reproduce the failure on the start commit.", item.id));
                }
            } else if checked && item.kind == "file" {
                let pattern = leading(item.path.as_deref().unwrap_or_default());
                let wanted: &[&str] = match item.change.as_deref() {
                    Some("created") => &["A"],
                    Some("modified") => &["M"],
                    _ => &["A", "M"],
                };
                let matched = glob(pattern).is_some_and(|regex| {
                    diff.as_array().is_some_and(|rows| rows.iter().any(|row| {
                        row["path"].as_str().is_some_and(|path| regex.is_match(path.as_bytes()).unwrap_or(false))
                            && row["status"].as_str().is_some_and(|status| wanted.contains(&status))
                    }))
                });
                if !matched {
                    failures.push(format!("{}: the checked diff does not contain the required file change.", item.id));
                }
            }
            let outcome = if !checked { "not_checked" } else if failures.is_empty() { "passed" } else { "failed" };
            json!({"id": item.id, "outcome": outcome, "failures": failures})
        })
        .collect()
}

/// The path without its leading `./` and `/` runs, as `item.path.replace(/^(?:\.\/|\/)+/, "")` strips them.
fn leading(path: &str) -> &str {
    let mut rest = path;
    loop {
        let stripped = rest.strip_prefix("./").or_else(|| rest.strip_prefix('/'));
        match stripped {
            Some(next) => rest = next,
            None => return rest,
        }
    }
}

/// The regular expression of a deliverable's path glob, a port of Deno std's posix `globToRegExp` with `extended` and
/// `globstar` (`jsr:@std/path@1`), which Swamp's check used: `**` crosses folders, `*` stays in one, `?` is one character,
/// `[...]` and `[!...]` classes, `{a,b}` and the extended `+(...)`, `@(...)`, `?(...)`, `*(...)`, `!(...)` groups.
fn glob(pattern: &str) -> Option<pcre2::bytes::Regex> {
    const ESCAPE: &[char] = &[
        '!', '$', '(', ')', '*', '+', '.', '=', '?', '[', '\\', '^', '{', '|',
    ];
    const RANGE_ESCAPE: &[char] = &['-', '\\', ']'];
    const SEP: &str = "\\/+";
    const SEP_MAYBE: &str = "\\/*";
    const GLOBSTAR: &str = "(?:[^/]*(?:\\/|$)+)*";
    const WILDCARD: &str = "[^/]*";
    if pattern.is_empty() {
        return pcre2::bytes::RegexBuilder::new().build("(?!)").ok();
    }
    let mut glob: Vec<char> = pattern.chars().collect();
    while glob.len() > 1 && glob.last() == Some(&'/') {
        glob.pop();
    }
    let at = |index: usize| glob.get(index).copied();
    let escaped = |c: char, set: &[char]| {
        if set.contains(&c) {
            format!("\\{c}")
        } else {
            c.to_string()
        }
    };
    let mut out = String::new();
    let mut j = 0;
    while j < glob.len() {
        let mut segment = String::new();
        let mut groups: Vec<&str> = Vec::new();
        let (mut in_range, mut in_escape, mut ends_with_sep) = (false, false, false);
        let mut i = j;
        while i < glob.len() && !(glob[i] == '/' && groups.is_empty()) {
            let c = glob[i];
            if in_escape {
                in_escape = false;
                segment += &escaped(c, if in_range { RANGE_ESCAPE } else { ESCAPE });
            } else if c == '\\' {
                in_escape = true;
            } else if c == '[' && !in_range {
                in_range = true;
                segment.push('[');
                if at(i + 1) == Some('!') {
                    i += 1;
                    segment.push('^');
                } else if at(i + 1) == Some('^') {
                    i += 1;
                    segment += "\\^";
                }
            } else if c == '[' && at(i + 1) == Some(':') && class(&glob, i).is_some() {
                let (end, value) = class(&glob, i).unwrap_or_default();
                i = end;
                segment += value;
            } else if c == ']' && in_range {
                in_range = false;
                segment.push(']');
            } else if in_range {
                segment.push(c);
            } else if c == ')' && groups.last().is_some_and(|group| *group != "BRACE") {
                segment.push(')');
                match groups.pop() {
                    Some("!") => segment += WILDCARD,
                    Some("@") | None => {}
                    Some(kind) => segment += kind,
                }
            } else if c == '|' && groups.last().is_some_and(|group| *group != "BRACE") {
                segment.push('|');
            } else if matches!(c, '+' | '@' | '?' | '*' | '!') && at(i + 1) == Some('(') {
                i += 1;
                groups.push(match c {
                    '+' => "+",
                    '@' => "@",
                    '?' => "?",
                    '*' => "*",
                    _ => "!",
                });
                segment += if c == '!' { "(?!" } else { "(?:" };
            } else if c == '?' {
                segment.push('.');
            } else if c == '{' {
                groups.push("BRACE");
                segment += "(?:";
            } else if c == '}' && groups.last() == Some(&"BRACE") {
                groups.pop();
                segment.push(')');
            } else if c == ',' && groups.last() == Some(&"BRACE") {
                segment.push('|');
            } else if c == '*' {
                let previous = i.checked_sub(1).and_then(at);
                let mut stars = 1;
                while at(i + 1) == Some('*') {
                    i += 1;
                    stars += 1;
                }
                let next = at(i + 1);
                if stars == 2 && previous.is_none_or(|p| p == '/') && next.is_none_or(|n| n == '/')
                {
                    segment += GLOBSTAR;
                    ends_with_sep = true;
                } else {
                    segment += WILDCARD;
                }
            } else {
                segment += &escaped(c, ESCAPE);
            }
            i += 1;
        }
        if !groups.is_empty() || in_range || in_escape {
            segment = glob[j..i].iter().map(|c| escaped(*c, ESCAPE)).collect();
            ends_with_sep = false;
        }
        out += &segment;
        if !ends_with_sep {
            out += if i < glob.len() { SEP } else { SEP_MAYBE };
        }
        while at(i) == Some('/') {
            i += 1;
        }
        j = i;
    }
    pcre2::bytes::RegexBuilder::new()
        .utf(true)
        .build(&format!("^{out}$"))
        .ok()
}

/// A POSIX class such as `[:alpha:]` inside a range: where it ends and what it stands for.
fn class(glob: &[char], start: usize) -> Option<(usize, &'static str)> {
    let mut k = start + 1;
    let mut value = String::new();
    while let Some(c) = glob.get(k + 1).filter(|c| **c != ':') {
        value.push(*c);
        k += 1;
    }
    if glob.get(k + 1) != Some(&':') || glob.get(k + 2) != Some(&']') {
        return None;
    }
    let set = match value.as_str() {
        "alnum" => "\\dA-Za-z",
        "alpha" => "A-Za-z",
        "ascii" => "\\x00-\\x7F",
        "blank" => "\\t ",
        "cntrl" => "\\x00-\\x1F\\x7F",
        "digit" => "\\d",
        "graph" => "\\x21-\\x7E",
        "lower" => "a-z",
        "print" => "\\x20-\\x7E",
        "punct" => "!\"#$%&'()*+,\\-./:;<=>?@[\\\\\\]^_‘{|}~",
        "space" => "\\s\\v",
        "upper" => "A-Z",
        "word" => "\\w",
        "xdigit" => "\\dA-Fa-f",
        _ => "",
    };
    Some((k + 2, set))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const TREE: &str = "2222222222222222222222222222222222222222";
    const MOVED: &str = "3333333333333333333333333333333333333333";

    fn plan(deliverables: Value, merge: bool) -> Value {
        json!({"plan": {
            "at": {"instance": {"project": "p", "name": "n"}}, "git_at": {"instance": {"project": "p", "name": "n"}, "user": "agent"},
            "uid": 1000, "gid": 1000, "root": "/srv/workspace", "scratch": "/tmp/s", "receipt": "/srv/workspace/.git/orbit-handoff/delivery.json",
            "service": {"project": "p", "name": "n", "generation": "g"},
            "units": {"project": {"token": "a", "unit": "tc-p-a.service"}, "d0": {"token": "b", "unit": "tc-d0-b.service"}},
            "environment": {}, "seconds": 3600, "command": "composer test", "deliverables": deliverables,
            "identity": {"name": "N", "email": "n@example.test"}, "message": "m", "merge_message": "mm",
            "default_ref": "refs/remotes/origin/main", "start": "", "recorded_prefix": "refs/x/", "pin_ref": "refs/x/9",
            "handoff_gate": false, "merge": merge,
        }})
    }

    fn row(name: &str, output: Value) -> StepRow {
        StepRow {
            id: 0,
            name: name.into(),
            node_id: 1,
            action: String::new(),
            target: "1".into(),
            after: "[]".into(),
            status: "done".into(),
            sends: 1,
            budget_ms: 1000,
            resend_ms: 1000,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: None,
            output: Some(output.to_string()),
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    fn snapshot(tree: &str, changed: Value) -> Value {
        json!({"head": HEAD, "tree": tree, "git_dir": "/srv/workspace/.git", "changed": changed})
    }

    fn command(unit: &str, exit: Option<i64>) -> Vec<StepRow> {
        vec![
            row(
                &format!("launch-{unit}"),
                json!({"invocation": unit, "state": "running"}),
            ),
            row(
                &format!("observe-{unit}"),
                json!({"invocation": unit, "state": if exit == Some(0) { "finished" } else { "failed" }, "exit_code": exit}),
            ),
            row(&format!("stop-{unit}"), json!({"state": "removed"})),
            row(
                &format!("output-{unit}"),
                json!({"state": "present", "output": "x"}),
            ),
        ]
    }

    /// A check that ran up to its last snapshot, with the deliverable command's exit and the diff from the start.
    fn ran(deliverable_exit: Option<i64>, diff: Value) -> Vec<StepRow> {
        let mut steps = vec![
            row("scratch-reset", json!({"cleared": true})),
            row("handed", snapshot(TREE, json!(null))),
            row("receipt-before", json!({})),
        ];
        steps.extend(command("project", Some(0)));
        steps.extend([
            row("receipt", json!({"parts": null})),
            row("receipt-after", json!({})),
            row("before", snapshot(TREE, diff)),
        ]);
        steps.extend(command("d0", deliverable_exit));
        steps.extend([
            row("receipt-final", json!({})),
            row("after", snapshot(TREE, json!([]))),
        ]);
        steps
    }

    fn name(next: &Next) -> String {
        match next {
            Next::Step { name, .. } => name.clone(),
            Next::Finish(result) => format!("finish {}", result["outcome"]),
            Next::Fail(code) => format!("fail {code}"),
            Next::FailObserved { code, .. } => format!("failed {code}"),
        }
    }

    #[test]
    fn a_passed_check_is_committed_and_pinned_and_a_failed_one_never() {
        let deliverables = json!([{"id": "test", "type": "command", "command": "true"}, {"id": "doc", "type": "file", "path": "docs/*.md", "change": "created"}]);
        let input = plan(deliverables, false);
        let diff = json!([{"status": "A", "path": "docs/new.md"}]);
        assert_eq!(
            name(&next(&input, &ran(Some(0), diff.clone())).unwrap()),
            "commit"
        );
        // A failing command deliverable: the scratch goes, then the failed decision; no commit.
        let mut failed = ran(Some(1), diff.clone());
        assert_eq!(name(&next(&input, &failed).unwrap()), "scratch-clear");
        failed.push(row("scratch-clear", json!({})));
        let Next::Finish(decision) = next(&input, &failed).unwrap() else {
            panic!("a decision")
        };
        assert_eq!(
            (
                decision["outcome"].clone(),
                decision["failed_deliverables"].clone()
            ),
            (json!("failed"), json!(["test"]))
        );
        // A file deliverable without its change in the diff from the start fails too.
        let mut missing = ran(Some(0), json!([{"status": "M", "path": "docs/old.md"}]));
        missing.push(row("scratch-clear", json!({})));
        let Next::Finish(decision) = next(&input, &missing).unwrap() else {
            panic!("a decision")
        };
        assert_eq!(decision["deliverables"][1]["outcome"], "failed");
        // The commit is the checked tree on the checked head: then the pin, then the passed decision with the commit.
        let mut passed = ran(Some(0), diff);
        passed.push(row("commit", json!({"committed": true, "commit": MOVED, "tree": TREE, "parent": HEAD, "merge_facts": null})));
        assert_eq!(name(&next(&input, &passed).unwrap()), "pin");
        passed.extend([
            row("pin", json!({"commit": MOVED, "changes": 1})),
            row("scratch-clear", json!({})),
        ]);
        let Next::Finish(decision) = next(&input, &passed).unwrap() else {
            panic!("a decision")
        };
        assert_eq!(
            (decision["outcome"].clone(), decision["commit"].clone()),
            (json!("passed"), json!(MOVED))
        );
    }

    #[test]
    fn a_tree_that_moved_is_changed_and_a_commit_off_the_checked_tree_too() {
        let input = plan(json!([]), false);
        let mut steps = ran(Some(0), json!([]));
        steps.retain(|step| !step.name.ends_with("d0") && step.name != "receipt-final");
        let last = steps.len() - 1;
        steps[last] = row("after", snapshot(MOVED, json!([])));
        steps.push(row("scratch-clear", json!({})));
        let Next::Finish(decision) = next(&input, &steps).unwrap() else {
            panic!("a decision")
        };
        assert_eq!(decision["outcome"], "changed");
    }

    #[test]
    fn a_conflict_or_a_command_without_an_exit_code_fails_after_the_scratch_goes() {
        let input = plan(json!([]), true);
        let mut steps = vec![
            row("scratch-reset", json!({})),
            row(
                "merge",
                json!({"state": "conflict", "conflicting_paths": ["a"], "conflicting_more": 0,
            "handed_head": HEAD, "handed_tree": TREE, "default_commit": MOVED}),
            ),
        ];
        assert_eq!(name(&next(&input, &steps).unwrap()), "scratch-clear");
        steps.push(row("scratch-clear", json!({})));
        assert_eq!(
            name(&next(&input, &steps).unwrap()),
            "failed tasks.check_conflict"
        );
        let input = plan(json!([]), false);
        let mut steps = vec![
            row("scratch-reset", json!({})),
            row("handed", snapshot(TREE, json!(null))),
            row("receipt-before", json!({})),
        ];
        steps.extend(command("project", None));
        steps.push(row("scratch-clear", json!({})));
        assert_eq!(
            name(&next(&input, &steps).unwrap()),
            "failed tasks.workspace_phase_failed"
        );
    }

    #[test]
    fn a_stopping_run_stops_a_launched_unit_then_clears_the_scratch() {
        let mut input = plan(json!([]), false);
        input["rollback_stopping"] = json!(true);
        let mut steps = vec![
            row("scratch-reset", json!({})),
            row(
                "launch-project",
                json!({"invocation": "i", "state": "running"}),
            ),
        ];
        assert_eq!(name(&next(&input, &steps).unwrap()), "recover-stop-project");
        steps.push(row("recover-stop-project", json!({"state": "removed"})));
        assert_eq!(
            name(&next(&input, &steps).unwrap()),
            "recover-scratch-clear"
        );
        steps.push(row("recover-scratch-clear", json!({})));
        assert_eq!(
            name(&next(&input, &steps).unwrap()),
            "fail tasks.repository_execution_unknown"
        );
    }

    /// A gated handoff behind main: the merge succeeds, and the gate compares the work after the merge with the snapshot before
    /// the deliverables (the review of #4706).
    fn gated_after_merge(handed: Value) -> (Value, Vec<StepRow>) {
        let mut input = plan(json!([]), true);
        input["plan"]["handoff_gate"] = json!(true);
        let merged =
            json!({"head": MOVED, "tree": MOVED, "git_dir": "/srv/workspace/.git", "changed": []});
        let mut steps = vec![
            row("scratch-reset", json!({})),
            row(
                "merge",
                json!({"state": "merged", "handed_head": HEAD, "handed_tree": TREE, "default_commit": MOVED, "commit": MOVED, "start_tree": null}),
            ),
            row("handed", handed),
            row("receipt-before", json!({})),
        ];
        steps.extend(command("project", Some(0)));
        steps.extend([
            row("receipt", json!({"parts": null})),
            row("receipt-after", json!({})),
            row("before", merged.clone()),
            row("after", merged),
        ]);
        (input, steps)
    }

    #[test]
    fn a_gated_handoff_whose_clean_merge_passes_is_committed() {
        let (input, mut steps) = gated_after_merge(
            json!({"head": MOVED, "tree": MOVED, "git_dir": "/srv/workspace/.git"}),
        );
        assert_eq!(
            name(&next(&input, &steps).unwrap()),
            "commit",
            "a clean merge under the gate commits"
        );
        steps.extend([
            row("commit", json!({"committed": true, "commit": HEAD, "tree": MOVED, "parent": MOVED, "merge_facts": null})),
            row("pin", json!({"commit": HEAD, "changes": 1})),
            row("scratch-clear", json!({})),
        ]);
        let Next::Finish(decision) = next(&input, &steps).unwrap() else {
            panic!("a decision")
        };
        // The result names the work as it was handed off, before the merge.
        assert_eq!(
            (
                decision["outcome"].clone(),
                decision["handed_off_head"].clone()
            ),
            (json!("passed"), json!(HEAD))
        );
    }

    #[test]
    fn a_gated_handoff_whose_work_moved_after_the_merge_is_changed() {
        let (input, mut steps) = gated_after_merge(
            json!({"head": MOVED, "tree": TREE, "git_dir": "/srv/workspace/.git"}),
        );
        steps.push(row("scratch-clear", json!({})));
        let Next::Finish(decision) = next(&input, &steps).unwrap() else {
            panic!("a decision")
        };
        assert_eq!(decision["outcome"], "changed");
    }

    /// A plan with one `fails_on_base` command deliverable and a start commit, run up to its `before` snapshot.
    fn base_plan() -> (Value, Vec<StepRow>) {
        let mut input = plan(
            json!([{"id": "bug", "type": "command", "command": "vendor/bin/pest", "fails_on_base": true, "paths": ["tests/BugTest.php"]}]),
            false,
        );
        input["plan"]["start"] = json!(HEAD);
        input["plan"]["units"]["b0"] = json!({"token": "c", "unit": "tc-b0-c.service"});
        let mut steps = vec![
            row("scratch-reset", json!({})),
            row("handed", snapshot(TREE, json!(null))),
            row("receipt-before", json!({})),
        ];
        steps.extend(command("project", Some(0)));
        steps.extend([
            row("receipt", json!({"parts": null})),
            row("receipt-after", json!({})),
            row("before", snapshot(TREE, json!([]))),
        ]);
        (input, steps)
    }

    fn staged(answer: Value) -> Vec<StepRow> {
        vec![
            row("export", json!({"target": "/tmp/s/base"})),
            row("stage-b0", answer),
        ]
    }

    #[test]
    fn a_fails_on_base_deliverable_runs_on_the_start_first_and_passes_only_when_it_failed_there() {
        let (input, mut steps) = base_plan();
        assert_eq!(name(&next(&input, &steps).unwrap()), "export");
        steps.push(row("export", json!({"target": "/tmp/s/base"})));
        let Next::Step { name: stage, spec } = next(&input, &steps).unwrap() else {
            panic!("a step")
        };
        assert_eq!(
            (stage.as_str(), spec["input"]["paths"].clone()),
            ("stage-b0", json!(["tests/BugTest.php"]))
        );
        steps.push(row(
            "stage-b0",
            json!({"overlay": "ok", "directory": true, "links": 0}),
        ));
        assert_eq!(name(&next(&input, &steps).unwrap()), "launch-b0");
        // The base run fails, as the bug did; its folder goes, then the head run passes.
        steps.extend(command("b0", Some(1)));
        assert_eq!(name(&next(&input, &steps).unwrap()), "clear-b0");
        steps.push(row("clear-b0", json!({"cleared": true})));
        assert_eq!(name(&next(&input, &steps).unwrap()), "launch-d0");
        steps.extend(command("d0", Some(0)));
        steps.extend([
            row("receipt-final", json!({})),
            row("after", snapshot(TREE, json!([]))),
        ]);
        assert_eq!(name(&next(&input, &steps).unwrap()), "commit");
        // The same deliverable passing on the start too fails, with Swamp's reason.
        let (input, mut steps) = base_plan();
        steps.extend(staged(json!({"overlay": "ok", "directory": true})));
        steps.extend(command("b0", Some(0)));
        steps.extend([row("clear-b0", json!({}))]);
        steps.extend(command("d0", Some(0)));
        steps.extend([
            row("receipt-final", json!({})),
            row("after", snapshot(TREE, json!([]))),
            row("scratch-clear", json!({})),
        ]);
        let Next::Finish(decision) = next(&input, &steps).unwrap() else {
            panic!("a decision")
        };
        assert_eq!(decision["outcome"], "failed");
        assert_eq!(
            decision["deliverables"][0]["failures"][0],
            "bug: the command did not reproduce the failure on the start commit."
        );
    }

    /// The `directory` input of the step `next` names.
    fn folder(next: &Next) -> Value {
        let Next::Step { spec, .. } = next else {
            panic!("a step")
        };
        spec["input"]["directory"].clone()
    }

    #[test]
    fn a_folder_as_entered_runs_as_its_canonical_form_on_the_start_and_the_head() {
        for entered in ["./web", "web/", "./web//."] {
            let (mut input, mut steps) = base_plan();
            input["plan"]["deliverables"][0]["directory"] = json!(entered);
            steps.push(row("export", json!({"target": "/tmp/s/base"})));
            let stage = next(&input, &steps).unwrap();
            let Next::Step { spec, .. } = &stage else {
                panic!("a step")
            };
            assert_eq!(
                (folder(&stage), spec["budget_ms"].clone()),
                (json!("web"), json!(STAGE_BUDGET_MS)),
                "{entered}"
            );
            steps.push(row(
                "stage-b0",
                json!({"overlay": "ok", "directory": true, "links": 0}),
            ));
            assert_eq!(
                folder(&next(&input, &steps).unwrap()),
                json!("/tmp/s/base-0/web"),
                "{entered}"
            );
            steps.extend(command("b0", Some(1)));
            steps.push(row("clear-b0", json!({"cleared": true})));
            assert_eq!(
                folder(&next(&input, &steps).unwrap()),
                json!("/srv/workspace/web"),
                "{entered}"
            );
        }
        for (entered, canonical_form) in [
            (None, "."),
            (Some(""), "."),
            (Some("./"), "."),
            (Some("a/./b/"), "a/b"),
            (Some("/abs"), "/abs"),
        ] {
            assert_eq!(canonical(entered), canonical_form);
        }
    }

    #[test]
    fn a_base_run_refuses_a_bad_overlay_a_missing_start_and_a_run_without_an_exit_code() {
        for (answer, code) in [
            (
                json!({"overlay": "failed", "directory": true}),
                "failed tasks.deliverable_invalid",
            ),
            (
                json!({"overlay": "ok", "directory": false}),
                "failed tasks.deliverable_invalid",
            ),
            (
                json!({"refused": "guest.stage_outside"}),
                "failed tasks.workspace_phase_failed",
            ),
        ] {
            let (input, mut steps) = base_plan();
            steps.extend(staged(answer));
            steps.push(row("scratch-clear", json!({})));
            assert_eq!(name(&next(&input, &steps).unwrap()), code);
        }
        let (input, mut steps) = base_plan();
        steps.extend(staged(json!({"overlay": "ok", "directory": true})));
        steps.extend(command("b0", None));
        steps.push(row("scratch-clear", json!({})));
        assert_eq!(
            name(&next(&input, &steps).unwrap()),
            "failed tasks.workspace_phase_failed"
        );
        let (mut input, mut steps) = base_plan();
        input["plan"]["start"] = json!("");
        steps.push(row("scratch-clear", json!({})));
        assert_eq!(
            name(&next(&input, &steps).unwrap()),
            "failed tasks.deliverable_invalid"
        );
    }

    #[test]
    fn a_long_command_runs_from_a_script_file_and_a_stopping_base_run_is_stopped() {
        let mut input = plan(json!([]), false);
        let long = format!("echo start\n{}", "x".repeat(3000));
        input["plan"]["command"] = json!(long);
        let steps = vec![
            row("scratch-reset", json!({})),
            row("handed", snapshot(TREE, json!(null))),
            row("receipt-before", json!({})),
        ];
        let Next::Step { name: script, spec } = next(&input, &steps).unwrap() else {
            panic!("a step")
        };
        assert_eq!(
            (
                script.as_str(),
                spec["input"]["content"]["blob"]["content"].clone()
            ),
            ("script-project", json!(long))
        );
        let mut steps = steps;
        steps.push(row("script-project", json!({"bytes": long.len()})));
        let Next::Step { spec, .. } = next(&input, &steps).unwrap() else {
            panic!("a step")
        };
        assert_eq!(spec["input"]["argv"][4], "/tmp/s/project.sh");
        let (mut input, mut steps) = base_plan();
        input["rollback_stopping"] = json!(true);
        steps.extend(staged(json!({"overlay": "ok", "directory": true})));
        steps.push(row(
            "launch-b0",
            json!({"invocation": "b", "state": "running"}),
        ));
        assert_eq!(name(&next(&input, &steps).unwrap()), "recover-stop-b0");
    }

    #[test]
    fn globs_match_as_the_check_reads_them() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("task_check_globs.json")).unwrap();
        for case in cases {
            let regex = glob(case["glob"].as_str().unwrap()).unwrap();
            assert_eq!(
                regex
                    .is_match(case["path"].as_str().unwrap().as_bytes())
                    .unwrap(),
                case["matches"] == true,
                "{case}"
            );
        }
    }
}
