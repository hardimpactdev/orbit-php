//! Join runner observations to the already ordered CI jobs in an admitted PHP snapshot.
use std::{collections::HashMap, net::SocketAddr};

use laravel::axum::{
    Extension, Json,
    body::to_bytes,
    extract::{ConnectInfo, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::firewall_ingress::PhpIngress;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    #[serde(rename = "generated_at")]
    _generated_at: String,
    #[serde(rename = "window_hours")]
    _window_hours: usize,
    nodes: Vec<Node>,
    #[serde(rename = "repositories")]
    _repositories: Vec<Value>,
    #[serde(rename = "github_error_code")]
    _github_error_code: Option<String>,
    #[serde(default, rename = "github_observed_at")]
    _github_observed_at: Option<String>,
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    node_id: i64,
    #[serde(rename = "node_name")]
    _node_name: String,
    #[serde(rename = "places")]
    _places: Value,
    #[serde(rename = "proof_copies")]
    _proof_copies: Vec<Value>,
    #[serde(rename = "resources")]
    _resources: Value,
    #[serde(rename = "runner_state")]
    _runner_state: Value,
    runners: Vec<Runner>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Runner {
    name: String,
    #[serde(rename = "state")]
    _state: String,
    #[serde(rename = "service")]
    _service: String,
    #[serde(rename = "busy")]
    _busy: bool,
    #[serde(rename = "version")]
    _version: Option<String>,
}

#[derive(Deserialize)]
struct Job {
    job_id: i64,
    repository: String,
    workflow: String,
    job: String,
    runner_name: Option<String>,
    status: String,
    conclusion: Option<String>,
    started_at: Option<String>,
    url: Option<String>,
    queue_wait_seconds: Option<i64>,
    run_seconds: Option<i64>,
}

#[derive(Default)]
struct Group<'a> {
    current: Option<&'a Job>,
    count: usize,
    failed: usize,
    wait: Vec<i64>,
    run: Vec<i64>,
}

impl Group<'_> {
    fn stats(&mut self) -> Option<Stats> {
        Some(Stats {
            jobs: self.count,
            failed: self.failed,
            busy_seconds: self
                .run
                .iter()
                .try_fold(0i64, |sum, &n| sum.checked_add(n))?,
            queue_wait_seconds_median: median(&mut self.wait)?,
            run_seconds_median: median(&mut self.run)?,
        })
    }
}

fn median(values: &mut [i64]) -> Option<Option<i64>> {
    if values.is_empty() {
        return Some(None);
    }
    values.sort_unstable();
    let middle = values.len() / 2;
    let value = if values.len().is_multiple_of(2) {
        values[middle - 1].checked_add(values[middle])? / 2
    } else {
        values[middle]
    };
    Some(Some(value))
}

#[derive(Clone, Copy, Default, Serialize)]
struct Stats {
    jobs: usize,
    failed: usize,
    queue_wait_seconds_median: Option<i64>,
    run_seconds_median: Option<i64>,
    busy_seconds: i64,
}

#[derive(Serialize)]
struct CurrentJob<'a> {
    job_id: i64,
    repository: &'a str,
    workflow: &'a str,
    job: &'a str,
    started_at: Option<&'a str>,
    url: Option<&'a str>,
}

impl<'a> From<&'a Job> for CurrentJob<'a> {
    fn from(job: &'a Job) -> Self {
        Self {
            job_id: job.job_id,
            repository: &job.repository,
            workflow: &job.workflow,
            job: &job.job,
            started_at: job.started_at.as_deref(),
            url: job.url.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct RunnerProjection<'a> {
    name: &'a str,
    current_job: Option<CurrentJob<'a>>,
    stats: Stats,
}

#[derive(Serialize)]
struct NodeProjection<'a> {
    node_id: i64,
    runners: Vec<RunnerProjection<'a>>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Answer<'a> {
    Report { nodes: Vec<NodeProjection<'a>> },
    InvalidRequest,
}

impl Snapshot {
    fn project(&self) -> Option<(Vec<NodeProjection<'_>>, usize)> {
        // Only names found on a Node need stats. Multiple Nodes can share one job projection.
        let mut groups: HashMap<&str, Group<'_>> = self
            .nodes
            .iter()
            .flat_map(|node| {
                node.runners
                    .iter()
                    .map(|runner| (runner.name.as_str(), Group::default()))
            })
            .collect();
        let mut visits = 0;
        if !groups.is_empty() {
            for job in &self.jobs {
                visits += 1;
                let Some(group) = job
                    .runner_name
                    .as_deref()
                    .and_then(|name| groups.get_mut(name))
                else {
                    continue;
                };
                match job.status.as_str() {
                    "in_progress" => {
                        group.current.get_or_insert(job);
                    }
                    "completed" => {
                        group.count += 1;
                        if matches!(
                            job.conclusion.as_deref(),
                            Some("failure" | "timed_out" | "startup_failure")
                        ) {
                            group.failed += 1;
                        }
                        group.wait.extend(job.queue_wait_seconds);
                        group.run.extend(job.run_seconds);
                    }
                    _ => {}
                }
            }
        }

        let projections = groups
            .into_iter()
            .map(|(name, mut group)| Some((name, (group.current, group.stats()?))))
            .collect::<Option<HashMap<_, _>>>()?;
        let nodes = self
            .nodes
            .iter()
            .map(|node| NodeProjection {
                node_id: node.node_id,
                runners: node
                    .runners
                    .iter()
                    .map(|runner| {
                        let (current, stats) = projections[runner.name.as_str()];
                        RunnerProjection {
                            name: &runner.name,
                            current_job: current.map(CurrentJob::from),
                            stats,
                        }
                    })
                    .collect(),
            })
            .collect();
        Some((nodes, visits))
    }
}

pub async fn from_gateway(
    Extension(_ingress): Extension<PhpIngress>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let Some(request_id) = parts
        .headers
        .get("x-orbit-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| uuid::Uuid::parse_str(value).is_ok())
    else {
        return (StatusCode::BAD_REQUEST, Json(Answer::InvalidRequest)).into_response();
    };
    // The owner-only PHP transport can carry an entire window, including answers over Axum's JSON extractor limit.
    let snapshot = match to_bytes(body, usize::MAX).await {
        Ok(bytes) => serde_json::from_slice::<Snapshot>(&bytes).ok(),
        Err(_) => None,
    };
    let Some(snapshot) = snapshot else {
        return (StatusCode::BAD_REQUEST, Json(Answer::InvalidRequest)).into_response();
    };
    let Some((nodes, visits)) = snapshot.project() else {
        return (StatusCode::BAD_REQUEST, Json(Answer::InvalidRequest)).into_response();
    };
    if std::env::var_os("SPIKE_TRACE_CI_RUNNERS").is_some() {
        let runners: usize = nodes.iter().map(|node| node.runners.len()).sum();
        eprintln!(
            "ci-private-response {request_id} 200 {} {runners} {visits}",
            snapshot.jobs.len()
        );
    }
    (StatusCode::OK, Json(Answer::Report { nodes })).into_response()
}
