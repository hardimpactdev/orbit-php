//! Gateway-local Project operation decisions and SQLite projection.

mod admission;
#[allow(
    dead_code,
    reason = "The project.detect plan wires the inspection library in (project.detect PR 3)"
)]
mod detect;
mod forge;
mod merge_admission;
mod observation;
mod settlement;

use laravel::time::{Timestamp, ToSpan, tz::TimeZone};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) fn register(routing: &mut laravel::routing::Routing) {
    routing.api(|route| {
        route.post("/v1/projects/{project}/pr-merge", merge_admission::merge);
        route.post(
            "/v1/projects/{project}/maintenance/inspect",
            admission::inspect,
        );
        route.post(
            "/v1/projects/{project}/maintenance/routine",
            admission::routine,
        );
    });
}

pub(crate) const LOCAL_PLANS: &[&str] = &[
    "project.detect",
    "project.observe",
    "project.pr_merge",
    "project.routine",
];

pub(super) const ENGINE_HANDLER: super::super::EngineHandler = super::super::EngineHandler {
    supports: |kind| LOCAL_PLANS.contains(&kind),
    advance: |id, deadline| Box::pin(settlement::advance(id, deadline)),
    // These plans have no machine steps.
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

const POLICY: &str = include_str!(
    "../../../../../swamp/extensions/behaviors/operations/project-maintenance/projects.json"
);

#[derive(Clone, Deserialize, PartialEq)]
struct Snapshot {
    id: i64,
    repository: String,
    default_branch: String,
    check: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PolicyEntry {
    project_id: i64,
    repository: String,
    default_branch: String,
    check: String,
}

fn repository_identity(repository: &str) -> Option<String> {
    let path = repository
        .strip_prefix("https://github.com/")
        .or_else(|| repository.strip_prefix("git@github.com:"))?;
    let path = path.strip_suffix(".git").unwrap_or(path).to_lowercase();
    let (owner, repo) = path.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    };
    (path.len() <= 501 && valid(owner) && valid(repo)).then_some(path)
}

#[derive(Deserialize)]
struct Group {
    project_id: i64,
    brief: Option<String>,
    status: String,
    taskable_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutineIntent {
    project: Snapshot,
    groups: Vec<Group>,
    admitted_at: String,
}

fn configured(project: &Snapshot) -> Option<()> {
    let policy = serde_json::from_str::<Vec<PolicyEntry>>(POLICY)
        .expect("checked-in Project policy")
        .into_iter()
        .find(|entry| entry.project_id == project.id)?;
    (policy.default_branch == project.default_branch
        && policy.check == project.check
        && repository_identity(&policy.repository)? == repository_identity(&project.repository)?)
    .then_some(())
}

fn routine_slot(
    project: &Snapshot,
    groups: &[Group],
    admitted: Timestamp,
) -> Option<(String, bool, bool)> {
    configured(project)?;
    let date = TimeZone::UTC.to_datetime(admitted).date();
    let monday = date
        .checked_sub(i64::from(date.weekday().to_monday_zero_offset()).days())
        .ok()?;
    let key = format!("{}-routine-{monday}", project.id);
    let marker = format!("Swamp schedule: {key}");
    let mut completed = false;
    let mut blocked = false;
    for group in groups.iter().filter(|group| group.project_id == project.id) {
        if group
            .brief
            .as_deref()
            .is_some_and(|brief| brief.lines().any(|line| line == marker))
        {
            completed |= group.status == "completed";
        } else {
            blocked |= !matches!(group.status.as_str(), "completed" | "cancelled" | "failed")
                || group.taskable_id.is_some();
        }
    }
    Some((key, completed, blocked))
}

fn routine_capture(intent: RoutineIntent) -> Option<Value> {
    if !intent.admitted_at.ends_with('Z') {
        return None;
    }
    let admitted: Timestamp = intent.admitted_at.parse().ok()?;
    let (key, completed, blocked) = routine_slot(&intent.project, &intent.groups, admitted)?;
    (completed || blocked).then(|| {
        json!({"maintenance": {
            "project_id": intent.project.id,
            "key": key,
            "requests": [],
            "blocked": if blocked { vec!["project_has_unfinished_work"] } else { vec![] }
        }})
    })
}

fn object_sha(sha: &str) -> bool {
    sha.len() == 40 && lowercase_hex(sha)
}

fn blob_sha(sha: &str) -> bool {
    (40..=64).contains(&sha.len()) && lowercase_hex(sha)
}

fn lowercase_hex(sha: &str) -> bool {
    sha.bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

crate::families::engine_handler!(ENGINE_HANDLER);

#[cfg(test)]
mod tests {
    use super::*;

    fn routine_fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../../swamp/project/routine/fulfilled-slot.json"
        ))
        .unwrap()
    }

    #[test]
    fn fulfilled_slot_matches_stock_selector() {
        let capture = routine_capture(serde_json::from_value(routine_fixture()).unwrap());
        let expected = json!({"maintenance": {
            "project_id": 32, "key": "32-routine-2026-11-16", "requests": [], "blocked": []
        }});
        assert_eq!(capture, Some(expected.clone()));
        if let Some(path) = std::env::var_os("ORBIT_PROJECT_ROUTINE_STOCK_CAPTURE") {
            let stock: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(stock, expected);
        }
    }

    #[test]
    fn same_group_must_be_completed_for_the_captured_week() {
        let mut fixture = routine_fixture();
        fixture["admitted_at"] = json!("2026-11-23T00:00:00Z");
        assert!(routine_capture(serde_json::from_value(fixture).unwrap()).is_none());

        let mut fixture = routine_fixture();
        fixture["groups"][0]["status"] = json!("cancelled");
        assert!(routine_capture(serde_json::from_value(fixture).unwrap()).is_none());
    }
}
