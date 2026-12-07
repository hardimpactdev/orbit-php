# Conn provider attempts and terminal receipts

The private Conn endpoints use the existing Operation row as the effect journal. The Gateway must commit the selected owner, run ID and administrator credential snapshot with the admitted Operation before dispatch. Store the run as `state.swamp_run_id`, set `state.engine.owner` to `rust` and store the admission-time credential in `state.engine.conn_admin_snapshot` using Laravel's string encryption with the Gateway application key. Public requests cannot supply any of these fields.

The Unix handler checks the Operation kind, target, run, registration URL and credential snapshot before claiming work. It also checks the pairing owner, admitted issue body, revoke selectors or cleanup revision as appropriate. The journal stores an encrypted request fingerprint. A second request with the same attempt identity returns the encrypted receipt after it is available. The provider call survives a disconnected Unix client. An elapsed attempt whose worker lost the reply settles to the operation-specific failure without issuing the request again. Conn 0.7.0 cannot replay a minted credential.

| Operation | Effect claims | Terminal receipt |
| --- | --- | --- |
| `conn.pairing_create` | Issue the admitted link once. | Issued-link metadata and an encrypted, owner-bound credential, or the issue failure. |
| `conn.session_hold` | Issue once, then redeem the exact link stored in that run's issue receipt. | Held-session metadata and an encrypted, owner-bound token, or an issue or redemption failure. |
| `conn.pairing_revoke` | Select against the admitted pairing and link snapshots and revoke. | Session and link receipts retain completed indexes for partial projection. A zero match follows the stock unmatched path. |
| `conn.gateway_sessions_revoke` | Revoke old Gateway sessions for the admitted revision using its administrator snapshot. | Revoked count and admitted revision, or the revocation failure. |

The projector reads `POST /api/v1/private/conn/terminal-attempt` with `operation_id` and `run` after the effect. A hold with an issued link waits for redemption. Use the private receipt with the existing locked Conn projection and publish only the Operation's public result. Call `POST /api/v1/private/conn/retire-attempts` with the same identity after the projector commits. The retirement handler requires a terminal Operation and removes its encrypted snapshot and receipts. Both endpoints require the trusted Unix ingress extension.

## Gateway runtime

Set `ORBIT_RUST_CONN_OPERATIONS_SOCKET` on an isolated Gateway to opt these four admissions into the private Rust worker. Admission pins the Unix socket, `engine-<operation ID>` run, and encrypted administrator snapshot in the server transaction. The Gateway dispatches `RunRustConnOperation` on the existing Operation Starts queue after commit. A retry rereads the owner and the private terminal decision, so a change to the configured socket affects only new admissions. Replays use the stored journal receipt. A cancellation before a provider attempt ends without dispatch. A cancellation between a held link and redemption preserves the unknown-outcome cleanup path.

The extension passes success and partial revocation receipts through the ordinary locked Conn projectors. For issued credentials and held sessions it decrypts the owner-bound receipt and verifies the Operation, pairing, environment, caller, origin and link before writing to the original encrypted pairing row. Retirement removes the snapshot and effect receipts after the projection commits. A retry after projection continues retirement.

In the parent-owned `src/families/conn_tasks/mod.rs`, compile `mod conn` in the serving binary and call `conn::register(routing)` on the trusted Unix listener. Public Conn mutation routing remains gated on separate parity through the ordinary public address.

The paired contract workflow runs the stock PHP feature fixtures and Rust provider and attempt contracts. The candidate Gateway settlement workflow drives the four admitted Operations through a real Unix listener, an isolated SQLite store and a loopback provider, and checks retirement and provider call counts. Both use disposable fixtures.
