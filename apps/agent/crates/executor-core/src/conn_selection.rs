//! Selection and receipt rules shared by explicit pairing revoke and Gateway cleanup.
//! The caller supplies an authenticated, validated Conn auth snapshot. Timestamp
//! inputs use the same millisecond precision as the stock selector.
use std::collections::HashSet;

/// Maximum number of entries in one selection or inventory.
pub const MAX_ROWS: usize = 4096;

/// Why selection or its receipts cannot prove revocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RevocationError {
    /// The snapshot or a provider response was invalid.
    Failed,
    /// No matching session was confirmed revoked.
    Unmatched,
}

/// The verified fields of a provider session used by selection.
#[derive(Debug)]
pub struct Session<'a> {
    /// Exact provider session ID.
    pub id: &'a str,
    /// Whether the order authenticated as this session.
    pub current: bool,
    /// The provider subject that issued the session.
    pub subject: &'a str,
    /// The label stored by the provider.
    pub label: Option<&'a str>,
    /// The address stored by the provider.
    pub ip_address: Option<&'a str>,
    /// The issue time recorded by the provider.
    pub issued_at_ms: Option<i64>,
}

/// The fields that match an admitted pairing to a provider session.
#[derive(Debug)]
pub struct Pairing<'a> {
    /// The admitted pairing label.
    pub label: &'a str,
    /// The subject Node’s address for a legacy MCP-client match.
    pub ip_address: &'a str,
    /// The inclusive start of the admitted legacy window.
    pub issued_after_ms: i64,
    /// The inclusive end of the admitted legacy window.
    pub expires_at_ms: i64,
    /// Whether the pairing was delivered to its caller.
    pub delivered: bool,
    /// Whether the Gateway holds the session on the Node’s behalf.
    pub held: bool,
}

impl Pairing<'_> {
    fn matches(&self, session: &Session<'_>) -> bool {
        !session.current
            && match session.subject {
                "one-time-token" => session.label == Some(self.label),
                "orbit-held-session" => self.held && session.label == Some(self.label),
                "mcp-client" => {
                    !self.held
                        && session.ip_address == Some(self.ip_address)
                        && session.issued_at_ms.is_some_and(|issued| {
                            issued >= self.issued_after_ms && issued <= self.expires_at_ms
                        })
                }
                _ => false,
            }
    }
}

/// Selected provider sessions and their pairing slots.
#[derive(Debug, Eq, PartialEq)]
pub struct Selection<'a> {
    /// Selected session IDs, in provider reply slot order.
    pub session_ids: Vec<&'a str>,
    delivered_slots: Vec<Vec<usize>>,
    has_pairings: bool,
}

/// Accept only bounded opaque provider IDs.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 1024
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Match eligible sessions against one admitted selection.
///
/// # Errors
///
/// Returns an error for an invalid inventory or input, or when a pairing requires a match and finds none.
pub fn select<'a>(
    sessions: &[Session<'a>],
    labels: &[&str],
    pairings: &[Pairing<'_>],
) -> Result<Selection<'a>, RevocationError> {
    let mut ids = HashSet::with_capacity(sessions.len().min(MAX_ROWS));
    if sessions.len() > MAX_ROWS
        || labels.len() > MAX_ROWS
        || pairings.len() > MAX_ROWS
        || sessions
            .iter()
            .any(|session| !valid_id(session.id) || !ids.insert(session.id))
        || labels
            .iter()
            .any(|label| label.encode_utf16().count() > 1024)
        || pairings.iter().any(|pairing| pairing.ip_address.is_empty())
    {
        return Err(RevocationError::Failed);
    }

    // The two stock admissions use disjoint selectors. Cleanup may succeed
    // with an empty inventory, while explicit revocation requires a match.
    if !labels.is_empty() {
        if !pairings.is_empty() {
            return Err(RevocationError::Failed);
        }
        let session_ids = sessions
            .iter()
            .filter(|session| !session.current && labels.contains(&session.label.unwrap_or("\0")))
            .map(|session| session.id)
            .collect();
        return Ok(Selection {
            session_ids,
            delivered_slots: Vec::new(),
            has_pairings: false,
        });
    }

    let mut session_ids = Vec::new();
    let mut slots = vec![Vec::new(); pairings.len()];
    for session in sessions {
        let mut selected = false;
        for (pairing, slots) in pairings.iter().zip(&mut slots) {
            if pairing.matches(session) {
                selected = true;
                slots.push(session_ids.len());
            }
        }
        if selected {
            session_ids.push(session.id);
        }
    }
    let delivered_slots: Vec<_> = slots
        .into_iter()
        .zip(pairings)
        .filter_map(|(slots, pairing)| pairing.delivered.then_some(slots))
        .collect();
    if session_ids.is_empty() || delivered_slots.iter().any(Vec::is_empty) {
        return Err(RevocationError::Unmatched);
    }

    Ok(Selection {
        session_ids,
        delivered_slots,
        has_pairings: true,
    })
}

/// Public evidence from the provider’s boolean answers.
#[derive(Debug, Eq, PartialEq)]
pub struct Receipt {
    /// Slots with a verified boolean reply.
    pub completed: Vec<usize>,
    /// The number of true replies.
    pub revoked: usize,
    /// The reason the receipt cannot settle revocation.
    pub error: Option<RevocationError>,
}

fn receipt(replies: &[Option<bool>]) -> Receipt {
    let completed: Vec<_> = replies
        .iter()
        .enumerate()
        .filter_map(|(index, reply)| reply.is_some().then_some(index))
        .collect();
    Receipt {
        error: (completed.len() != replies.len()).then_some(RevocationError::Failed),
        completed,
        revoked: replies.iter().filter(|reply| **reply == Some(true)).count(),
    }
}

impl Selection<'_> {
    /// Each slot is the provider's boolean on a bounded, successful HTTP
    /// response. Failed requests and malformed bodies have no boolean.
    pub fn session_receipt(&self, replies: &[Option<bool>]) -> Receipt {
        if replies.len() != self.session_ids.len() {
            return Receipt {
                completed: Vec::new(),
                revoked: 0,
                error: Some(RevocationError::Failed),
            };
        }
        let mut receipt = receipt(replies);
        if receipt.error.is_none()
            && ((self.has_pairings && receipt.revoked == 0)
                || self
                    .delivered_slots
                    .iter()
                    .any(|slots| !slots.iter().any(|index| replies[*index] == Some(true))))
        {
            receipt.error = Some(RevocationError::Unmatched);
        }
        receipt
    }
}

/// Keep the slots of the verified link replies.
pub fn link_receipt(replies: &[Option<bool>]) -> Receipt {
    receipt(replies)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session<'a>(id: &'a str, label: &'a str) -> Session<'a> {
        Session {
            id,
            current: false,
            subject: "one-time-token",
            label: Some(label),
            ip_address: None,
            issued_at_ms: None,
        }
    }

    fn pairing(label: &str) -> Pairing<'_> {
        Pairing {
            label,
            ip_address: "192.0.2.1",
            issued_after_ms: 10,
            expires_at_ms: 20,
            delivered: true,
            held: false,
        }
    }

    #[test]
    fn cleanup_preserves_current_session_and_accepts_zero_revocations() {
        let rows = [
            Session {
                current: true,
                ..session("self", "Gateway")
            },
            session("old", "Gateway"),
            session("other", "Other"),
        ];
        let selection = select(&rows, &["Gateway"], &[]).expect("fixture has a valid selection");
        assert_eq!(selection.session_ids, ["old"]);
        assert_eq!(
            selection.session_receipt(&[Some(false)]),
            Receipt {
                completed: vec![0],
                revoked: 0,
                error: None,
            }
        );
        let no_sessions: [&str; 0] = [];
        assert_eq!(
            select(&rows, &["Absent"], &[])
                .expect("fixture has a valid selection")
                .session_ids,
            no_sessions
        );
    }

    #[test]
    fn duplicate_inventory_fails_closed() {
        let rows = [session("old", "Gateway"), session("old", "Other")];
        assert_eq!(
            select(&rows, &["Gateway"], &[]),
            Err(RevocationError::Failed)
        );
    }

    #[test]
    fn pairing_matches_mcp_inside_inclusive_window_unless_held() {
        let rows = [
            Session {
                id: "oauth",
                current: false,
                subject: "mcp-client",
                label: None,
                ip_address: Some("192.0.2.1"),
                issued_at_ms: Some(20),
            },
            session("linked", "Phone"),
            Session {
                subject: "orbit-held-session",
                ..session("orbit-held", "Phone")
            },
        ];
        let normal =
            select(&rows, &[], &[pairing("Phone")]).expect("fixture has a valid selection");
        assert_eq!(normal.session_ids, ["oauth", "linked"]);
        let held = select(
            &rows,
            &[],
            &[Pairing {
                held: true,
                ..pairing("Phone")
            }],
        )
        .expect("fixture has a valid selection");
        assert_eq!(held.session_ids, ["linked", "orbit-held"]);
    }

    #[test]
    fn each_delivered_pairing_requires_a_confirmed_revocation() {
        let rows = [session("a", "Phone"), session("b", "Laptop")];
        let pairings = [pairing("Phone"), pairing("Laptop")];
        let selection = select(&rows, &[], &pairings).expect("fixture has a valid selection");
        assert_eq!(
            selection.session_receipt(&[Some(true), None]),
            Receipt {
                completed: vec![0],
                revoked: 1,
                error: Some(RevocationError::Failed),
            }
        );
        assert_eq!(
            select(&rows[..1], &[], &pairings),
            Err(RevocationError::Unmatched)
        );
    }

    #[test]
    fn false_link_reply_is_completed_and_missing_reply_is_failed() {
        assert_eq!(
            link_receipt(&[Some(true), Some(false), None]),
            Receipt {
                completed: vec![0, 1],
                revoked: 1,
                error: Some(RevocationError::Failed),
            }
        );
    }
}
