use crate::families::{EngineHandler, engine_handler, local_plan, receipt_plan};

local_plan!("process.update.r1");
engine_handler!(EngineHandler {
    supports: |kind| kind == "process.update",
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
});
crate::firewall_notices::activity_command!("process:update");
