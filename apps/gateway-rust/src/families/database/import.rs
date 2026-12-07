//! `database.import` on the executor (docs/cli/database/import.mdx): one caller's dump loaded into one empty managed
//! PostgreSQL or MySQL database, as its owner, through the sqlx actions of the Node's host family.
//!
//! The run holds the server fence. It inspects the exact container run, starts the load (`database.dump.load.start`,
//! which opens the dump as the Node's SSH user, logs in as the owner at the published port and proves the database is
//! the recorded, empty one), then polls `database.dump.load.read` until the load ends. A long load never holds the
//! executor's target lock. Every failure ends the run with `database_state`, so the fence is always released.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use orbit_executor_core::{action::Action, executor::RUN_INTERRUPTED};
use orbit_nats::machine::{NodeCapabilities, Outcome};
use serde_json::{Map, Value, json};

use super::{
    create, engine as worker,
    engine::{Extension, Verdict},
    read,
    server_create::reject,
};
use crate::{activity_http::Answer, credential_admission::Replay, engine as bus, firewall};

pub(super) const KIND: &str = "database.import";

/// The actions a Node must report, as Node targets, to run an import.
const REQUIRED: &[Action] = &[
    Action::DockerContainerRead,
    Action::DatabaseDumpLoadStart,
    Action::DatabaseDumpLoadRead,
];

/// The capability features the exact-run container read needs.
const FEATURES: &[&str] = &[
    "docker.container.read_membership",
    "docker.container.read_replay",
];

const INSPECT: &str = "inspect-container";
const START: &str = "start-load";
const POLL: &str = "read-load";
/// PHP's public name of the failed step.
const LOAD_STEP: &str = "Load the dump";

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| Some(format!("database_server:{}", intent["server_id"].as_i64()?)),
    steps: &[
        worker::StepDefinition {
            name: INSPECT,
            failure_code: |_| "database.import_login_failed",
            ..read::INSPECT
        },
        worker::StepDefinition {
            name: START,
            action: Action::DatabaseDumpLoadStart,
            budget_ms: 90_000,
            resend_ms: 40_000,
            order_input: |intent, previous| {
                let run = previous.ok_or_else(intent_invalid)?;
                Ok(json!({
                    "run": {"id":run["id"], "started_at":run["started_at"],
                        "container_port":intent["container_port"], "host":intent["host"],
                        "port":intent["port"], "user":intent["owner"]},
                    "driver": intent["driver"], "database": intent["database"],
                    "path": intent["file"], "file_account": intent["file_account"], "load": intent["load"],
                }))
            },
            evidence: |_, _, _| None,
            failure_code: |_| "database.import_failed",
        },
        worker::StepDefinition {
            name: POLL,
            action: Action::DatabaseDumpLoadRead,
            // The executor ends every load within 3600 seconds; the margin covers the last poll.
            budget_ms: 3_720_000,
            resend_ms: 10_000,
            order_input: |intent, _| Ok(json!({"load": intent["load"]})),
            evidence: |_, _, _| None,
            failure_code: |_| "database.import_failed",
        },
    ],
    project: |_, _, proof| Box::pin(async move { Ok(proof.clone()) }),
    project_failure: Some(|_, _, _, _, _| Box::pin(async { Ok(LOAD_STEP) })),
};

pub(super) static EXTENSION: Extension = Extension {
    poll_step: POLL,
    poll_ms: 2_000,
    verdict,
    step_record: |_, proof| proof.clone(),
    failure_result,
};

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.import_intent_invalid")
}

fn state(database_state: &str) -> Value {
    json!({"database_state": database_state})
}

/// A failure without evidence: before the start, nothing on the server changed; at the poll, the load's state is unknown.
fn failure_result(step: &str) -> Value {
    state(if step == POLL { "unknown" } else { "unchanged" })
}

fn verdict(step: &str, intent: &Value, previous: Option<&Value>, outcome: Outcome) -> Verdict {
    let unknown = || Verdict::Failed {
        code: "database.import_failed",
        result: state("unknown"),
    };
    match (step, outcome) {
        (INSPECT, Outcome::Failed { .. }) => Verdict::Failed {
            code: "database.import_login_failed",
            result: state("unchanged"),
        },
        (INSPECT, outcome) => super::server_close::inspect_evidence(intent, previous, outcome)
            .map_or_else(
                || Verdict::Failed {
                    code: "database.import_login_failed",
                    result: state("unchanged"),
                },
                Verdict::Proof,
            ),
        (START, Outcome::Failed { code, .. }) => match code.as_str() {
            RUN_INTERRUPTED => unknown(),
            "database.load_start_timeout" => Verdict::Failed {
                code: "database.import_login_failed",
                result: state("unchanged"),
            },
            _ => Verdict::Failed {
                code: "database.import_failed",
                result: state("unchanged"),
            },
        },
        (START, outcome) => match read::output(outcome) {
            Some(answer) if answer == json!({"state":"loading"}) => {
                previous.map_or_else(unknown, |run| Verdict::Proof(run.clone()))
            }
            Some(answer) => finished(&answer).unwrap_or_else(unknown),
            None => unknown(),
        },
        (POLL, Outcome::Output { stdout }) => {
            let Ok(read) = serde_json::from_str::<Value>(&stdout) else {
                return unknown();
            };
            match read["state"].as_str() {
                Some("running") => Verdict::Running,
                Some("finished") => finished(&read["result"]).unwrap_or_else(unknown),
                _ => unknown(),
            }
        }
        _ => unknown(),
    }
}

/// One load answer as the run's end: PHP's `DatabaseImport::outcome`. A success is the Operation's result
/// (`exit_code` 0, `bytes_read` and `tables`); every other outcome fails with its code and `database_state`.
fn finished(answer: &Value) -> Option<Verdict> {
    let object = answer.as_object()?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "outcome" | "database_state" | "exit_code" | "bytes_read" | "tables" | "error"
        )
    }) {
        return None;
    }
    let state = object.get("database_state")?.as_str()?;
    if !matches!(
        state,
        "done" | "unchanged" | "empty" | "partial" | "unknown"
    ) {
        return None;
    }
    let mut fields = Map::new();
    for (key, value) in object {
        let valid = match key.as_str() {
            "exit_code" => value.as_i64().is_some_and(|code| (0..=255).contains(&code)),
            "bytes_read" => value.is_u64(),
            "tables" => value.as_i64().is_some_and(|tables| tables >= 0),
            "error" => value.as_str().is_some_and(|error| {
                (1..=64).contains(&error.len())
                    && error
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" ()".contains(&b))
            }),
            _ => continue,
        };
        if !valid {
            return None;
        }
        fields.insert(key.clone(), value.clone());
    }
    let code = match object.get("outcome")?.as_str()? {
        "ok" if state == "done" && fields.get("exit_code") == Some(&json!(0)) => {
            let result = json!({"exit_code":0, "bytes_read":fields.get("bytes_read")?,
                "tables":fields.get("tables")?});
            return Some(Verdict::Proof(result));
        }
        "file_refused" if state == "unchanged" => "database.import_file_refused",
        "login_failed" if state == "unchanged" => "database.import_login_failed",
        "not_empty" if state == "unchanged" => "database.not_empty",
        "failed" if state != "done" && state != "unchanged" => "database.import_failed",
        _ => return None,
    };
    let mut result = Map::new();
    result.insert("database_state".into(), json!(state));
    for key in ["exit_code", "bytes_read", "tables", "error"] {
        if let Some(value) = fields.remove(key) {
            result.insert(key.into(), value);
        }
    }
    Some(Verdict::Failed {
        code,
        result: Value::Object(result),
    })
}

/// The start's sealed secret: the owner's password from the Gateway's encrypted connection record, while the
/// connection, its server and Process are those admitted. The other steps carry no secret.
pub(super) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    if action != Action::DatabaseDumpLoadStart {
        return Ok(None);
    }
    let recipient = intent["recipient"].as_str().ok_or_else(intent_invalid)?;
    let id = |value: &Value| value.as_i64().ok_or_else(intent_invalid);
    let sealed = crate::activity_http::gateway_db()?
        .query(
            r#"select c.password from database_connections c
            join database_servers s on s.id=c.database_server_id
            join processes p on p.id=s.process_id
            where c.id=? and s.id=? and s.node_id=? and p.id=? and s.status='active'
            and c.driver=s.driver and c.driver=? and c.username=? and c."database"=?"#,
        )
        .bind(id(&intent["connection_id"])?)
        .bind(id(&intent["server_id"])?)
        .bind(id(&intent["node_id"])?)
        .bind(id(&intent["process_id"])?)
        .bind(intent["driver"].as_str())
        .bind(intent["owner"].as_str())
        .bind(intent["database"].as_str())
        .scalar::<Option<String>>()
        .await?
        .flatten()
        .ok_or_else(intent_invalid)?;
    let password = laravel::crypt::decrypt_string(&sealed).map_err(|_| intent_invalid())?;
    if password.is_empty() || password.len() > 1024 || password.contains('\0') {
        return Err(intent_invalid());
    }
    Ok(Some((recipient.to_owned(), json!({"password": password}))))
}

pub(super) fn executor_unavailable() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot run this database import on its executor.",
    )
}

/// What the import needs from its server's Node before anything is recorded: the server's running Docker Process, the
/// Node's recorded recipient key and its report of the import actions. Answers the recipient key.
pub(super) async fn executor_ready(
    tx: &mut AnyTransaction<'_>,
    server: i64,
    node: i64,
) -> laravel::Result<Option<String>> {
    let ready = tx
        .query(
            r"select 1 from database_servers s join processes p on p.id=s.process_id
            and p.owner_id=s.node_id and p.owner_type='App\Models\Node'
            where s.id=? and p.runtime='docker' and p.status='active' and p.desired_state='running'",
        )
        .bind(server)
        .scalar::<i64>()
        .await?
        .is_some();
    let Some(recipient) = super::credentials::recipient_in(tx, node)
        .await?
        .filter(|_| ready)
    else {
        return Ok(None);
    };
    let report = tokio::time::timeout(std::time::Duration::from_secs(2), bus::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
    let featured = report.as_ref().is_some_and(|report| {
        FEATURES
            .iter()
            .all(|feature| report.features.iter().any(|entry| entry == feature))
    });
    Ok((featured && create::reports_actions(report.as_ref(), REQUIRED)).then_some(recipient))
}

/// Records the engine-run Operation under the server fence and admits its first step. The caller commits, then
/// publishes the start with [`publish`].
pub(super) async fn record(
    tx: &mut AnyTransaction<'_>,
    request: &str,
    replay: Option<&Replay>,
    connection: i64,
    node: i64,
    input: &Value,
) -> laravel::Result<(Value, i64)> {
    let fence = (ENGINE.fence)(input).ok_or_else(intent_invalid)?;
    let now = bus::now();
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_connection',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(connection)
        .bind(node)
        .bind(input.to_string())
        .bind(request)
        .bind(replay.map(|value| value.key.as_str()))
        .bind(replay.map(|value| value.fingerprint.as_str()))
        .bind(&fence)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database import Operation"))?;
    worker::record_start(tx, operation, &ENGINE).await?;
    crate::firewall_notices::operation(tx, operation, true, true).await?;
    let data = firewall::operation_data(tx, operation, false).await?;
    Ok((data, operation))
}

pub(super) async fn publish(id: i64) {
    if bus::publish_start(id).await.is_err() {
        tracing::error!(
            operation = id,
            "Database import start publish was not confirmed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(value: Value) -> Outcome {
        Outcome::Output {
            stdout: value.to_string(),
        }
    }

    fn failed(verdict: Verdict) -> (&'static str, Value) {
        match verdict {
            Verdict::Failed { code, result } => (code, result),
            _ => panic!("not a failure"),
        }
    }

    #[test]
    fn a_finished_load_maps_to_phps_result_and_codes() {
        let ok = json!({"outcome":"ok","database_state":"done","exit_code":0,"bytes_read":120,"tables":3});
        assert!(
            matches!(finished(&ok), Some(Verdict::Proof(result)) if result == json!({"exit_code":0,"bytes_read":120,"tables":3}))
        );
        let cases = [
            (
                json!({"outcome":"not_empty","database_state":"unchanged","tables":2}),
                "database.not_empty",
                json!({"database_state":"unchanged","tables":2}),
            ),
            (
                json!({"outcome":"file_refused","database_state":"unchanged"}),
                "database.import_file_refused",
                json!({"database_state":"unchanged"}),
            ),
            (
                json!({"outcome":"login_failed","database_state":"unchanged"}),
                "database.import_login_failed",
                json!({"database_state":"unchanged"}),
            ),
            (
                json!({"outcome":"failed","database_state":"partial","exit_code":1,"bytes_read":9,"tables":1,
                    "error":"ERROR 1146 (42S02) at line 7"}),
                "database.import_failed",
                json!({"database_state":"partial","exit_code":1,"bytes_read":9,"tables":1,
                    "error":"ERROR 1146 (42S02) at line 7"}),
            ),
        ];
        for (answer, code, result) in cases {
            assert_eq!(
                failed(finished(&answer).expect("valid")),
                (code, result),
                "{answer}"
            );
        }
        for invalid in [
            json!({"outcome":"ok","database_state":"done","exit_code":1,"bytes_read":1,"tables":1}),
            json!({"outcome":"failed","database_state":"unchanged","exit_code":1}),
            json!({"outcome":"failed","database_state":"empty","error":"text\nwith a line"}),
            json!({"outcome":"failed","database_state":"empty","name":"secret"}),
            json!({"outcome":"not_empty","database_state":"partial"}),
        ] {
            assert!(finished(&invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn the_poll_runs_until_a_final_state_and_a_lost_load_is_unknown() {
        let intent = json!({});
        assert!(matches!(
            verdict(POLL, &intent, None, output(json!({"state":"running"}))),
            Verdict::Running
        ));
        assert_eq!(
            failed(verdict(
                POLL,
                &intent,
                None,
                output(json!({"state":"lost"}))
            )),
            (
                "database.import_failed",
                json!({"database_state":"unknown"})
            )
        );
        assert_eq!(
            failed(verdict(
                START,
                &intent,
                Some(&json!({})),
                Outcome::Failed {
                    code: RUN_INTERRUPTED.into(),
                    detail: None,
                    runtime_state: None,
                }
            )),
            (
                "database.import_failed",
                json!({"database_state":"unknown"})
            )
        );
        let run = json!({"id":"a","started_at":"b"});
        assert!(
            matches!(verdict(START, &intent, Some(&run), output(json!({"state":"loading"}))), Verdict::Proof(proof) if proof == run)
        );
        assert_eq!(failure_result(POLL), json!({"database_state":"unknown"}));
        assert_eq!(
            failure_result(INSPECT),
            json!({"database_state":"unchanged"})
        );
    }

    #[test]
    fn the_start_order_names_the_owner_at_the_published_port() {
        let intent = json!({"container_port":5432,"host":"10.0.0.2","port":15432,"owner":"shop","driver":"pgsql",
            "database":"shop","file":"/home/orbit/shop.sql","file_account":"orbit","load":"ab"});
        let run = json!({"id":"c","started_at":"2026-12-05T00:00:00Z"});
        let input = (ENGINE.steps[1].order_input)(&intent, Some(&run)).unwrap();
        assert_eq!(
            input["run"],
            json!({"id":"c","started_at":"2026-12-05T00:00:00Z","container_port":5432,"host":"10.0.0.2","port":15432,"user":"shop"})
        );
        assert_eq!(input["path"], "/home/orbit/shop.sql");
        assert!(input.get("password").is_none());
        assert_eq!(
            (ENGINE.steps[2].order_input)(&intent, None).unwrap(),
            json!({"load":"ab"})
        );
    }
}
