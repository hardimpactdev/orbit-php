//! Public Project maintenance admission: the Gateway's Rust plan runs an inspection; a routine runs locally or on Swamp.
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};

use crate::activity_http::{
    Answer, active_peer, error, gateway_access, gateway_db, request_id, respond,
};
use crate::public_http::{
    CommandAudit, PublicInput, accepted_operation, idempotency_key,
    operation_fingerprint_preserving_fractions, replay_operation_answer, unique_json,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Maintenance {
    Inspect,
    Routine,
}

impl Maintenance {
    fn command(self) -> &'static str {
        match self {
            Self::Inspect => "project:maintenance:inspect",
            Self::Routine => "project:maintenance:routine",
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Inspect => "project.detect",
            Self::Routine => "project.routine",
        }
    }
}

#[derive(laravel::db::FromRow)]
struct Project {
    id: i64,
    source_access: String,
    repository_url: Option<String>,
    default_branch: Option<String>,
    task_check: Option<String>,
    maintenance: bool,
}

pub(super) async fn inspect(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(project): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    content: Bytes,
) -> Response {
    maintenance(Maintenance::Inspect, peer, project, uri, headers, content).await
}

pub(super) async fn routine(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(project): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    content: Bytes,
) -> Response {
    maintenance(Maintenance::Routine, peer, project, uri, headers, content).await
}

async fn maintenance(
    mode: Maintenance,
    peer: SocketAddr,
    project: String,
    uri: Uri,
    headers: HeaderMap,
    content: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    if project.is_empty() || !project.bytes().all(|byte| byte.is_ascii_digit()) {
        let (status, body, _) = missing_project(json!([]));
        return respond(status, &request_id, body);
    }

    let response_id = request_id.clone();
    laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, content) {
            Ok(input) => input,
            Err(answer) => return CommandAudit::refuse_unparsed(mode.command(), &request_id, peer, &laravel::axum::http::Method::POST, &uri, answer).await,
        };
        let audit = CommandAudit::start(mode.command(), &request_id, peer, &uri, &input.fields)
        .await;
        let mut subject = None;
        let (status, body, _) = match &audit {
            Ok(_) => {
                match admit(
                    mode,
                    peer,
                    &project,
                    &headers,
                    &input,
                    &request_id,
                    &mut subject,
                )
                .await
                {
                    Ok(answer) => answer,
                    Err(_) => {
                        tracing::error!(%request_id, command = mode.command(), "Project admission failed");
                        unhandled()
                    }
                }
            }
            Err(_) => {
                tracing::error!(%request_id, command = mode.command(), "Project admission Activity insert failed");
                unhandled()
            }
        };
        if let Ok(audit) = audit
            && audit
                .finish_subject(
                    subject.map(|id| ("App\\Models\\Project", id, None)),
                    status.as_u16(),
                    &body,
                )
                .await
                .is_err()
        {
            tracing::error!("Project maintenance Activity completion failed");
        }
        respond(status, &request_id, body)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = unhandled();
        respond(status, &response_id, body)
    })
}

async fn admit(
    mode: Maintenance,
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    input: &PublicInput,
    request_id: &str,
    subject: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let consumer = match active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(answer) => return Ok(answer),
    };
    let db = gateway_db()?;
    let Some(id) = db
        .query("select id from projects where id = ?")
        .bind(selector.to_owned())
        .scalar::<i64>()
        .await?
    else {
        return Ok(missing_project(json!({})));
    };
    *subject = Some(id);
    if let Some(answer) = gateway_access(&consumer).await? {
        return Ok(answer);
    }

    let key = match if mode == Maintenance::Routine {
        crate::public_http::required_idempotency_key(headers).map(Some)
    } else {
        idempotency_key(headers)
    } {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint = key.map(|_| {
        operation_fingerprint_preserving_fractions(
            None,
            &format!(r#"{{"project":{id}}}"#),
            &input.bytes,
        )
    });
    let worker_configured = std::env::var("ORBIT_ENGINE_KINDS")
        .unwrap_or_default()
        .split(',')
        .any(|kind| kind.trim() == mode.kind());
    let worker_available =
        worker_configured && crate::engine_worker::supports_local_plan(mode.kind()).await;
    let mut tx = db.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    if let Some((key, fingerprint)) = key.zip(fingerprint.as_deref())
        && let Some(answer) =
            replay_operation_answer(&mut tx, mode.kind(), key, fingerprint, request_id).await?
    {
        return Ok(answer);
    }
    let open = match inspect_open(mode, &input.bytes, &input.fields) {
        Ok(open) => open,
        Err(details) => return Ok(validation(details)),
    };
    let Some(project) = tx.query("select id, source_access, repository_url, default_branch, task_check, maintenance from projects where id = ?")
        .bind(id).select_one_as::<Project>().await? else {
        return Ok(missing_project(json!({})));
    };
    let Some((repository, branch, check)) = project
        .repository_url
        .zip(project.default_branch)
        .zip(project.task_check)
        .map(|((repository, branch), check)| (repository, branch, check))
        .filter(|(repository, branch, check)| {
            project.source_access == "github_app"
                && !repository.is_empty()
                && !branch.is_empty()
                && !check.is_empty()
        })
    else {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "project.maintenance_unavailable",
            "Project maintenance requires its GitHub App repository and configured check.",
            json!({}),
        ));
    };
    if !project.maintenance {
        return Ok(error(
            StatusCode::CONFLICT,
            "project.maintenance_disabled",
            "Dependency maintenance is off for this Project; turn it on with project:maintenance:enable.",
            json!({}),
        ));
    }
    if mode == Maintenance::Inspect {
        // Opening maintenance groups from an inspection comes with slice B; until then nothing is recorded.
        if open {
            return Ok(error(
                StatusCode::CONFLICT,
                "project.open_unavailable",
                "An inspection cannot open maintenance groups yet; inspect without open.",
                json!({}),
            ));
        }
        if !worker_available || orbit_gateway::forge_urls::ForgeUrls::read().is_err() {
            return Ok(executor_unavailable());
        }
    }
    // The Gateway runs an inspection itself; a routine still names the swamp Node.
    let node_sql = if mode == Maintenance::Inspect {
        "select node_id from node_roles where role = 'gateway' and status = 'active' limit 1"
    } else {
        "select node_id from node_roles where role = 'swamp' and status in ('active', 'provisioning') limit 1"
    };
    let Some(node) = tx.query(node_sql).scalar::<i64>().await? else {
        if mode == Maintenance::Inspect {
            return Ok(executor_unavailable());
        }
        return Ok(error(
            StatusCode::CONFLICT,
            "swamp.node_missing",
            "No Node holds the swamp role.",
            json!({}),
        ));
    };
    let now = laravel::time::Timestamp::now();
    let at = now.strftime("%Y-%m-%d %H:%M:%S").to_string();
    let mut intent = json!({
        "project": {"id": project.id, "repository": repository, "default_branch": branch, "check": check},
        "admitted_at": now.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
    });
    if mode == Maintenance::Inspect {
        intent["open"] = json!(open);
    } else {
        let groups = tx.query("select json_group_array(json_object(
                'id', id, 'project_id', project_id, 'status', status, 'orchestration', orchestration,
                'brief', brief, 'pr_url', pr_url, 'watched_pr_url', watched_pr_url,
                'watched_pr_state', watched_pr_state, 'taskable_id', taskable_id, 'maintenance', json(maintenance)))
            from (select * from tasks where project_id = ? and parent_id is null order by id)")
            .bind(project.id)
            .scalar::<String>()
            .await?
            .unwrap_or_else(|| "[]".into());
        intent["groups"] = serde_json::from_str(&groups)?;
    }
    let local_routine = mode == Maintenance::Routine
        && worker_configured
        && serde_json::from_value::<super::Snapshot>(intent["project"].clone())
            .ok()
            .zip(serde_json::from_value::<Vec<super::Group>>(intent["groups"].clone()).ok())
            .is_some_and(|(project, groups)| {
                super::routine_slot(&project, &groups, now)
                    .is_some_and(|(_, completed, _)| completed)
            });
    if local_routine && !worker_available {
        return Ok(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "project.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        ));
    }
    let inserted = tx.query("insert into operations (operation_version, kind, target_type, target_id, node_id,
        input, state, status, sequence, attempts, triggered_by, request_id, idempotency_key,
        idempotency_fingerprint, created_at, updated_at)
        values (1, ?, 'project', ?, ?, ?, '[]', 'queued', 1, 0, 'project-maintenance', ?, ?, ?, ?, ?) returning id")
        .bind(mode.kind()).bind(project.id).bind(node).bind(intent.to_string()).bind(request_id.to_owned())
        .bind(key.map(str::to_owned)).bind(fingerprint).bind(at.clone()).bind(at)
        .insert_returning_id().await;
    let operation = match inserted {
        Ok(Some(id)) => id,
        Err(reason) if reason.to_string().contains("operation.version_deprecated") => {
            return Ok(error(
                StatusCode::CONFLICT,
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
                json!({}),
            ));
        }
        Err(reason) => return Err(reason),
        Ok(None) => {
            return Err(std::io::Error::other("Project maintenance insert returned no ID").into());
        }
    };
    let local = local_routine || mode == Maintenance::Inspect;
    let mut deadline_ms = None;
    if local {
        let budget = if mode == Maintenance::Inspect {
            DETECT_BUDGET_SECONDS
        } else {
            routine_budget(&mut tx).await?
        };
        let deadline = now.as_millisecond() + budget * 1000;
        deadline_ms = Some(deadline);
        let state = json!({"swamp_run_id": format!("engine-{operation}"),
            "engine": {"owner": "rust", "local_plan": mode.kind(), "start_pending": true,
                "budget_seconds": budget, "deadline_ms": deadline}});
        tx.query("update operations set state = ? where id = ?")
            .bind(state.to_string())
            .bind(operation)
            .statement()
            .await?;
    } else {
        // Only a routine still runs on Swamp here.
        let state = json!({"swamp_start": {"key": format!("operation:{operation}"), "workflow": "project-routine"}});
        crate::public_http::stage_native_start(&mut tx, operation, &state).await?;
    }
    // The `operation.created` event, as PHP admission broadcasts it.
    crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
    let answer = accepted_operation(&mut tx, operation, false, request_id).await?;
    tx.commit().await?;
    // An inspection's deadline event settles it as timed out should its run never end.
    if mode == Maintenance::Inspect
        && let Some(at) = deadline_ms
        && crate::engine::schedule_deadline(operation, "detect", 1, at + 1_000)
            .await
            .is_err()
    {
        tracing::error!(
            operation,
            "project.detect deadline schedule failed; the engine sweep settles it"
        );
    }
    if local && crate::engine::publish_start(operation).await.is_err() {
        tracing::error!(
            operation,
            command = mode.command(),
            "Project start publish failed; Gateway recovery can retry"
        );
    }
    Ok(answer)
}

/// The run budget of one inspection: GitHub reads, changed blobs and the registry check of every stale package.
const DETECT_BUDGET_SECONDS: i64 = 900;

crate::firewall_notices::activity_command!("project:maintenance:inspect");

fn executor_unavailable() -> Answer {
    error(
        StatusCode::CONFLICT,
        "project.executor_unavailable",
        "No Gateway engine worker can run this inspection now.",
        json!({}),
    )
}

async fn routine_budget(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<i64> {
    let longest = tx.query("select max(unixepoch(finished_at, 'subsec') - unixepoch(started_at, 'subsec')) from operations
        where kind = 'project.routine' and status = 'succeeded' and json_extract(state,'$.swamp_run_id') is not null
        and finished_at >= datetime('now','-14 days') and finished_at <= datetime('now')
        and unixepoch(finished_at, 'subsec') >= unixepoch(started_at, 'subsec')")
        .scalar::<Option<f64>>().await?.flatten();
    Ok(longest.map_or(1800, |seconds| {
        ((seconds / 40.0).ceil() as i64 * 60).max(900)
    }))
}

fn inspect_open(mode: Maintenance, content: &[u8], fields: &Value) -> Result<bool, Value> {
    let content = content.trim_ascii();
    if !content.is_empty() && content != b"[]" {
        let Some(Value::Object(parsed)) = serde_json::from_slice::<Value>(content).ok() else {
            return Err(json!({"body": ["The request body must be a valid JSON object."]}));
        };
        if unique_json(content).is_none() {
            return Err(json!({"body": ["The request body contains duplicate top-level keys."]}));
        }
        if parsed
            .keys()
            .any(|key| mode != Maintenance::Inspect || key != "open")
        {
            return Err(json!({"body": ["The request body contains unsupported top-level keys."]}));
        }
        if let Some(value) = parsed.get("open")
            && !matches!(value, Value::Bool(_))
            && !matches!(value.as_i64(), Some(0 | 1))
            && !matches!(value.as_str(), Some("0" | "1"))
        {
            return Err(json!({"open": ["The open field must be true or false."]}));
        }
    }
    let value = &fields["open"];
    Ok(value == true
        || value.as_i64() == Some(1)
        || value.as_str().is_some_and(|text| {
            matches!(
                text.to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        }))
}

fn validation(details: Value) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        details,
    )
}

fn missing_project(details: Value) -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        details,
    )
}

fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_checks_raw_json_and_reads_open_from_laravel_input() {
        let cases = [
            (br#""#.as_slice(), json!({"open": "on"}), Ok(true)),
            (br#"[]"#, json!({}), Ok(false)),
            (br#"{"open":1}"#, json!({"open": 1}), Ok(true)),
            (
                br#"{"open":"true"}"#,
                json!({"open": "true"}),
                Err(json!({"open": ["The open field must be true or false."]})),
            ),
            (
                br#"{"open":false,"\u006fpen":true}"#,
                json!({}),
                Err(json!({"body": ["The request body contains duplicate top-level keys."]})),
            ),
            (
                br#"{"unknown":true}"#,
                json!({}),
                Err(json!({"body": ["The request body contains unsupported top-level keys."]})),
            ),
            (
                br#"[false]"#,
                json!({}),
                Err(json!({"body": ["The request body must be a valid JSON object."]})),
            ),
        ];
        for (content, fields, expected) in cases {
            assert_eq!(
                inspect_open(Maintenance::Inspect, content, &fields),
                expected
            );
        }
    }

    #[test]
    fn routine_accepts_empty_requests_and_refuses_body_options() {
        for content in [b"".as_slice(), b"{}", b"[]"] {
            assert_eq!(
                inspect_open(Maintenance::Routine, content, &json!({})),
                Ok(false)
            );
        }
        let failure = inspect_open(
            Maintenance::Routine,
            br#"{"open":true}"#,
            &json!({"open": true}),
        );
        assert_eq!(
            failure,
            Err(json!({"body": ["The request body contains unsupported top-level keys."]}))
        );
    }

    #[tokio::test]
    async fn routine_budget_uses_recent_successful_runs() -> laravel::Result<()> {
        use laravel::{
            config::database::{ConnectionConfig, Database},
            db::DatabaseManager,
        };
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query("create table operations (kind text, status text, state text, started_at text, finished_at text)")
            .statement()
            .await?;
        assert_eq!(routine_budget(&mut tx).await?, 1800);
        tx.query(r#"insert into operations values
            ('project.routine', 'succeeded', '{"swamp_run_id":"run"}', datetime('now','-100 seconds'), datetime('now')),
            ('project.routine', 'failed', '{"swamp_run_id":"run"}', datetime('now','-2000 seconds'), datetime('now')),
            ('project.routine', 'succeeded', '{}', datetime('now','-2000 seconds'), datetime('now'))"#)
            .statement().await?;
        assert_eq!(routine_budget(&mut tx).await?, 900);
        tx.query(
            "update operations set started_at = datetime('now','-641 seconds')
            where status = 'succeeded' and json_extract(state,'$.swamp_run_id') is not null",
        )
        .statement()
        .await?;
        assert_eq!(routine_budget(&mut tx).await?, 1020);
        Ok(())
    }
}
