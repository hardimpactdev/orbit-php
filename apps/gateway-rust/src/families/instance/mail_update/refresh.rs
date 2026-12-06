use std::collections::BTreeSet;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::StepRow;

use super::{
    Container, FAILED, Next, digest, done, effective, observe, output_step, owned_fragment,
    refresh_units, step,
};

const EDIT: &str = "/srv/workspace/.env";
const SCRIPT: &str = "/usr/local/libexec/orbit-app-user";
const UNIT: &str = "orbit-mail-app-account.service";
const UNIT_PATH: &str = "/etc/systemd/system/orbit-mail-app-account.service";
const UNIT_BYTES: &str = "# Managed by Orbit: development mail.\n[Unit]\nDescription=Initialize Orbit app account for development mail\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/usr/local/libexec/orbit-app-user\n[Install]\nWantedBy=multi-user.target\n";

pub(super) enum Refresh {
    Step(Next),
    Result(Value),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Obligation {
    guest: String,
    project: String,
    before: String,
    after: String,
    lines: Vec<u64>,
    cache_done: bool,
    refreshed: BTreeSet<String>,
}

fn exchange(at: &Value) -> Value {
    json!({"at":at,"path":EDIT,"literal_exchange":{"key":"MAIL_MAILER","replacements":{
        "MAIL_MAILER=log":"MAIL_MAILER=smtp",
        "MAIL_MAILER=\"log\"":"MAIL_MAILER=\"smtp\"",
        "MAIL_MAILER='log'":"MAIL_MAILER='smtp'",
    }}})
}

fn journal_bytes(journal: &Obligation) -> Result<Vec<u8>, &'static str> {
    serde_json::to_vec(journal).map_err(|_| FAILED)
}

fn revision_for(hash: &str, mode: &str) -> Value {
    json!({"sha256":hash,"mode":mode,"uid":0,"gid":0})
}

pub(super) fn revision(entry: &Value) -> Value {
    json!({"sha256":entry["sha256"],"mode":entry["mode"],"uid":entry["uid"],"gid":entry["gid"]})
}

fn journal_write(
    name: &str,
    path: &str,
    journal: &Obligation,
    old: Option<&str>,
) -> Result<Next, &'static str> {
    let mut input = json!({"state":"file","path":path,"owner":{"user":"root","group":"root","mode":"0600"},
        "content":{"blob":{"base64":STANDARD.encode(journal_bytes(journal)?)}}});
    if let Some(old) = old {
        input["from_sha256"] = json!(old);
    } else {
        input["expect_absent"] = json!(true);
    }
    Ok(step(name, "file.ensure", input, false))
}

fn read_journal(marker: &Value, container: &Container) -> Result<Option<Obligation>, &'static str> {
    if marker["state"] == "absent" {
        return Ok(None);
    }
    if marker["type"] != "file"
        || marker["uid"] != 0
        || marker["gid"] != 0
        || marker["mode"] != "0600"
        || marker["size"].as_u64().is_none_or(|size| size > 4096)
    {
        return Err(FAILED);
    }
    let bytes = STANDARD
        .decode(marker["content"]["base64"].as_str().ok_or(FAILED)?)
        .map_err(|_| FAILED)?;
    let value: Obligation = serde_json::from_slice(&bytes).map_err(|_| FAILED)?;
    let sha256 =
        |value: &str| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit());
    if container.identity["uuid"] != value.guest
        || container.project != value.project
        || !sha256(&value.before)
        || !sha256(&value.after)
        || value.before == value.after
        || value.lines.len() != 1
        || value.lines[0] == 0
    {
        return Err(FAILED);
    }
    Ok(Some(value))
}

fn edit_journal(container: &Container, preview: &Value) -> Result<Obligation, &'static str> {
    Ok(Obligation {
        guest: container.identity["uuid"]
            .as_str()
            .ok_or(FAILED)?
            .to_owned(),
        project: container.project.clone(),
        before: preview["before_sha256"].as_str().ok_or(FAILED)?.to_owned(),
        after: preview["after_sha256"].as_str().ok_or(FAILED)?.to_owned(),
        lines: serde_json::from_value(preview["lines"].clone()).map_err(|_| FAILED)?,
        cache_done: false,
        refreshed: BTreeSet::new(),
    })
}

fn preview_result(mut preview: Value) -> Result<Refresh, &'static str> {
    let fields = preview.as_object_mut().ok_or(FAILED)?;
    fields.remove("before_sha256");
    fields.remove("after_sha256");
    if preview["status"] == "already_desired" {
        preview["status"] = json!("already_smtp");
    }
    Ok(Refresh::Result(preview))
}

pub(super) fn plan(
    container: &Container,
    at: &Value,
    directory: &str,
    refresh: &Value,
    steps: &[StepRow],
) -> Result<Refresh, &'static str> {
    let path = format!("{directory}/refresh.json");
    let Some(marker) = observe(steps, "read-refresh-obligation")? else {
        return Ok(Refresh::Step(step(
            "read-refresh-obligation",
            "file.read",
            json!({"path":path,"content":{"offset":0,"length":4096}}),
            true,
        )));
    };
    let Some(preview) = observe(steps, "preview-mailer")? else {
        let mut order = exchange(at);
        order["preview"] = json!(true);
        return Ok(Refresh::Step(output_step(
            "preview-mailer",
            "dotenv.ensure",
            order,
        )));
    };
    let status = preview["status"].as_str().ok_or(FAILED)?;
    let mut saved = read_journal(&marker, container)?;
    let mut current = marker["sha256"].as_str().map(str::to_owned);
    let editing = status == "changed";
    if editing
        && !saved.as_ref().is_some_and(|journal| {
            preview["before_sha256"] == journal.before && preview["after_sha256"] == journal.after
        })
    {
        if saved.is_none() && !done(steps, "refresh-directory") {
            return Ok(Refresh::Step(step(
                "refresh-directory",
                "file.ensure",
                json!({
                    "state":"directory","path":directory,"owner":{"user":"root","group":"root","mode":"0700"}
                }),
                false,
            )));
        }
        let journal = edit_journal(container, &preview)?;
        if !done(steps, "save-refresh-obligation") {
            return journal_write(
                "save-refresh-obligation",
                &path,
                &journal,
                current.as_deref(),
            )
            .map(Refresh::Step);
        }
        current = Some(digest(&journal_bytes(&journal)?));
        saved = Some(journal);
    }
    let Some(mut journal) = saved else {
        return preview_result(preview);
    };
    if editing && !done(steps, "edit-mailer") {
        let mut order = exchange(at);
        order["from_sha256"] = json!(journal.before);
        return Ok(Refresh::Step(output_step(
            "edit-mailer",
            "dotenv.ensure",
            order,
        )));
    }
    if editing && observe(steps, "edit-mailer")?.is_none_or(|edit| edit["status"] != "changed") {
        return Err("env.configuration_invalid");
    }

    if !journal.cache_done {
        if let Some(next) = account(container, at, steps)? {
            return Ok(Refresh::Step(next));
        }
        if let Some(next) = refresh_units(
            "mailer-cache",
            at,
            &json!({
                "php":refresh["php"],"application":refresh["application"],"units":[]
            }),
            steps,
        )? {
            return Ok(Refresh::Step(next));
        }
        journal.cache_done = true;
        if !done(steps, "record-mailer-cache") {
            return journal_write("record-mailer-cache", &path, &journal, current.as_deref())
                .map(Refresh::Step);
        }
        current = Some(digest(&journal_bytes(&journal)?));
    }
    for (index, unit) in refresh["units"]
        .as_array()
        .ok_or(FAILED)?
        .iter()
        .enumerate()
    {
        let unit = unit.as_str().ok_or(FAILED)?;
        if journal.refreshed.contains(unit) {
            continue;
        }
        let label = format!("mailer-unit-{index}");
        if let Some(next) = refresh_units(&label, at, &json!({"units":[unit]}), steps)? {
            return Ok(Refresh::Step(next));
        }
        journal.refreshed.insert(unit.to_string());
        let mark = format!("record-{label}");
        if !done(steps, &mark) {
            return journal_write(&mark, &path, &journal, current.as_deref()).map(Refresh::Step);
        }
        current = Some(digest(&journal_bytes(&journal)?));
    }
    if !done(steps, "clear-refresh-obligation") {
        return Ok(Refresh::Step(step(
            "clear-refresh-obligation",
            "file.ensure",
            json!({
                "state":"absent","path":path,"from_revision":revision_for(current.as_deref().ok_or(FAILED)?, "0600"),
            }),
            false,
        )));
    }
    match status {
        "changed" => Ok(Refresh::Result(
            json!({"status":"changed","lines":journal.lines}),
        )),
        "already_desired" => Ok(Refresh::Result(
            json!({"status":"already_smtp","lines":journal.lines}),
        )),
        _ => preview_result(preview),
    }
}

const ACCOUNTS: [&str; 3] = ["www-data", "agent", "orbit"];

fn joined(account: &Value, group: &str) -> bool {
    account["group"] == group
        || account["memberships"]
            .as_array()
            .is_some_and(|groups| groups.contains(&json!(group)))
}

fn accounts_match(accounts: &[Value], nested: bool) -> bool {
    let [app, agent, orbit] = accounts else {
        return false;
    };
    app["state"] == "present"
        && app["uid"] == 33
        && app["gid"] == 33
        && app["group"] == "www-data"
        && agent["state"] == "present"
        && joined(agent, "www-data")
        && if nested {
            orbit["state"] == "present"
                && orbit["uid"] == 1000
                && orbit["gid"] == 2760
                && orbit["group"] == "work"
                && joined(app, "work")
        } else {
            orbit["state"] == "absent"
        }
}

fn account_observation(
    label: &str,
    at: &Value,
    steps: &[StepRow],
) -> Result<Result<Vec<Value>, Next>, &'static str> {
    let mut accounts = Vec::new();
    for user in ACCOUNTS {
        let name = format!("{label}-{user}");
        let Some(account) = observe(steps, &name)? else {
            return Ok(Err(step(
                &name,
                "account.read",
                json!({"at":at,"user":user,"memberships":true}),
                true,
            )));
        };
        accounts.push(account);
    }
    Ok(Ok(accounts))
}

fn guarded_file(
    name: &str,
    at: &Value,
    path: &str,
    bytes: &[u8],
    mode: &str,
    before: &Value,
) -> Next {
    let mut order = json!({"at":at,"state":"file","path":path,"owner":{"uid":0,"gid":0,"mode":mode},
        "content":{"blob":{"base64":STANDARD.encode(bytes)}}});
    if before["state"] == "absent" {
        order["expect_absent"] = json!(true);
    } else {
        order["from_revision"] = revision(before);
    }
    step(name, "file.ensure", order, false)
}

fn account(
    container: &Container,
    at: &Value,
    steps: &[StepRow],
) -> Result<Option<Next>, &'static str> {
    let Some(unit) = observe(steps, "read-account-unit")? else {
        return Ok(Some(step(
            "read-account-unit",
            "file.read",
            json!({"at":at,"path":UNIT_PATH,"prefix":super::MARKER}),
            true,
        )));
    };
    let unit_digest = digest(UNIT_BYTES.as_bytes());
    if unit["state"] != "absent"
        && (unit["uid"] != 0
            || unit["gid"] != 0
            || unit["mode"] != "0644"
            || unit["sha256"] != unit_digest)
    {
        return Err(FAILED);
    }
    let accounts = match account_observation("initial-account", at, steps)? {
        Ok(accounts) => accounts,
        Err(next) => return Ok(Some(next)),
    };
    let repair = !accounts_match(&accounts, container.nested_fleet);
    if !repair && unit["state"] == "absent" {
        return Ok(None);
    }
    if repair {
        if container.app_account.path != SCRIPT {
            return Err(FAILED);
        }
        let Some(script) = observe(steps, "read-app-account-script")? else {
            return Ok(Some(step(
                "read-app-account-script",
                "file.read",
                json!({"at":at,"path":SCRIPT,"prefix":"#!/"}),
                true,
            )));
        };
        if script["state"] != "absent"
            && (script["type"] != "file" || script["uid"] != 0 || script["gid"] != 0)
        {
            return Err(FAILED);
        }
        let bytes = container.app_account.content.as_bytes();
        if (script["sha256"] != digest(bytes) || script["mode"] != "0755")
            && !done(steps, "write-app-account-script")
        {
            return Ok(Some(guarded_file(
                "write-app-account-script",
                at,
                SCRIPT,
                bytes,
                "0755",
                &script,
            )));
        }
        if unit["state"] == "absent" && !done(steps, "write-app-account-unit") {
            return Ok(Some(guarded_file(
                "write-app-account-unit",
                at,
                UNIT_PATH,
                UNIT_BYTES.as_bytes(),
                "0644",
                &unit,
            )));
        }
        if !done(steps, "reload-app-account-unit") {
            return Ok(Some(step(
                "reload-app-account-unit",
                "systemd.manager.ensure",
                json!({"at":at,"force":true,"reloaded":true,"budget_ms":4000}),
                false,
            )));
        }
    }
    let Some(effective_unit) = observe(steps, "effective-app-account-unit")? else {
        return Ok(Some(step(
            "effective-app-account-unit",
            "systemd.unit.read",
            effective(at, UNIT),
            true,
        )));
    };
    let drop_ins = app_account_unit_drop_ins(&effective_unit).ok_or(FAILED)?;
    if repair {
        if !done(steps, "run-app-account-unit") {
            return Ok(Some(step(
                "run-app-account-unit",
                "systemd.unit.ensure",
                json!({
                    "at":at,"unit":UNIT,"strict":true,"enabled":false,"state":"running","budget_ms":45000,
                    "expected_identity":{"fragment_path":UNIT_PATH,"drop_in_paths":drop_ins},
                }),
                false,
            )));
        }
        let verified = match account_observation("verified-account", at, steps)? {
            Ok(accounts) => accounts_match(&accounts, container.nested_fleet),
            Err(next) => return Ok(Some(next)),
        };
        if !verified {
            if let Some(cleanup) = recovery(at, steps) {
                return Ok(Some(cleanup));
            }
            return Err(FAILED);
        }
    }
    if !done(steps, "stop-app-account-unit") {
        return Ok(Some(stop_unit("stop-app-account-unit", at, drop_ins)));
    }
    if !done(steps, "drop-app-account-unit") {
        return Ok(Some(drop_unit("drop-app-account-unit", at)));
    }
    Ok(None)
}

fn app_account_unit_drop_ins(unit: &Value) -> Option<&str> {
    if owned_fragment(unit, UNIT_PATH)
        && unit["load_state"] == "loaded"
        && unit["unit_file_state"] == "disabled"
    {
        return unit["drop_in_paths"].as_str();
    }
    None
}

fn stop_unit(name: &str, at: &Value, drop_ins: &str) -> Next {
    Next::Step {
        name: name.into(),
        spec: json!({"action":"systemd.unit.ensure","budget_ms":6000,"input":{
            "at":at,"unit":UNIT,"strict":true,"enabled":false,"state":"stopped","reset_failed":true,"budget_ms":4000,
            "expected_identity":{"fragment_path":UNIT_PATH,"drop_in_paths":drop_ins},
        }}),
    }
}

fn drop_unit(name: &str, at: &Value) -> Next {
    Next::Step {
        name: name.into(),
        spec: json!({"action":"file.ensure","budget_ms":6000,"input":{
            "at":at,"state":"absent","path":UNIT_PATH,"from_revision":revision_for(&digest(UNIT_BYTES.as_bytes()),"0644"),
        }}),
    }
}

pub(super) fn recovery(at: &Value, steps: &[StepRow]) -> Option<Next> {
    let owned = done(steps, "write-app-account-unit")
        || observe(steps, "read-account-unit")
            .ok()
            .flatten()
            .is_some_and(|entry| {
                entry["uid"] == 0
                    && entry["gid"] == 0
                    && entry["mode"] == "0644"
                    && entry["sha256"] == digest(UNIT_BYTES.as_bytes())
            });
    let attempted = |name| steps.iter().any(|row| row.name == name);
    if !owned || done(steps, "drop-app-account-unit") {
        return None;
    }
    if attempted("run-app-account-unit")
        && !done(steps, "stop-app-account-unit")
        && !done(steps, "recover-stop-app-account-unit")
    {
        if attempted("recover-stop-app-account-unit") {
            return None;
        }
        let unit = observe(steps, "effective-app-account-unit").ok()??;
        let drop_ins = app_account_unit_drop_ins(&unit)?;
        return Some(stop_unit("recover-stop-app-account-unit", at, drop_ins));
    }
    if !attempted("recover-drop-app-account-unit") {
        return Some(drop_unit("recover-drop-app-account-unit", at));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(name: &str, output: Value) -> StepRow {
        StepRow {
            id: 1,
            name: name.into(),
            node_id: 1,
            action: String::new(),
            target: "1".into(),
            after: "[]".into(),
            status: "done".into(),
            sends: 1,
            budget_ms: 4000,
            resend_ms: 4000,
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

    fn test_container() -> Container {
        serde_json::from_value(json!({
            "name":"instance-1","project":"guests","network":"test-br","acl":"instance-1",
            "bridge_cidr":"192.0.2.0/24","bridge_admitted_at":1,"mail_units":[],
            "mail":{"host":"192.0.2.1","port":1025,"docker":false},
            "identity":{"uuid":"guest"},"nested_fleet":false,
            "app_account":{"path":SCRIPT,"content":""}
        }))
        .unwrap()
    }

    fn stale_refresh(preview: Value) -> (Container, Vec<StepRow>) {
        let bytes = journal_bytes(&Obligation {
            guest: "guest".into(),
            project: "guests".into(),
            before: "a".repeat(64),
            after: "b".repeat(64),
            lines: vec![3],
            cache_done: true,
            refreshed: BTreeSet::from(["previous.service".into()]),
        })
        .unwrap();
        let marker = json!({"type":"file","uid":0,"gid":0,"mode":"0600","size":bytes.len(),
            "sha256":digest(&bytes),"content":{"base64":STANDARD.encode(bytes)}});
        (
            test_container(),
            vec![
                observed("read-refresh-obligation", marker),
                observed("preview-mailer", preview),
            ],
        )
    }

    fn expect_step(next: Refresh, expected: &str) -> Value {
        let Refresh::Step(Next::Step { name, spec }) = next else {
            panic!("expected {expected}");
        };
        assert_eq!(name, expected);
        spec["input"].clone()
    }

    #[test]
    fn a_new_exact_edit_replaces_a_stale_journal_and_resets_refresh_progress() {
        let (container, mut steps) = stale_refresh(json!({"status":"changed",
            "before_sha256":"c".repeat(64),"after_sha256":"d".repeat(64),"lines":[8]}));
        let at = json!({});
        let refresh = json!({"units":[]});
        let input = expect_step(
            plan(&container, &at, "/journal", &refresh, &steps).unwrap(),
            "save-refresh-obligation",
        );
        let marker: Value = serde_json::from_str(steps[0].output.as_deref().unwrap()).unwrap();
        assert_eq!(input["from_sha256"], marker["sha256"]);
        let bytes = STANDARD
            .decode(input["content"]["blob"]["base64"].as_str().unwrap())
            .unwrap();
        let replacement: Obligation = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(replacement.before, "c".repeat(64));
        assert_eq!(replacement.after, "d".repeat(64));
        assert_eq!(replacement.lines, [8]);
        assert!(!replacement.cache_done);
        assert!(replacement.refreshed.is_empty());
        steps.push(observed("save-refresh-obligation", Value::Null));
        let input = expect_step(
            plan(&container, &at, "/journal", &refresh, &steps).unwrap(),
            "edit-mailer",
        );
        assert_eq!(input["from_sha256"], replacement.before);
    }

    #[test]
    fn preview_without_an_edit_finishes_the_owed_refresh_after_external_changes() {
        for (preview, outcome) in [
            ("already_desired", "already_smtp"),
            ("left_as_written", "left_as_written"),
            ("not_present", "not_present"),
        ] {
            let (container, mut steps) =
                stale_refresh(json!({"status":preview,"before_sha256":"c".repeat(64)}));
            let at = json!({});
            let refresh = json!({"units":["previous.service", "active.service"]});
            let input = expect_step(
                plan(&container, &at, "/journal", &refresh, &steps).unwrap(),
                "mailer-unit-1-read-0",
            );
            assert_eq!(input["unit"], "active.service");
            steps.push(observed(
                "mailer-unit-1-read-0",
                json!({"active_state":"active","invocation_id":"run"}),
            ));
            let input = expect_step(
                plan(&container, &at, "/journal", &refresh, &steps).unwrap(),
                "mailer-unit-1-restart-0",
            );
            assert_eq!(input["from_invocation"], "run");
            steps.push(observed("mailer-unit-1-restart-0", Value::Null));
            expect_step(
                plan(&container, &at, "/journal", &refresh, &steps).unwrap(),
                "record-mailer-unit-1",
            );
            steps.push(observed("record-mailer-unit-1", Value::Null));
            expect_step(
                plan(&container, &at, "/journal", &refresh, &steps).unwrap(),
                "clear-refresh-obligation",
            );
            steps.push(observed("clear-refresh-obligation", Value::Null));
            let Refresh::Result(result) =
                plan(&container, &at, "/journal", &refresh, &steps).unwrap()
            else {
                panic!("expected the refreshed outcome");
            };
            assert_eq!(result["status"], outcome);
            assert!(result.get("before_sha256").is_none());
        }
    }

    #[test]
    fn a_legacy_account_oneshot_starts_and_stops_with_its_type_wide_drop_in() {
        let container = test_container();
        let at = json!({});
        let lxc = "/run/systemd/system/service.d/zzz-lxc-service.conf";
        let unit = json!({"load_state":"loaded","unit_file_state":"disabled",
            "fragment_path":UNIT_PATH,"drop_in_paths":lxc,"unit_drop_in_paths":""});
        let agent = json!({"state":"present","memberships":["www-data"]});
        let mut steps = vec![
            observed("read-account-unit", json!({"state":"absent"})),
            observed("initial-account-www-data", json!({"state":"absent"})),
            observed("initial-account-agent", agent.clone()),
            observed(
                "initial-account-orbit",
                json!({"state":"present","uid":1000}),
            ),
            observed("read-app-account-script", json!({"state":"absent"})),
            observed("write-app-account-script", Value::Null),
            observed("write-app-account-unit", Value::Null),
            observed("reload-app-account-unit", Value::Null),
            observed("effective-app-account-unit", unit),
        ];
        let started = account(&container, &at, &steps).unwrap().unwrap();
        assert_eq!(
            expect_step(Refresh::Step(started), "run-app-account-unit")["expected_identity"],
            json!({"fragment_path":UNIT_PATH,"drop_in_paths":lxc}),
        );
        steps.extend([
            observed("run-app-account-unit", Value::Null),
            observed(
                "verified-account-www-data",
                json!({"state":"present","uid":33,"gid":33,"group":"www-data"}),
            ),
            observed("verified-account-agent", agent),
            observed("verified-account-orbit", json!({"state":"absent"})),
        ]);
        let stopped = account(&container, &at, &steps).unwrap().unwrap();
        assert_eq!(
            expect_step(Refresh::Step(stopped), "stop-app-account-unit")["expected_identity"],
            json!({"fragment_path":UNIT_PATH,"drop_in_paths":lxc}),
        );
        let recovered = recovery(&at, &steps).unwrap();
        assert_eq!(
            expect_step(Refresh::Step(recovered), "recover-stop-app-account-unit")["expected_identity"],
            json!({"fragment_path":UNIT_PATH,"drop_in_paths":lxc}),
        );
        let mut failed_stop = observed("recover-stop-app-account-unit", Value::Null);
        failed_stop.status = "failed".into();
        steps.push(failed_stop);
        assert!(recovery(&at, &steps).is_none());

        steps.push(observed("stop-app-account-unit", Value::Null));
        let dropped = account(&container, &at, &steps).unwrap().unwrap();
        assert_eq!(
            expect_step(Refresh::Step(dropped), "drop-app-account-unit")["path"],
            UNIT_PATH
        );
    }

    #[test]
    fn nested_guests_require_both_supplemental_memberships_and_keep_the_workspace_account() {
        let app =
            json!({"state":"present","uid":33,"gid":33,"group":"www-data","memberships":["work"]});
        let agent = json!({"state":"present","uid":2750,"gid":2750,"group":"agent","memberships":["www-data"]});
        let orbit =
            json!({"state":"present","uid":1000,"gid":2760,"group":"work","memberships":[]});
        assert!(accounts_match(
            &[app.clone(), agent.clone(), orbit.clone()],
            true
        ));
        assert!(!accounts_match(
            &[app.clone(), agent.clone(), orbit.clone()],
            false
        ));
        let mut missing = app.clone();
        missing["memberships"] = json!([]);
        assert!(!accounts_match(
            &[missing, agent.clone(), orbit.clone()],
            true
        ));
        let mut missing = agent.clone();
        missing["memberships"] = json!([]);
        assert!(!accounts_match(&[app.clone(), missing, orbit], true));
        assert!(accounts_match(
            &[app, agent, json!({"state":"absent"})],
            false
        ));
    }
}
