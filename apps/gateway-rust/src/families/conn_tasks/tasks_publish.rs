use crate::families::{EngineHandler, receipt_plan};

const KIND: &str = "tasks.publish";
pub(crate) const PLAN: &str = "tasks.publish.r1";

pub(super) const ENGINE_HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

crate::families::engine_handler!(ENGINE_HANDLER);

crate::families::local_plan!(PLAN);
