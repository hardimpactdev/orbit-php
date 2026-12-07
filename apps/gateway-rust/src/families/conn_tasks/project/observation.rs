//! Read a Project's watched pull requests and prepare its findings publication before taking the writer.

use futures_util::{StreamExt as _, stream};
use laravel::db::AnyTransaction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Snapshot, blob_sha,
    detect::run::{Admitted, Prepared, SCAN_FAILED, Scan},
    repository_identity,
};

crate::families::local_plan!("project.observe");

#[derive(Deserialize)]
pub(super) struct ObserveIntent {
    pub project: Snapshot,
    groups: Vec<ObserveGroup>,
    pr_urls: Vec<String>,
}

#[derive(Deserialize)]
struct ObserveGroup {
    id: i64,
    project_id: i64,
    status: String,
    pr_url: Option<String>,
    watched_pr_url: Option<String>,
    watched_pr_state: Option<String>,
    maintenance: Option<Value>,
}

fn ended(status: &str) -> bool {
    matches!(status, "completed" | "cancelled" | "failed")
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum PullState {
    Open,
    Closed,
    Merged,
}

impl PullState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
        }
    }
}

pub(super) struct PullReading {
    number: i64,
    state: PullState,
    head: String,
}

#[cfg(test)]
pub(super) fn closed_reading(number: i64, head: String) -> PullReading {
    PullReading {
        number,
        state: PullState::Closed,
        head,
    }
}

#[derive(Deserialize)]
struct ForgePull {
    number: i64,
    html_url: String,
    state: String,
    merged: bool,
    head: ForgeHead,
}

#[derive(Deserialize)]
struct ForgeHead {
    sha: String,
}

fn pull_number(url: &str, repository: &str) -> Option<i64> {
    let (repo, number) = url
        .strip_prefix("https://github.com/")?
        .rsplit_once("/pull/")?;
    if !repo.eq_ignore_ascii_case(repository)
        || number.is_empty()
        || number.len() > 10
        || number.starts_with('0')
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    number.parse().ok()
}

fn reading(body: &[u8], repository: &str, number: i64) -> Option<PullReading> {
    let pull: ForgePull = serde_json::from_slice(body).ok()?;
    if pull.number != number
        || pull_number(&pull.html_url, repository) != Some(number)
        || !blob_sha(&pull.head.sha)
    {
        return None;
    }
    let state = match (pull.state.as_str(), pull.merged) {
        ("open", false) => PullState::Open,
        ("closed", false) => PullState::Closed,
        ("closed", true) => PullState::Merged,
        _ => return None,
    };
    Some(PullReading {
        number,
        state,
        head: pull.head.sha,
    })
}

impl ObserveIntent {
    fn pulls(&self, repository: &str) -> Option<Vec<i64>> {
        if self.pr_urls.len() > 128
            || self
                .groups
                .iter()
                .any(|group| group.project_id != self.project.id)
        {
            return None;
        }
        let mut urls = Vec::new();
        for group in self.groups.iter().filter(|group| !ended(&group.status)) {
            for url in [&group.pr_url, &group.watched_pr_url].into_iter().flatten() {
                if !url.is_empty() && !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }
        if !urls.into_iter().eq(self.pr_urls.iter()) {
            return None;
        }
        self.pr_urls
            .iter()
            .map(|url| pull_number(url, repository))
            .collect()
    }
}

pub(super) struct PreparedObservation {
    pub intent: ObserveIntent,
    pub readings: Vec<PullReading>,
    pub findings: Prepared,
}

pub(super) async fn run(
    intent: ObserveIntent,
    now: i64,
) -> laravel::Result<Result<PreparedObservation, &'static str>> {
    let Some(repository) = repository_identity(&intent.project.repository) else {
        return Ok(Err(super::detect::run::NOT_CONFIGURED));
    };
    let Some(pulls) = intent.pulls(&repository) else {
        return Ok(Err("operation.result_invalid"));
    };
    let admitted = Admitted::from(&intent.project);
    let scan = match Scan::start(&admitted, !pulls.is_empty(), now).await? {
        Ok(scan) => scan,
        Err(code) => return Ok(Err(code)),
    };
    let readings: Vec<Option<PullReading>> = stream::iter(pulls)
        .map(|number| {
            let scan = &scan;
            let repository = repository.as_str();
            async move { reading(&scan.pull(number).await?, repository, number) }
        })
        .buffered(8)
        .collect()
        .await;
    let Some(readings) = readings.into_iter().collect::<Option<Vec<_>>>() else {
        return Ok(Err(SCAN_FAILED));
    };
    let findings = match scan.inspect(&admitted, false, now).await? {
        Ok(findings) => findings,
        Err(code) => return Ok(Err(code)),
    };
    Ok(Ok(PreparedObservation {
        intent,
        readings,
        findings,
    }))
}

#[derive(Serialize)]
struct Observation<'a> {
    group_id: i64,
    url: &'a str,
    state: PullState,
    head: &'a str,
}

#[derive(laravel::db::FromRow)]
struct LiveGroup {
    status: String,
    watched_pr_url: Option<String>,
    watched_pr_number: Option<i64>,
    watched_pr_state: Option<String>,
    maintenance: Option<String>,
}

impl PreparedObservation {
    pub(super) async fn apply(
        &self,
        tx: &mut AnyTransaction<'_>,
        id: i64,
        node_id: i64,
        matches: bool,
        now: &str,
    ) -> laravel::Result<Value> {
        let project_id = self.intent.project.id;
        let mut observations = Vec::new();
        for (pull, url) in self.readings.iter().zip(&self.intent.pr_urls) {
            for group in self.intent.groups.iter().filter(|group| {
                !ended(&group.status)
                    && (group.pr_url.as_ref() == Some(url)
                        || group.watched_pr_url.as_ref() == Some(url))
            }) {
                observations.push(Observation {
                    group_id: group.id,
                    url,
                    state: pull.state,
                    head: &pull.head,
                });
                if matches {
                    apply_reading(tx, id, node_id, project_id, group, url, pull, now).await?;
                }
            }
        }
        let mut resume_group_ids = Vec::new();
        if matches {
            for group in self.intent.groups.iter().filter(|group| {
                group
                    .maintenance
                    .as_ref()
                    .is_some_and(|maintenance| maintenance["admission_pending"] == true)
            }) {
                if request_resume(tx, group, id, now).await? {
                    resume_group_ids.push(group.id);
                }
            }
            super::detect::write::publish_observation(tx, project_id, &self.findings, now).await?;
        }
        Ok(json!({
            "project_id": project_id, "observations": observations, "resume_group_ids": resume_group_ids, "requests": []
        }))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The write binds the operation, project, group and exact reading"
)]
async fn apply_reading(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node_id: i64,
    project_id: i64,
    group: &ObserveGroup,
    url: &str,
    pull: &PullReading,
    now: &str,
) -> laravel::Result<()> {
    let Some(live) = tx
        .query("select status, watched_pr_url, watched_pr_number, watched_pr_state, maintenance from tasks
            where id = ? and project_id = ? and parent_id is null")
        .bind(group.id).bind(project_id).select_one_as::<LiveGroup>().await?
    else {
        return Ok(());
    };
    let maintenance: Option<Value> = live
        .maintenance
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    if ended(&live.status)
        || live.watched_pr_url.as_deref() != Some(url)
        || live.watched_pr_url != group.watched_pr_url
        || live.watched_pr_state != group.watched_pr_state
        || maintenance != group.maintenance
    {
        return Ok(());
    }
    let state = pull.state.as_str();
    if live.watched_pr_number != Some(pull.number)
        || live.watched_pr_state.as_deref() != Some(state)
    {
        tx.query("update tasks set watched_pr_number = ?, watched_pr_state = ?, updated_at = ? where id = ?")
            .bind(pull.number).bind(state).bind(now).bind(group.id).statement().await?;
    }
    if pull.state != PullState::Open
        && let Some(maintenance) = maintenance
    {
        super::super::tasks_maintenance_finish::apply(
            tx,
            group.id,
            project_id,
            node_id,
            id,
            url,
            state,
            &maintenance,
            now,
        )
        .await?;
    }
    Ok(())
}

async fn request_resume(
    tx: &mut AnyTransaction<'_>,
    group: &ObserveGroup,
    id: i64,
    now: &str,
) -> laravel::Result<bool> {
    let Some((maintenance,)) = tx
        .query(
            "select maintenance from tasks where id = ? and project_id = ? and parent_id is null
            and status = 'todo' and taskable_id is null and not assistance_requested
            and (watched_pr_completion is null or watched_pr_completion not in ('merged', 'closed'))
            and json_type(maintenance, '$.admission_pending') = 'true'
            and json_extract(maintenance, '$.observe_resume_id') is null",
        )
        .bind(group.id)
        .bind(group.project_id)
        .select_one_as::<(String,)>()
        .await?
    else {
        return Ok(false);
    };
    if Some(serde_json::from_str::<Value>(&maintenance)?) != group.maintenance {
        return Ok(false);
    }
    tx.query("update tasks set maintenance = json_set(maintenance, '$.observe_resume_id', ?), updated_at = ? where id = ?")
        .bind(id).bind(now).bind(group.id).statement().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::DatabaseManager,
    };

    #[tokio::test]
    async fn capacity_wait_does_not_restore_a_consumed_resume_request() -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query("create table tasks (id integer primary key, project_id integer, parent_id integer,
            status text, taskable_id integer, assistance_requested integer, watched_pr_completion text,
            capacity_wait_reason text, maintenance text, updated_at text)")
            .statement()
            .await?;
        let pending = json!({"admission_pending": true});
        let group = ObserveGroup {
            id: 5,
            project_id: 32,
            status: "todo".into(),
            pr_url: None,
            watched_pr_url: None,
            watched_pr_state: None,
            maintenance: Some(json!({"admission_pending": true, "observe_resume_id": 41})),
        };
        // The minute sweep consumed 41 and the group still waits for capacity.
        tx.query("insert into tasks (id, project_id, status, assistance_requested, capacity_wait_reason, maintenance, updated_at)
            values (5, 32, 'todo', 0, 'No capacity', ?, 'swept')")
            .bind(pending.to_string())
            .statement()
            .await?;

        assert!(!request_resume(&mut tx, &group, 42, "observed").await?);
        let row: (String, String, String) = tx
            .query("select maintenance, capacity_wait_reason, updated_at from tasks where id = 5")
            .select_one_as()
            .await?
            .unwrap();
        assert_eq!(
            row,
            (pending.to_string(), "No capacity".into(), "swept".into())
        );
        Ok(())
    }

    #[test]
    fn only_a_pull_url_of_the_admitted_repository_matches() {
        for (url, expected) in [
            (
                "https://github.com/orbit--proof/detect-fixture/pull/42",
                Some(42),
            ),
            (
                "https://github.com/Orbit--Proof/Detect-Fixture/pull/1",
                Some(1),
            ),
            ("https://github.com/orbit--proof/foreign/pull/42", None),
            (
                "https://github.com/orbit--proof/detect-fixture/pull/0",
                None,
            ),
            (
                "https://github.com/orbit--proof/detect-fixture/pull/012",
                None,
            ),
            (
                "https://github.com/orbit--proof/detect-fixture/pull/12345678901",
                None,
            ),
            (
                "https://github.com/orbit--proof/detect-fixture/pull/42?x=1",
                None,
            ),
            ("https://github.com/orbit--proof/detect-fixture/pull/", None),
            (
                "http://github.com/orbit--proof/detect-fixture/pull/42",
                None,
            ),
        ] {
            assert_eq!(
                pull_number(url, "orbit--proof/detect-fixture"),
                expected,
                "{url}"
            );
        }
    }
}
