//! The package group request of an inspection with targets (slice B): the request the TypeScript `updates` step built over
//! `batchReceipt` (swamp/extensions/behaviors/_lib/project_schedule.ts). Existing groups carry its `Swamp schedule:` line,
//! so the key, brief and deliverables must match the TypeScript byte for byte; the differential corpus checks the whole
//! request (`corpus/requests.json`).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::policy::DependencyProject;
use super::updates::UpdateTarget;

const TITLE: &str = "Update all eligible dependency majors and advisory fixes";

/// `scheduleMarker`: the standalone line that names the batch in its task brief.
pub(crate) fn schedule_marker(key: &str) -> String {
    format!("Swamp schedule: {key}")
}

/// `matchesScheduleBrief`: a group's brief is this request's when it equals it or holds its schedule line.
pub(crate) fn matches_schedule_brief(brief: &str, key: &str, expected: &str) -> bool {
    if brief == expected {
        return true;
    }
    let marker = schedule_marker(key);
    brief
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .any(|line| line == marker)
}

/// `canonical` (canonical_json.ts): sorted keys, no spaces, `JSON.stringify` scalars.
fn canonical(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            // JavaScript sorts by UTF-16 code units; every key here is ASCII, where that is byte order.
            keys.sort();
            format!(
                "{{{}}}",
                keys.iter()
                    .map(|key| format!(
                        "{}:{}",
                        Value::String((*key).clone()),
                        canonical(&map[*key])
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        scalar => scalar.to_string(),
    }
}

/// `taskDeliverables(project, "package", targets)`.
fn deliverables(check: &str, targets: &[UpdateTarget]) -> Vec<Value> {
    let mut deliverables = vec![
        json!({"id": "project-check", "type": "command",
            "description": "Pass the configured project check in the task checkout.", "command": check, "directory": "."}),
        json!({"id": "package", "type": "review",
            "description": "Record Swamp maintenance workflow and worker execution evidence, the passed Gateway handoff check, dependency PR or no-change result, and worker departure when the group ends."}),
    ];
    if !targets.is_empty() {
        let mut locks: Vec<String> = Vec::new();
        for target in targets {
            let names: &[&str] = if target.manager == "composer" {
                &["composer.lock"]
            } else {
                &[
                    "bun.lock",
                    "package-lock.json",
                    "npm-shrinkwrap.json",
                    "pnpm-lock.yaml",
                ]
            };
            for name in names {
                let lock = if target.path == "." {
                    (*name).to_owned()
                } else {
                    format!("{}/{name}", target.path)
                };
                if !locks.contains(&lock) {
                    locks.push(lock);
                }
            }
        }
        let path = if locks.len() == 1 {
            locks.remove(0)
        } else {
            format!("{{{}}}", locks.join(","))
        };
        deliverables.push(json!({"id": "dependency-lock", "type": "file",
            "description": "Record the selected project batch lockfile changes.", "path": path, "change": "modified"}));
    }
    deliverables
}

/// The `create_group` request for `targets` found at `commit`, or none without targets.
pub(crate) fn package_request(
    project: &DependencyProject,
    entry: &Value,
    commit: &str,
    targets: &[UpdateTarget],
) -> Option<Value> {
    if targets.is_empty() {
        return None;
    }
    let id = project.project_id;
    let targets_value = serde_json::to_value(targets).ok()?;
    let digest = Sha256::digest(canonical(&json!([id, commit, targets_value])).as_bytes());
    let key = format!("batch-{}", hex::encode(digest));
    let batch = format!("{id}-{commit}");
    let check = &project.check;
    let brief = [
        "**Problem:**".to_owned(),
        format!(
            "- Update all eligible dependency majors and advisory fixes for batch {batch} ({} target(s); 0 blocked finding(s) retained).",
            targets.len()
        ),
        String::new(),
        "**Expected outcome:**".to_owned(),
        format!("- Apply the entire admitted Swamp batch in one task copy and one PR. Pass {check}."),
        String::new(),
        "**Guardrails:**".to_owned(),
        "- Preserve unrelated constraints and release-age policy.".to_owned(),
        "- Gateway owns checks, repair and publication.".to_owned(),
        String::new(),
        format!("Batch: {batch}"),
        format!("Targets: {}", targets.len()),
        "Blocked findings retained: 0".to_owned(),
        format!("Check: {check}"),
        schedule_marker(&key),
    ]
    .join("\n");
    Some(json!({
        "action": "create_group",
        "project_id": id,
        "key": key,
        "input": {
            "project_id": id, "title": TITLE, "brief": brief, "status": "backlog", "orchestration": "external",
            "deliverables": deliverables(check, targets),
        },
        "maintenance": {"mode": "package", "project": parsed_entry(entry), "targets": targets_value, "source_commit": commit},
    }))
}

/// The policy entry as `DependencyProjectSchema.parse` returns it: its keys in schema order, with the schema's defaults.
pub(crate) fn parsed_entry(entry: &Value) -> Value {
    let mut out = Map::new();
    out.insert(
        "exceptions".into(),
        entry
            .get("exceptions")
            .cloned()
            .unwrap_or_else(|| json!({"schema": 1, "exceptions": []})),
    );
    if let Some(smoke) = entry.get("productionSmoke") {
        let mut smoke = smoke.clone();
        if let Some(fields) = smoke.as_object_mut() {
            let mut ordered = Map::new();
            for key in ["instance", "baseUrl", "workflow", "ref"] {
                if let Some(value) = fields.get(key) {
                    ordered.insert(key.into(), value.clone());
                }
            }
            ordered.insert(
                "timeoutSeconds".into(),
                fields.get("timeoutSeconds").cloned().unwrap_or(json!(600)),
            );
            smoke = Value::Object(ordered);
        }
        out.insert("productionSmoke".into(), smoke);
    }
    out.insert(
        "dependencyAutoMerge".into(),
        entry
            .get("dependencyAutoMerge")
            .cloned()
            .unwrap_or(json!(false)),
    );
    for key in ["projectId", "repository"] {
        out.insert(key.into(), entry[key].clone());
    }
    let mut worker = Map::new();
    for key in ["composerPaths", "jsPaths", "jsPackageManagers", "policy"] {
        if let Some(value) = entry["worker"].get(key) {
            worker.insert(key.into(), value.clone());
        }
    }
    out.insert("worker".into(), Value::Object(worker));
    for key in ["check", "defaultBranch"] {
        out.insert(key.into(), entry[key].clone());
    }
    Value::Object(out)
}
