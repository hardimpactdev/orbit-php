# Phase 1 pass-through inventory

Snapshot `c707098ffd` on `cutover/rust-service-packaging`. PHP selects a route for the shared Rust socket. Rust owns the public contract for each route selected. The service currently mixes public handlers, PHP-built adapter calls, and worker-only ports. A matching path in PHP or an implemented migration ledger entry alone does not establish a Rust HTTP handler.

`ORBIT_RUST_FAMILIES` is comma-separated. PHP's `RustGatewayRouting` reads it with `ORBIT_RUST_SOCKET` and `ORBIT_RUST_EXCLUDED_OPERATIONS`. Rust boots the managed router with `ORBIT_RUST_LISTEN_SOCKET`. The current PHP selector checks `StartsOperation::requestKind` on annotated routes. Confirm the same exclusions in direct admissions and child selection, since those can enter without this middleware. S means shared-layer adoption or a small adapter, M means endpoint-specific admission parity, and L means an admission/plan port or a multi-resource contract. Sizes assume the foundation lands first. Every forwarded row currently inherits PHP peer/access and Activity where the route declares them, unless the row describes a different entry point.

Rust's `gateway_config::enabled_families` parses the switch. The managed router in `main.rs` still mounts a fixed set of handlers, including the private Route and Schedule adapters, and omits the dedicated Conn-provider, Doctor, CI and Extension fixture registrations. The coverage-gap rows identify PHP siblings that need an explicit scope decision before their family is enabled. Worker-backed rows describe candidates for public admission and do not imply that the public route is mounted.

## Endpoint inventory

### Firewall and Activity

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `GET /api/v1/firewall-rules` | firewall | Forward public path | Collection scope and Activity | List resolves peer, access and filters. Socket mode skips Rust audit, standalone audit is reusable | S |
| `POST /api/v1/nodes/{node}/firewall-rules/allow` | node | Public path, rebuilt body | Merged FormRequest fields, external fingerprint, SSH/Swamp start context | Peer, target access, operation admission and replay. Native Swamp handoff consumes PHP capture | M |
| `POST /api/v1/nodes/{node}/firewall-rules/deny` | node | Public path, rebuilt body | Merged FormRequest fields, external fingerprint, SSH/Swamp start context | Peer, target access, operation admission and replay. Native Swamp handoff consumes PHP capture | M |
| `POST /api/v1/nodes/{node}/firewall-rules/remove` | node | Public path, rebuilt body | Merged FormRequest fields, external fingerprint, SSH/Swamp start context | Peer, target access, operation admission and replay. Native Swamp handoff consumes PHP capture | M |
| `GET /api/v1/activities` | activity | Public path → from_gateway | Validates merged query, rewrites query, logs Activity | Standalone list already audits peer and gateway access. Port validated filters and read sampling | S |
| `GET /api/v1/activities/{activity}` | activity | Public path → from_gateway | Access and Activity, drops incoming body/query | Standalone show already audits and scopes the lookup. Compare malformed ID and metadata | S |
| `GET /api/v1/operations/{operation}` | operations | PHP public polling, Rust standalone public read | Visibility, terminal response and poll hints | Standalone operation_show exists. Shared phase 1 poll stays PHP | S |

### Database and database user/server

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/database-connections` | database | Forward public path, database_create | Only configured PostgreSQL server, only slug/server, PHP replay | Rust admits scoped creation and qualifies executor. Move public input and server access | M |
| `PATCH /api/v1/database-connections/{database_connection}` | database | Public path, PHP-built JSON | Managed Valkey/Docker scope, validate only changed index, replay | Rust index-change admission and engine | M |
| `DELETE /api/v1/database-connections/{database_connection}` | database | Forward public path, PHP scope gate | Managed PgSQL/Docker only, no test aliases or target links, replay | Rust plans and executes its served teardown scope | M |
| `POST /api/v1/database-connections/{database_connection}/query` | database | Public path, PHP-built JSON | Read/write split, narrow integer assignment validation, replay | Rust assignment parser and executor verification. Other SQL needs its own parity before cutover | L |
| `GET /api/v1/database-connections/{database_connection}/tables` | database | Forward public path, PHP scope gate | Managed PgSQL/Docker readiness, access, replay wrapper | Rust native catalogue read | M |
| `POST /api/v1/database-connections/{database_connection}/import` | database | Public path, PHP-built JSON | Validated dump path and .sql scope, managed server checks, replay | Rust import execution. Move path validation, source access and business scope | L |
| `POST /api/v1/database-connections/{database_connection}/users` | database_user | Forward public path, database_user_create | Read-only, no replication, candidate decline resumes PHP | Rust scoped user admission and execution | M |
| `GET /api/v1/database-connections/{database_connection}/users` | database_user | Forward configured, handler gap | Serving server, list and secret-free projection | No matched public Rust GET in this snapshot | M |
| `POST /api/v1/database-servers` | database_server | Forward public path, database_server_create | Configured Node, fresh default-tag Valkey, private addresses and Process specification | Rust scoped create and executor readiness checks | L |
| `PATCH /api/v1/database-servers/{database_server}` | database_server | Forward public path | Binding, access and Activity. Candidate/executor decline may fall back | Rust scoped server close; public PATCH must preserve other accepted shapes before switch | L |
| `DELETE /api/v1/database-servers/{database_server}` | database_server | Forward public path | Binding, scope/decline and Activity | Rust scoped withdrawal and executor guards | L |

### Route and schedule

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/routes` | route | Public path, PHP-built plan | FormRequest, placement, route/target and TLS/Caddy inputs, version and replay | Route create plan admission and graph | L |
| `PATCH /api/v1/routes/{route}` | route | Public path, PHP-built plan | Bound Route, DNS and publication capture, replay | Route update admission and graph | L |
| `PUT /api/v1/routes/{route}/target` | route | Public path, PHP-built plan | Bound Route and target, holds and publication capture, replay | Route target-set graph and waiting promotion | L |
| `DELETE /api/v1/routes/{route}` | route | Public path, PHP-built plan | Bound Route, withdrawal and publication capture, replay | Route withdrawal graph | L |
| `GET /api/v1/routes` | route | PHP branch of middleware | Filter scope and representation | Public list missing | M |
| `GET /api/v1/routes/{route}` | route | PHP branch of middleware | Bound Route visibility and representation | Public show missing | M |
| `DELETE /api/v1/routes/{route}/target` | route | PHP branch of middleware | Target wipe, lock and publication | Public clear missing | L |
| `POST /api/v1/schedules/{schedule}/disable` | schedule | Public path, PHP-built JSON | Node-owned non-cron branch, empty request, caller ID, pinned version, replay and record broadcast | Rust scoped cancellation/disable. Other branches use PHP or worker | L |
| `POST /api/v1/schedules/{schedule}/activate` | schedule | PHP admission → worker | Schedule target, calendar and host/container timer eligibility, fence | Host-control and receipt-plan engines | L |
| `POST /api/v1/schedules` | schedule | PHP admission + direct /engine/schedule/plan | Validate body and target; classify cron and resolve native timer inputs | Rust cron planner, installer and container plans | L |
| `POST /api/v1/schedules/{schedule}/run` | schedule | PHP admission → worker | Bind schedule and execution target, authorization and run intent | Rust scheduled execution/receipt paths | L |
| `DELETE /api/v1/schedules/{schedule}` | schedule | PHP admission → worker | Bind scope and lock, choose native timer cleanup | Rust container timer plan | L |

### WebSocket, vault, analytics and node roles

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/websocket-sync` | websocket | Direct public path, PHP-built JSON | Validates requested sync scope, actor and target revision | Rust sync admission and registry orchestration | L |
| `POST /api/v1/websocket-apps` | websocket | Direct public path, PHP-built JSON | FormRequest, actor, app defaults and runtime compatibility | Rust app admission and projection | M |
| `POST /api/v1/websocket-apps/{websocket_app}/rotate` | websocket | Direct public path, PHP-built JSON | Binds app, actor, version and revision; repair/deletion conflicts | Rust rotate admission and worker | M |
| `DELETE /api/v1/websocket-apps/{websocket_app}` | websocket | Direct public path, PHP-built JSON | Binds app and actor, attachments and rollout policy | Rust destruction admission and worker | L |
| `GET /api/v1/websocket-operations/{operation}` | websocket | PHP public polling | Actor/access and UUID poll representation | Preserve PHP polling contract in phase 1 | M |
| `DELETE /api/v1/vault` | vault | Public path, JSON via RouteVaultRetention | Only keep-items branch, gateway ID, secret revision, integration and Operation version | Rust retention admission and settlement. Full teardown needs separate parity | L |
| `PUT /api/v1/vault` | vault | PHP admission → Rust worker (CLI capability gate) | Vault settings, revisions and private material, Gateway selection | Rust setup/worker plans | L |
| `POST /api/v1/vault/sync` | vault | PHP admission → Rust worker (CLI capability gate) | Vault revision and secret copies, Gateway selection | Rust sync/worker plans | L |
| `DELETE /api/v1/instances/{instance}/analytics` | analytics | Direct /api/v1/analytics-disable-r2 | Instance, eligibility, caller, admission capture | Rust teardown admission and plan | L |
| `POST /api/v1/instances/{instance}/analytics` | analytics | PHP receipt plan | Provider eligibility, route/site configuration and credentials | Rust analytics enable engine | L |
| `POST /api/v1/analytics/update` | analytics | Forward configured; PHP worker admission exists | Provider/account/credential lookup and fleet update plan | Rust receipt plan. Public Rust route missing | L |
| `POST /api/v1/nodes/{node}/roles` | node_roles | Direct public path, RustNodeRoles | Bound Node, role/add-vs-converge validation, config/caller and replay | Rust role plan, mutation and notices | L |
| `DELETE /api/v1/nodes/{node}/roles/{role}` | node_roles | Direct public path, RustNodeRoles | Role resolution and permitted removal, actor, revision | Rust role removal and notices | L |
| `POST /api/v1/nodes/{node}/roles/{role}/relocate` | node_roles | PHP admission + /engine/role-relocate/manifest | Source/destination access, locked assignment and validated manifest capture | Rust manifest and relocation worker | L |

### Instance

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/instances/{instance}/sleep` | instance | Selection + private /instance-power/sleep/admit | Resolve runtime, published route, Incus identity and marker. PHP creates Operation and binds step | Rust validates private binding and handles signed execution | L |
| `POST /api/v1/instances/{instance}/wake` | instance | Selection + private /instance-power/wake/admit | Sleep evidence, web configuration, runtime/route, wake identity and PHP admission | Rust private qualification and wake engine. Preserve frozen identity and journal semantics | L |
| `POST /api/v1/instances` | instance | Selection + /engine/instance-create-plan | Production/dev candidate checks, placement, credentials and setup inputs, Operation and hold | Rust plan and graph. Public binder missing | L |
| `POST /api/v1/instances/{candidate}/clone` | instance | Selection + /engine/instance-clone-plan | Candidate and source authority, repository/credential capture and preview | Rust plan and graph | L |
| `POST /api/v1/instances/{instance}/restore` | instance | Selection + /engine/instance-restore-plan | Pending release, domain/runtime readiness, pinned archive/credential intent | Rust plan and graph | L |
| `POST /api/v1/instances/{instance}/transfer` | instance | Selection + /engine/instance-transfer-preparation | Both hosts, source and destination, private material and checkpoint plan | Rust preparation plan and worker | L |
| `POST /api/v1/instances/{instance}/migrate` | instance | Selection + PHP receipt plan | Source and destination authority, graph/capability capture, native workflow checkpoints | Rust receipt plan | L |
| `POST /api/v1/instances/{instance}/setup` | instance | Selection inside PHP admission | Setup steps and target resolution, canonical instance placement | Rust worker slices; public setup endpoint missing | L |
| `POST /api/v1/instances/{instance}/complete` | instance | Selection + /engine/local-plans | Caller must match node; running nondefault app-dev runtime; create lineage and fences | Rust complete graph | L |
| `POST /api/v1/instances/register` | instance | Selection + PHP-bound worker | Register form, scans, placement and instance/process-member intent | Rust register and member engines | L |
| `POST /api/v1/instances/{instance}/unregister` | instance | Selection + PHP-bound worker | Member and teardown scope, locks; selects narrow no-route/no-teardown case | Rust unregister graph | L |
| `DELETE /api/v1/instances/{instance}` | instance | PHP-owned admission → worker | Target lock, teardown and resource/provider scope | Rust selected direct destroy graph | L |
| `POST /api/v1/instances/{instance}/environment/import` | instance | PHP admission → RustEngineWorker | Resolve development checkout and user, no replace/runtime, sealed-read capability and recipient | Rust guarded read/decrypt/apply worker. No separate HTTP import socket | L |

### Conn and candidate private adapters

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `GET /api/v1/conn/me` | conn | Forward configured | Peer identity and extension policy | Managed router has no matching public handler | M |
| `GET /api/v1/conn/operations/{operation}` | conn | Forward configured | Conn operation ownership/visibility and polling envelope | Managed router has no matching public handler | M |
| `POST /api/v1/conn/operations/{operation}/cancel` | conn | Forward configured | Conn ownership and cancellability, lock and cancellation | Managed router has no matching public handler | L |
| `POST /api/v1/conn/launches` | conn | PHP admission + private provider/job | Profile, project, caller-scoped key, prompt and durable launch intent | Rust dispatch/inspect worker and private settlement. Public creation missing | L |
| `GET /api/v1/conn/launches/{operation_id}` | conn | PHP read and settlement | Caller launch visibility and projection of private provider state | Rust launch inspection/settlement worker, no public GET | M |
| `POST /api/v1/conn/launches/{operation_id}/cancel` | conn | PHP control and settlement | Caller, launch attempt and fence, private terminal observation; attempt cleanup | Rust private attempt provider, no public cancel | L |
| `POST /api/v1/conn/launches/{operation_id}/retry` | conn | PHP control and settlement | Caller, durable request and attempt generation; retire prior attempts | Rust provider/recovery, no public retry | L |
| `POST /api/v1/conn/environments/{environment}/pairings` | conn | Direct private /conn/pairing-create | Environment membership, Admin session and signed operation binding | Rust private pairing provider and receipt checks | L |
| `POST /api/v1/conn/environments/{environment}/pairings/revoke` | conn | Direct private /conn/pairing-revoke | Environment and pairing selection, credential/authority, PHP projection | Rust private revocation provider | L |
| `POST /api/v1/conn/environments/{environment}/sessions/cleanup` | conn | Direct private /conn/gateway-sessions-revoke | Identify obsolete sessions, caller grant and Admin credential | Rust bulk provider and terminal result | L |
| `GET /api/v1/conn/environments/{environment}/session` | conn | PHP session and hold admission | Environment access and credential identity; session response rules | Private session-hold link/redeem are providers. Public session read needs parity | L |
| `POST /api/v1/doctor` | doctor | Fixture private /api/v1/private/doctor/role → from_gateway | Doctor parameter/role and Node selection, permission, validated plan and Activity | Private doctor role handler. No live PHP substitution found at this ref | L |
| `GET /api/v1/ci/runners` | ci | Fixture private /api/v1/private/ci/runners → from_gateway | Role/target/CI allowlists, inspection plan, Activity | Private runners handler. No live PHP substitution found | M |
| `GET /api/v1/extensions` | extension | Fixture public path → from_gateway | Extension registry, Gateway access and Activity | Rust reads provided SQLite registry. Public parity remains | M |
| `POST /api/v1/extensions/{extension}/enable` | extension | Fixture private documents enable | Registry and extension selection, actor/access and operation configuration | Rust documents-specific private write. General public route must dispatch correctly | L |
| `POST /api/v1/extensions/{extension}/disable` | extension | Fixture private documents disable | Same selection, disable guards, actor/access and configuration | Rust documents-specific private write. General public route must dispatch correctly | L |

### Explicitly excluded

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/ai-router/task-guard` | ai_router | PHP · ai_router.task_guard | Stock admission and existing access/Activity | Rust worker/candidate exists. Keep exclusion until separately approved | — |
| `POST /api/v1/nodes` | nodes | PHP · node.add | Stock admission and existing access/Activity | Rust worker/candidate exists. Keep exclusion until separately approved | — |

### Instance worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/conn/projects/{project}/instances` | conn | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `POST /api/v1/conn/reservations/{reservation}/finalize` | conn | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `POST /api/v1/conn/instances/{instance_id}/destroy` | conn | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `POST /api/v1/conn/instances/{instance_id}/complete` | conn | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `POST /api/v1/instances/{instance}/deploy` | instance | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `POST /api/v1/instances/{instance}/deploy/automatic` | instance | PHP admission | Caller-bound key, deploy policy, source and signed runtime intent | Rust engine slices. Verify automatic and manual admission separately | L |
| `POST /api/v1/instances/{instance}/rollback` | instance | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `DELETE /api/v1/instances/{instance}/node-service-targets/{target}` | instance | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `POST /api/v1/instances/{instance}/server-switch` | instance | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `POST /api/v1/instances/{instance}/mail` | instance | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |
| `POST /api/v1/instances/{instance}/environment/sync` | instance | PHP admission → worker/provider | Instance resolution, placement/runtime and held operation/child state | Rust selected instance worker slice | L |

### Conn worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/conn/environments/{environment}/renew` | conn | PHP admission → worker/provider | Extension and environment/caller visibility, server identity, credentials or sealed envelopes | Rust scoped provider or receipt plan | L |

### Tool worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/nodes/{node}/tools/converge` | tool | PHP admission → worker/provider | Tool target, package/policy and permitted repositories, credential and version binding | Rust scoped receipt graph | L |
| `POST /api/v1/tools` | tools | PHP admission → worker/provider | Tool target, package/policy and permitted repositories, credential and version binding | Rust scoped receipt graph | L |
| `POST /api/v1/tools/{tool}/update` | tools | PHP admission → worker/provider | Tool target, package/policy and permitted repositories, credential and version binding | Rust scoped receipt graph | L |
| `DELETE /api/v1/tools/{tool}` | tools | PHP admission → worker/provider | Tool target, package/policy and permitted repositories, credential and version binding | Rust scoped receipt graph | L |
| `POST /api/v1/apt-repositories` | tool | PHP admission → worker/provider | Tool target, package/policy and permitted repositories, credential and version binding | Rust scoped receipt graph | L |
| `DELETE /api/v1/apt-repositories/{repository}` | tool | PHP admission → worker/provider | Tool target, package/policy and permitted repositories, credential and version binding | Rust scoped receipt graph | L |

### Proof worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |

### Tasks worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/tasks/{task}/sync` | tasks | PHP admission → worker | Repository credential, copy eligibility, locks and graph | Rust signed sync graph | L |
| `POST /api/v1/tasks/{task}/dependency-merge` | tasks | PHP admission → worker | Dependency order and merge scope, GitHub credential and replay | Rust provider settlement | L |
| `POST /api/v1/tasks/{task}/pr-ready` | tasks | PHP admission → worker | Repository allowlist and expected PR/head, credential and replay | Rust scoped PR plan | L |
| `POST /api/v1/tasks/{task}/pr-merge` | tasks | PHP admission → worker | Held target, PR and commit checks, GitHub token scope | Rust receipt/settlement slice | L |
| `POST /api/v1/tasks/{task}/publish` | tasks | PHP admission → worker | Checkout, recipient, lock and publish credentials | Rust signed publish plan | L |
| `POST /api/v1/tasks/{task}/check` | tasks | PHP admission → worker | Resolve task, checkout/commit and proof policy | Rust provider / receipt projection | L |
| `POST /api/v1/tasks/{task}/turn` | tasks | PHP admission → worker | Task/copy/Conn ownership, recipient or session binding and intent | Rust private turn plan | L |
| `POST /api/v1/tasks/{task}/start` | tasks | PHP admission → worker | Copy allocation, placement and work identity | Rust provision plan | L |
| `POST /api/v1/tasks/{task}/cancel` | tasks | Forward configured; direct task_cancel socket | Resolve task/copy and dependencies, caller permission and cancellation effects | Rust task cancel transaction and effects outbox | L |

### Project worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/projects/{project}/maintenance/inspect` | project | PHP admission → worker/provider | Project access and task/maintenance policy, selected run or GitHub intent | Rust Project provider via engine event/receipt and PHP projection | L |
| `POST /api/v1/projects/{project}/maintenance/routine` | project | PHP admission → worker/provider | Project access and task/maintenance policy, selected run or GitHub intent | Rust Project provider via engine event/receipt and PHP projection | L |
| `POST /api/v1/projects/{project}/pr-merge` | project | PHP admission → worker/provider | Project access and task/maintenance policy, selected run or GitHub intent | Rust Project provider via engine event/receipt and PHP projection | L |

### Process worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/processes` | process | Forward configured; scoped PHP worker path | Bound Process/owner and serving Node, runtime spec, target-safe plans and holds | Rust supported systemd/container lifecycle, host-control or upgrade plan | L |
| `PATCH /api/v1/processes/{process}` | process | Forward configured; scoped PHP worker path | Bound Process/owner and serving Node, runtime spec, target-safe plans and holds | Rust supported systemd/container lifecycle, host-control or upgrade plan | L |
| `POST /api/v1/processes/{process}/start` | process | Forward configured; scoped PHP worker path | Bound Process/owner and serving Node, runtime spec, target-safe plans and holds | Rust supported systemd/container lifecycle, host-control or upgrade plan | L |
| `POST /api/v1/processes/{process}/stop` | process | Forward configured; scoped PHP worker path | Bound Process/owner and serving Node, runtime spec, target-safe plans and holds | Rust supported systemd/container lifecycle, host-control or upgrade plan | L |
| `POST /api/v1/processes/{process}/restart` | process | Forward configured; scoped PHP worker path | Bound Process/owner and serving Node, runtime spec, target-safe plans and holds | Rust supported systemd/container lifecycle, host-control or upgrade plan | L |
| `POST /api/v1/processes/{process}/upgrade` | process | Forward configured; scoped PHP worker path | Bound Process/owner and serving Node, runtime spec, target-safe plans and holds | Rust supported systemd/container lifecycle, host-control or upgrade plan | L |
| `DELETE /api/v1/processes/{process}` | process | Forward configured; scoped PHP worker path | Bound Process/owner and serving Node, runtime spec, target-safe plans and holds | Rust supported systemd/container lifecycle, host-control or upgrade plan | L |

### Executor worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/nodes/{node}/executor/proof` | executor | PHP + /engine/executor-proof/start and /finish | Build signed order and verify wait/receipt under caller deadline | Rust checks and settles the bound proof row | L |

### Node worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/nodes/{node}/ssh-access/converge` | node | Forward configured; scoped PHP worker path | Target Node/roles, directed access, validated input and scoped SSH/runtime plan | Rust node worker/receipt slice | L |
| `POST /api/v1/nodes/{node}/converge` | node | Forward configured; scoped PHP worker path | Target Node/roles, directed access, validated input and scoped SSH/runtime plan | Rust node worker/receipt slice | L |
| `POST /api/v1/nodes/{node}/base-inventory` | node | Forward configured; scoped PHP worker path | Target Node/roles, directed access, validated input and scoped SSH/runtime plan | Rust node worker/receipt slice | L |
| `PATCH /api/v1/nodes/{node}` | node | Forward configured; scoped PHP worker path | Target Node/roles, directed access, validated input and scoped SSH/runtime plan | Rust node worker/receipt slice | L |
| `DELETE /api/v1/nodes/{node}` | node | Forward configured; scoped PHP worker path | Target Node/roles, directed access, validated input and scoped SSH/runtime plan | Rust node worker/receipt slice | L |

### Metrics worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/metrics` | metrics | Forward configured; scoped PHP worker path | Gateway or exporter target, role/credential and endpoint validation | Rust exporter/metrics worker and local plan | L |
| `DELETE /api/v1/metrics` | metrics | Forward configured; scoped PHP worker path | Gateway or exporter target, role/credential and endpoint validation | Rust exporter/metrics worker and local plan | L |
| `PUT /api/v1/metrics/exporters/{node}` | metrics | Forward configured; scoped PHP worker path | Gateway or exporter target, role/credential and endpoint validation | Rust exporter/metrics worker and local plan | L |
| `DELETE /api/v1/metrics/exporters/{node}` | metrics | Forward configured; scoped PHP worker path | Gateway or exporter target, role/credential and endpoint validation | Rust exporter/metrics worker and local plan | L |
| `POST /api/v1/metrics/credentials/reset` | metrics | PHP admission → worker | Gateway scope, metrics credential identity, lock and reset intent | Rust credential-reset worker | L |

### Gateway worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/gateway/releases` | gateway | Forward configured; ordinary PHP orchestration | Pinned artifact, role, release inventory and topology | Rust release worker slices. No public admission | L |
| `POST /api/v1/gateway/releases/{release}/rollback` | gateway | Forward configured; PHP retained-release opt-in | Retained SHA, release inventory, rollback and health policy | Rust retained rollback plan | L |

### Fleet worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `POST /api/v1/fleet/rollout` | fleet | Forward configured; scoped PHP worker path | Fleet scope, version and selected Nodes, target holds and rollout policy | Rust scoped fleet graph or receipts | L |
| `POST /api/v1/fleet/reboot` | fleet | Forward configured; scoped PHP worker path | Fleet scope, version and selected Nodes, target holds and rollout policy | Rust scoped fleet graph or receipts | L |
| `POST /api/v1/fleet/conn-server/rollout` | fleet | Forward configured; scoped PHP worker path | Fleet scope, version and selected Nodes, target holds and rollout policy | Rust scoped fleet graph or receipts | L |
| `POST /api/v1/fleet/cli/converge` | fleet | Forward configured; scoped PHP worker path | Fleet scope, version and selected Nodes, target holds and rollout policy | Rust scoped fleet graph or receipts | L |
| `POST /api/v1/fleet/nodes/{node}/peer-dns` | fleet | Forward configured; scoped PHP worker path | Fleet scope, version and selected Nodes, target holds and rollout policy | Rust scoped fleet graph or receipts | L |

### Cluster worker-backed endpoints

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `PUT /api/v1/clusters/{cluster}/router/{node}` | clusters | PHP admission → worker/provider | Cluster peers and target, router/DNS admission checks and state capture | Rust router worker or guarded Unix writer | L |
| `DELETE /api/v1/clusters/{cluster}/router` | clusters | PHP admission → worker/provider | Cluster peers and target, router/DNS admission checks and state capture | Rust router worker or guarded Unix writer | L |

### Family route coverage gaps

| Public endpoint | Family | Current mechanism | PHP work for Rust to take over | Existing Rust and remaining work | Size |
| --- | --- | --- | --- | --- | --- |
| `GET /api/v1/tasks/status` | tasks | PHP or family middleware without matching Rust registration | TasksController::status, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/tasks` | tasks | PHP or family middleware without matching Rust registration | TaskGroupsController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `POST /api/v1/tasks` | tasks | PHP or family middleware without matching Rust registration | TaskGroupsController::store, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `GET /api/v1/tasks/{task}` | tasks | PHP or family middleware without matching Rust registration | TaskGroupsController::show, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `PATCH /api/v1/tasks/{task}` | tasks | PHP or family middleware without matching Rust registration | TaskGroupsController::update, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `GET /api/v1/processes` | process | PHP or family middleware without matching Rust registration | ProcessesController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/processes/{process}/logs` | process | PHP or family middleware without matching Rust registration | ProcessesController::logs, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/metrics/status` | metrics | PHP or family middleware without matching Rust registration | MetricsController::status, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/metrics/credentials` | metrics | PHP or family middleware without matching Rust registration | MetricsController::credentials, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/nodes` | nodes | PHP or family middleware without matching Rust registration | NodesController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/nodes/{node}` | node | PHP or family middleware without matching Rust registration | NodesController::show, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/nodes/{node}/roles` | node_roles | PHP or family middleware without matching Rust registration | NodeRolesController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/instances` | instance | PHP or family middleware without matching Rust registration | InstancesController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/instances/{instance}` | instance | PHP or family middleware without matching Rust registration | InstancesController::show, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/instances/resolve` | instance | PHP or family middleware without matching Rust registration | ResolveInstanceController::__invoke, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/instances/resolve-directory` | instance | PHP or family middleware without matching Rust registration | ResolveDirectoryInstanceController::__invoke, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/schedules` | schedule | PHP or family middleware without matching Rust registration | SchedulesController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/schedules/{schedule}` | schedule | PHP or family middleware without matching Rust registration | SchedulesController::show, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/websocket-apps` | websocket | PHP or family middleware without matching Rust registration | WebSocketAppsController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/websocket-apps/{websocket_app}` | websocket | PHP or family middleware without matching Rust registration | WebSocketAppsController::show, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/vault` | vault | PHP or family middleware without matching Rust registration | VaultController::status, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/ai-router` | ai_router | PHP or family middleware without matching Rust registration | AiRouterController::status, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/ai-router/providers` | ai_router | PHP or family middleware without matching Rust registration | AiRouterController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/ai-router/providers/{provider}` | ai_router | PHP or family middleware without matching Rust registration | AiRouterController::show, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/ai-router/models` | ai_router | PHP or family middleware without matching Rust registration | AiRouterController::models, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `POST /api/v1/ai-router` | ai_router | PHP or family middleware without matching Rust registration | AiRouterController::store, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `DELETE /api/v1/ai-router` | ai_router | PHP or family middleware without matching Rust registration | AiRouterController::destroy, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `POST /api/v1/ai-router/accounts/{account}/enable` | ai_router | PHP or family middleware without matching Rust registration | AiRouterController::enableAccount, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `POST /api/v1/ai-router/accounts/{account}/disable` | ai_router | PHP or family middleware without matching Rust registration | AiRouterController::disableAccount, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `GET /api/v1/gateway/releases` | gateway | PHP or family middleware without matching Rust registration | GatewayReleasesController::index, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/gateway/releases/{release}` | gateway | PHP or family middleware without matching Rust registration | GatewayReleasesController::show, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `GET /api/v1/gateway/release-automation` | gateway | PHP or family middleware without matching Rust registration | GatewayReleaseAutomationController::show, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | M |
| `POST /api/v1/gateway/release-automation/enable` | gateway | PHP or family middleware without matching Rust registration | GatewayReleaseAutomationController::enable, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `POST /api/v1/gateway/release-automation/disable` | gateway | PHP or family middleware without matching Rust registration | GatewayReleaseAutomationController::disable, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `POST /api/v1/gateway/release-automation/resume` | gateway | PHP or family middleware without matching Rust registration | GatewayReleaseAutomationController::resume, bound-resource access, request validation and Activity policy | Public route needed if included in the family cutover | L |
| `GET /api/v1/database-connections` | database | PHP · public route | Collection grant and scoped/redacted list | No matching Rust public registration. Include only if planned for family cutover | M |
| `GET /api/v1/database-connections/{database_connection}` | database | PHP · public route | Connection lookup and redacted detail | No matching Rust public registration. Include only if planned for family cutover | M |
| `GET /api/v1/database-connections/{database_connection}/schema` | database | PHP · public route | Managed connection access and schema projection | No matching Rust public registration. Include only if planned for family cutover | M |
| `GET /api/v1/database-connections/{database_connection}/describe/{table}` | database | PHP · public route | Identifier validation and schema projection | No matching Rust public registration. Include only if planned for family cutover | M |
| `GET /api/v1/database-servers` | database_server | PHP · public route | Gateway/Node list scope | No matching Rust public registration. Include only if planned for family cutover | M |
| `GET /api/v1/database-servers/{database_server}` | database_server | PHP · public route | Bound server and credential-safe detail | No matching Rust public registration. Include only if planned for family cutover | M |
| `GET /api/v1/conn/launches` | conn | PHP · public route | Caller visibility, extension policy and environment/profile scope | Private Rust providers leave these public reads in PHP | M |
| `GET /api/v1/conn/environments` | conn | PHP · public route | Caller visibility, extension policy and environment/profile scope | Private Rust providers leave these public reads in PHP | M |
| `GET /api/v1/conn/environments/{environment}/pairings` | conn | PHP · public route | Caller visibility, extension policy and environment/profile scope | Private Rust providers leave these public reads in PHP | M |
| `GET /api/v1/conn/environments/{environment}/pairings/{pairing}` | conn | PHP · public route | Caller visibility, extension policy and environment/profile scope | Private Rust providers leave these public reads in PHP | M |
| `POST /api/v1/schedules/{schedule}/complete` | schedule | PHP path or switch reaches unregistered Rust route | ScheduleCompletionsController::store, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | L |
| `POST /api/v1/schedules/{schedule}/log-streams` | schedule | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `PUT /api/v1/schedules/{schedule}/log-streams/{stream}` | schedule | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/schedules/{schedule}/log-streams/{stream}` | schedule | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/schedules/{schedule}/logs` | schedule | PHP path or switch reaches unregistered Rust route | SchedulesController::logs, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | M |
| `POST /api/v1/processes/{process}/log-streams` | process | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `PUT /api/v1/processes/{process}/log-streams/{stream}` | process | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/processes/{process}/log-streams/{stream}` | process | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `PUT /api/v1/processes/{process}/artifact` | process | PHP path or switch reaches unregistered Rust route | ProcessesController::setArtifact, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/processes/{process}/artifact` | process | PHP path or switch reaches unregistered Rust route | ProcessesController::unsetArtifact, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | L |
| `POST /api/v1/nodes/{node}/ssh-host-key` | node | PHP path or switch reaches unregistered Rust route | NodeSshHostKeysController::store, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/nodes/{node}/metrics` | node | PHP path or switch reaches unregistered Rust route | NodeMetricsController::show, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | M |
| `PATCH /api/v1/nodes/{node}/wireguard-key` | node | PHP path or switch reaches unregistered Rust route | NodesController::wireguardKey, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | L |
| `PUT /api/v1/nodes/{servingNode}/access/{consumerNode}` | node | PHP path or switch reaches unregistered Rust route | NodeAccessController::store, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/nodes/{servingNode}/access/{consumerNode}` | node | PHP path or switch reaches unregistered Rust route | NodeAccessController::destroy, bind target and enforce its serving-node rule | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/projects/{project}/setup-steps` | instance | PHP path or switch reaches unregistered Rust route | ProjectLifecycleStepsController::setupIndex, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `POST /api/v1/projects/{project}/setup-steps` | instance | PHP path or switch reaches unregistered Rust route | ProjectLifecycleStepsController::setupStore, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `PATCH /api/v1/projects/{project}/setup-steps/{step}` | instance | PHP path or switch reaches unregistered Rust route | ProjectLifecycleStepsController::setupUpdate, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/projects/{project}/setup-steps/{step}` | instance | PHP path or switch reaches unregistered Rust route | ProjectLifecycleStepsController::setupDestroy, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/projects/{project}/teardown-steps` | instance | PHP path or switch reaches unregistered Rust route | ProjectLifecycleStepsController::teardownIndex, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `POST /api/v1/projects/{project}/teardown-steps` | instance | PHP path or switch reaches unregistered Rust route | ProjectLifecycleStepsController::teardownStore, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `PATCH /api/v1/projects/{project}/teardown-steps/{step}` | instance | PHP path or switch reaches unregistered Rust route | ProjectLifecycleStepsController::teardownUpdate, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/projects/{project}/teardown-steps/{step}` | instance | PHP path or switch reaches unregistered Rust route | ProjectLifecycleStepsController::teardownDestroy, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/instances/{instance}/dependencies` | instance | PHP path or switch reaches unregistered Rust route | InstanceDependenciesController::show, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `GET /api/v1/instances/{instance}/analytics/stats` | analytics | PHP path or switch reaches unregistered Rust route | InstanceAnalyticsController::stats, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `GET /api/v1/instances/{instance}/analytics` | analytics | PHP path or switch reaches unregistered Rust route | InstanceAnalyticsController::show, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `PATCH /api/v1/instances/{instance}` | instance | PHP path or switch reaches unregistered Rust route | InstancesController::update, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `POST /api/v1/instances/{instance}/auto-deploy/enable` | instance | PHP path or switch reaches unregistered Rust route | InstancesController::enableAutoDeploy, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `POST /api/v1/instances/{instance}/auto-deploy/disable` | instance | PHP path or switch reaches unregistered Rust route | InstancesController::disableAutoDeploy, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `POST /api/v1/instances/{instance}/rename` | instance | PHP path or switch reaches unregistered Rust route | InstancesController::rename, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/instances/{instance}/deploy-steps` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeployStepsController::index, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `POST /api/v1/instances/{instance}/deploy-steps` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeployStepsController::store, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `PATCH /api/v1/instances/{instance}/deploy-steps/{step}` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeployStepsController::update, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/instances/{instance}/deploy-steps/{step}` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeployStepsController::destroy, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/instances/{instance}/deployment-source/head` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeploymentSourceController::head, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `GET /api/v1/instances/{instance}/deployment-source/commits` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeploymentSourceController::commits, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `GET /api/v1/instances/{instance}/deployment-source/checks` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeploymentSourceController::checks, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `POST /api/v1/instances/{instance}/deploy/automatic/resolve` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeploymentsController::resolve, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/instances/{instance}/deploy/automatic/receipt` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeploymentsController::receipt, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `PUT /api/v1/instances/{instance}/auto-deploy/policy` | instance | PHP path or switch reaches unregistered Rust route | InstanceAutomaticDeployPolicyController::update, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/instances/{instance}/releases` | instance | PHP path or switch reaches unregistered Rust route | InstanceReleasesController::index, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `GET /api/v1/instances/{instance}/queue` | instance | PHP path or switch reaches unregistered Rust route | InstanceQueueController::show, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `GET /api/v1/instances/{instance}/logs` | instance | PHP path or switch reaches unregistered Rust route | InstanceLogsController::show, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `POST /api/v1/instances/{instance}/log-streams` | instance | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `PUT /api/v1/instances/{instance}/log-streams/{stream}` | instance | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/instances/{instance}/log-streams/{stream}` | instance | PHP path or switch reaches unregistered Rust route | Bind resource and caller; preserve stream token, TTL and no-audit renewal policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/instances/{instance}/deployments` | instance | PHP path or switch reaches unregistered Rust route | InstanceDeploymentsController::index, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `GET /api/v1/deployments/{deployment}` | deployments | PHP path or switch reaches unregistered Rust route | InstanceDeploymentsController::show, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `GET /api/v1/instances/{instance}/node-service-targets` | instance | PHP path or switch reaches unregistered Rust route | InstanceNodeServiceTargetsController::index, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | M |
| `POST /api/v1/instances/{instance}/node-service-targets` | instance | PHP path or switch reaches unregistered Rust route | InstanceNodeServiceTargetsController::store, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `PUT /api/v1/instances/{instance}/database-connections/{database_connection}` | instance | PHP path or switch reaches unregistered Rust route | DatabaseConnectionAttachmentsController::store, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/instances/{instance}/database-connections/{database_connection}` | instance | PHP path or switch reaches unregistered Rust route | DatabaseConnectionAttachmentsController::destroy, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `PUT /api/v1/instances/{instance}/websocket-apps/{websocket_app}` | instance | PHP path or switch reaches unregistered Rust route | WebSocketAppAttachmentsController::store, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/instances/{instance}/websocket-apps/{websocket_app}` | instance | PHP path or switch reaches unregistered Rust route | WebSocketAppAttachmentsController::destroy, resolve Instance/Project and enforce target access | Needs public Rust handler if this endpoint joins the cutover | L |
| `GET /api/v1/analytics/credentials` | analytics | PHP path or switch reaches unregistered Rust route | Gateway scope and credential visibility, masking and write policy | Needs public Rust handler if this endpoint joins the cutover | M |
| `PUT /api/v1/analytics/credentials` | analytics | PHP path or switch reaches unregistered Rust route | Gateway scope and credential visibility, masking and write policy | Needs public Rust handler if this endpoint joins the cutover | L |
| `DELETE /api/v1/analytics/credentials` | analytics | PHP path or switch reaches unregistered Rust route | Gateway scope and credential visibility, masking and write policy | Needs public Rust handler if this endpoint joins the cutover | L |

## Transport and existing internal calls

These entry points support mounted routes, existing in-flight Operations or CLI/scheduled consumers. Preserve the underlying provider or worker capability. Internal request schemas and credentials stay internal once Rust owns public admission.

| Entry point | Current contract and disposition |
| --- | --- |
| `POST /engine/event`, `POST /engine/receipt`, `GET /engine/local-plans` | `RustEngineWorker` sends authenticated PHP JetStream deliveries by recorded owner, requests journal settlement where needed and qualifies plans against the local store. Keep the worker socket private. PHP remains the subscriber and acknowledger and existing owners drain. |
| `POST /internal/caddy-build` | `CaddyBuildCommand → RustCaddyBuild` passes qualified Node/build inputs and receives an Operation. CLI entry, no public API route to invent. Preserve freeze, publication holds and reconciliation. |
| Instance worker planning RPCs | `/engine/instance-{create,clone,restore}-plan`, `/engine/instance-transfer-preparation`, `/engine/instance-php-index/qualify` and local-plan discovery receive PHP captures. Rust public handlers can call Rust planning functions directly. PHP index, seed copy, fleet, start and connection-environment include background/child or CLI entry points. Keep `instance.start` and `instance.fleet` excluded. |
| Node, Process and Schedule internal admissions | `/engine/role-relocate/manifest`, `/engine/schedule/plan` and the signed member-install callbacks carry qualified state. Node agent rekey and worker-known-hosts also have non-HTTP entry points. Retain the worker contracts and service authentication. |
| Executor proof | Worker RPC `/engine/executor-proof/{start,finish}` receives Operation ID, request ID and a verified wait/receipt from PHP. Its configured listener uses a synthetic loopback header. That identity can never qualify a public request. Power proof has its own private proof path. |
| Conn provider | `/api/v1/private/conn/{pairing-create,pairing-revoke,session-hold/link,session-hold/redeem,gateway-sessions-revoke,terminal-attempt,retire-attempts,launch-settlement}`. PHP passes persisted attempt/Operation identity and credential snapshots. Pairing, cleanup and held-session jobs enter through `RustConnOperations`, launch settlement through `ConnLaunchRustSettlement`. Terminal observation and retirement are internal provider operations. |
| Task cancellation and Cluster router unset | `RustTaskCancel` uses AF_UNIX JSON and SCM_RIGHTS to share the held execution lock, then claims effects. `RustRouterUnsetWriter` uses a guarded Unix writer for a qualified DB transaction. Both carry state that public Rust admission must obtain itself. |
| Project, Vault and proof providers | `ProjectRustSettlement` binds detect/observe, routine and PR-merge provider state with plan checks, and PHP still projects results. Vault uses local worker/CLI eligibility and private secret snapshots. Proof verify/command use configured evaluators, including paths invoked by another admission. Caddy, background Project observation, task maintenance finish, and several ledger-only member operations have no standalone public admission in this snapshot. |

## Switches and qualifications

| Setting | What to account for |
| --- | --- |
| `ORBIT_RUST_FAMILIES`, `ORBIT_RUST_EXCLUDED_OPERATIONS`, `ORBIT_RUST_SOCKET`, `ORBIT_RUST_LISTEN_SOCKET` | Use a per-method, per-route capability map. Family labels include subscopes such as `database_create`, `database_import`, `database_server_create`, `database_user_create`, `node_roles`, and `executor`. The default exclusions are `ai_router.task_guard`, `instance.start`, `node.add`, `instance.fleet`. Do not send unsupported siblings to a Rust 404. |
| `ORBIT_RUST_DATABASE_CREATE_SERVER`, `ORBIT_RUST_DATABASE_SERVER_CREATE_NODE`, `ORBIT_RUST_METRICS_PACKAGE_VERSIONS` | Move named PostgreSQL server, Valkey freshness and Metrics package qualification beside the Rust admissions. Current database declines return to PHP only before admission. Decide the supported input envelope before enabling the whole route. |
| `ORBIT_RUST_ENGINE_SOCKET`, `ORBIT_RUST_RECEIPT_PLANS`, `ORBIT_RUST_HOST_CONTROL`, `ORBIT_RUST_TASKS_SYNC`, `ORBIT_RUST_HELD_FLEET_REBOOT`, `ORBIT_RUST_METRICS_EXPORTER_PREFERENCE` | Worker address and plan/host-control eligibility. Keep capability checks and pinned ownership. Record which settings still belong to executor plan rollout after HTTP pass-through. |
| `ORBIT_RUST_CONN_OPERATIONS_SOCKET`, `ORBIT_RUST_ANALYTICS_DISABLE_SOCKET`, `ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET`, `ORBIT_RUST_TASK_CANCEL_SOCKET` / `_STORE`, `ORBIT_RUST_VAULT_CLI` | Existing alternate transports and shared-store checks. Public ingress must stop depending on PHP to produce their plan data. Keep internal service clients where needed. |
| `ORBIT_RUST_CONN_SERVER_ROLLOUT_NODES`, `ORBIT_RUST_OBSERVER_ROLLOUT_NODES`, `ORBIT_RUST_FLEET_CLI_NODES`, `ORBIT_RUST_RETAINED_RELEASE_SHA` | Fleet canaries and retained Gateway release qualification. Move their checks with the corresponding Rust admission. |
| `ORBIT_RUST_TASK_TURN_RECIPIENTS`, `ORBIT_RUST_TASK_PUBLISH_RECIPIENTS`, `ORBIT_RUST_TASKS_PR_READY_REPOSITORIES`, `ORBIT_RUST_TOOL_KEY_HOSTS` | Explicit recipient, repository and key-source allowlists. Preserve fail-closed lookup and private material handling. Node SSH/known-hosts selectors include `ORBIT_RUST_NODE_SSH_CONTROL_NODE`, `ORBIT_RUST_NODE_SSH_ACCESS_NODE`, `ORBIT_RUST_NODE_ADD_NAME`, and `ORBIT_RUST_WORKER_KNOWN_HOSTS_{PIN_NODE,CALLER_NODE,SCOPE_FILE}`. |

## Shared public front door

| Contract | Existing anchor and remaining work |
| --- | --- |
| Socket identity and pass-through | `firewall_ingress.rs::original_peer` can set `ConnectInfo` at the private Unix listener. Accept one valid, server-injected `X-Orbit-Ingress-Peer` there and strip any incoming copy in PHP before setting it from `REMOTE_ADDR`. On TCP derive identity from the accepted socket. Preserve original method, encoded path, query and body bytes, content type including boundaries, Accept and allowed end-to-end headers. Strip hop-by-hop headers, prevent client header spoofing, preserve response status and end-to-end headers. No PHP-generated fingerprint, Swamp binding or normalized JSON. |
| `RequireActiveWireGuardPeer` | `activity_http::active_peer` already queries an active Node by WireGuard IP. Match PHP address handling and its 403 `peer.identity_unknown` envelope, including the empty details shape. Match middleware ordering for extension/peer checks, model binding and Activity. |
| `RequireNodeAccess` | `gateway_nodes_access` and `allows_serving` cover active Gateway/directed-edge basics. Port `ServingNodeResolver`, declared route scopes, Gateway authority/remembered serving host and its configuration, collection filtering, process owning and route ownership, all-target vs any-target rules, instance transfer/candidate and self-host exceptions. Preserve refusal details and the order of target lookup and access checks. Firewall list/allow/deny/remove give collection vs bound-Node reference cases. |
| Request ID | `activity_http::{request_id,respond}` validate/echo UUIDs. Match PHP's request context, API meta/header and Operation/Activity correlation, including errors and forwarded client IDs. Use one canonical ID for failures handled locally. Do not rely on PHP rewriting a successful request's ID. |
| Validation and error shape | PHP `ApiErrorResponse`, exception rendering, binding 404s and FormRequests set exact statuses, codes, messages and details. Match query/body precedence, JSON/form/multipart handling, empty vs absent fields, malformed JSON, unknown fields, normalized whitespace, arrays vs objects, request-method/body defaults and error-field order where contractual. Run authorization and validation in parity order. |
| Activity | `activity_http::audited`, `activity_list` and `firewall*.rs` offer working slices. Match `RecordCommandActivity` and `CommandActivityInputSanitizer` before production exposure. Preserve route name, caller/target, client, request ID, redacted request and result, error attribution, read sampling, excluded log/realtime routes and completion timing. Rust records one Activity for an accepted forwarded request. Preserve PHP-owned route behavior. |
| Idempotency | Use `HandleOperationIdempotency`, `StartsOperation`, `OperationRequestFingerprint` and the firewall replay tests as parity inputs. Calculate from public bytes and canonical path/target/caller constraints in Rust. Keep operation kind selection, exact key validation, aliases, parent scoping, conflict shape and transaction/hold semantics. A keyed retry works across either owner and returns the original Operation. |

## MCP and socket failure

`routes/ai.php` runs the peer check for both servers. `/mcp` calls the catalogue tools directly and `/mcp/search` uses `ExtensionAwareExecuteTools` over the same catalogue. `ApiOperationTool` calls `ApiDispatcher`, which constructs the tool's API request and invokes the Laravel HTTP kernel with the original caller's `REMOTE_ADDR`. The same named route and `RouteRustFamily` run, so the trusted header carries the original peer. Pass-through forwards the internal API request bytes produced by MCP. JSON-RPC framing, search, batching and its client marker stay at the PHP front door in phase 1.

On local connect failure return the existing family error `503 <family>.gateway_unavailable` with the request ID. PHP records one redacted failed Activity for a pre-dispatch failure, with route, peer and transport classification. A completed Rust response, including a validation or access refusal, keeps its Rust Activity and response. Keep credentials and the socket path out of the public error.

A timeout after dispatch leaves admission uncertain. Return the transport error and record that uncertainty in PHP's request log. Let Rust own the Activity for the request it received. Re-admission through PHP and automatic write retries would risk duplicate effects. Clients can retry with the same idempotency key. A cross-runtime Activity upsert would need a shared attempt identity, which peer-only forwarding does not provide when the caller supplied no request ID.

## Parallel PR split

Each family PR follows the foundation and owns its route registrations, qualification, contract fixtures and proof. Pin the served implementation, and prove a public HTTP and MCP request through ordinary ingress. Reuse earlier Swamp cases to verify result, authorization, idempotency and target effects again through the new path.

| PR | Scope and Swamp proof to reuse |
| --- | --- |
| Foundation | Shared Rust public middleware and thin PHP pass-through, firewall first. Reuse `swamp/routing`, `worker-routing`, `dashboard-routing` and `legacy-routing`. Add direct TCP/header spoof, malformed input, mixed MCP, timeout and one-Activity assertions. |
| Reads and private adapters | Activity, Doctor, CI runners and Extension list/Documents toggles. Reuse `swamp/activity-routing` and the Doctor/CI/Extension candidate proofs. Compare raw input, denial, extension disabled and read sampling. |
| Data services | Database/Server/User and Vault. Reuse `swamp/database`, `database_server`, `database_user`, and `vault`. Exercise scope declines, replay, import and redaction. |
| Control and publication | Route/Caddy, Schedule, Process and WebSocket. Reuse `swamp/route`, `route-target-set`, `route-caddy-converge`, `schedule`, `process-start`, `process-stop` and `websocket`. Drive mixed PHP/Rust owners and record notifications. |
| Host and fleet | Node/roles, Gateway release, executor proof, Fleet, Cluster and Tool. Reuse `swamp/node`, `fleet`, `gateway`, `executor-proof`, `cluster` and `tool`. Exercise declared scopes and private worker qualification. |
| Instance | Power, registration, placement changes, environment import and other selected instance writes. Reuse `swamp/instance` and `instance-sleep`. Assert both endpoint and admitted-child identities and exclusions. |
| Conn and Projects/Tasks | Public Conn, Project, Tasks and Proof admissions. Reuse `swamp/conn`, `project`, `tasks` and `proof`. Preserve extension/caller scopes and credential redaction; test two owners on retry. |
| Analytics, Metrics and AI Router | Reuse `swamp/analytics`, `metrics` and `ai_router/model_forwarder`. Include credential failure and redaction, and keep the task guard exclusion. |

## Source anchors

| Surface | Snapshot sources |
| --- | --- |
| PHP route and service selection | [RouteRustFamily](../../../apps/gateway/app/Http/Middleware/RouteRustFamily.php), [RustGatewayRouting](../../../apps/gateway/app/Domain/Operations/RustGatewayRouting.php), [public route declarations](../../../apps/gateway/routes/api), [Conn routes](../../../apps/gateway/extensions/conn/routes/api.php) |
| Rust registration and parity examples | [Managed router](../src/main.rs), [family dispatch](../src/families/mod.rs), [Unix ingress](../src/firewall_ingress.rs), [Activity HTTP](../src/activity_http.rs), [firewall admission](../src/firewall.rs), [firewall list](../src/firewall_list.rs) |
| Worker and proof inventory | [PHP worker transport](../../../apps/gateway/app/Infrastructure/Engine/RustEngineWorker.php), [migration ledger](../ledger/families), [Swamp proof tree](../swamp) |
| MCP ingress | [MCP routes](../../../apps/gateway/routes/ai.php), [ApiDispatcher](../../../apps/gateway/app/Http/Mcp/ApiDispatcher.php), [search execution](../../../apps/gateway/app/Http/Mcp/ExtensionAwareExecuteTools.php) |
