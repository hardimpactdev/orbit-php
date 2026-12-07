//! Public input and receipt for the signed Conn provider revocation primitive.

use serde::{Deserialize, Serialize};

/// The provider and the subset of its access the order may remove.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// The registered provider's base URL.
    pub url: String,
    /// The registration row the Gateway admitted.
    pub environment_id: i64,
    /// The admitted selection bound to this provider.
    pub selection: Selection,
}

/// The selector with the identities from admission. The authenticating session is always excluded.
#[derive(Debug, Deserialize, Serialize)]
#[non_exhaustive]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Selection {
    /// Remove earlier sessions with the exact requested label.
    GatewayCleanup {
        /// The cleanup revision that can be settled by the receipt.
        revision: i64,
        /// The provider label that qualifies a session.
        label: String,
    },
    /// Remove access belonging to the admitted pairing rows.
    Pairing {
        /// The subject Node for those rows.
        subject_node_id: i64,
        /// The admitted pairing windows and labels.
        pairings: Vec<Pairing>,
        /// Exact provider link IDs, in the order used by the receipt.
        links: Vec<String>,
    },
}

/// One admitted pairing and the data that identifies its session at the provider.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pairing {
    /// The pairing row identity at admission.
    pub id: i64,
    /// Exact provider label for a paired or held session.
    pub label: String,
    /// The subject's address for selecting legacy MCP-client sessions.
    pub ip_address: String,
    /// The inclusive beginning of the legacy pairing window.
    pub issued_after_ms: i64,
    /// The inclusive end of the legacy pairing window.
    pub expires_at_ms: i64,
    /// A delivered pairing must have at least one proven session revoke.
    pub delivered: bool,
    /// Held sessions are selected by their exact label.
    pub held: bool,
}

/// Bounded, public evidence tied to the order's selector.
#[derive(Debug, Deserialize, Serialize)]
#[non_exhaustive]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Receipt {
    /// Every selected Gateway session request answered with a boolean.
    GatewayCleanup {
        /// The registration row named by the order.
        environment_id: i64,
        /// The cleanup revision named by the order.
        revision: i64,
        /// The number of positive provider replies.
        revoked_sessions: usize,
    },
    /// A pairing revoke can have independent session and link effects.
    Pairing {
        /// The registration row named by the order.
        environment_id: i64,
        /// The Node named by the order.
        subject_node_id: i64,
        /// Session evidence, if the selector found a matching session.
        session_receipt: Option<SessionReceipt>,
        /// Link evidence, if the selector named work to send.
        link_receipt: Option<LinkReceipt>,
        /// The overall error, if the revocation did not complete.
        error_code: Option<ErrorCode>,
    },
}

/// Evidence from the selected session revocations.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionReceipt {
    /// Every request answered and each delivered pairing has a positive reply.
    pub valid: bool,
    /// The number of positive replies.
    pub revoked: usize,
    /// The reason an incomplete session receipt could not settle the pairing.
    pub error_code: Option<ErrorCode>,
}

/// Evidence from the exact selected link revocations.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkReceipt {
    /// Every link had a verified boolean answer.
    pub valid: bool,
    /// Slots whose requests answered with a boolean, including false for an absent link.
    pub completed: Vec<usize>,
}

/// The pairing outcome when the provider did not confirm full revocation.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[non_exhaustive]
pub enum ErrorCode {
    /// No eligible session was confirmed revoked.
    #[serde(rename = "conn.revocation_unmatched")]
    Unmatched,
    /// A selected request or its answer failed.
    #[serde(rename = "conn.revocation_failed")]
    Failed,
}
