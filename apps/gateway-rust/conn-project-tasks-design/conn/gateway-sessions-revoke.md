# conn.gateway_sessions_revoke

[Chart](gateway-sessions-revoke.mmd) · R1 · blob `3468e5c647d9707287fb502835395ff968065457`

The phase 1 delivery uses the [signed executor path](/reference/conn#session-cleanup). This record describes the historical PHP and Swamp baseline.

## Original chart scope

Public host cleanup and internal container admissions share the revision and blocking rules. Scope includes current-admin preservation and owed work. Managed target notices are outside this cleanup.

No signed host action. Candidate needs the same trusted Conn list/revoke transport and exact revision-bound settlement.

Conn 0.7.0 lists current-session identity and returns a boolean `revoked` on revoke-by-ID. Preserve the stock authenticated listing, current-admin exclusion and exact label matching. [Conn auth controller](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/http/controllers/auth.rs)

The chart traces the stock PHP/Swamp owner. Keep public admission and caller authorization, run ownership, timeout reconciliation and terminal projection together. A lost provider reply needs its own recovery evidence before another write can be considered.

Conn 0.7.0 is pinned by #4489. ADR 0275 and #4490 put managed-authority notices on JetStream `TARGET_NOTICES` under `orbit-nats`, alongside PHP’s configured Reverb publisher. Conn 0.7.0 still reads `relay_url` and fails closed on revocation consumer loss. Preserve the discovery alias and compatible imports while this release is deployed. The six ordinary Operations use provider APIs and private Swamp results. Managed-grant revocation has its own admission and notice publisher. [Conn 0.7.0 notice client](https://github.com/nckrtl/conn/blob/baecc15ef8ade21b72c512fbb93b1c126375c456/apps/server/crates/conn-server/src/managed/notices.rs)

## Stock proof

Seed one old Gateway client plus current admin and an unrelated client, verify one revocation and no link effects. Verify cleanup revision and a subsequent 204.

[Persistent PHP feature baseline](../../swamp/conn/gateway_sessions_revoke/proof.yaml) runs the selected stock tests against isolated SQLite and fake provider or Swamp boundaries. The live comparison above requires a disposable Conn 0.7.0 target and real nested Swamp execution.

## Source pins

PHP and stock workflow pins use `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The landed Conn and executor contract pins use `f9f06d2cb1`, the parent migration’s upstream snapshot.

- `7429330fcc23f9274b88c203fd8bb286d2e3393d` `apps/gateway/extensions/conn/src/Actions/AdmitConnCleanupAction.php`
- `7340d765d674fddff9aa2d1fa1102728d6abc808` `apps/gateway/extensions/conn/routes/api.php`
- `d8e1c57219438a23482b75f1821782546ad824dd` `apps/gateway/extensions/conn/src/Domain/ConnCleanupProjection.php`
- `0797b3572d8d461fe2627deefed54e482456aebb` `apps/gateway/extensions/conn/src/Domain/ConnDirectOperations.php`
- `66e22ede427be18defcb6ecf568aa73a2cf52b63` `swamp/workflows/workflow-operation-conn-direct.yaml`
- `8abcb1958308e3707da18810f86e313a90fac837` `apps/gateway/extensions/conn/src/Domain/Managed/NatsConnManagedNoticePublisher.php`
- `95a15517c71a16cd9d200c4104c33656e5ab637b` `apps/agent/crates/executor-core/src/action.rs`
- `23da9ffe037cc991cd5b08a60362e92337bac07b` `swamp/workflows/workflow-operation-conn-pairing-revoke.yaml`
