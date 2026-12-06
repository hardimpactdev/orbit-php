use orbit_executor_core::executor::{ORDER_EXPIRED, RUN_INTERRUPTED};
use orbit_nats::machine::Outcome;
use serde_json::Value;

use super::Run;

pub(super) fn outcome(line: &Value, run: &Run) -> Option<Outcome> {
    let result = if line["status"] == "refused" && line["reason"] == "replayed_nonce" {
        &line["first"]
    } else {
        line
    };
    if result["operation"] != line["operation"]
        || result["action"] != run.step.action
        || result["target"] != run.step.target
    {
        return None;
    }
    let outcome = serde_json::from_value::<Outcome>(result.clone()).ok()?;
    match &outcome {
        Outcome::Failed { code, .. }
            if code == ORDER_EXPIRED
                || (code == RUN_INTERRUPTED
                    && !(run.op.kind == super::super::create::worker::KIND
                        && super::super::create::worker::mutates(run.spec.action))
                    // An import's interrupted start ends the run, its state unknown.
                    && run.op.kind != super::super::import::KIND
                    && run.op.kind != super::super::server_create::KIND
                    && run.spec.action != orbit_executor_core::action::Action::DatabaseSqlWrite)
                || code.starts_with("blob.") =>
        {
            None
        }
        Outcome::Applied { .. }
        | Outcome::Output { .. }
        | Outcome::Done
        | Outcome::Failed { .. } => Some(outcome),
        _ => None,
    }
}
