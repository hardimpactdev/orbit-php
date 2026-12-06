//! Receipt bindings for the local checkout archive and fresh guest of Instance Migrate.

use std::collections::BTreeSet;

use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::engine::{self, StepRow};
use crate::families::{EngineHandler, receipt_plan};

pub(in crate::families) const KIND: &str = "instance.migrate";
pub(crate) const PLAN: &str = "instance.migrate.r1";

pub(in crate::families) fn is_restoration(step: &StepRow) -> bool {
    step.name == "verify-migration-restored"
        && step.action == "instance.migrate.restore.confirm"
        && step.node_id == 0
        && step.target == "gateway"
}

pub(in crate::families) fn route_restored(steps: &[StepRow]) -> bool {
    steps.iter().all(|step| {
        let Some(node) = step.name.strip_prefix("publish-caddy-") else {
            return true;
        };
        step.first_order_expires_ms.is_none()
            || steps.iter().any(|other| {
                other.name == format!("verify-restored-caddy-{node}") && other.status == "done"
            })
    })
}

pub(in crate::families) fn recovery_ready(steps: &[StepRow]) -> bool {
    let done = |name| {
        steps
            .iter()
            .any(|step| step.name == name && step.status == "done")
    };
    let never_sent = |name| {
        steps
            .iter()
            .any(|step| step.name == name && step.first_order_expires_ms.is_none())
    };
    // A plan bound before the stability pair has no `verify-restored-host-process-stable` step: its absence is satisfied.
    let absent_or_done = |name| steps.iter().all(|step| step.name != name) || done(name);
    route_restored(steps)
        && (never_sent("stop-migration-host-process")
            || (done("verify-restored-host-process")
                && absent_or_done("verify-restored-host-process-stable")))
        && done("verify-migration-guest-removed")
        && done("release-migration-acl")
}

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

fn invalid() -> laravel::Error {
    engine::fail("instance.migrate_checkout_binding_invalid")
}

fn output(steps: &[StepRow], name: &str, action: &str, node: i64) -> laravel::Result<Value> {
    let stdout = steps
        .iter()
        .find(|step| {
            step.name == name
                && step.action == action
                && step.node_id == node
                && step.status == "done"
        })
        .and_then(|step| step.output.as_deref())
        .ok_or_else(invalid)?;
    serde_json::from_str(stdout).map_err(|_| invalid())
}

fn identity(value: &Value) -> bool {
    value["device"].is_u64() && value["inode"].as_u64().is_some_and(|inode| inode > 0)
}

fn digest(value: &Value) -> bool {
    value.as_str().is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

fn commit(value: &Value) -> Option<&str> {
    value.as_str().filter(|head| {
        matches!(head.len(), 40 | 64)
            && head
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

pub(in crate::families) fn resolve(
    step: &StepRow,
    spec: &mut Value,
    steps: &[StepRow],
) -> laravel::Result<()> {
    let node = step.node_id;
    match (step.action.as_str(), spec["migrate"].as_str()) {
        ("incus.instance.launch", Some("launch")) => {
            let image = output(steps, "read-local-image", "incus.image.read", node)?;
            if !digest(&image["fingerprint"]) || image["alias"] != spec["image_alias"] {
                return Err(invalid());
            }
            spec["input"]["fingerprint"] = image["fingerprint"].clone();
        }
        ("archive.pack", Some("pack" | "recheck")) | ("directory.retire", Some("retire")) => {
            let checkout = output(steps, "read-host-checkout", "archive.checkout.read", node)?;
            if checkout["source"] != spec["input"]["source"] || !identity(&checkout["identity"]) {
                return Err(invalid());
            }
            let field = if step.action == "archive.pack" {
                "source_identity"
            } else {
                output(steps, "recheck-host-checkout", "archive.pack", node)?;
                let retained = output(
                    steps,
                    "prepare-retained-checkout",
                    "directory.create.private",
                    node,
                )?;
                if !identity(&retained) {
                    return Err(invalid());
                }
                spec["input"]["destination_parent"] = retained;
                "identity"
            };
            spec["input"][field] = checkout["identity"].clone();
        }
        ("directory.create.private", Some("retention-root")) => {
            let parent = output(steps, "read-retirement-parent", "directory.read", node)?;
            if parent["state"] != "present" || !identity(&parent["identity"]) {
                return Err(invalid());
            }
            spec["input"]["parent_identity"] = parent["identity"].clone();
        }
        ("file.create_if_absent", Some("retention-receipt")) => {
            let path = spec["input"]["path"]
                .as_str()
                .and_then(|path| path.strip_suffix("/retained.json"))
                .ok_or_else(invalid)?;
            let prepared = steps
                .iter()
                .find(|step| {
                    step.name == "prepare-retained-checkout"
                        && step.node_id == node
                        && step.action == "directory.create.private"
                        && step.status == "done"
                })
                .and_then(|step| step.done_ms)
                .ok_or_else(invalid)?;
            let timestamp = engine::zulu(prepared);
            if timestamp.is_empty() {
                return Err(invalid());
            }
            let receipt = json!({"retained_git_path":path, "retained_git_at":timestamp});
            spec["input"]["content"] = json!({"blob":{"content":format!("{receipt}\n")}});
        }
        ("archive.unpack.new", Some("unpack")) => {
            let archive = output(steps, "pack-host-checkout", "archive.pack", node)?;
            if archive["archive"] != spec["input"]["archive"] || !digest(&archive["sha256"]) {
                return Err(invalid());
            }
            spec["input"]["sha256"] = archive["sha256"].clone();
        }
        ("archive.pack", Some("runtime-pack")) => {
            let source = output(
                steps,
                "read-migration-runtime-source",
                "directory.read",
                node,
            )?;
            if source["state"] != "present" || !identity(&source["identity"]) {
                return Err(invalid());
            }
            spec["input"]["source_identity"] = source["identity"].clone();
        }
        ("archive.unpack.new", Some("runtime-unpack")) => {
            let archive = output(steps, "pack-migration-runtime", "archive.pack", node)?;
            if archive["archive"] != spec["input"]["archive"] || !digest(&archive["sha256"]) {
                return Err(invalid());
            }
            spec["input"]["sha256"] = archive["sha256"].clone();
        }
        ("ca.trust.ensure", Some("trust-bundle")) => {
            let binding = spec["binding"].as_str().ok_or_else(invalid)?;
            let read = output(steps, binding, "file.read", node)?;
            if read["state"] != "present" || read["type"] != "file" || !digest(&read["sha256"]) {
                return Err(invalid());
            }
            spec["input"]["from_sha256"] = read["sha256"].clone();
        }
        ("file.ensure", Some("seed-manifest")) => {
            let manifest = seed_manifest(&spec["manifest"], steps, node)?;
            spec["input"]["content"] = json!({"blob":{"content":format!("{}\n", manifest)}});
        }
        ("file.delete_if_digest", Some("retire-unit")) => {
            let unit = output(steps, "read-migration-host-unit-file", "file.read", node)?;
            if unit["state"] != "present" || unit["type"] != "file" || !digest(&unit["sha256"]) {
                return Err(invalid());
            }
            spec["input"]["sha256"] = unit["sha256"].clone();
        }
        ("directory.discard", Some("discard-stage" | "runtime-discard" | "discard-retention")) => {
            let name = match spec["migrate"].as_str() {
                Some("runtime-discard") => "create-migration-runtime-stage",
                Some("discard-retention") => "prepare-retained-checkout",
                _ => "stage-checkout-archive",
            };
            let stage = output(steps, name, "directory.create.private", node)?;
            if !identity(&stage) {
                return Err(invalid());
            }
            spec["input"]["identity"] = stage;
        }
        ("git.worktree.read", Some("guest-git")) => {
            spec["git_evidence"] = output(steps, "read-host-git", "git.worktree.read", node)?;
        }
        ("incus.snapshot.ensure", Some("seed-create"))
        | ("incus.instance.read", Some("seed-read")) => {
            let verified = output(steps, "read-guest-git", "git.worktree.read", node)?;
            let head = commit(&verified["head"]).ok_or_else(invalid)?;
            let seed = json!(format!("seed-{head}"));
            if step.action == "incus.snapshot.ensure" {
                spec["input"]["name"] = seed;
            } else {
                spec["seed_name"] = seed;
            }
        }
        ("incus.image.read", Some("image"))
        | ("archive.checkout.read", Some("checkout"))
        | ("directory.read", Some("runtime-source" | "retention-parent"))
        | ("file.read", Some("seed-inventory" | "seed-material"))
        | ("systemd.unit.read", Some("boot-systemd"))
        | ("git.worktree.read", Some("source-git"))
        | ("incus.instance.read", Some("guest-owned"))
        | ("directory.create.private", Some("stage")) => {}
        (_, Some(_)) => return Err(invalid()),
        (_, None) => {}
    }
    Ok(())
}

pub(in crate::families) fn seed_inventory(stdout: &str) -> Option<String> {
    let value: Value = serde_json::from_str(stdout).ok()?;
    if value["state"] == "absent" {
        return Some("[]".to_owned());
    }
    if value["state"] != "present"
        || value["type"] != "directory"
        || value["listing"]["state"] != "names"
        || value["listing"]["truncated"] != false
    {
        return None;
    }
    let names = value["listing"]["names"].as_array()?;
    names
        .iter()
        .all(|name| name.as_str().is_some())
        .then(|| json!(names).to_string())
}

fn object(value: &Value) -> laravel::Result<&Map<String, Value>> {
    value
        .as_object()
        .or_else(|| {
            static EMPTY: std::sync::LazyLock<Map<String, Value>> =
                std::sync::LazyLock::new(Map::new);
            value
                .as_array()
                .is_some_and(Vec::is_empty)
                .then_some(&*EMPTY)
        })
        .ok_or_else(invalid)
}

fn seed_material(names: &Value, steps: &[StepRow], node: i64) -> laravel::Result<String> {
    let mut bytes = Vec::new();
    let mut revision = None;
    for (index, name) in names.as_array().ok_or_else(invalid)?.iter().enumerate() {
        let value = output(steps, name.as_str().ok_or_else(invalid)?, "file.read", node)?;
        let size = value["size"].as_u64().ok_or_else(invalid)?;
        let digest = value["sha256"].as_str().ok_or_else(invalid)?;
        if revision.get_or_insert((size, digest.to_owned())) != &(size, digest.to_owned())
            || value["content"]["offset"] != json!(index * 32768)
        {
            return Err(invalid());
        }
        let content = value["content"]["base64"].as_str().ok_or_else(invalid)?;
        let part = base64::engine::general_purpose::STANDARD
            .decode(content)
            .map_err(|_| invalid())?;
        if value["content"]["length"] != json!(part.len()) || part.len() > 32768 {
            return Err(invalid());
        }
        bytes.extend(part);
    }
    let (size, sha256) = revision.ok_or_else(invalid)?;
    if bytes.len() as u64 != size || hex::encode(Sha256::digest(&bytes)) != sha256 {
        return Err(invalid());
    }
    String::from_utf8(bytes).map_err(|_| invalid())
}

fn seed_manifest(plan: &Value, steps: &[StepRow], node: i64) -> laravel::Result<Value> {
    let mut bundles = Map::new();
    for (path, reads) in object(&plan["bundles"])? {
        let content = seed_material(reads, steps, node)?;
        let fingerprints: BTreeSet<_> = content
            .split("-----BEGIN CERTIFICATE-----")
            .skip(1)
            .filter_map(|cert| cert.split_once("-----END CERTIFICATE-----"))
            .map(|(body, _)| {
                hex::encode(Sha256::digest(
                    body.split_whitespace().collect::<String>().as_bytes(),
                ))
            })
            .collect();
        if fingerprints.is_empty() {
            return Err(invalid());
        }
        bundles.insert(path.clone(), json!(fingerprints));
    }
    let mut nss = Map::new();
    for (path, plan) in object(&plan["nss"])? {
        let content = seed_material(&plan["reads"], steps, node)?;
        nss.insert(
            path.clone(),
            json!({"version": plan["version"], "lines": content.lines().collect::<Vec<_>>()}),
        );
    }
    let mut units = Vec::new();
    for (path, step) in object(&plan["inventories"])? {
        let names = output(steps, step.as_str().ok_or_else(invalid)?, "file.read", node)?;
        for name in names.as_array().ok_or_else(invalid)? {
            let name = name.as_str().ok_or_else(invalid)?;
            if seed_unit(path, name) {
                units.push(format!("{path}/{name}"));
            }
        }
    }
    let links = object(&plan["links"])?;
    let folders = object(&plan["folders"])?;
    let agent_digest = folders.iter().next().map(|(folder, files)| {
        let prefix = format!("{folder}/");
        let links: Map<String, Value> = links
            .iter()
            .filter(|(_, target)| {
                target
                    .as_str()
                    .is_some_and(|target| target.starts_with(&prefix))
            })
            .map(|(path, target)| (path.clone(), target.clone()))
            .collect();
        let evidence = json!({"folder":folder,"files":files["files"],"links":links});
        hex::encode(Sha256::digest(evidence.to_string().as_bytes()))
    });
    Ok(
        json!({"version":1,"files":object(&plan["files"])?,"links":links,"folders":folders,"bundles":bundles,
        "nss":nss,"units":units,"workspace_clean":false,"agent_digest":agent_digest,"services_digest":Value::Null}),
    )
}

fn seed_unit(path: &str, name: &str) -> bool {
    let process = name.starts_with("orbit-process-") && name.ends_with(".service");
    let schedule = name.starts_with("orbit-schedule-");
    let service = name.starts_with("orbit-node-service-");
    match path {
        "/etc/systemd/system/multi-user.target.wants" => {
            name.starts_with("orbit-")
                && name.ends_with(".service")
                && name != "orbit-inner-fleet-tunnel.service"
        }
        "/etc/systemd/system" => {
            process
                || schedule && (name.ends_with(".service") || name.ends_with(".timer"))
                || service
        }
        "/etc/orbit/processes" => true,
        "/etc/systemd/system/sockets.target.wants" => service,
        "/etc/systemd/system/timers.target.wants" => schedule && name.ends_with(".timer"),
        "/etc/orbit/schedules" => name.ends_with(".sh") || name.ends_with(".complete"),
        _ => false,
    }
}

pub(in crate::families) fn git_evidence(
    step: &StepRow,
    spec: &Value,
    stdout: &str,
) -> laravel::Result<String> {
    let value: Value = serde_json::from_str(stdout).map_err(|_| invalid())?;
    let head = commit(&value["head"]).ok_or_else(invalid)?;
    if step.action != "git.worktree.read"
        || value["state"] != "present"
        || value["branch"] != spec["branch"]
        || value["modified"]["truncated"] != false
        || value["untracked"]["truncated"] != false
        || !value["heads"].is_object()
        || !value["stashes"].is_array()
    {
        return Err(invalid());
    }
    let fields = [
        "head",
        "branch",
        "heads",
        "stashes",
        "staged",
        "unstaged",
        "unmerged",
        "modified",
        "untracked",
    ];
    let comparison: Vec<_> = fields.iter().map(|key| &value[*key]).collect();
    let revision = hex::encode(Sha256::digest(
        serde_json::to_vec(&comparison).map_err(|_| invalid())?,
    ));
    let result = json!({"head": head, "revision_sha256": revision});
    if spec["migrate"] == "guest-git" && spec["git_evidence"] != result {
        return Err(invalid());
    }
    Ok(result.to_string())
}

pub(in crate::families) fn seed_evidence(spec: &Value, stdout: &str) -> Option<String> {
    let value: Value = serde_json::from_str(stdout).ok()?;
    let snapshots = value["snapshots"].as_array()?;
    let [seed] = snapshots.as_slice() else {
        return None;
    };
    if value["state"] != "present"
        || value["status"] != "Running"
        || seed["name"] != spec["seed_name"]
    {
        return None;
    }
    let created = seed["created_at"]
        .as_str()
        .filter(|stamp| !stamp.is_empty() && stamp.len() <= 64)?;
    Some(json!({"name": seed["name"], "created_at": created}).to_string())
}

pub(in crate::families) fn guest_owned(spec: &Value, stdout: &str) -> bool {
    serde_json::from_str::<Value>(stdout).is_ok_and(|guest| {
        guest["state"] == "present"
            && guest["config"]["user.creation_identity"].as_str().is_some()
            && guest["config"]["user.creation_identity"] == spec["identity"]
    })
}

pub(in crate::families) fn report(
    input: &Value,
    steps: &[StepRow],
    succeeded: bool,
    node: i64,
) -> laravel::Result<Value> {
    let done = |name| {
        steps
            .iter()
            .any(|step| step.name == name && step.status == "done")
    };
    let path = &input["rust_migrate_retained_checkout"];
    let moved = done("retire-host-checkout");
    let ready = done("read-first-seed")
        && done("probe-migrated-route")
        && done("verify-migrated-guest-process");
    let restored = done("verify-migration-restored");
    if succeeded && (!moved || !ready || restored) {
        return Err(invalid());
    }
    let mut result = json!({"instance_id":input["instance_id"], "ready":ready, "moved":moved, "restored":restored});
    if moved {
        let output = output(steps, "read-guest-git", "git.worktree.read", node)?;
        result["commit"] = json!(commit(&output["head"]).ok_or_else(invalid)?);
        result["retained_git_path"] = json!(path.as_str().ok_or_else(invalid)?);
    }
    Ok(result)
}

pub(in crate::families) fn recheck(
    step: &StepRow,
    input: &Value,
    stdout: &str,
    steps: &[StepRow],
) -> bool {
    let Ok(original) = output(steps, "pack-host-checkout", "archive.pack", step.node_id) else {
        return false;
    };
    if !evidence("pack", input, stdout) {
        return false;
    }
    serde_json::from_str::<Value>(stdout).is_ok_and(|new| {
        new["archive"] == original["archive"]
            && new["sha256"] == original["sha256"]
            && new["bytes"] == original["bytes"]
    })
}

pub(in crate::families) fn evidence(phase: &str, input: &Value, stdout: &str) -> bool {
    serde_json::from_str::<Value>(stdout).is_ok_and(|value| match phase {
        "image" => value["alias"] == input["alias"] && digest(&value["fingerprint"]),
        "checkout" => input["source"].as_str().is_some_and(|source| {
            let git = format!("{source}/.git");
            value["source"] == source
                && value["git_dir"] == git
                && value["common_dir"] == git
                && identity(&value["identity"])
        }),
        "runtime-source" | "retention-parent" => {
            value["state"] == "present" && identity(&value["identity"])
        }
        "stage" | "retention-root" => identity(&value),
        "pack" | "runtime-pack" => {
            value["archive"] == input["archive"]
                && digest(&value["sha256"])
                && value["bytes"]
                    .as_u64()
                    .is_some_and(|bytes| (1..=16 << 30).contains(&bytes))
        }
        "unpack" | "runtime-unpack" => {
            value["path"] == input["destination"] && identity(&value["identity"])
        }
        _ => false,
    })
}

crate::families::engine_handler!(HANDLER);
crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_seed_is_named_from_the_verified_guest_commit_and_read_back() {
        let head = "b".repeat(40);
        let verified = step(
            "read-guest-git",
            "git.worktree.read",
            Some(json!({"head": head}).to_string()),
        );
        let order = step("create-first-seed", "incus.snapshot.ensure", None);
        let mut spec =
            json!({"migrate":"seed-create","input":{"project":"copies","instance":"copy-1"}});
        resolve(&order, &mut spec, &[verified]).unwrap();
        let name = format!("seed-{head}");
        assert_eq!(spec["input"]["name"], name);
        let spec = json!({"seed_name":name});
        let receipt = json!({"state":"present","status":"Running","snapshots":[{"name":name,"created_at":"2026-12-03T02:05:00Z"}]});
        assert!(seed_evidence(&spec, &receipt.to_string()).is_some());
        assert!(seed_evidence(&json!({"seed_name":"seed-other"}), &receipt.to_string()).is_none());
    }

    fn step(name: &str, action: &str, stdout: Option<String>) -> StepRow {
        StepRow {
            id: 1,
            name: name.into(),
            node_id: 2,
            action: action.into(),
            target: "2".into(),
            after: "[]".into(),
            status: "done".into(),
            sends: 1,
            budget_ms: 10_000,
            resend_ms: 1_000,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: None,
            output: stdout,
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    #[test]
    fn a_restored_host_process_counts_only_once_it_stays_up() {
        let mut stop = step("stop-migration-host-process", "systemd.unit.ensure", None);
        stop.first_order_expires_ms = Some(1);
        let restored = [
            stop,
            step("verify-restored-host-process", "systemd.unit.read", None),
            step(
                "verify-migration-guest-removed",
                "incus.instance.read",
                None,
            ),
            step("release-migration-acl", "incus.network_acl.ensure", None),
        ];
        // A plan bound before the stability pair has no stable step.
        assert!(recovery_ready(&restored));
        let mut stable = step(
            "verify-restored-host-process-stable",
            "systemd.unit.read",
            None,
        );
        for (status, ready) in [("failed", false), ("pending", false), ("done", true)] {
            stable.status = status.into();
            let mut steps = restored.to_vec();
            steps.push(stable.clone());
            assert_eq!(recovery_ready(&steps), ready, "{status}");
        }
        // A host Process that was never stopped needs no restored read.
        let mut unsent = restored.to_vec();
        unsent[0].first_order_expires_ms = None;
        unsent[1].status = "failed".into();
        stable.status = "failed".into();
        unsent.push(stable);
        assert!(recovery_ready(&unsent));
    }

    #[test]
    fn git_verification_records_only_the_commit_and_a_digest_and_refuses_drift() {
        let git = step("read-host-git", "git.worktree.read", None);
        let source = json!({"migrate":"source-git","branch":"main"});
        let mut state = json!({
            "state":"present","head":"a".repeat(40),"branch":"main",
            "heads":{"refs/heads/main":"a".repeat(40)},
            "stashes":[{"commit":"b".repeat(40),"label":"fixture stash label"}],
            "staged":1,"unstaged":0,"unmerged":0,
            "modified":{"count":1,"paths":["staged"],"truncated":false},
            "untracked":{"count":1,"paths":["untracked"],"truncated":false},
            "worktree":"/host"
        });
        let sealed = git_evidence(&git, &source, &state.to_string()).unwrap();
        assert!(!sealed.contains("fixture stash label"));
        let target = json!({"migrate":"guest-git","branch":"main",
            "git_evidence":serde_json::from_str::<Value>(&sealed).unwrap()});
        state["worktree"] = json!("/guest");
        assert_eq!(
            git_evidence(&git, &target, &state.to_string()).unwrap(),
            sealed
        );
        state["staged"] = json!(0);
        assert!(git_evidence(&git, &target, &state.to_string()).is_err());
    }

    #[test]
    fn retirement_recheck_compares_original_digest_size_and_archive_path() {
        let archive = "/var/tmp/private/checkout.tar";
        let initial = json!({"archive":archive,"sha256":"a".repeat(64),"bytes":512,"changes":1});
        let original = step(
            "pack-host-checkout",
            "archive.pack",
            Some(initial.to_string()),
        );
        let recheck_step = step("recheck-host-checkout", "archive.pack", None);
        let input = json!({"archive":archive});
        let current = json!({"archive":archive,"sha256":"a".repeat(64),"bytes":512,"changes":0});
        assert!(recheck(
            &recheck_step,
            &input,
            &current.to_string(),
            std::slice::from_ref(&original)
        ));
        let changed = json!({"archive":archive,"sha256":"b".repeat(64),"bytes":512,"changes":1});
        assert!(!recheck(
            &recheck_step,
            &input,
            &changed.to_string(),
            &[original]
        ));
    }
}
