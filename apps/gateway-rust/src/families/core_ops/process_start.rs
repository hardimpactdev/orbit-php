use crate::families::{EngineHandler, engine_handler, local_plan, receipt_plan};

local_plan!("process.start.r1");
engine_handler!(EngineHandler {
    supports: |kind| kind == "process.start",
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
});
