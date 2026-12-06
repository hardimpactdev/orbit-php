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
    let Some(mut preview) = observe(steps, "preview-mailer")? else {
        let mut order = exchange(at);
        order["preview"] = json!(true);
        return Ok(Refresh::Step(output_step(
            "preview-mailer",
            "dotenv.ensure",
            order,
        )));
    };
    let before = preview["before_sha256"].as_str().map(str::to_owned);
    let status = preview["status"].as_str().ok_or(FAILED)?;
    let saved = read_journal(&marker, container)?;
    let mut current = marker["sha256"].as_str().map(str::to_owned);
    let mut journal = match saved {
        Some(journal) => journal,
        None if status == "changed" => {
            if !done(steps, "refresh-directory") {
                return Ok(Refresh::Step(step(
                    "refresh-directory",
                    "file.ensure",
                    json!({
                        "state":"directory","path":directory,"owner":{"user":"root","group":"root","mode":"0700"}
                    }),
                    false,
                )));
            }
            let journal = Obligation {
                guest: container.identity["uuid"]
                    .as_str()
                    .ok_or(FAILED)?
                    .to_owned(),
                project: container.project.clone(),
                before: before.clone().ok_or(FAILED)?,
                after: preview["after_sha256"].as_str().ok_or(FAILED)?.to_owned(),
                lines: serde_json::from_value(preview["lines"].clone()).map_err(|_| FAILED)?,
                cache_done: false,
                refreshed: BTreeSet::new(),
            };
            if !done(steps, "save-refresh-obligation") {
                return journal_write("save-refresh-obligation", &path, &journal, None)
                    .map(Refresh::Step);
            }
            current = Some(digest(&journal_bytes(&journal)?));
            journal
        }
        None => {
            let fields = preview.as_object_mut().ok_or(FAILED)?;
            fields.remove("before_sha256");
            fields.remove("after_sha256");
            if preview["status"] == "already_desired" {
                preview["status"] = json!("already_smtp");
            }
            return Ok(Refresh::Result(preview));
        }
    };
    let resumed = before.as_deref() == Some(journal.after.as_str()) && status == "already_desired";
    if !resumed
        && !(before.as_deref() == Some(journal.before.as_str())
            && preview["after_sha256"] == journal.after
            && status == "changed")
    {
        return Err("env.configuration_invalid");
    }
    if !resumed && !done(steps, "edit-mailer") {
        let mut order = exchange(at);
        order["from_sha256"] = json!(journal.before);
        return Ok(Refresh::Step(output_step(
            "edit-mailer",
            "dotenv.ensure",
            order,
        )));
    }
    if !resumed && observe(steps, "edit-mailer")?.is_none_or(|edit| edit["status"] != "changed") {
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
    Ok(Refresh::Result(json!({
        "status": if resumed { "already_smtp" } else { "changed" },
        "lines":journal.lines,
    })))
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
    if !owned_fragment(&effective_unit, UNIT_PATH)
        || effective_unit["fragment_path"] != UNIT_PATH
        || effective_unit["unit_file_state"] != "disabled"
    {
        return Err(FAILED);
    }
    if repair {
        if !done(steps, "run-app-account-unit") {
            return Ok(Some(step(
                "run-app-account-unit",
                "systemd.unit.ensure",
                json!({
                    "at":at,"unit":UNIT,"strict":true,"enabled":false,"state":"running","budget_ms":45000,
                    "expected_identity":{"fragment_path":UNIT_PATH,"drop_in_paths":""},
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
        return Ok(Some(stop_unit("stop-app-account-unit", at)));
    }
    if !done(steps, "drop-app-account-unit") {
        return Ok(Some(drop_unit("drop-app-account-unit", at)));
    }
    Ok(None)
}

fn stop_unit(name: &str, at: &Value) -> Next {
    Next::Step {
        name: name.into(),
        spec: json!({"action":"systemd.unit.ensure","budget_ms":6000,"input":{
            "at":at,"unit":UNIT,"strict":true,"enabled":false,"state":"stopped","reset_failed":true,"budget_ms":4000,
            "expected_identity":{"fragment_path":UNIT_PATH,"drop_in_paths":""},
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
        && !attempted("recover-stop-app-account-unit")
    {
        return Some(stop_unit("recover-stop-app-account-unit", at));
    }
    if !attempted("recover-drop-app-account-unit") {
        return Some(drop_unit("recover-drop-app-account-unit", at));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
