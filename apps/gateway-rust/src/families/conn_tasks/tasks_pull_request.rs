//! Operation-bound GitHub writes and terminal projection for task PR steps.
use futures_util::StreamExt as _;
use laravel::{
    http::client::{self, PendingRequest, reqwest::Method},
    time::ToSpan as _,
};
use orbit_gateway::forge_urls::ForgeUrls;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    activity_http::gateway_db,
    engine::{TERMINAL, WRITER, claim, fail, now_ms, operation, state_of},
};

pub(crate) const LOCAL_PLANS: &[&str] = &[
    "tasks.pr_ready.r1",
    "tasks.pr_merge.r1",
    "tasks.dependency_merge.r1",
];

pub(super) const ENGINE_HANDLER: super::super::EngineHandler = super::super::EngineHandler {
    supports: |kind| Step::from_kind(kind).is_some(),
    advance: |id, _| Box::pin(advance(id)),
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

static FORGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Ready,
    Merge,
    Dependency,
}

impl Step {
    fn from_kind(value: &str) -> Option<Self> {
        match value {
            "tasks.pr_ready" => Some(Self::Ready),
            "tasks.pr_merge" => Some(Self::Merge),
            "tasks.dependency_merge" => Some(Self::Dependency),
            _ => None,
        }
    }

    fn refused(self) -> &'static str {
        match self {
            Self::Ready => "tasks_pr.ready_refused",
            Self::Merge => "tasks_pr.merge_refused",
            Self::Dependency => "dependency_merge.merge_refused",
        }
    }
}

#[derive(Deserialize)]
struct Intent {
    group_id: i64,
    repository: String,
    pr_number: i64,
    head_sha: String,
    mode: Option<String>,
}

#[derive(Deserialize)]
struct GitHubRef {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
    repo: GitHubRepository,
}

#[derive(Deserialize)]
struct GitHubRepository {
    full_name: String,
}

#[derive(Deserialize)]
struct GitHubReviewer {
    login: String,
}

#[derive(Deserialize)]
struct Pull {
    number: i64,
    state: String,
    draft: bool,
    head: GitHubRef,
    base: GitHubRef,
    node_id: String,
    merged: bool,
    merge_commit_sha: Option<String>,
    requested_reviewers: Vec<GitHubReviewer>,
}

fn sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn repository(value: &str) -> bool {
    value.len() <= 210
        && value.split_once('/').is_some_and(|(owner, name)| {
            [owner, name].iter().all(|part| {
                !part.is_empty()
                    && *part != "."
                    && *part != ".."
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
            })
        })
}

impl Pull {
    fn matches(&self, intent: &Intent, base: &str) -> bool {
        self.number == intent.pr_number
            && self.head.sha == intent.head_sha
            && self.base.name == base
            && self
                .head
                .repo
                .full_name
                .eq_ignore_ascii_case(&intent.repository)
            && self
                .base
                .repo
                .full_name
                .eq_ignore_ascii_case(&intent.repository)
    }

    fn result(self, step: Step, intent: &Intent, base: &str) -> Option<Value> {
        if !self.matches(intent, base) || self.draft {
            return None;
        }
        let mut result =
            json!({"pull_request_number": intent.pr_number, "head_sha": intent.head_sha});
        match step {
            Step::Ready if self.state == "open" && !self.merged => {
                result["draft"] = json!(false);
                result["reviewers"] = json!(
                    self.requested_reviewers
                        .into_iter()
                        .map(|user| user.login)
                        .collect::<Vec<_>>()
                );
            }
            Step::Merge | Step::Dependency if self.state == "closed" && self.merged => {
                let commit = self.merge_commit_sha.filter(|sha_value| sha(sha_value))?;
                if step == Step::Dependency {
                    result.as_object_mut()?.remove("pull_request_number");
                }
                result["merged"] = json!(true);
                result["merge_sha"] = json!(commit);
            }
            _ => return None,
        }
        Some(result)
    }
}

struct GitHub<'a> {
    api: String,
    path: String,
    token: &'a str,
    ca: Option<client::reqwest::Certificate>,
}

impl<'a> GitHub<'a> {
    fn new(intent: &Intent, token: &'a str) -> laravel::Result<Self> {
        let ca = std::env::var_os("ORBIT_RUST_TASKS_FORGE_CA")
            .map(|path| {
                let pem = std::fs::read(path).map_err(|_| fail("tasks_pr.tls_unavailable"))?;
                client::reqwest::Certificate::from_pem(&pem)
                    .map_err(|_| fail("tasks_pr.tls_unavailable"))
            })
            .transpose()?;
        let api = ForgeUrls::read()
            .map_err(|_| fail("tasks_pr.forge_unavailable"))?
            .github_api;
        Ok(Self {
            api,
            path: format!("/repos/{}/pulls/{}", intent.repository, intent.pr_number),
            token,
            ca,
        })
    }

    fn request(&self, method: Method, path: &str) -> PendingRequest {
        let ca = self.ca.clone();
        client::request(method, format!("{}{path}", self.api))
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "orbit-gateway")
            .timeout(2.seconds())
            .configure_transport(move |transport| {
                let transport = transport
                    .redirect(client::reqwest::redirect::Policy::none())
                    .retry(client::reqwest::retry::never());
                match ca.clone() {
                    Some(ca) => transport.add_root_certificate(ca),
                    None => transport,
                }
            })
    }

    async fn read(&self) -> Option<Pull> {
        let response = self.request(Method::GET, &self.path).stream().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let mut chunks = response.chunks();
        let mut bytes = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.ok()?;
            if bytes.len() + chunk.len() > 262_144 {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).ok()
    }

    async fn write(&self, step: Step, intent: &Intent, node: Option<&str>) {
        let request = match (step, node) {
            (Step::Ready, Some(node)) => self.request(Method::POST, "/graphql").json(json!({
                "query": "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { pullRequest { isDraft } } }",
                "variables": {"id": node},
            })),
            (Step::Merge | Step::Dependency, _) => self.request(Method::PUT, &format!("{}/merge", self.path)).json(json!({
                "merge_method": "squash", "sha": intent.head_sha,
            })),
            _ => return,
        };
        // A missing response does not make the write safe to repeat. Use the same readback.
        let _ = request.stream().await;
    }

    async fn revoke(&self) -> laravel::Result<()> {
        let response = self
            .request(Method::DELETE, "/installation/token")
            .stream()
            .await
            .map_err(|_| fail("tasks_pr.grant_cleanup_pending"))?;
        if matches!(response.status().as_u16(), 204 | 401) {
            return Ok(());
        }
        Err(fail("tasks_pr.grant_cleanup_pending"))
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Succeeded { result: Value },
    Failed { code: String },
    Cancelled,
}

impl Outcome {
    fn refused(step: Step) -> Self {
        Self::Failed {
            code: step.refused().into(),
        }
    }

    fn from_readback(readback: Option<Pull>, step: Step, intent: &Intent, base: &str) -> Self {
        match readback.and_then(|pull| pull.result(step, intent, base)) {
            Some(result) => Self::Succeeded { result },
            None => Self::refused(step),
        }
    }

    fn value(&self) -> Value {
        match self {
            Self::Succeeded { result } => json!({"status":"succeeded","result":result}),
            Self::Failed { code } => json!({"status":"failed","code":code}),
            Self::Cancelled => json!({"status":"cancelled"}),
        }
    }
}

async fn claim_write(id: i64) -> laravel::Result<bool> {
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    claim(&mut tx, id).await?;
    let row = operation(&mut tx, id).await?.ok_or_else(mismatch)?;
    let mut state = state_of(&row);
    let deadline = state["engine"]["deadline_ms"]
        .as_i64()
        .ok_or_else(mismatch)?;
    if row.cancel_requested_at.is_some()
        || now_ms() >= deadline
        || TERMINAL.contains(&row.status.as_str())
        || state["engine"]["forge_write_claimed"] == true
    {
        return Ok(false);
    }
    state["engine"]["forge_write_claimed"] = json!(true);
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    tx.commit().await?;
    Ok(true)
}

fn mismatch() -> laravel::Error {
    fail("tasks_pr.owner_mismatch")
}

async fn advance(id: i64) -> laravel::Result<()> {
    // A redelivery can observe a durable write claim, but must not read back while this worker
    // still has its original request outstanding.
    let _forge = FORGE.lock().await;
    let row = {
        let mut tx = gateway_db()?.begin().await?;
        operation(&mut tx, id).await?.ok_or_else(mismatch)?
    };
    if TERMINAL.contains(&row.status.as_str()) {
        return Ok(());
    }
    let step = Step::from_kind(&row.kind).ok_or_else(mismatch)?;
    let intent: Intent = serde_json::from_str(&row.input).map_err(|_| mismatch())?;
    let state = state_of(&row);
    let engine = &state["engine"];
    if intent.group_id <= 0
        || !repository(&intent.repository)
        || intent.pr_number <= 0
        || !sha(&intent.head_sha)
        || (step == Step::Ready && intent.mode.as_deref() != Some("automatic"))
        || row.lock_key.as_deref() != Some(&format!("task_group:{}", intent.group_id))
        || engine["owner"] != "rust"
        || engine["local_plan"] != format!("{}.r1", row.kind)
        || engine["start_pending"] != true
        || state["swamp_run_id"] != format!("engine-{id}")
    {
        return Err(mismatch());
    }
    let base = engine["base_ref"].as_str().ok_or_else(mismatch)?;
    let deadline = engine["deadline_ms"].as_i64().ok_or_else(mismatch)?;
    let dependency_base = if step == Step::Dependency {
        state["dependency_policy_run_id"]
            .as_str()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .ok_or_else(mismatch)?;
        Some(
            engine["base_commit"]
                .as_str()
                .filter(|value| sha(value))
                .ok_or_else(mismatch)?,
        )
    } else {
        None
    };
    let already_claimed = engine["forge_write_claimed"] == true;
    let token = engine["forge_grant"]
        .as_str()
        .map(|grant| {
            laravel::crypt::decrypt_string(grant).map_err(|_| fail("tasks_pr.grant_unavailable"))
        })
        .transpose()?;
    let github = token
        .as_deref()
        .map(|token| GitHub::new(&intent, token))
        .transpose()?;
    let outcome = if !engine["forge_outcome"].is_null() {
        serde_json::from_value(engine["forge_outcome"].clone()).map_err(|_| mismatch())?
    } else if already_claimed {
        let github = github.as_ref().ok_or_else(mismatch)?;
        Outcome::from_readback(github.read().await, step, &intent, base)
    } else if row.cancel_requested_at.is_some() {
        Outcome::Cancelled
    } else if now_ms() >= deadline {
        Outcome::Failed {
            code: "operation.timed_out".into(),
        }
    } else if step == Step::Dependency && !engine["observed_merge_sha"].is_null() {
        let merge = engine["observed_merge_sha"]
            .as_str()
            .filter(|value| sha(value))
            .ok_or_else(mismatch)?;
        Outcome::Succeeded {
            result: json!({"merged": true, "head_sha": intent.head_sha, "merge_sha": merge}),
        }
    } else if let Some(github) = &github {
        match step {
            Step::Ready => match github.read().await {
                Some(pull)
                    if pull.matches(&intent, base)
                        && pull.state == "open"
                        && pull.draft
                        && !pull.node_id.is_empty() =>
                {
                    if claim_write(id).await? {
                        github.write(step, &intent, Some(&pull.node_id)).await;
                        Outcome::from_readback(github.read().await, step, &intent, base)
                    } else {
                        Outcome::Cancelled
                    }
                }
                Some(pull) if !pull.matches(&intent, base) || pull.state != "open" => {
                    Outcome::Failed {
                        code: "tasks_pr.head_moved".into(),
                    }
                }
                Some(pull) => Outcome::from_readback(Some(pull), step, &intent, base),
                None => Outcome::refused(step),
            },
            Step::Dependency => match github.read().await {
                Some(pull) if pull.matches(&intent, base) && pull.merged => {
                    Outcome::from_readback(Some(pull), step, &intent, base)
                }
                Some(pull)
                    if pull.matches(&intent, base)
                        && pull.state == "open"
                        && !pull.draft
                        && Some(pull.base.sha.as_str()) == dependency_base
                        && pull.head.name == format!("task-{}", intent.group_id) =>
                {
                    if claim_write(id).await? {
                        github.write(step, &intent, None).await;
                        Outcome::from_readback(github.read().await, step, &intent, base)
                    } else {
                        Outcome::Cancelled
                    }
                }
                Some(_) => Outcome::Failed {
                    code: "dependency_merge.pr_changed".into(),
                },
                None => Outcome::refused(step),
            },
            Step::Merge => {
                if claim_write(id).await? {
                    github.write(step, &intent, None).await;
                    Outcome::from_readback(github.read().await, step, &intent, base)
                } else {
                    Outcome::Cancelled
                }
            }
        }
    } else if engine["forge_grant_refused"] == true {
        Outcome::refused(step)
    } else {
        return Err(fail("tasks_pr.grant_unavailable"));
    };
    if let Some(github) = &github {
        save_outcome(id, &outcome).await?;
        github.revoke().await?;
    }
    finish(id, outcome).await
}

async fn save_outcome(id: i64, outcome: &Outcome) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    gateway_db()?
        .query(
            "update operations set state = json_set(state, '$.engine.forge_outcome', json(?))
        where id = ? and json_extract(state, '$.engine.owner') = 'rust'",
        )
        .bind(outcome.value().to_string())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

async fn finish(id: i64, outcome: Outcome) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    let (status, error, result) = match outcome {
        Outcome::Succeeded { result } => ("succeeded", None, Some(result)),
        Outcome::Failed { code } => (
            "failed",
            Some(code.clone()),
            Some(json!({"error_code": code})),
        ),
        Outcome::Cancelled => ("cancelled", None, None),
    };
    gateway_db()?.query("update operations set status = ?, error_code = ?, result = ?,
        started_at = coalesce(started_at, datetime('now')), finished_at = datetime('now'),
        state = json_remove(json_set(state, '$.engine.start_pending', json('false'), '$.engine.finished_ms', ?), '$.engine.forge_grant', '$.engine.forge_outcome'),
        lock_key = null, current_step = null, failed_step = null, sequence = sequence + 1, updated_at = datetime('now')
        where id = ? and status in ('queued', 'running') and json_extract(state, '$.engine.owner') = 'rust'")
        .bind(status).bind(error).bind(result.map(|json| json.to_string()))
        .bind(now_ms()).bind(id).statement().await?;
    Ok(())
}

crate::families::engine_handler!(ENGINE_HANDLER);
