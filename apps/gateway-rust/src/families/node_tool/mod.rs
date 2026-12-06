//! Candidate admission for the approved Node and Cluster Router Set slices.
//! PHP owns caller authorization and canonical request fingerprints.

use laravel::{db::sqlx, routing::Routing};
use orbit_executor_core::action::Action;
use orbit_nats::{
    machine::{OrderPayload, Outcome, Receipt},
    subjects,
};
use sha2::{Digest, Sha256};

use crate::route_engine::Step;

pub(crate) mod add;
pub(crate) mod agent_rekey;
#[allow(dead_code, reason = "first-Router bind and projection pending")]
mod cluster_router_set;
#[allow(
    dead_code,
    reason = "private candidate transport pending Operation qualification"
)]
mod control_ssh;
pub(crate) mod converge;
pub(crate) mod inventory;
mod inventory_receipt;
pub(crate) mod remove;
pub(crate) mod role_relocate;
mod role_relocate_dns;
pub(crate) mod role_remove;
mod roles;
mod scope;
#[cfg(test)]
mod ssh_fixture_tests;
pub(crate) mod ssh_operations;
pub(crate) mod update;
pub(crate) mod worker_known_hosts;
mod worker_known_hosts_runtime;

use scope::Scope;

pub(crate) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/nodes/{node}/roles", roles::add_or_converge);
        route.delete("/v1/nodes/{node}/roles/{role}", roles::remove);
    });
}

#[derive(Debug, PartialEq, Eq)]
enum Admission {
    Replay(i64),
    Conflict,
    OutsideScope,
    Blocked,
}

struct RequestKey<'a> {
    key: &'a str,
    fingerprint: &'a str,
    parent: Option<i64>,
}

/// Called with a fingerprint and scope snapshot from the authorized Gateway admission owner.
/// Replay precedes scope selection so missing live records do not prevent returning an existing
/// receipt. The operation id is all this returns: the ordinary authorized read owns its envelope.
#[allow(
    dead_code,
    reason = "candidate admission stays private until fleet qualification"
)]
async fn admit(
    db: &mut sqlx::SqliteConnection,
    scope: Scope<'_>,
    request: Option<RequestKey<'_>>,
) -> sqlx::Result<Admission> {
    let rekey;
    let request = match scope {
        Scope::AgentRekey {
            node,
            attempt,
            active_managed_linux: true,
            ..
        } if node > 0 && attempt > 0 => {
            rekey = rekey_identity(node, attempt);
            Some(RequestKey {
                key: &rekey.0,
                fingerprint: &rekey.1,
                parent: None,
            })
        }
        Scope::AgentRekey { .. } => return Ok(Admission::OutsideScope),
        _ => request,
    };
    if let Some(request) = request {
        let saved: Option<(i64, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT o.id, saved.fingerprint, coalesce(o.parent_operation_id,
                json_extract(o.state, '$.conn_launch_owner'),
                json_extract(o.input, '$.launch_operation_id'),
                json_extract(o.input, '$.proof_operation_id'))
            FROM (
                SELECT id, idempotency_fingerprint AS fingerprint, 0 AS priority
                FROM operations WHERE kind = ?1 AND idempotency_key = ?2
                UNION ALL
                SELECT o.id, a.fingerprint, 1
                FROM operation_idempotency_aliases a JOIN operations o ON o.id = a.operation_id
                WHERE a.kind = ?1 AND a.key = ?2
            ) AS saved JOIN operations o ON o.id = saved.id
            ORDER BY saved.priority LIMIT 1",
        )
        .bind(scope.kind())
        .bind(request.key)
        .fetch_optional(&mut *db)
        .await?;
        if let Some((id, fingerprint, owner)) = saved {
            return Ok(
                if fingerprint.as_deref() == Some(request.fingerprint)
                    && request.parent.is_none_or(|parent| owner == Some(parent))
                {
                    Admission::Replay(id)
                } else {
                    Admission::Conflict
                },
            );
        }
    }

    if let Scope::SshAccessConverge {
        node,
        digest: Some(digest),
        ..
    } = scope
    {
        // Check the latest matching receipt before evaluating readiness, even when an older
        // successful receipt was ready. This is the stock Node SSH access reuse rule.
        let saved: Option<(i64, String, Option<i64>)> = sqlx::query_as(
            "SELECT id, status, json_type(result, '$.ssh_access_ready') = 'true'
            FROM operations WHERE kind = 'node.ssh_access_converge'
                AND target_type = 'node' AND target_id = ?
                AND json_extract(input, '$.intent.digest') = ?
                AND status IN ('queued', 'running', 'succeeded')
            ORDER BY id DESC LIMIT 1",
        )
        .bind(node)
        .bind(digest)
        .fetch_optional(&mut *db)
        .await?;
        if let Some((id, status, ready)) = saved
            && (status != "succeeded" || ready == Some(1))
        {
            return Ok(Admission::Replay(id));
        }
    }

    Ok(if scope.matches_chart() {
        Admission::Blocked
    } else {
        Admission::OutsideScope
    })
}

fn rekey_identity(node: i64, attempt: i64) -> (String, String) {
    (
        format!("node-agent-rekey-{node}-{attempt}"),
        hex::encode(Sha256::digest(format!("[{node},{attempt}]"))),
    )
}

/// Application-level destinations for the chart's physical exchanges. The worker must also bind
/// each step's operation, target and nonce before any use of these subjects.
#[allow(dead_code, reason = "transport remains dormant")]
fn exchange_subjects(order: &OrderPayload, exchange: Exchange) -> (String, Option<String>) {
    let node = &order.node;
    match exchange {
        Exchange::Read => (subjects::node_reads(node), None),
        Exchange::Mutation => (
            subjects::node_orders(node),
            Some(subjects::node_receipts(node)),
        ),
    }
}

#[allow(dead_code, reason = "transport remains dormant")]
enum Exchange {
    Read,
    Mutation,
}

/// Decode a terminal mutation result only after the worker has found the recorded publication.
/// The executor uses the order nonce as the message ID for the original result. Refusals
/// use a different ID and remain subject to worker reconciliation.
#[allow(dead_code, reason = "transport remains dormant")]
fn mutation_outcome(
    order: &OrderPayload,
    subject: &str,
    message_id: &str,
    payload: &[u8],
) -> Option<Outcome> {
    if subject != subjects::node_receipts(&order.node) || message_id != order.nonce.to_string() {
        return None;
    }
    let Receipt { node, line } = serde_json::from_slice(payload).ok()?;
    if node != order.node
        || line["operation"].as_str() != Some(order.operation.as_str())
        || line["action"].as_str() != Some(&order.action)
        || line["target"].as_str() != Some(order.target.as_str())
    {
        return None;
    }
    match serde_json::from_value(line).ok()? {
        outcome @ (Outcome::Applied { .. } | Outcome::Output { .. } | Outcome::Failed { .. }) => {
            Some(outcome)
        }
        _ => None,
    }
}

fn steps(node: i64, write: &str, read: &str) -> [Step; 2] {
    [
        Step::host(write, node, Action::FileEnsure, vec![], 60_000, 10_000),
        Step::host(
            read,
            node,
            Action::FileRead,
            vec![write.into()],
            60_000,
            10_000,
        ),
    ]
}

fn matches_step(actual: &Step, expected: &Step) -> bool {
    actual.name == expected.name
        && actual.node_id == expected.node_id
        && actual.target == expected.target
        && actual.action == expected.action
        && actual.after == expected.after
}

#[cfg(test)]
mod tests;
