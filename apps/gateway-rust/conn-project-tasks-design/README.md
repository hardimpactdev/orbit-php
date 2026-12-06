# Conn, Project and Tasks operation designs

Source `e41b21770bcdcebab1299b8476b61246484a48c5`. Codex turn state reports `gpt-6.2-sol`, reasoning effort `high`, branch `t3/f189966d` and worktree `/home/agent/.t3/userdata/worktrees/workspace/t3-f189966d-31c7affcce2eb257`. The instance record identifies `gateway-rust-spike` on Beast, ID `4225`, Project `orbit` (78). The base worktree and serving source checkout had the same commit when the inventory was taken.

## Loaded registration and admission

Bootstrapped the pinned PHP console kernel using in-memory SQLite and array cache/session, without sending HTTP requests or starting workers. Read `OperationKinds::definitions()`, `DirectOperation::definitions()`, `EngineKinds::Definitions` and the loaded route collection. There are 23 durable registry entries in scope, 22 direct entries and one engine binding. The ninth Conn entry, `conn.launch`, is a Gateway coordinator. `tasks.provision` is a current request kind and old direct projector. Current accepted starts admit `instance.create` and replay its key there. `tasks.cancel` and `tasks.maintenance_finish` retain old direct declarations, although the selected scope records local completion. The live registry is a property of the bootstrapped source, including extension providers. It does not establish feature toggles or executor capabilities on a live target.

| Kind | Loaded admission surface | Stock execution owner |
| --- | --- | --- |
| `conn.environment_renew` | `POST /conn/environments/{environment}/renew`, hourly Conn renewal command | `operation-conn-environment-renew`, then cleanup and due held renewals |
| `conn.gateway_sessions_revoke` | `POST /conn/environments/{environment}/sessions/cleanup`, registration and owed-work hooks | `operation-conn-direct` invoking the session branch of `operation-conn-pairing-revoke` |
| `conn.launch` | `POST /conn/launches`, separate Conn show/cancel/retry | PHP coordinator and linked children |
| `conn.launch_dispatch` | Private coordinator child | `operation-conn-launch` in send or recovery mode |
| `conn.launch_inspect` | Private coordinator child | `operation-conn-launch` in inspect mode |
| `conn.pairing_create` | `POST /conn/environments/{environment}/pairings`, reservation pairing can admit internally | `operation-conn-pairing-create` |
| `conn.pairing_revoke` | `POST /conn/environments/{environment}/pairings/revoke`, owed portal work after workspace lifecycle | `operation-conn-pairing-revoke` |
| `conn.session_hold` | Miss on `GET /conn/environments/{environment}/session`, held-session renewal/sweep | `operation-conn-session-hold` |
| `project.detect` | `POST /projects/{project}/maintenance/inspect`, hourly tick | `project-maintenance-inspect` |
| `project.observe` | Hourly maintenance callback, with due group and observe preference | `project-observe` and its dependency-evidence workflow |
| `project.pr_merge` | `POST /projects/{project}/pr-merge` | `operation-task-pr-merge`, Project fence |
| `project.routine` | `POST /projects/{project}/maintenance/routine`, hourly tick selects weekly slot | `project-routine` |
| `tasks.cancel` | `POST /tasks/{task}/cancel`, group branch | Local terminal record or owned Instance destroy chain |
| `tasks.check` | `POST /tasks/{task}/check`, internal review-round check | `operation-task-check` with nested `task-instance-check`, scheduled `task-check-ci` for hosted result |
| `tasks.copy_turn` | `POST /tasks/{task}/turn` | `operation-task-copy-turn`, scoped Ansible and guest T3 RPC |
| `tasks.dependency_merge` | `POST /tasks/{task}/dependency-merge` | `operation-dependency-merge` |
| `tasks.maintenance_finish` | Internal Project observe projection | Local keyed terminal record for workspace-free maintenance |
| `tasks.pr_merge` | `POST /tasks/{task}/pr-merge`, internal gate progression | `operation-task-pr-merge`, Task group fence |
| `tasks.pr_ready` | `POST /tasks/{task}/pr-ready`, internal gate progression | `operation-task-pr-ready` |
| `tasks.provision` | `POST /tasks/{task}/start`, maintenance provision admission | Current `instance.create` admission and projection |
| `tasks.publish` | `POST /tasks/{task}/publish`, done/release and merge-round paths | `operation-task-publish` |
| `tasks.sync` | `POST /tasks/{task}/sync`, internal merge-round sync | `TaskSyncEngineFlow` when eligible, otherwise `operation-task-sync-copy` |

Routes above are relative to `/api/v1`. The public peer/extension/Node checks precede selection. Conn launch admission deliberately omits the generic Node-access middleware and resolves the caller’s expected device/profile and target access itself. Its three kinds are private at ordinary Operation discovery. Conn operation read/cancel uses environment access and caller binding where set. Conn registration, pairing reveal and managed target grant control have their own route contracts. The live route collection verifies PHP registration. MCP uses generated tools and the same API middleware for exposed operations. It omits callback/private routes. No generated MCP manifest was present in the checkout, so this audit did not execute a generated tool or count loaded MCP tools.

## Runtime ownership and trust

- The stock direct starter binds Swamp's run ID after preparing operation-specific inputs. The reconciler identifies the bound run and start uncertainty, projects the declared terminal step and captures, records timeout and cancellation and recovers lost start evidence. Stock native cancellation sends through the stored run and the minute reconciler, with a 60-minute forwarding window. A timed-out record can still hold an unresolved run or fence. Legacy result projection remains with PHP.
- Private `/api/v1/direct-operations/{operation}` routes cover input, result, primitive, private material, secret output and GitHub token issuance. Peer authentication alone is insufficient. Run, participant, kind and allowed fields or token purpose are bound and validated. For `TaskGitHubTokens`, the peer is generally the configured Swamp Node, with the admitted Node additionally allowed for hosted checks. Terminal or cancelled work cannot mint. Keys or opaque handles can cross the orchestrator boundary. Public, receipt and log surfaces carry redacted evidence. `project:dependency-read-token` is a separate, authorized Project-scoped App read token route, outside these 23 operations.
- The candidate keeps Laravel caller checks, IP/Node authorization and public projection. Eligibility is decided before any candidate effect, key consumption into another kind, write credential, queue dispatch or child admission. Prior keyed requests replay their bound row and owner. Persist the plan, fences, runner/attempt and child lineage before work becomes visible. Unsupported entry scope uses the entire normal PHP path. An in-flight Rust record keeps its matching worker after route reversal.
- The proposed Gateway worker keeps a per-effect durable claim and absolute deadline. An undispatched step may cancel before its first effect. A write with uncertain acknowledgement recovers by exact resource identity, authoritative provider readback or a supported idempotency key before another write can occur. Terminal receipts are scoped to the original owner, operation, node/resource and attempt. Close or retain the fence according to the proven outcome. Signed Node work uses the existing receipt and journal rules. Provider callbacks and hosted status use their own immutable correlation fields.
- A successful Conn handoff permits delayed application observation. A PHP task check can likewise remain pending after its native workflow ends. The scheduled CI owner validates the scheduled workflow and matches check, repository, branch, candidate commit, head, tree, group and subtask before projection. A cancelled check cannot be reported passed from late CI. Project hourly results follow a separate workflow-ID and name guard and monotonic tick/key dedupe. Observe's implicit finish and provision calls retain their own guarded admission.
- Proofs are a separate family and runner. A future paired comparison may use the existing native Swamp runner with independent reads and cleanup while the candidate product Operation itself runs without Swamp. Task checks, provider turns, publish and CI settlement are product runtime. Their own Swamp dependencies still count. These charts neither alter the proof runner nor qualify a scope based on its proof transport.

## Review order and open gates

Start with the signed `tasks.sync` path and record-only endings. Review host session cleanup against trusted T3 transport, then the narrow GitHub-only merge and routine scopes. Pairing issuance and held-session renewal need correlated provider recovery and secure custody. Conn launch needs both qualified children, a transport that preserves incarnation, and a closed Instance graph for any broader scope. Project observe needs findings-index ownership and any selected delayed children. Project detect has a concrete manual unchanged-path prequalification and needs separately qualified changed and scheduled flows. The runtime Task check, copy turn, publish and dependency merge charts record their missing contracts and intended comparisons. Physical counts that depend on unresolved adapters, pagination or polling remain open in the briefs.

Every case is a proposal. None was executed. Chart validation used the repository checker, scratch placements through the original bundler, and the canonical renderer with a minimal DOM harness. That harness opened every numbered step panel and checked annotations. It did not open a browser or load the migration dashboard.

## Latest pair pins

Each row names the commit containing the latest brief/chart pair and both blob IDs. The individual briefs pin their PHP and workflow source blobs to the base commit above.

| Kind | Pair commit | Chart blob | Brief blob |
| --- | --- | --- | --- |
| `conn.environment_renew` · [chart](conn/environment-renew.mmd) · [brief](conn/environment-renew.md) | `d4b7d763b0f60eb8c08efd7ee5fb757b0bfe8b9c` | `8236928664053f2c060d09409edda364963de56a` | `2101aad2bc4a28260f5a9f3396905647fc3138b5` |
| `conn.gateway_sessions_revoke` · [chart](conn/gateway-sessions-revoke.mmd) · [brief](conn/gateway-sessions-revoke.md) | `4f4df204e02b586ba071f1ecefd1cea8fd7586b1` | `892105d745d4a9e4c0aae01bb29642262b0f8ed7` | `d0e43c43f3600a7affa3b2374f88db58b1a1dbf1` |
| `conn.launch_dispatch` · [chart](conn/launch-dispatch.mmd) · [brief](conn/launch-dispatch.md) | `72b52684065441d2d3cbbae3cf9edaf973c9e1d2` | `4f5fe3e4537a304fc6ce137b857d658781778af0` | `82cb9d8d94dfb09fbb1a8b142296930acc64d0d7` |
| `conn.launch_inspect` · [chart](conn/launch-inspect.mmd) · [brief](conn/launch-inspect.md) | `f34139533b430e9a799bc1850e37aba509aae3ca` | `9ae998be0b063843546a2f03dd0e4810a2e03210` | `b61671ecfcd9b1aa2de664c04676f7921c0ff8e9` |
| `conn.launch` · [chart](conn/launch.mmd) · [brief](conn/launch.md) | `1c1a74d26758ad200a016d688cc26a621b5613af` | `cd6e100d58e962593ae25f01aaa7d07b3dcfc7fe` | `05d57fc9a3c7807af77a5e4d358f401082975f1e` |
| `conn.pairing_create` · [chart](conn/pairing-create.mmd) · [brief](conn/pairing-create.md) | `2b8876a8f79103ebaa2bf45c1684105ef8718ba3` | `fc345cb40028eaf1b0af77fa0a6eda376c8786ea` | `396549a11b10c1b222215dd8ce98cf42508c8f35` |
| `conn.pairing_revoke` · [chart](conn/pairing-revoke.mmd) · [brief](conn/pairing-revoke.md) | `b9b6147d5abdddbb0d0b07eef3090ab60263581a` | `c4615a0816cafa705ad17a48cfe2f6b2a6084675` | `10bfc804dcbd161e955beb4f7417890a7b9d5a3c` |
| `conn.session_hold` · [chart](conn/session-hold.mmd) · [brief](conn/session-hold.md) | `56681599feee1aede4e64ff4c11f7d76e397e331` | `cd7e211c1cc5228f44031067cff65c4d5bdd2ec2` | `eb3e0bd84ce33dd754538c23ff3e81c690970b5d` |
| `project.detect` · [chart](project/detect.mmd) · [brief](project/detect.md) | `1574afd677cfe026dd91facb4b5053211d0171bd` | `568f265bd31b83d83d7582f13530bdaa36644734` | `b633cce1080c9bc191cf29d05dc72d2c48f2ead4` |
| `project.observe` · [chart](project/observe.mmd) · [brief](project/observe.md) | `def095dcca9e66a5c734a71ebe93682ff1206e9e` | `9a9ddc3ca36614503b20251cb9afe34c2ce4c3b3` | `05e853bcb387338a60aeff1c23ee688064879977` |
| `project.pr_merge` · [chart](project/pr-merge.mmd) · [brief](project/pr-merge.md) | `73f2e54de384d6762a5494e0181a0c5abd31189d` | `0108518f2dfdd5ccbb903938d1876f0e7e5d3667` | `52659097a266f607346b66947de1aa5757fb66e0` |
| `project.routine` · [chart](project/routine.mmd) · [brief](project/routine.md) | `ea4eb239a8cf5ace48df014d07321681d18ea1d0` | `6db77e094f389088bede56ffe67556f5224b942b` | `c3f45221d7638c3246085e71f7d250c35f63315a` |
| `tasks.cancel` · [chart](tasks/cancel.mmd) · [brief](tasks/cancel.md) | `0c24e227317a541100d74b6b8f3a2e1d47eaa445` | `91a4d3d64184b22e9977787c16ccb70e66033e7d` | `12e19ffa84d4e114b42e918f0f9e71c0dbf1f7e0` |
| `tasks.check` · [chart](tasks/check.mmd) · [brief](tasks/check.md) | `b61491da849ba8e1a33a4e854c87f98165f9fc52` | `715e40916a9eb610126c49c35baeb0bbe4cb0d77` | `5bf7cae93926fbdc1bcf7668d6c9aebd44c1b0dc` |
| `tasks.copy_turn` · [chart](tasks/copy-turn.mmd) · [brief](tasks/copy-turn.md) | `2d2209d2cafc3f9e76b0b7f84181275c9f04b499` | `2bc4141ffd260f4472829159f5a13f73d2451d5c` | `911470bda258fc05f7f6e697d6566e4c1d5288da` |
| `tasks.dependency_merge` · [chart](tasks/dependency-merge.mmd) · [brief](tasks/dependency-merge.md) | `a40671e74e20f7b1a6bacc2f32e561e81e43374e` | `b63695d4a301e51fbeecb7ec2e2f321bf2077e34` | `258585995114b36f78b8bee9e7772abb22b60d77` |
| `tasks.maintenance_finish` · [chart](tasks/maintenance-finish.mmd) · [brief](tasks/maintenance-finish.md) | `a791f05be0eadcf8487fbf136647fcab44e8fc46` | `7b56648dba64731d5cdc7d2559d1cd792fbe0b14` | `861dd2ac7042df40d1f1b1b281300b978497adfa` |
| `tasks.pr_merge` · [chart](tasks/pr-merge.mmd) · [brief](tasks/pr-merge.md) | `6caa580d4f000df63b8c621a01e31e2123791303` | `322e32150a59b543edaa550409a435c1a2d8cc55` | `d9b8e64f981f5df6a33186f140517bbcf9898e11` |
| `tasks.pr_ready` · [chart](tasks/pr-ready.mmd) · [brief](tasks/pr-ready.md) | `03522e094138fc2c03dc6d620380ae0f4d240057` | `c34e89381b7c8a04a3ad657ced8172f8b2e8420d` | `edf3673d6d6a68d327d824fd91c29af804ddc306` |
| `tasks.provision` · [chart](tasks/provision.mmd) · [brief](tasks/provision.md) | `d23b4c84fe349e8182d4a44cdd42dfc71c058ea3` | `09b4c74767da7924f99cff034200ed6373ce8c3a` | `06ec69fe88797e6bac7c0b17e6eb8ae68f265938` |
| `tasks.publish` · [chart](tasks/publish.mmd) · [brief](tasks/publish.md) | `cad6028b9d404e5dfd571daaadc9317d8c162216` | `a7b4562af4c004425b09ba19637fa762bc41c376` | `dd69fd92cdf21b9a0d9e1b46c86fea6248c0c8d0` |
| `tasks.sync` · [chart](tasks/sync.mmd) · [brief](tasks/sync.md) | `549d57dd2ea2610e14cfbd8287942d87a1ea40a3` | `3c78aabb482d98d880cbfac3641bcdf54908aeae` | `4e6e0c3267b542745b5dfaa9c4bc86c90f296d4c` |
