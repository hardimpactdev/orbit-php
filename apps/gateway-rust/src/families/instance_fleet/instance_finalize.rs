use serde_json::{Value, json};

use crate::engine::{self, StepRow, receipt_bound::Receipt};
use crate::families::{EngineHandler, receipt_plan};

pub(crate) const KIND: &str = "instance.finalize";
pub(crate) const PLAN: &str = "instance.finalize.r1";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

pub(crate) fn skip_probe(steps: &[StepRow], step: &StepRow) -> bool {
    step.name == "verify-reload"
        && step.status == "pending"
        && steps
            .iter()
            .any(|other| other.name == "signal-reload" && other.status == "failed")
}

pub(crate) fn result(steps: &[StepRow]) -> Option<Value> {
    let verified = steps.iter().find(|step| {
        matches!(step.name.as_str(), "verify-reload" | "verify-restart") && step.status == "done"
    })?;
    let signal = steps.iter().find(|step| step.name == "signal-reload")?;
    let elapsed = verified
        .done_ms?
        .saturating_sub(signal.first_sent_ms?)
        .max(0);
    Some(json!({"restart_ms": elapsed, "reloaded": verified.name == "verify-reload"}))
}

fn probe_evidence(expected: &Value, stdout: &str) -> bool {
    let Some(expected) = expected.as_str() else {
        return false;
    };
    let Some(body) = serde_json::from_str::<Value>(stdout)
        .ok()
        .and_then(|value| {
            value["body"]
                .as_str()
                .and_then(|body| serde_json::from_str::<Value>(body).ok())
        })
    else {
        return false;
    };
    body["label"].as_str() == Some(expected)
}

pub(crate) fn probe_deadline(steps: &[StepRow], step: &StepRow) -> Option<i64> {
    if !matches!(step.name.as_str(), "verify-reload" | "verify-restart") {
        return None;
    }
    let signal = steps.iter().find(|other| other.name == "signal-reload")?;
    let started = signal.first_sent_ms?;
    Some(if step.name == "verify-reload" {
        started + 2_000
    } else {
        started + 30_000
    })
}

pub(crate) async fn read(id: i64, step: &StepRow, spec: &Value, deadline: i64) -> Option<Receipt> {
    let unmet = || Receipt::Failed {
        code: "http.probe_unmet".to_owned(),
    };
    let left = deadline.saturating_sub(engine::now_ms());
    if left <= 0 {
        return Some(unmet());
    }
    let mut input = spec["input"].clone();
    input["budget_ms"] = json!(left.min(1_500));
    let observed = engine::request_read(id, step.node_id, &step.name, &step.action, input).await;
    let diagnostic = match observed {
        Ok(Some(line)) if line["status"] == "output" => {
            if line["stdout"]
                .as_str()
                .is_some_and(|body| probe_evidence(&spec["expect"]["finalize_label"], body))
                && engine::now_ms() <= deadline
            {
                return Some(Receipt::Done(String::new()));
            }
            "label-mismatch"
        }
        Ok(Some(line)) => match line["code"].as_str() {
            Some("http.probe_too_large") => "response-too-large",
            Some("http.probe_body_invalid") => "invalid-response-body",
            Some("http.probe_unmet") => "probe-unmet",
            Some("host.input_invalid") => "invalid-probe",
            _ => "no-output",
        },
        Ok(None) => "read-refused",
        Err(_) => "read-failed",
    };
    eprintln!("instance.finalize label read {diagnostic}");
    (engine::now_ms() >= deadline).then(unmet)
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_probe_requires_a_top_level_label_in_the_observed_body() {
        let expected = json!("ready.fixture");
        assert!(probe_evidence(
            &expected,
            &json!({"body": "{\"label\":\"ready.fixture\"}"}).to_string()
        ));
        assert!(!probe_evidence(
            &expected,
            &json!({"body": "{\"nested\":{\"label\":\"ready.fixture\"}}"}).to_string()
        ));
        assert!(!probe_evidence(
            &expected,
            &json!({"label": "ready.fixture"}).to_string()
        ));
    }
}

crate::families::engine_handler!(HANDLER);
