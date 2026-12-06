//! Receipt plan for the manual development host fast-forward.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::Next;
use crate::engine::{StepRow, fail};

const SOURCE: &str = "deployment.source_failed";

pub(super) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    let deploy = &input["deployment"];
    if deploy["variant"] != "development"
        || !input["origin"].is_null()
        || !input["commit"].is_null()
        || deploy["needs_vp"] != false
    {
        return Err(fail("engine.plan_input_invalid"));
    }
    let Some(script) = deploy["steps"]
        .as_array()
        .filter(|steps| steps.len() == 1 && steps[0]["required"] == true)
        .and_then(|steps| steps[0]["timeout_seconds"].as_u64())
        .filter(|seconds| (1..=5400).contains(seconds))
    else {
        return Err(fail("engine.plan_input_invalid"));
    };
    field(&input["host_deploy"], "url")?;
    let tree = field(deploy, "home")?;
    let branch = field(deploy, "branch")?;
    let user = field(deploy, "node_user")?;
    let source_ref = format!("refs/heads/{branch}");

    if let Some(result) = steps.iter().find(|step| step.status == "failed") {
        return Ok(Next::Fail(
            match (result.name.as_str(), result.error_code.as_deref()) {
                (_, Some("git.checkout_busy")) => "instance.lifecycle_busy",
                (_, Some("git.checkout_changed")) => "deployment.checkout_dirty",
                ("worktree-final", _) => "deployment.branch_changed",
                _ => SOURCE,
            },
        ));
    }
    let Some(account) = output(steps, "account")? else {
        return Ok(observe("account", "account.read", json!({"user": user})));
    };
    if account["state"] != "present"
        || account["user"] != user
        || !safe_id(&account["uid"])
        || !safe_id(&account["gid"])
    {
        return Ok(Next::Fail(SOURCE));
    }
    let account = json!({"name": user, "uid": account["uid"], "gid": account["gid"], "home": field(&account, "home")?});
    let Some(fetch) = output(steps, "fetch")? else {
        let mut source = json!({"url": field(&input["host_deploy"], "url")?});
        if let Some(credential) = input["host_deploy"]["credential"].as_object() {
            source["credential"] = json!(credential);
        }
        return Ok(change(
            "fetch",
            "git.fetch",
            json!({
                "repository": tree, "account": account, "source": {"url": source},
                "ref": source_ref, "into": format!("refs/remotes/origin/{branch}"),
            }),
            true,
        ));
    };
    let Some(desired) = commit(&fetch["commit"]) else {
        return Ok(Next::Fail(SOURCE));
    };

    let worktree = json!({"worktree": tree, "account": account, "budget_ms": 10_000});
    let Some(current) = output(steps, "worktree")? else {
        return Ok(observe(
            "worktree",
            "git.worktree.read",
            json!({
                "worktree": tree, "account": account, "budget_ms": 10_000,
                "lossy_names": true, "heads_bound": {"first": 1, "heads": [source_ref]},
            }),
        ));
    };
    if current["state"] != "present" {
        return Ok(Next::Fail(SOURCE));
    }
    if current["modified"]["count"] != 0 || current["unmerged"] != 0 {
        return Ok(Next::Fail("deployment.checkout_dirty"));
    }
    let before_branch = field(&current, "branch")?;
    let Some(before_head) = commit(&current["head"]) else {
        return Ok(Next::Fail(SOURCE));
    };
    let Some(local_head) = current["heads"]["named"]
        .as_array()
        .and_then(|heads| heads.iter().find(|head| head["ref"] == source_ref))
        .and_then(|head| commit(&head["commit"]))
    else {
        return Ok(Next::Fail("deployment.branch_diverged"));
    };
    let Some(ancestry) = output(steps, "ancestry")? else {
        return Ok(observe(
            "ancestry",
            "git.history.read",
            json!({
                "repository": tree, "account": account,
                "budget_ms": 10_000, "queries": [{"is_ancestor": [local_head, desired]}],
            }),
        ));
    };
    if ancestry["answers"] != json!([true]) {
        return Ok(Next::Fail("deployment.branch_diverged"));
    }

    let untracked = page(steps, "others", "entries_hex")?;
    if let Page::More(skip) = untracked {
        return Ok(observe(
            &format!("others-{skip}"),
            "git.worktree.read",
            json!({
                "worktree": tree, "account": account, "budget_ms": 10_000,
                "others_page": {"limit": 128, "skip": skip},
            }),
        ));
    }
    let directories = page(steps, "tree", "directories_hex")?;
    if let Page::More(skip) = directories {
        return Ok(observe(
            &format!("tree-{skip}"),
            "git.tree.read",
            json!({
                "repository": tree, "account": account, "budget_ms": 10_000,
                "commit": desired, "limit": 128, "skip": skip,
            }),
        ));
    }
    let (Page::Complete(untracked), Page::Complete(directories)) = (untracked, directories) else {
        return Err(fail("engine.plan_input_invalid"));
    };
    for (index, entry) in cleanup_entries(&untracked, directories)?
        .into_iter()
        .enumerate()
    {
        let mutation = |name: &str, action: &str| {
            change(
                name,
                "git.cleanup_entry",
                json!({
                    "worktree": tree, "account": account, "branch": before_branch, "head": before_head,
                    "entry_hex": entry, "change": action,
                }),
                true,
            )
        };
        let prepare = format!("writable-{index}");
        if entry.ends_with("2f") && !done(steps, &prepare) {
            return Ok(mutation(&prepare, "make_writable"));
        }
        let remove = format!("clean-{index}");
        if !done(steps, &remove) {
            return Ok(mutation(&remove, "remove"));
        }
    }

    if !done(steps, "checkout") {
        return Ok(change(
            "checkout",
            "git.checkout",
            json!({
                "worktree": tree, "account": account, "branch": branch, "start": desired,
                "recreate": true, "lock_worktree": true,
                "from_checkout": {"branch": before_branch, "head": before_head},
            }),
            true,
        ));
    }
    let Some(script_result) = output(steps, "project-script")? else {
        return Ok(observe(
            "project-script",
            "instance.deploy.project_script",
            json!({
                "worktree": tree, "account": account, "branch": branch, "repository_commit": desired,
                "timeout_seconds": script,
            }),
        ));
    };
    if script_result["exit_code"] != 0 {
        return Ok(Next::Fail(if script_result["exit_code"] == 73 {
            "instance.lifecycle_busy"
        } else {
            "deployment.step_failed"
        }));
    }
    let Some(after) = output(steps, "worktree-final")? else {
        let mut counts = worktree;
        counts["counts_only"] = json!(true);
        return Ok(observe("worktree-final", "git.worktree.read", counts));
    };
    if after["branch"] != branch || commit(&after["head"]) != Some(desired) {
        return Ok(Next::Fail("deployment.branch_changed"));
    }
    Ok(Next::Finish(json!({"commit": desired})))
}

enum Page {
    More(usize),
    Complete(Vec<String>),
}

fn page(steps: &[StepRow], prefix: &str, field_name: &str) -> laravel::Result<Page> {
    let mut entries = Vec::new();
    let mut skip = 0;
    loop {
        let Some(value) = output(steps, &format!("{prefix}-{skip}"))? else {
            return Ok(Page::More(skip));
        };
        let observed = value[field_name].as_array().ok_or_else(|| fail(SOURCE))?;
        for entry in observed {
            entries.push(entry.as_str().ok_or_else(|| fail(SOURCE))?.to_owned());
        }
        if value["next_skip"].is_null() {
            return Ok(Page::Complete(entries));
        }
        if !matches!(value["next_skip"].as_u64(), Some(next) if next == entries.len() as u64 && next > skip as u64)
        {
            return Err(fail(SOURCE));
        }
        skip = entries.len();
    }
}

fn cleanup_entries(untracked: &[String], directories: Vec<String>) -> laravel::Result<Vec<&str>> {
    let kept: BTreeSet<_> = directories.into_iter().collect();
    let mut selected = Vec::new();
    for raw in untracked {
        if raw.is_empty()
            || !raw.len().is_multiple_of(2)
            || !raw
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(fail(SOURCE));
        }
        let path = raw.strip_suffix("2f").unwrap_or(raw);
        let slash = path
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .rposition(|pair| pair == b"2f");
        if let Some(slash) = slash {
            let parent = &path[..slash * 2];
            if !kept.contains(parent) {
                selected.push(raw.as_str());
            }
        }
    }
    Ok(selected)
}

fn field<'a>(input: &'a Value, key: &str) -> laravel::Result<&'a str> {
    input[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| fail("engine.plan_input_invalid"))
}

fn safe_id(value: &Value) -> bool {
    value
        .as_u64()
        .is_some_and(|id| id > 0 && id < u64::from(u32::MAX))
}

fn commit(value: &Value) -> Option<&str> {
    value.as_str().filter(|sha| {
        matches!(sha.len(), 40 | 64)
            && sha
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn done(steps: &[StepRow], name: &str) -> bool {
    steps
        .iter()
        .any(|step| step.name == name && step.status == "done")
}

fn output(steps: &[StepRow], name: &str) -> laravel::Result<Option<Value>> {
    steps
        .iter()
        .find(|step| step.name == name && step.status == "done")
        .and_then(|step| step.output.as_deref())
        .map(|encoded| serde_json::from_str(encoded).map_err(|_| fail(SOURCE)))
        .transpose()
}

fn observe(name: &str, action: &str, input: Value) -> Next {
    Next::Step {
        name: name.into(),
        spec: json!({"action": action, "input": input, "observe": true, "optional": true}),
    }
}

fn change(name: &str, action: &str, input: Value, output: bool) -> Next {
    let mut spec = json!({"action": action, "input": input, "optional": true});
    if output {
        spec["receipt_expect"] = json!({});
    }
    Next::Step {
        name: name.into(),
        spec,
    }
}

crate::families::engine_handler!(handler!("instance.deploy", self));
crate::families::local_plan!("instance.deploy.r1");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_cleanup_keeps_root_entries_and_entries_below_a_target_directory() {
        let untracked = [
            "73656e74696e656c",
            "72657461696e65642f63616368652f",
            "6f6c642f7261770aff",
            "6f6c642f6469722f",
        ];
        let untracked = untracked.map(str::to_owned);
        let expected = ["6f6c642f7261770aff", "6f6c642f6469722f"];
        assert_eq!(
            cleanup_entries(&untracked, vec!["72657461696e6564".into()]).unwrap(),
            expected
        );
        assert!(cleanup_entries(&["ff2".into()], vec![]).is_err());
    }
}
