# Gateway-local Conn provider work

The migration targets the existing PHP authorizers and admission records. The Rust private handlers accept the admitted registration and exact operation inputs from the Gateway Unix listener through `PhpIngress`. PHP must reserve a durable owner and effect attempt before invoking the handlers, then settle it under the same owner. The handlers have no public entry point and depend on that private caller to enforce replay, cancellation, and deadlines.

## Registration

Add `mod conn;` without the test gate in `src/families/conn_tasks/mod.rs` and call `conn::register(routing)` from the family's registration. Each endpoint requires the private `PhpIngress` extension from the Unix listener.

| Private POST path | Admitted operation | Reply |
| --- | --- | --- |
| `/v1/private/conn/pairing-create` | `conn.pairing_create` | Link ID and expiry with an encrypted owner-bound credential |
| `/v1/private/conn/session-hold/link` | `conn.session_hold` | Link ID and expiry with an encrypted intermediate credential |
| `/v1/private/conn/session-hold/redeem` | `conn.session_hold` | Link and held session metadata with an encrypted owner-bound bearer |
| `/v1/private/conn/pairing-revoke` | `conn.pairing_revoke` | Session and link receipts with ordered completed indices |
| `/v1/private/conn/launch/settle` | `conn.launch` | Next coordination action for the bound child, run, and message |

Engine registration requires an `advance` implementation that loads and reserves the durable operation, opens its admitted credential snapshot, and applies the terminal projection. The generic `ENGINE_HANDLERS` registry can then match the exact owned operation kinds. The three direct provider operations have no machine receipt transition. Gateway session cleanup uses the signed execution path documented in [Gateway engine](/reference/gateway-engine). The launch settlement handler takes a settled child and the execution-copy retirement state. Launch still requires a provider transport that sends and reads the exact first message under the guest-local incarnation witness.

## Provider and settlement boundaries

The paired proof covers the HTTP POST and OAuth exchange, the stock authenticated `subscribeAuthAccess` WebSocket snapshot, bounded responses, no redirects or automatic retries, and revocation without selecting the current administrator. Rust uses the stock WebSocket reader with credentials passed over stdin. The notice adapter uses `orbit_nats::events::AuthorityRevokedNotice` and `orbit_nats::subjects::target_revoked` for the separate managed-authority path.

Keep the ciphertext in private custody. The recording path must verify the operation, environment, caller, pairing, purpose, and registered URL before reading its credential. Record the hold link durably before redeeming it, and verify the terminal record against the same attempt before publication. A lost issuance reply stays unknown. A lost or invalid redemption reply may have issued a session and requires the owed revoke by label.

Apply cleanup only to the admitted revision and advance owed work through the stock completion owner. For explicit revoke, use the completed link indices with the admitted ordering. On a partial failure, stock settles completed links only after a valid session receipt. Launch can publish after retiring the copy for the exact accepted child. A missing or ambiguous acceptance leads to readback under that incarnation.

Production admission, owner recording, projection, and a live Conn paired run remain pending. [Paired fixture](../../swamp/conn/paired/proof.yaml)
