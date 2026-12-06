use crate::families::{EngineHandler, engine_handler, local_plan, receipt_plan};

crate::firewall_notices::activity_command!("process:destroy");
local_plan!("process.destroy.r2");
engine_handler!(EngineHandler {
    supports: |kind| kind == "process.destroy",
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
});
