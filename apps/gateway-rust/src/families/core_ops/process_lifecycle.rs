use crate::families::{EngineHandler, receipt_plan};

pub(crate) const PLANS: &[&str] = &[
    "process.create.r1",
    "process.destroy.r1",
    "process.install_instance_definitions.r1",
    "process.upgrade.r1",
];

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| {
        matches!(
            kind,
            "process.create"
                | "process.destroy"
                | "process.install_instance_definitions"
                | "process.upgrade"
        )
    },
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};
