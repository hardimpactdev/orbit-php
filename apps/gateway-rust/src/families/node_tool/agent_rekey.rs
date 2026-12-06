use crate::{
    activity_http::gateway_db,
    engine,
    families::{EngineHandler, receipt_plan},
};

const KIND: &str = "node.agent_rekey";
pub(crate) const PLAN: &str = "node.agent_rekey.r1";
pub(crate) const WRITE_STEP: &str = "write-agent-key";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

#[derive(laravel::db::FromRow)]
struct Transfer {
    sealed: String,
}

/// The sealed key of a running rekey: the Node's one transfer, while it still holds the key this Operation admitted. The
/// transfer outlives a failed attempt, so a retry sends the same key; it goes only when the pending key settles.
pub(crate) async fn sealed_transfer(id: i64) -> laravel::Result<String> {
    let row = gateway_db()?
        .query(
            "SELECT t.sealed FROM node_agent_rekey_transfers t
                JOIN operations o ON o.target_type='node' AND o.target_id=t.node_id
                    AND json_extract(o.input, '$._agent_rekey.verifier_hash')=t.verifier_hash
                WHERE o.id=? AND o.kind=? AND o.status='running'",
        )
        .bind(id)
        .bind(KIND)
        .select_one_as::<Transfer>()
        .await
        .map_err(|_| engine::fail("node.agent_rekey_transfer_unavailable"))?;
    row.map(|row| row.sealed)
        .ok_or_else(|| engine::fail("node.agent_rekey_transfer_unavailable"))
}

crate::families::engine_handler!(HANDLER);

crate::families::local_plan!(PLAN);
