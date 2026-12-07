//! Check incoming work against PHP-owned automatic converge admission.
use std::{collections::BTreeSet, process::Stdio, time::Duration};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;

use crate::{
    activity_http::{Answer, error},
    credential_admission::{Operation, Request},
};

/// Access, replay and the SQLite writer reservation belong to the caller.
/// Hold the same transaction through this check and the Operation insert.
pub(crate) struct Work<'a> {
    pub kind: &'a str,
    pub node: i64,
    pub input: &'a Value,
    pub parent: Option<i64>,
    pub caller: i64,
    pub request_id: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Waits {
    waits: Vec<Wait>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Wait {
    pub(crate) node_id: i64,
    #[serde(deserialize_with = "required_holders")]
    pub(crate) holders: Option<Vec<i64>>,
}

fn required_holders<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<i64>>, D::Error> {
    Option::deserialize(deserializer)
}

#[allow(
    dead_code,
    reason = "Shared by the incoming Conn, Instance and Host admissions"
)]
pub(crate) async fn check(
    tx: &mut AnyTransaction<'_>,
    work: Work<'_>,
) -> laravel::Result<Option<Answer>> {
    let caller = work.caller;
    let request_id = work.request_id;
    check_with_wait(tx, work, async move |nodes| {
        let response = crate::credential_admission::send(&Request {
            caller,
            request_id: request_id.to_owned(),
            replay: None,
            operation: Operation::NodeWorkWaits {
                nodes: nodes.to_vec(),
            },
        })
        .await;
        let reply: Waits = response
            .filter(|reply| reply.0 == StatusCode::OK)
            .and_then(|reply| serde_json::from_value(reply.1).ok())
            .ok_or_else(unavailable)?;
        Ok(reply.waits)
    })
    .await
}

pub(crate) async fn check_on_worker(
    tx: &mut AnyTransaction<'_>,
    work: Work<'_>,
) -> laravel::Result<Option<Answer>> {
    check_with_wait(tx, work, async |nodes| {
        let reply = read_php_waits(nodes).await?;
        let typed: Waits = serde_json::from_value(reply).map_err(|_| unavailable())?;
        Ok(typed.waits)
    })
    .await
}

pub(crate) async fn check_with_wait(
    tx: &mut AnyTransaction<'_>,
    work: Work<'_>,
    read_waits: impl AsyncFnOnce(&[i64]) -> laravel::Result<Vec<Wait>>,
) -> laravel::Result<Option<Answer>> {
    if !blocks_on_converge(work.kind) {
        return Ok(None);
    }
    let participants = integers(&work.input["participant_node_ids"])?;
    let nodes: BTreeSet<_> = std::iter::once(work.node).chain(participants).collect();
    let nodes: Vec<_> = nodes.into_iter().collect();
    if nodes.iter().any(|&node| node < 1) {
        return Err(unavailable());
    }
    let lineage = lineage(tx, work.input, work.parent).await?;
    let waits = match read_waits(&nodes).await.and_then(|waits| {
        validate_waits(&nodes, &waits)?;
        Ok(waits)
    }) {
        Ok(waits) => waits,
        Err(_) => {
            return Ok(Some(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "operation.node_admission_unavailable",
                "The Gateway could not check the Node's admission wait.",
                json!({}),
            )));
        }
    };
    if waits.iter().any(|wait| {
        wait.holders
            .as_ref()
            .is_some_and(|holders| holders.iter().all(|holder| !lineage.contains(holder)))
    }) {
        return Ok(Some(busy(
            "An automatic role converge waits for this Node.",
            json!([]),
        )));
    }

    let converges = converges(tx, &nodes, &lineage).await?;
    if converges.is_empty() {
        return Ok(None);
    }
    Ok(Some(busy(
        "Automatic role convergence and Instance work share a Node.",
        json!({"operation_ids": converges}),
    )))
}

fn busy(message: &'static str, details: Value) -> Answer {
    error(
        StatusCode::CONFLICT,
        "operation.target_busy",
        message,
        details,
    )
}

fn blocks_on_converge(kind: &str) -> bool {
    kind.starts_with("conn.")
        || kind.starts_with("process.")
        || kind.starts_with("instance.deploy")
        || matches!(
            kind,
            "instance.node_service_detach"
                | "instance.mail_update"
                | "instance.server_switch"
                | "instance.connection_environment"
                | "instance.create"
                | "instance.complete"
                | "instance.migrate"
                | "instance.clone"
                | "instance.restore"
                | "instance.transfer"
        )
}

fn predecessors(input: &Value, parent: Option<i64>) -> impl Iterator<Item = i64> + '_ {
    parent.into_iter().filter(|id| *id != 0).chain(
        input
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| {
                key.ends_with("_operation_id")
                    .then(|| value.as_i64())
                    .flatten()
                    .filter(|id| *id != 0)
            }),
    )
}

async fn lineage(
    tx: &mut AnyTransaction<'_>,
    input: &Value,
    parent: Option<i64>,
) -> laravel::Result<BTreeSet<i64>> {
    let mut visited = BTreeSet::new();
    let mut next: BTreeSet<_> = predecessors(input, parent).collect();
    for depth in 0..4 {
        if next.is_empty() {
            break;
        }
        let ids = serde_json::to_string(&next)?;
        visited.append(&mut next);
        if depth == 3 {
            break;
        }
        let rows = tx
            .query("select parent_operation_id,input from operations where id in (select value from json_each(?))")
            .bind(ids)
            .select_as::<(Option<i64>, String)>()
            .await?;
        for (parent, input) in rows {
            let input: Value = serde_json::from_str(&input)?;
            next.extend(predecessors(&input, parent).filter(|id| !visited.contains(id)));
        }
    }
    Ok(visited)
}

// Match PHP's three indexed candidate reads while the caller holds the SQLite writer.
// Converge cannot own a Rust-local plan or hold native cancellation for a copy step.
const CONVERGE_BLOCKERS: &str = "
    with target_nodes as (select value from json_each(?)),
    candidates as (
        select id from operations indexed by operations_kind_node_id_status_created_at_index
        where kind='node.converge' and node_id in target_nodes
          and status in ('queued','running','waiting')
        union
        select id from operations indexed by operations_lock_key_unique
        where lock_key is not null and kind='node.converge' and node_id in target_nodes
        union
        select id from operations indexed by operations_error_code_index
        where error_code='operation.timed_out' and status='failed'
          and kind='node.converge' and node_id in target_nodes
          and json_type(state,'$.native_cancel_requested_at')='text'
          and julianday(json_extract(state,'$.native_cancel_requested_at')) > julianday('now','-60 minutes')
          and json_extract(state,'$.native_cancel_confirmed_at') is null
          and json_extract(state,'$.swamp_run_id') is not null
          and json_type(state,'$.native_timeout') in ('array','object')
          and json_extract(state,'$.native_timeout.native_terminal_status') is null
    )
    select id,json_extract(state,'$.admitted_beside') from operations
    where id in (select id from candidates)
      and json_extract(input,'$._converge.intent.automatic')=true
    order by id";

async fn converges(
    tx: &mut AnyTransaction<'_>,
    nodes: &[i64],
    lineage: &BTreeSet<i64>,
) -> laravel::Result<Vec<i64>> {
    let rows = tx
        .query(CONVERGE_BLOCKERS)
        .bind(serde_json::to_string(nodes)?)
        .select_as::<(i64, Option<String>)>()
        .await?;
    let mut blocking = Vec::new();
    for (id, beside) in rows {
        let beside = beside
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or(Value::Null);
        if integers(&beside)?
            .iter()
            .all(|holder| !lineage.contains(holder))
        {
            blocking.push(id);
        }
    }
    Ok(blocking)
}

fn integers(value: &Value) -> laravel::Result<Vec<i64>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    value
        .as_array()
        .ok_or_else(unavailable)?
        .iter()
        .map(|value| value.as_i64().ok_or_else(unavailable))
        .collect()
}

fn validate_waits(nodes: &[i64], reply: &[Wait]) -> laravel::Result<()> {
    if !reply
        .iter()
        .map(|wait| wait.node_id)
        .eq(nodes.iter().copied())
    {
        return Err(unavailable());
    }
    Ok(())
}

pub(crate) async fn read_php_waits(nodes: &[i64]) -> laravel::Result<Value> {
    const MAX_REPLY: usize = 1_048_576;
    let path = std::env::var_os("ORBIT_RUST_CADDY_PROVIDER").ok_or_else(unavailable)?;
    let php = std::env::var_os("ORBIT_RUST_CADDY_PHP").ok_or_else(unavailable)?;
    let mut child = tokio::process::Command::new(php)
        .arg(path)
        .arg("node-work-waits")
        .arg(serde_json::to_string(nodes)?)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| unavailable())?;
    let stdout = child.stdout.take().ok_or_else(unavailable)?;
    let bytes = tokio::time::timeout(Duration::from_secs(3), async {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_REPLY as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > MAX_REPLY || !child.wait().await?.success() {
            return Err(std::io::Error::other("Node admission cache reader failed"));
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    let reply: Value = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    let typed: Waits = serde_json::from_value(reply.clone()).map_err(|_| unavailable())?;
    validate_waits(nodes, &typed.waits)?;
    Ok(reply)
}

fn unavailable() -> laravel::Error {
    laravel::abort_with(503, "operation.node_admission_unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn applies_wait_priority_lineage_participants_and_unsettled_converges()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application
            .scope(async || {
                let db = crate::activity_http::gateway_db()?;
                for statement in [
                    "create table operations (id integer primary key, parent_operation_id integer,
                        node_id integer, kind text, input text, state text, status text,
                        lock_key text, error_code text, created_at text)",
                    "create index operations_kind_node_id_status_created_at_index
                        on operations(kind, node_id, status, created_at)",
                    "create unique index operations_lock_key_unique on operations(lock_key)",
                    "create index operations_error_code_index on operations(error_code)",
                    r#"insert into operations (id,parent_operation_id,input) values
                        (10,11,'{}'),(11,null,'{"create_operation_id":12}'),
                        (12,13,'{}'),(13,14,'{}'),(14,null,'{}')"#,
                    r#"insert into operations (id,node_id,kind,input,state,status,lock_key,error_code) values
                        (41,4,'node.converge','{"_converge":{"intent":{"automatic":true}}}','{"admitted_beside":[13]}','running',null,null),
                        (42,7,'node.converge','{"_converge":{"intent":{"automatic":true}}}','{"admitted_beside":[14]}','succeeded','node:7',null),
                        (43,7,'node.converge','{"_converge":{"intent":{"automatic":true}}}','{}','succeeded',null,null),
                        (44,7,'node.converge','{"_converge":{"intent":{"automatic":false}}}','{}','running',null,null),
                        (45,8,'node.converge','{"_converge":{"intent":{"automatic":true}}}','{}','running',null,null),
                        (46,7,'node.converge','{"_converge":{"intent":{"automatic":true}}}',
                            json_object('native_cancel_requested_at',datetime('now'),'swamp_run_id','pending',
                                'native_timeout',json_object()),'failed',null,'operation.timed_out'),
                        (47,7,'node.converge','{"_converge":{"intent":{"automatic":true}}}',
                            json_object('native_cancel_requested_at',datetime('now','-61 minutes'),'swamp_run_id','old',
                                'native_timeout',json_object()),'failed',null,'operation.timed_out'),
                        (48,7,'node.converge','{"_converge":{"intent":{"automatic":true}}}',
                            json_object('native_cancel_requested_at',datetime('now'),'swamp_run_id','ended',
                                'native_timeout',json_object('native_terminal_status','failed')),'failed',null,'operation.timed_out'),
                        (49,4,'node.converge','{"_converge":{"intent":{"automatic":true}}}','{}','waiting','node:4',null)"#,
                    r#"with recursive history(id) as (
                        values (1000) union all select id + 1 from history where id < 10999
                    ) insert into operations (id,node_id,kind,input,status)
                      select id,4,'node.converge','{"_converge":{"intent":{"automatic":true}}}','succeeded' from history"#,
                ] {
                    db.query(statement).statement().await?;
                }
                let plan = db.query(laravel::db::sqlx::AssertSqlSafe(format!(
                    "explain query plan {CONVERGE_BLOCKERS}"
                ))).bind("[4,7]").select_as::<(i64, i64, i64, String)>().await?;
                let searches: Vec<_> = plan.iter().map(|(_, _, _, detail)| detail.as_str())
                    .filter(|detail| detail.starts_with("SEARCH operations ")).collect();
                for index in [
                    "operations_kind_node_id_status_created_at_index",
                    "operations_lock_key_unique",
                    "operations_error_code_index",
                    "INTEGER PRIMARY KEY",
                ] {
                    assert!(searches.iter().any(|search| search.contains(index)), "{plan:?}");
                }
                let mut tx = db.begin().await?;
                let input = json!({"create_operation_id":10,"participant_node_ids":[7,4]});
                let work = |kind| Work {
                    kind, node:4, input:&input, parent:None, caller:3, request_id:"fixture",
                };
                let wait = |holder| Waits { waits:vec![
                    Wait {node_id:4,holders:None}, Wait {node_id:7,holders:Some(vec![holder])}
                ] };
                let answer = check_with_wait(&mut tx, work("instance.complete"), async |nodes| {
                    assert_eq!(nodes, [4,7]);
                    Ok(wait(14).waits)
                }).await?.unwrap();
                assert_eq!(answer.1["error"]["message"], "An automatic role converge waits for this Node.");
                assert_eq!(answer.1["error"]["details"], json!([]));
                let answer = check_with_wait(&mut tx, work("instance.complete"), async |_| Ok(wait(13).waits))
                    .await?.unwrap();
                assert_eq!(answer.1["error"]["details"]["operation_ids"],json!([42,46,49]));
                let answer = check_with_wait(&mut tx, work("instance.create"), async |_| Err(unavailable()))
                    .await?.unwrap();
                assert_eq!(answer.0, StatusCode::SERVICE_UNAVAILABLE);
                assert!(check_with_wait(&mut tx, work("instance.destroy"), async |_| {
                    panic!("removal must not consult the wait")
                }).await?.is_none());
                Ok(())
            })
            .await
    }

    #[test]
    fn typed_reply_requires_every_node_and_explicit_cache_status() {
        let valid: Waits =
            serde_json::from_str(r#"{"waits":[{"node_id":4,"holders":null}]}"#).unwrap();
        assert!(validate_waits(&[4], &valid.waits).is_ok());
        assert!(validate_waits(&[5], &valid.waits).is_err());
        assert!(validate_waits(&[4, 5], &valid.waits).is_err());
        assert!(serde_json::from_str::<Waits>(r#"{"waits":[{"node_id":4}]}"#).is_err());
        assert!(
            serde_json::from_str::<Waits>(r#"{"waits":[{"node_id":4,"holders":["8"]}]}"#).is_err()
        );
    }
}
