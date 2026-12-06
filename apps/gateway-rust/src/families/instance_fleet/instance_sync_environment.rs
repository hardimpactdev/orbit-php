//! `instance.sync_environment` on the engine. A host checkout or production home runs the receipt graph PHP admission
//! bound (`instance.sync_environment.r1`). The serving production release container runs the dynamic planner here
//! ([`next`]), one step at a time: it checks the release, every target file and every key before the first write, then
//! writes, refreshes the runtime and checks the release again. Nothing is rolled back: a later failure leaves what was
//! written, the settlement names it, and a rerun converges.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::env_import::{
    RELEASE_ROOT, Release, Selection, ancestors, file_json, path_ok, release_identity, selection,
    serves,
};
use crate::activity_http::gateway_db;
use crate::engine::{self, StepRow};
use crate::families::EngineHandler;
use crate::families::receipt_plan::{self, Next, Planner};

pub(crate) const PLAN: &str = "instance.sync_environment.r1";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == "instance.sync_environment",
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(on_receipt(node, line)),
};

crate::families::engine_handler!(HANDLER);

crate::families::local_plan!(PLAN);

/// The planner of an Operation whose plan PHP bound as dynamic (the serving release), or none for a bound graph.
async fn planner_of(id: i64) -> laravel::Result<Option<Planner>> {
    let mut tx = gateway_db()?.begin().await?;
    let Some(row) = engine::operation(&mut tx, id).await? else {
        return Ok(None);
    };
    let dynamic = engine::state_of(&row)["engine"]["receipt_plan"]["dynamic"] == true;
    tx.commit().await?;
    Ok(dynamic.then_some(next as Planner))
}

async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    let planner = planner_of(id).await?;
    receipt_plan::advance_plan(id, deadline, planner).await
}

async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, _)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    let planner = planner_of(id).await?;
    receipt_plan::on_receipt_plan(node, line, planner).await
}

const LIVE_CONTROL: &str = "deployment.live_control_unavailable";
const TESTING: &str = ".env.testing";

/// The admitted serving release and what the sync writes there.
struct Admitted {
    release: Release,
    project: String,
    base: String,
    force: bool,
    content: String,
    testing: Option<String>,
    laravel: bool,
    managed: BTreeSet<String>,
    units: Vec<(i64, String)>,
    sql: Value,
}

fn hex64(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| {
            text.len() == 64
                && text
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .map(str::to_owned)
}

fn admitted(input: &Value) -> Option<Admitted> {
    let instance = input["instance_id"].as_i64()?;
    let control = &input["production_control"];
    let plan = &input["direct_environment"];
    let sync = &input["release_sync"];
    let commit = control["release"].as_str()?;
    let name = control["name"].as_str()?;
    let base = plan["base"].as_str()?;
    let commit_ok = commit.len() == 40
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let base_ok =
        path_ok(base) && (base == RELEASE_ROOT || base.starts_with(&format!("{RELEASE_ROOT}/")));
    let units = sync["units"]
        .as_array()?
        .iter()
        .map(|unit| {
            let id = unit["id"].as_i64().filter(|id| *id > 0)?;
            let name = unit["unit"].as_str()?;
            name.strip_prefix(&format!("orbit-process-{id}-"))
                .and_then(|rest| rest.strip_suffix(".service"))
                .filter(|rest| {
                    !rest.is_empty()
                        && rest
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                })?;
            Some((id, name.to_owned()))
        })
        .collect::<Option<Vec<_>>>()?;
    let ok = control["instance_id"] == instance
        && control["project"] == "orbit-releases"
        && commit_ok
        && name == format!("instance-{instance}-{}", &commit[..12])
        && plan["user"] == "orbit"
        && base_ok
        && input["force"].is_boolean()
        && sync["laravel"].is_boolean()
        && sync["sql_devices"].is_object();
    ok.then_some(())?;
    Some(Admitted {
        release: Release {
            instance,
            name: name.to_owned(),
            commit: commit.to_owned(),
        },
        project: "orbit-releases".to_owned(),
        base: base.to_owned(),
        force: input["force"] == true,
        content: hex64(&plan["sha256"])?,
        testing: if plan["testing"].is_null() {
            None
        } else {
            Some(hex64(&plan["testing"]["sha256"])?)
        },
        laravel: sync["laravel"] == true,
        managed: sync["managed_keys"]
            .as_array()?
            .iter()
            .map(|key| key.as_str().map(str::to_owned))
            .collect::<Option<_>>()?,
        units,
        sql: sync["sql_devices"].clone(),
    })
}

fn at(admitted: &Admitted) -> Value {
    json!({"instance": {"project": admitted.project, "name": admitted.release.name}})
}

fn selection_reads(admitted: &Admitted, phase: &str) -> Vec<(String, Value)> {
    let root = format!("/var/lib/orbit/production/{}", admitted.release.instance);
    vec![
        (
            format!("{phase}-live"),
            json!({"action": "file.read", "observe": true,
            "input": {"path": format!("{root}/live"), "link_revision": true}}),
        ),
        (
            format!("{phase}-inventory"),
            json!({"action": "file.read", "observe": true,
            "input": {"path": format!("{root}/.release/inventory.json"), "content": {"offset": 0, "length": 8192}}}),
        ),
        (
            format!("{phase}-operation"),
            json!({"action": "file.read", "observe": true,
            "input": {"path": format!("{root}/.release/operation.json"), "content": {"offset": 0, "length": 8192}}}),
        ),
    ]
}

/// The application folders a release serves, as the release control helper derives them: the admitted base, and the
/// folder above each route web root named `public`, all inside the release's work tree.
fn folders(base: &str, record: &Value) -> Option<Vec<String>> {
    let mut found = BTreeSet::from([base.to_owned()]);
    for route in record["routes"].as_array()? {
        let web = route["web_root"].as_str()?;
        let full = if web.is_empty() || web == "." {
            RELEASE_ROOT.to_owned()
        } else {
            format!("{RELEASE_ROOT}/{}", web.trim_matches('/'))
        };
        if !path_ok(&full) {
            return None;
        }
        if let Some(parent) = full.strip_suffix("/public") {
            found.insert(parent.to_owned());
        }
    }
    found
        .into_iter()
        .map(|folder| {
            (folder == RELEASE_ROOT
                || (folder.starts_with(&format!("{RELEASE_ROOT}/")) && path_ok(&folder)))
            .then_some(folder)
        })
        .collect()
}

fn relative(folder: &str, leaf: &str) -> String {
    folder
        .strip_prefix(&format!("{RELEASE_ROOT}/"))
        .map_or_else(|| leaf.to_owned(), |rest| format!("{rest}/{leaf}"))
}

/// The orbit-sql proxy devices the container holds, which must be exactly the admitted ones.
fn sql_devices(read: &Value) -> Option<Value> {
    // `incus.instance.read` with `devices` answers `expanded_config` and `expanded_devices` beside the instance fields.
    let devices = read["expanded_devices"].as_object()?;
    Some(Value::Object(
        devices
            .iter()
            .filter(|(name, _)| name.starts_with("orbit-sql-"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    ))
}

/// Each write of the sync, in order: its step name, its path and the blob it writes.
fn writes(
    admitted: &Admitted,
    folders: &[String],
    tracked: &BTreeMap<String, bool>,
) -> Vec<(String, String, String)> {
    let mut writes = Vec::new();
    for (index, folder) in folders.iter().enumerate() {
        writes.push((
            format!("write-{index}"),
            format!("{folder}/.env"),
            admitted.content.clone(),
        ));
        if let Some(testing) = admitted
            .testing
            .as_ref()
            .filter(|_| !tracked.get(folder).copied().unwrap_or(true))
        {
            writes.push((
                format!("write-testing-{index}"),
                format!("{folder}/{TESTING}"),
                testing.clone(),
            ));
        }
    }
    writes
}

/// The read that checked a write's target: `keys-<i>` for `write-<i>`, `testing-file-<i>` for `write-testing-<i>`.
fn checked_by(write: &str) -> String {
    write.strip_prefix("write-testing-").map_or_else(
        || write.replacen("write-", "keys-", 1),
        |index| format!("testing-file-{index}"),
    )
}

/// The revision a guarded write requires: the checked file's digest, owner, group and mode, or `None` for a file that was
/// absent (`expect_absent`).
fn guard(checked: &Value) -> Option<Value> {
    (checked["state"] == "present").then(|| {
        json!({"sha256": checked["sha256"], "uid": checked["uid"], "gid": checked["gid"], "mode": checked["mode"]})
    })
}

/// What a failed run left, as the settlement reports it: nothing is rolled back, so each file the plan would write is
/// either written (its write is done) or not. Empty lists when the run failed before it knew the application folders.
pub(in crate::families) fn written(input: &Value, steps: &[StepRow]) -> Value {
    let output = |name: &str| {
        steps
            .iter()
            .find(|step| step.name == name && step.status == "done")
            .and_then(|step| step.output.as_deref())
            .and_then(|output| serde_json::from_str::<Value>(output).ok())
    };
    let known = admitted(input)
        .and_then(|admitted| {
            let record = output("record").and_then(|answer| file_json(&answer))?;
            let folders = folders(&admitted.base, &record)?;
            let read = output("tracked").unwrap_or(Value::Null);
            let tracked = folders
                .iter()
                .map(|folder| {
                    (
                        folder.clone(),
                        read["tracked"][relative(folder, TESTING)]
                            .as_bool()
                            .unwrap_or(true),
                    )
                })
                .collect();
            Some(writes(&admitted, &folders, &tracked))
        })
        .unwrap_or_default();
    let done = |name: &str| {
        steps
            .iter()
            .any(|step| step.name == name && step.status == "done")
    };
    let (written, unwritten): (Vec<_>, Vec<_>) =
        known.into_iter().partition(|(name, _, _)| done(name));
    json!({"written": written.into_iter().map(|(_, path, _)| path).collect::<Vec<_>>(),
        "unwritten": unwritten.into_iter().map(|(_, path, _)| path).collect::<Vec<_>>()})
}

/// The next step of one serving-release sync, from its input and the steps it ran.
pub(in crate::families) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    let step = |name: &str| steps.iter().find(|step| step.name == name);
    let output = |name: &str| {
        step(name)
            .filter(|step| step.status == "done")
            .and_then(|step| step.output.as_deref())
            .and_then(|output| serde_json::from_str::<Value>(output).ok())
    };
    let emit = |name: String, spec: Value| Ok(Next::Step { name, spec });
    let Some(admitted) = admitted(input) else {
        return Ok(Next::Fail("operation.execution_forbidden"));
    };
    let at = at(&admitted);

    // The release that serves, before anything else.
    let read_selection = |phase: &str| -> Result<Option<Selection>, (String, Value)> {
        let reads = selection_reads(&admitted, phase);
        for (name, spec) in &reads {
            if step(name).is_none() {
                return Err((name.clone(), spec.clone()));
            }
        }
        let answers: Vec<Option<Value>> = reads.iter().map(|(name, _)| output(name)).collect();
        Ok(match answers.as_slice() {
            [Some(live), Some(inventory), Some(operation)] => selection(live, inventory, operation),
            _ => None,
        })
    };
    let before = match read_selection("before") {
        Err((name, spec)) => return emit(name, spec),
        Ok(before) => before,
    };
    let Some(before) = before.filter(|before| serves(before, &admitted.release)) else {
        return Ok(Next::Fail(LIVE_CONTROL));
    };
    if step("identity").is_none() {
        return emit(
            "identity".into(),
            json!({"action": "incus.instance.read", "observe": true,
            "input": {"project": admitted.project, "name": admitted.release.name, "devices": true, "timeout_seconds": 5}}),
        );
    }
    let Some(identity) =
        output("identity").filter(|read| release_identity(read, &admitted.release))
    else {
        return Ok(Next::Fail(LIVE_CONTROL));
    };
    if sql_devices(&identity).as_ref() != Some(&admitted.sql) {
        return Ok(Next::Fail("deployment.database_endpoint_changed"));
    }
    if step("record").is_none() {
        let path = format!(
            "/var/lib/orbit/production/{}/.release/{}.json",
            admitted.release.instance, admitted.release.name
        );
        return emit(
            "record".into(),
            json!({"action": "file.read", "observe": true,
            "input": {"path": path, "content": {"offset": 0, "length": 32768}}}),
        );
    }
    let record = output("record")
        .and_then(|answer| file_json(&answer))
        .unwrap_or(Value::Null);
    let php = record["php_version"].as_str().filter(|version| {
        version.split_once('.').is_some_and(|(major, minor)| {
            [major, minor].iter().all(|part| {
                !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit())
            })
        })
    });
    let (Some(php), Some(folders)) = (php, folders(&admitted.base, &record)) else {
        return Ok(Next::Fail(LIVE_CONTROL));
    };
    if step("account").is_none() {
        return emit(
            "account".into(),
            json!({"action": "account.read", "observe": true, "input": {"user": "orbit", "at": at}}),
        );
    }
    let account = output("account").unwrap_or(Value::Null);
    let (Some(uid), Some(gid)) = (account["uid"].as_u64(), account["gid"].as_u64()) else {
        return Ok(Next::Fail("env.file_unsafe"));
    };
    if account["state"] != "present" || account["user"] != "orbit" || uid == 0 {
        return Ok(Next::Fail("env.file_unsafe"));
    }

    // Every folder down to each application, and every target file and its keys, before the first write.
    let walk: BTreeSet<String> = folders
        .iter()
        .flat_map(|folder| ancestors(folder))
        .collect();
    for (index, folder) in walk.iter().enumerate() {
        let name = format!("folder-{index}");
        if step(&name).is_none() {
            return emit(
                name,
                json!({"action": "file.read", "observe": true, "input": {"path": folder, "at": at}}),
            );
        }
        let found = output(&name).unwrap_or(Value::Null);
        if found["state"] != "present" || found["type"] != "directory" {
            return Ok(Next::Fail(LIVE_CONTROL));
        }
    }
    for (index, folder) in folders.iter().enumerate() {
        let name = format!("keys-{index}");
        if step(&name).is_none() {
            return emit(
                name,
                json!({"action": "file.read", "observe": true,
                "input": {"path": format!("{folder}/.env"), "at": at, "dotenv_keys": true}}),
            );
        }
        let found = output(&name).unwrap_or(Value::Null);
        match found["state"].as_str() {
            Some("absent") if !admitted.force => return Ok(Next::Fail("env.keys_not_observed")),
            Some("absent") => {}
            Some("present") if found["type"] == "file" => {
                let keys = found["keys"]
                    .as_array()
                    .ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
                if !admitted.force
                    && keys.iter().any(|key| {
                        key.as_str()
                            .is_none_or(|key| !admitted.managed.contains(key))
                    })
                {
                    return Ok(Next::Fail("env.sync_would_drop_keys"));
                }
            }
            _ => return Ok(Next::Fail("env.file_unsafe")),
        }
    }
    let mut tracked: BTreeMap<String, bool> = BTreeMap::new();
    if admitted.testing.is_some() {
        if step("tracked").is_none() {
            let paths: Vec<String> = folders
                .iter()
                .map(|folder| relative(folder, TESTING))
                .collect();
            return emit(
                "tracked".into(),
                json!({"action": "git.worktree.read", "observe": true, "input": {
                "worktree": RELEASE_ROOT, "at": {"instance": at["instance"], "user": "orbit"}, "tracked": paths, "budget_ms": 5000}}),
            );
        }
        let read = output("tracked").unwrap_or(Value::Null);
        for folder in &folders {
            let Some(held) = read["tracked"][relative(folder, TESTING)].as_bool() else {
                return Ok(Next::Fail("env.runtime_refresh_failed"));
            };
            tracked.insert(folder.clone(), held);
        }
        for (index, folder) in folders
            .iter()
            .enumerate()
            .filter(|(_, folder)| !tracked[*folder])
        {
            let name = format!("testing-file-{index}");
            if step(&name).is_none() {
                return emit(
                    name,
                    json!({"action": "file.read", "observe": true, "input": {"path": format!("{folder}/{TESTING}"), "at": at}}),
                );
            }
            let found = output(&name).unwrap_or(Value::Null);
            if found["state"] != "absent"
                && (found["state"] != "present" || found["type"] != "file")
            {
                return Ok(Next::Fail("env.file_unsafe"));
            }
        }
    }

    // The writes, as the account's own 0600 files, from the rendered blobs in the Node's content store.
    let owner = json!({"uid": uid, "gid": gid, "mode": "0600"});
    let writes = writes(&admitted, &folders, &tracked);
    for (name, path, digest) in &writes {
        if step(name).is_none() {
            // The guarded stage-then-rename write: it requires the exact file the checks read (or none), so a write
            // that dies midway never leaves a truncated file, and a file changed since the check is refused.
            let checked = output(&checked_by(name)).unwrap_or(Value::Null);
            let mut input = json!({"state": "file", "path": path, "at": at,
                "content": {"blob": {"sha256": digest}}, "owner": owner});
            match guard(&checked) {
                Some(revision) => input["from_revision"] = revision,
                None => input["expect_absent"] = json!(true),
            }
            return emit(
                name.clone(),
                json!({"action": "file.ensure", "input": input}),
            );
        }
    }
    if admitted.laravel {
        if step("config-cache").is_none() {
            return emit(
                "config-cache".into(),
                json!({"action": "laravel.config.cache", "budget_ms": 150_000, "input": {
                "at": at, "application": admitted.base, "php": format!("/opt/orbit-runtime/current/php/{php}/bin/php"),
                "user": "orbit", "timeout_seconds": 120}}),
            );
        }
        if step("restart-web").is_none() {
            return emit(
                "restart-web".into(),
                json!({"action": "systemd.unit.restart", "budget_ms": 150_000, "receipt_expect": {},
                "input": {"unit": "orbit-frankenphp.service", "at": at, "budget_ms": 120_000}}),
            );
        }
    }
    let mut restarted = Vec::new();
    for (id, unit) in &admitted.units {
        let read = format!("unit-{id}");
        if step(&read).is_none() {
            return emit(
                read,
                json!({"action": "systemd.unit.read", "observe": true, "input": {"unit": unit, "at": at, "budget_ms": 5000}}),
            );
        }
        if output(&read).is_some_and(|found| found["active_state"] == "active") {
            let name = format!("restart-{id}");
            if step(&name).is_none() {
                return emit(
                    name,
                    json!({"action": "systemd.unit.restart", "budget_ms": 210_000, "receipt_expect": {},
                    "input": {"unit": unit, "at": at, "budget_ms": 180_000}}),
                );
            }
            restarted.push(*id);
        }
    }

    // The same release still serves, and nothing switched while the sync ran.
    let after = match read_selection("after") {
        Err((name, spec)) => return emit(name, spec),
        Ok(after) => after,
    };
    if after.as_ref() != Some(&before) {
        return Ok(Next::Fail(LIVE_CONTROL));
    }
    let changed = |name: &str| step(name).and_then(|step| step.output.as_deref()) == Some("1");
    let written: Vec<&str> = writes
        .iter()
        .filter(|(name, _, _)| changed(name))
        .map(|(_, path, _)| path.as_str())
        .collect();
    let testing_status = admitted.testing.as_ref().map(|_| {
        if writes
            .iter()
            .any(|(name, _, _)| name.starts_with("write-testing-") && changed(name))
        {
            "written"
        } else if tracked.values().any(|held| *held) {
            "skipped_tracked"
        } else {
            "unchanged"
        }
    });
    Ok(Next::Finish(json!({
        "instance_id": admitted.release.instance, "release": admitted.release.commit,
        "environment_changed": writes.iter().any(|(name, _, _)| name.starts_with("write-") && !name.starts_with("write-testing-") && changed(name)),
        "testing_status": testing_status, "restarted_process_ids": restarted, "written": written,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> Value {
        json!({"instance_id": 4, "force": false,
            "production_control": {"instance_id": 4, "node_id": 2, "project": "orbit-releases",
                "release": "f32d7019cbd0ab0c378b3154c551d0c60c553ebc", "name": "instance-4-f32d7019cbd0"},
            "direct_environment": {"base": "/srv/workspace/current", "user": "orbit", "sha256": "a".repeat(64), "testing": null},
            "release_sync": {"laravel": true, "managed_keys": ["APP_KEY", "APP_URL"], "units": [{"id": 7, "unit": "orbit-process-7-queue.service"}],
                "sql_devices": {}}})
    }

    fn row(name: &str, status: &str, output: Option<Value>) -> StepRow {
        StepRow {
            id: 0,
            name: name.to_owned(),
            node_id: 2,
            action: String::new(),
            target: "2".to_owned(),
            after: "[]".to_owned(),
            status: status.to_owned(),
            sends: 1,
            budget_ms: 1000,
            resend_ms: 100,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: None,
            output: output.map(|value| match value {
                Value::String(text) => text,
                other => other.to_string(),
            }),
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    fn file(content: &Value) -> Value {
        use base64::Engine as _;
        let bytes = content.to_string();
        json!({"state": "present", "type": "file", "size": bytes.len(),
            "content": {"base64": base64::engine::general_purpose::STANDARD.encode(bytes.as_bytes())}})
    }

    fn selection_rows(phase: &str) -> Vec<StepRow> {
        use sha2::Digest as _;
        let link = hex::encode(sha2::Sha256::digest(b"instance-4-f32d7019cbd0"));
        vec![
            row(
                &format!("{phase}-live"),
                "done",
                Some(json!({"state": "present", "type": "symlink", "link_sha256": link})),
            ),
            row(
                &format!("{phase}-inventory"),
                "done",
                Some(file(
                    &json!({"live": "f32d7019cbd0ab0c378b3154c551d0c60c553ebc"}),
                )),
            ),
            row(
                &format!("{phase}-operation"),
                "done",
                Some(file(&json!({"action": "deploy", "retired": true}))),
            ),
        ]
    }

    fn checked() -> Vec<StepRow> {
        let mut rows = selection_rows("before");
        rows.push(row("identity", "done", Some(json!({"state": "present", "status": "Running",
            "config": {"user.orbit.release.target": "instance-4", "user.orbit.release.commit": "f32d7019cbd0ab0c378b3154c551d0c60c553ebc"},
            "expanded_config": {}, "expanded_devices": {"eth0": {"type": "nic"}}}))));
        rows.push(row("record", "done", Some(file(&json!({"php_version": "8.4", "routes": [{"web_root": "public"}, {"web_root": "admin/public"}]})))));
        rows.push(row(
            "account",
            "done",
            Some(json!({"state": "present", "user": "orbit", "uid": 1000, "gid": 1001})),
        ));
        for (index, _) in ancestors("/srv/workspace/current/admin").iter().enumerate() {
            rows.push(row(
                &format!("folder-{index}"),
                "done",
                Some(json!({"state": "present", "type": "directory"})),
            ));
        }
        rows
    }

    fn named(next: Next) -> String {
        match next {
            Next::Step { name, .. } => name,
            Next::Finish(_) => "finish".into(),
            Next::Fail(code) | Next::FailObserved { code, .. } => format!("fail:{code}"),
        }
    }

    #[test]
    fn it_checks_the_release_then_every_folder_and_file_before_the_first_write() {
        assert_eq!(named(next(&input(), &[]).unwrap()), "before-live");
        let mut rows = checked();
        assert_eq!(
            named(next(&input(), &rows).unwrap()),
            "keys-0",
            "two application folders: the base and admin"
        );
        rows.push(row(
            "keys-0",
            "done",
            Some(json!({"state": "present", "type": "file", "keys": ["APP_KEY"]})),
        ));
        assert_eq!(named(next(&input(), &rows).unwrap()), "keys-1");
        rows.push(row(
            "keys-1",
            "done",
            Some(json!({"state": "present", "type": "file", "keys": ["APP_URL", "MINE"]})),
        ));
        assert_eq!(
            named(next(&input(), &rows).unwrap()),
            "fail:env.sync_would_drop_keys",
            "nothing is written"
        );
        let mut forced = input();
        forced["force"] = json!(true);
        assert_eq!(named(next(&forced, &rows).unwrap()), "write-0");
    }

    #[test]
    fn it_refuses_a_missing_file_unforced_a_changed_route_and_a_release_that_does_not_serve() {
        let mut rows = checked();
        rows.push(row("keys-0", "done", Some(json!({"state": "absent"}))));
        assert_eq!(
            named(next(&input(), &rows).unwrap()),
            "fail:env.keys_not_observed"
        );
        let mut routed = input();
        routed["release_sync"]["sql_devices"] = json!({"orbit-sql-3": {"type": "proxy"}});
        assert_eq!(
            named(next(&routed, &checked()).unwrap()),
            "fail:deployment.database_endpoint_changed"
        );
        let mut switching = checked();
        switching[2] = row(
            "before-operation",
            "done",
            Some(file(&json!({"action": "deploy"}))),
        );
        assert_eq!(
            named(next(&input(), &switching).unwrap()),
            "fail:deployment.live_control_unavailable"
        );
    }

    #[test]
    fn it_writes_caches_restarts_running_units_and_finishes_only_if_the_release_did_not_change() {
        let mut rows = checked();
        rows.push(row(
            "keys-0",
            "done",
            Some(
                json!({"state": "present", "type": "file", "keys": ["APP_KEY"],
                "sha256": "c".repeat(64), "uid": 1000, "gid": 1001, "mode": "0600"}),
            ),
        ));
        rows.push(row("keys-1", "done", Some(json!({"state": "absent"}))));
        let mut forced = input();
        forced["force"] = json!(true);
        let spec_of = |rows: &[StepRow]| match next(&forced, rows).unwrap() {
            Next::Step { spec, .. } => spec,
            other => panic!("{}", named(other)),
        };
        assert_eq!(
            spec_of(&rows)["input"]["from_revision"],
            json!({"sha256": "c".repeat(64), "uid": 1000, "gid": 1001, "mode": "0600"}),
            "write-0 requires the checked file"
        );
        let mut absent = rows.clone();
        absent.push(row("write-0", "done", Some(json!("1"))));
        assert_eq!(
            spec_of(&absent)["input"]["expect_absent"],
            json!(true),
            "write-1's checked file was absent"
        );
        for (name, output) in [
            ("write-0", "1"),
            ("write-1", "0"),
            ("config-cache", "1"),
            ("restart-web", "1"),
        ] {
            assert_eq!(named(next(&forced, &rows).unwrap()), name);
            rows.push(row(name, "done", Some(json!(output))));
        }
        assert_eq!(named(next(&forced, &rows).unwrap()), "unit-7");
        rows.push(row(
            "unit-7",
            "done",
            Some(json!({"active_state": "active"})),
        ));
        assert_eq!(named(next(&forced, &rows).unwrap()), "restart-7");
        rows.push(row("restart-7", "done", Some(json!("1"))));
        assert_eq!(named(next(&forced, &rows).unwrap()), "after-live");
        let mut changed = rows.clone();
        changed.extend(selection_rows("after"));
        let last = changed.len() - 2;
        changed[last] = row(
            "after-inventory",
            "done",
            Some(file(
                &json!({"live": "f32d7019cbd0ab0c378b3154c551d0c60c553ebc", "old": "x"}),
            )),
        );
        assert_eq!(
            named(next(&forced, &changed).unwrap()),
            "fail:deployment.live_control_unavailable"
        );
        rows.extend(selection_rows("after"));
        match next(&forced, &rows).unwrap() {
            Next::Finish(result) => assert_eq!(
                result,
                json!({"instance_id": 4, "release": "f32d7019cbd0ab0c378b3154c551d0c60c553ebc",
                "environment_changed": true, "testing_status": null, "restarted_process_ids": [7],
                "written": ["/srv/workspace/current/.env"]})
            ),
            other => panic!("{}", named(other)),
        }
    }

    #[test]
    fn it_writes_testing_only_where_git_does_not_track_it() {
        let mut with_testing = input();
        with_testing["force"] = json!(true);
        with_testing["direct_environment"]["testing"] = json!({"sha256": "b".repeat(64)});
        let mut rows = checked();
        rows.push(row("keys-0", "done", Some(json!({"state": "absent"}))));
        rows.push(row("keys-1", "done", Some(json!({"state": "absent"}))));
        assert_eq!(named(next(&with_testing, &rows).unwrap()), "tracked");
        rows.push(row("tracked", "done", Some(json!({"state": "present", "tracked": {".env.testing": true, "admin/.env.testing": false}}))));
        assert_eq!(named(next(&with_testing, &rows).unwrap()), "testing-file-1");
        rows.push(row(
            "testing-file-1",
            "done",
            Some(json!({"state": "present", "type": "symlink"})),
        ));
        assert_eq!(
            named(next(&with_testing, &rows).unwrap()),
            "fail:env.file_unsafe"
        );
    }

    #[test]
    fn a_failed_run_names_what_it_wrote_and_what_it_did_not() {
        let mut rows = checked();
        rows.push(row("write-0", "done", Some(json!("1"))));
        rows.push(row("write-1", "failed", None));
        assert_eq!(
            written(&input(), &rows),
            json!({"written": ["/srv/workspace/current/.env"],
            "unwritten": ["/srv/workspace/current/admin/.env"]})
        );
        assert_eq!(
            written(&input(), &[]),
            json!({"written": [], "unwritten": []})
        );
    }
}
