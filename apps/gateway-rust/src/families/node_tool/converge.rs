use crate::families::{EngineHandler, receipt_plan};

pub(crate) const PLAN: &str = "node.converge.r1";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == "node.converge",
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

crate::families::engine_handler!(HANDLER);

crate::families::local_plan!(PLAN);
