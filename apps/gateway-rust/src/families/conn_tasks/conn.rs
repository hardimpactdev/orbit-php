mod attempt;
mod gateway;
mod http;
mod launch;
#[expect(
    dead_code,
    reason = "Managed authority notices are staged until the revocation coordinator calls the publisher"
)]
mod notices;
mod selection;
pub(super) mod thread_refresh;

use selection::{
    MAX_ROWS, Pairing, Receipt, RevocationError, Session, link_receipt, select, valid_id,
};

pub(super) use gateway::register;
pub(super) use gateway::register_worker;

pub(crate) mod public;
