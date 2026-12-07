//! Machine bus payloads.
use crate::ids::{NodeId, Nonce, OperationId, TargetId};
use serde::{Deserialize, Serialize};
/// The largest order the executor reads, in bytes.
pub const MAX_ORDER_BYTES: usize = 4096;

/// How far ahead of the executor's clock an expiry may be, in milliseconds.
pub const MAX_EXPIRY_AHEAD_MS: u64 = 10_000;

/// The signed payload. Unknown fields refuse.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderPayload {
    /// Primitive wire name.
    pub action: String,
    /// Receiving Node.
    pub node: NodeId,
    /// Action target.
    pub target: TargetId,
    /// Owning Operation.
    pub operation: OperationId,
    /// Order replay identifier.
    pub nonce: Nonce,
    /// Expiry in Unix milliseconds.
    pub expires_ms: u64,
    #[serde(default, skip_serializing_if = "PowerCheck::is_default")]
    /// Additional power requirement.
    pub power_check: PowerCheck,
    /// The primitive's public typed input (ADR 0271). The primitive checks it against its own schema; an action without input
    /// receives `null`.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    /// Public primitive input.
    pub input: serde_json::Value,
}

/// An additional requirement or exception derived from the admitted container intent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PowerCheck {
    /// Use the action's normal checks.
    #[default]
    Default,
    /// Sleep requires Caddy's marker rule.
    Route,
    /// Wake an Instance that has no web unit without probing its app port.
    NoWeb,
    /// Resume for a deploy or start. The workflow owns readiness and the marker.
    Resume,
}

impl PowerCheck {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde passes the field by reference"
    )]
    fn is_default(&self) -> bool {
        *self == Self::Default
    }
}
/// How an action ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Outcome {
    /// The action finished.
    Done,
    /// Sleep completed and measured the actual container state after reclaim.
    Slept {
        /// Public sleep measurements, retained for a repeated delivery.
        receipt: serde_json::Value,
    },
    /// The action finished, but part of its work was cut short: a wake whose container runs again without every recorded
    /// page restored.
    Partial {
        /// Why the work was cut short.
        code: String,
    },
    /// The action failed with a stable code.
    Failed {
        /// The failure's code.
        code: String,
        /// Bounded public diagnostics for actions that provide them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// The last public runtime state read by the action, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime_state: Option<String>,
    },
    /// A desired-state primitive converged its resource and checked it (ADR 0271). A journal holding this outcome
    /// needs an executor that knows it: roll back only to a release that has the firewall family.
    Applied {
        /// How many changes it made; 0 means the resource was already right.
        changes: u32,
    },
    /// A primitive answered public text the Gateway reads, such as a certificate request (ADR 0271). Never a secret: the
    /// journal keeps it for a repeated delivery. A journal holding this outcome needs an executor that has the route family.
    Output {
        /// The answer.
        stdout: String,
    },
}

impl Outcome {
    /// A failure with no public diagnostic.
    pub fn failed(code: impl Into<String>) -> Self {
        Self::failed_with_state(code, None)
    }

    /// A failure with an optional runtime readback.
    pub fn failed_with_state(code: impl Into<String>, runtime_state: Option<String>) -> Self {
        Self::Failed {
            code: code.into(),
            detail: None,
            runtime_state,
        }
    }
}

/// Receipt published by the Node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    /// Reporting Node.
    pub node: NodeId,
    /// Result or refusal from the executor.
    pub line: serde_json::Value,
}

/// Node capability report in the NODES bucket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeCapabilities {
    /// Enabled primitives.
    pub actions: Vec<String>,
    /// Primitives accepting Node targets.
    pub node_targets: Vec<String>,
    /// Supported optional inputs.
    pub features: Vec<String>,
    /// Executor package version.
    pub version: String,
    /// Kernel clock synchronization state.
    pub clock_synchronized: Option<bool>,
}
