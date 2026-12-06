//! `node.role_remove` on the generic receipt-plan engine: PHP binds the typed steps across the Nodes the removal names
//! (`RustNodeRoleRemoval`), and the engine sends them in order and records each receipt.
use crate::families::{EngineHandler, receipt_plan};

const KIND: &str = "node.role_remove";
pub(crate) const PLAN: &str = "node.role_remove.r1";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

crate::families::engine_handler!(HANDLER);
crate::families::local_plan!(PLAN);
