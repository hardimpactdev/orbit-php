//! An explicitly held fleet pass observes each admitted Node without changing it.
use std::time::Duration;

use orbit_nats::machine::Outcome;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{claim, end, gateway_db};
use crate::engine::{now_ms, request_read};

const KIND: &str = "fleet.reboot";
pub(crate) const PLAN: &str = "fleet.reboot.held.r1";

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, _| Box::pin(advance(id)),
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

fn incompatible() -> laravel::Error {
    laravel::abort_with(503, "engine.reboot_plan_mismatch")
}

#[derive(Deserialize)]
struct Member {
    node_id: i64,
    name: String,
    defer: String,
    group: u8,
    kind: String,
    ci_project: Option<String>,
    gateway: Option<Value>,
}

#[derive(Deserialize)]
struct Boot {
    boot_id: String,
}

#[derive(Deserialize)]
struct Kernel {
    release: String,
}

#[derive(Deserialize)]
struct FailedUnits {
    units: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Marker {
    Present { mtime_unix_seconds: i64 },
    Absent,
}

struct Assessment {
    operation: i64,
    ordinal: usize,
    node: i64,
    deadline: i64,
}

#[derive(Clone, Copy)]
enum ReadFailure {
    Unreachable,
    Cut,
    Failed,
}

impl Assessment {
    async fn read<T: DeserializeOwned>(
        &self,
        label: &str,
        action: &str,
        input: Value,
    ) -> Result<T, ReadFailure> {
        // A cancellation can land between any two reads, while PHP retains terminal ownership.
        let active = gateway_db()
            .map_err(|_| ReadFailure::Cut)?
            .query("select count(*) from operations where id = ? and status = 'running' and cancel_requested_at is null")
            .bind(self.operation)
            .scalar::<i64>()
            .await
            .map_err(|_| ReadFailure::Cut)?;
        if active != Some(1) {
            return Err(ReadFailure::Cut);
        }
        let remaining = (self.deadline - now_ms()).clamp(0, 3_000);
        if remaining == 0 {
            return Err(ReadFailure::Cut);
        }
        let name = format!("node-{}-{label}", self.ordinal);
        let receipt = tokio::time::timeout(
            Duration::from_millis(remaining as u64),
            request_read(self.operation, self.node, &name, action, input),
        )
        .await
        .map_err(|_| {
            if now_ms() >= self.deadline {
                ReadFailure::Cut
            } else {
                ReadFailure::Unreachable
            }
        })?
        .map_err(|_| ReadFailure::Unreachable)?;
        decode_read(receipt)
    }

    async fn observe(&self, member: &Member) -> Result<Value, ReadFailure> {
        let before: Boot = self
            .read("boot-before", "machine.boot.read", json!({}))
            .await?;
        let marker: Marker = self
            .read(
                "marker",
                "file.stat",
                json!({"path": "/var/run/reboot-required"}),
            )
            .await?;
        let kernel: Kernel = self
            .read("kernel", "machine.kernel.read", json!({}))
            .await?;
        let failed: FailedUnits = self
            .read(
                "failed-units",
                "systemd.unit.failed_list",
                json!({"timeout_seconds": 2}),
            )
            .await?;
        let after: Boot = self
            .read("boot-after", "machine.boot.read", json!({}))
            .await?;
        if before.boot_id != after.boot_id {
            return Err(ReadFailure::Cut);
        }
        let mut row = json!({"node_id": member.node_id, "name": member.name, "kernel_before": kernel.release});
        match marker {
            Marker::Absent => row["outcome"] = "not_due".into(),
            Marker::Present { mtime_unix_seconds } => {
                let since = laravel::time::Timestamp::from_second(mtime_unix_seconds)
                    .map_err(|_| ReadFailure::Failed)?;
                row["outcome"] = "deferred".into();
                row["reason"] = "operator_hold".into();
                row["boot_id_before"] = before.boot_id.into();
                row["due_since"] = since.strftime("%Y-%m-%dT%H:%M:%SZ").to_string().into();
            }
        }
        // Stock records the pre-boot failed list internally without exposing it in held rows.
        Ok(json!({"row": row, "failed_units": failed.units}))
    }
}

fn decode_read<T: DeserializeOwned>(receipt: Option<Value>) -> Result<T, ReadFailure> {
    let receipt = receipt.ok_or(ReadFailure::Failed)?;
    let Outcome::Output { stdout } =
        serde_json::from_value(receipt).map_err(|_| ReadFailure::Failed)?
    else {
        return Err(ReadFailure::Failed);
    };
    serde_json::from_str(&stdout).map_err(|_| ReadFailure::Failed)
}

async fn load(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<Option<(super::Operation, Value, Value)>> {
    tx.query("update operations set id = id where id = ?")
        .bind(id)
        .statement()
        .await?;
    let Some(row) = tx.query(
        "select kind, operation_version, parent_operation_id, target_type, target_id, node_id,
         triggered_by, lock_key, status, cancel_requested_at, input, state from operations where id = ?",
    ).bind(id).select_one_as::<super::Operation>().await? else {
        return Ok(None);
    };
    if !matches!(row.status.as_str(), "queued" | "running") {
        return Ok(None);
    }
    let input: Value = serde_json::from_str(&row.input).map_err(|_| incompatible())?;
    let state: Value = serde_json::from_str(&row.state).map_err(|_| incompatible())?;
    if row.kind != KIND
        || row.operation_version != 1
        || row.parent_operation_id.is_some()
        || row.target_type != "fleet"
        || row.target_id <= 0
        || row.lock_key.as_deref() != Some(&format!("fleet_reboot:{}", row.target_id))
        || state["swamp_run_id"] != format!("engine-{id}")
        || state["engine"]["owner"] != "rust"
        || state["engine"]["instance_plan"] != PLAN
        || input["intent"]["window"]["enforced"] != false
    {
        return Err(incompatible());
    }
    Ok(Some((row, input, state)))
}

fn members(input: &Value, serving: i64, swamp: i64) -> laravel::Result<Vec<Member>> {
    let order = input["intent"]["order"]
        .as_array()
        .filter(|order| !order.is_empty())
        .ok_or_else(incompatible)?;
    let admitted = input["intent"]["nodes"]
        .as_object()
        .filter(|nodes| nodes.len() == order.len())
        .ok_or_else(incompatible)?;
    let mut previous = (0, 0);
    order
        .iter()
        .map(|value| {
            let id = value
                .as_i64()
                .filter(|id| *id > 0 && *id != serving && *id != swamp)
                .ok_or_else(incompatible)?;
            let member: Member = serde_json::from_value(
                admitted
                    .get(&id.to_string())
                    .ok_or_else(incompatible)?
                    .clone(),
            )
            .map_err(|_| incompatible())?;
            let key = (member.group, id);
            if member.node_id != id
                || member.defer != "operator_hold"
                || member.kind != "node"
                || !(1..5).contains(&member.group)
                || member.ci_project.is_some()
                || member.gateway.is_some()
                || key <= previous
            {
                return Err(incompatible());
            }
            previous = key;
            Ok(member)
        })
        .collect()
}

async fn advance(id: i64) -> laravel::Result<()> {
    let db = gateway_db()?;
    // Stay within PHP's private request budget. Redelivery resumes at the committed ordinal.
    let stop = now_ms() + 7_000;
    loop {
        let mut tx = db.begin().await?;
        let Some((row, input, mut state)) = load(&mut tx, id).await? else {
            return Ok(());
        };
        if !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let members = members(&input, row.target_id, row.node_id)?;
        let deadline = state["engine"]["deadline_ms"]
            .as_i64()
            .ok_or_else(incompatible)?;
        claim(&mut tx, id, &row, &mut state).await?;
        let observations = state["engine"]["reboot_observations"]
            .as_array()
            .ok_or_else(incompatible)?;
        let ordinal = observations.len();
        let mut rows: Vec<_> = observations
            .iter()
            .map(|observation| observation["row"].clone())
            .collect();
        let status = if row.cancel_requested_at.is_some() {
            Some(("cancelled", Some("operation.cancelled")))
        } else if now_ms() >= deadline {
            Some(("failed", Some("operation.timed_out")))
        } else if rows.last().is_some_and(|last| last["outcome"] == "failed") {
            rows.extend(members.iter().skip(ordinal).map(|member| {
                json!({"node_id": member.node_id, "name": member.name, "outcome": "skipped", "reason": "halted"})
            }));
            Some(("failed", Some("operation.native_failed")))
        } else if ordinal == members.len() {
            Some(("succeeded", None))
        } else {
            None
        };
        if let Some((status, code)) = status {
            end(
                &mut tx,
                id,
                state,
                json!({"status": status, "error_code": code, "result": {"nodes": rows}}),
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        }
        let member = members.get(ordinal).ok_or_else(incompatible)?;
        tx.commit().await?;
        if stop - now_ms() < 3_000 {
            return Err(laravel::abort_with(503, "engine.reboot_cursor_pending"));
        }
        let assessment = Assessment {
            operation: id,
            ordinal,
            node: member.node_id,
            deadline: deadline.min(stop),
        };
        let observed = match assessment.observe(member).await {
            Ok(observed) => observed,
            Err(_) if now_ms() < deadline && stop - now_ms() >= 2_500 => assessment
                .observe(member)
                .await
                .unwrap_or_else(|failure| failed(member, failure)),
            Err(_) if now_ms() >= stop && now_ms() < deadline => {
                return Err(laravel::abort_with(503, "engine.reboot_cursor_pending"));
            }
            Err(failure) => failed(member, failure),
        };

        let mut tx = db.begin().await?;
        let Some((current, _, mut state)) = load(&mut tx, id).await? else {
            return Ok(());
        };
        if state["engine"]["finished_ms"].is_null()
            && current.cancel_requested_at.is_none()
            && now_ms() < deadline
        {
            let observations = state["engine"]["reboot_observations"]
                .as_array_mut()
                .ok_or_else(incompatible)?;
            if observations.len() == ordinal {
                observations.push(observed);
                tx.query("update operations set state = ?, sequence = sequence + 1, updated_at = ? where id = ?")
                    .bind(state.to_string())
                    .bind(super::timestamp())
                    .bind(id)
                    .statement()
                    .await?;
            }
        }
        tx.commit().await?;
    }
}

fn failed(member: &Member, failure: ReadFailure) -> Value {
    let mut row = json!({"node_id": member.node_id, "name": member.name, "outcome": "failed",
    "step": "drain", "error_code": match failure {
        ReadFailure::Unreachable => "fleet.node_unreachable",
        ReadFailure::Cut => "fleet.reboot_cut",
        ReadFailure::Failed => "fleet.reboot_drain_failed",
    }});
    if matches!(failure, ReadFailure::Unreachable) {
        row["error_detail"] = "The Node did not return a signed assessment reply.".into();
    }
    if matches!(failure, ReadFailure::Failed) {
        row["failed_units"] = json!([]);
    }
    json!({"row": row, "failed_units": []})
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod assessment_tests {
    use super::*;

    #[test]
    fn assessment_failure_distinguishes_unreachable_cut_and_failed_reads() {
        let member = Member {
            node_id: 7,
            name: "held-node".into(),
            defer: "operator_hold".into(),
            group: 0,
            kind: "ordinary".into(),
            ci_project: None,
            gateway: None,
        };
        let unreachable = failed(&member, ReadFailure::Unreachable);
        assert_eq!(unreachable["row"]["error_code"], "fleet.node_unreachable");
        assert!(unreachable["row"]["error_detail"].is_string());
        let cut = failed(&member, ReadFailure::Cut);
        assert_eq!(cut["row"]["error_code"], "fleet.reboot_cut");
        assert!(cut["row"]["error_detail"].is_null());
        let drain_failure = failed(&member, ReadFailure::Failed);
        assert_eq!(
            drain_failure["row"]["error_code"],
            "fleet.reboot_drain_failed"
        );
        assert_eq!(drain_failure["row"]["failed_units"], json!([]));
        for receipt in [
            None,
            Some(json!({"status":"failed", "code":"unit.read_failed"})),
            Some(json!({"status":"output", "stdout":"malformed"})),
        ] {
            assert!(matches!(
                decode_read::<Boot>(receipt),
                Err(ReadFailure::Failed)
            ));
        }
    }
}

crate::families::engine_handler!(HANDLER);
