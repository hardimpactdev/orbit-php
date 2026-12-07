/// The engine handler of a receipt-plan operation of this family: its `next` step drives the shared receipt plan.
/// Each operation declares it in its own module: `engine_handler!(handler!("instance.deploy", self))`.
macro_rules! handler {
    ($kind:literal, $operation:ident) => {
        $crate::families::EngineHandler {
            supports: |kind| kind == $kind,
            advance: |id, deadline| {
                Box::pin($crate::families::receipt_plan::advance_plan(
                    id,
                    deadline,
                    Some($operation::next),
                ))
            },
            on_receipt: |node, line| {
                Box::pin($crate::families::receipt_plan::on_receipt_plan(
                    node,
                    line,
                    Some($operation::next),
                ))
            },
        }
    };
}

pub(crate) mod admission;
pub(crate) mod alias_intents;
pub(crate) mod clone;
mod completion;
mod connection_environment;
pub(crate) mod create;
mod default_readiness;
mod deploy;
pub(crate) mod environment;
pub(crate) mod mail_update;
pub(crate) mod migrate;
pub(crate) mod native_destroy;
mod node_service_detach;
pub(crate) mod registration_route;
mod removal_inventory;
pub(crate) mod restore;
mod rollback;
pub(crate) mod seed_copy;
mod server_switch;
mod stability;
mod start;
pub(crate) mod transfer;

use super::receipt_plan;
use receipt_plan::Next;

pub(crate) fn register(routing: &mut laravel::routing::Routing) {
    routing.api(|route| {
        route.post(
            "/v1/instances/{instance}/mail",
            mail_update::admit::from_gateway,
        );
    });
}
