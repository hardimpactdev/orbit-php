---
title: "AI router"
description: "The optional Orbit extension that collects CLIProxyAPI quota and model lists into shared Valkey, publishes collector.ai-router.orbit, and guards model access from containers."
covers:
  - apps/gateway/extensions/ai-router/**
  - apps/gateway/app/{Domain/RoutedClients/**,Models/RoutedClientInstance.php}
  - apps/gateway/database/migrations/2027_03_29_000000_create_routed_client_instances_table.php
  - swamp/ansible/ai-router-model-forwarder.yml
  - apps/web/src/extensions/ai-router/**
---

# AI router

`ai-router` is an optional Gateway extension that collects CLIProxyAPI account quota and model lists into a shared Valkey snapshot. The Orbit web app, CLI, MCP, and CodexBar read provider pools from that snapshot without polling upstream providers.

## Switch and setup

The extension switch and fleet deployment are independent:

- `orbit extension:enable ai-router` exposes `ai-router:*` commands, API routes, MCP tools, and web pages without deploying anything.
- `orbit ai-router:setup` deploys the collector Process and publishes `https://collector.ai-router.orbit`.
- `orbit ai-router:destroy` removes the collector and withdraws the hostname.
- `orbit extension:disable ai-router` hides and refuses extension routes (`extension.disabled`) without tearing down the collector.

While a [Gateway engine run](/reference/gateway-engine#processstart-and-processstop) holds the collector Process, setup refuses `operation.target_busy` before it writes the collector source or calls the Node.

### Valkey placement and setup

Shared Valkey runs as a [Valkey Database server](/reference/database-servers#a-valkey-server) on an active `database` Node (or an external Redis host with no Node). Setup validates the cache connection (`ai_router.cache_missing`, `ai_router.cache_invalid`, `ai_router.cache_unplaced`) and target Node (`ai_router.node_invalid`, active Linux Node with WireGuard IP), refusing any existing Process attached as a Node service target (`process.node_service_ownership_conflict`):

```bash
orbit node:role:add db-1 database
orbit database:server:create valkey --node=db-1 --driver=redis
orbit database:create ai-router-cache --server=valkey --pattern='orbit:ai-router:*' --allow=@connection --allow=@string --allow=@keyspace --allow=eval
orbit extension:enable ai-router
orbit ai-router:setup --node=<collector-node> --cache-connection=ai-router-cache --cliproxy-url=http://127.0.0.1:8317 --cliproxy-management-key-file=./management.key
```

Setup deploys `/usr/local/bin/orbit-agent service ai-router-collector` as systemd Process `ai-router-collector` listening on `127.0.0.1:8787`, stores the management key and generated read/control tokens as Gateway secrets, publishes the Orbit CA leaf and Caddy site for reserved hostname `collector.ai-router.orbit` (`route.domain_conflict` on manual Route creation), and publishes its private DNS record. Re-running setup on the same Node updates the Process in place while keeping its ID and tokens.

Setup publishes the collector's Caddy site as the Node's Caddy publication (`route.caddy_converge`) and waits for it:

- **Refused or failed:** setup restores the ai-router settings it found and answers `ai_router.caddy_publication_failed` (422). The Node is unchanged.
- **Still running, or waiting behind another write on the Node:** setup keeps the new settings.
  - Private DNS, the takeover Route removal and the collector converge still run.
  - Setup then answers `ai_router.caddy_publication_pending` (409) with `error.details.operation_id`.
- **Status:** a read that cannot reach shared Valkey answers `collected_at: null`.

Setup creates or updates the collector through the ordinary Process create or update Operation and waits for it. That Operation writes the unit's root-only environment file, so the unit never holds the management key, tokens or cache password. A failed collector Operation answers `ai_router.collector_failed` (502). One still running after the wait answers `ai_router.collector_pending` (409). Both name the Operation in `error.details.operation_id`. Setup also takes `cliproxy_client_key`, an entry of CLIProxyAPI's `api-keys`: the direct-client key that agent Nodes' [routed clients](#routed-agent-clients) carry. It is kept as a Gateway secret, kept by a setup without it, and removed with the router.

While setup is active, `process:destroy` refuses (`process.required_by_ai_router`) and `database:destroy` refuses (`database_connection.required_by_ai_router`, HTTP 409) even when the extension switch is off.

## Upgrade CLIProxyAPI

The extension declares the artifact preset `cliproxyapi`: releases of `router-for-me/CLIProxyAPI`, asset `CLIProxyAPI_{version}_linux_amd64.tar.gz`, binary `cli-proxy-api`, `checksums.txt`, and `--help` to print the version. Record it on the router Process with `process:artifact:set PROCESS --preset=cliproxyapi`, then upgrade with `process:upgrade PROCESS VERSION`. [Upgrade a Process](/reference/processes-and-schedules#upgrade-a-process) describes the steps and the rollback. A restart drops the model calls in flight; Tasks retries them after a backoff.

## Follow the cache connection

The collector reads its Valkey credentials from the configured Database connection (`AI_ROUTER_CACHE_HOST`, `AI_ROUTER_CACHE_PORT`, `AI_ROUTER_CACHE_USERNAME`, `AI_ROUTER_CACHE_PASSWORD`). Updating that connection validates driver and placement first, saves the updated connection, and reconverges the collector Process in place (restarting only if running). Identical retries also reconverge to recover interrupted updates.

## Collection

Every minute, the collector takes Valkey lock `orbit:ai-router:lock` (120-second TTL), reads CLIProxyAPI auth files, fetches due account quota via `POST /v0/management/api-call`, and updates `orbit:ai-router:raw`, `orbit:ai-router:snapshot`, and `orbit:ai-router:model-files`.

| Rule | Value |
| --- | --- |
| Poll interval per account | 5 minutes (15 minutes for Claude) |
| Disabled account | Never polled |
| Failed check | 1-hour backoff, doubling up to 24 hours (respects longer `Retry-After`) |
| Interrupted check | 1-hour backoff |

Each account's schedule persists in Valkey across restarts. The collector reports Claude, Codex, Grok, Kimi, and Antigravity windows by duration label (`d`/`w`, then `h`/`m`/`s`, then other labels), omitting absent windows rather than reporting zero.

### A cooldown that outlives its limit

CLIProxyAPI keeps an account in status `error` after a provider limit until its own cooldown ends, and a cooldown it never clears keeps the account out of the pool for hours. CLIProxyAPI has no call that clears a cooldown alone: only enabling a disabled account drops it.

When an enabled account is in status `error`, the collector therefore disables and enables it through `PATCH /v0/management/auth-files/status` as soon as the quota check of that round shows every window with headroom, or the `next_retry_after` of the error has passed. It logs `Cleared the stale cooldown of account <id>` and leaves the account alone for 15 minutes after the attempt, so a limit the provider really enforces is not cleared at every round.

An elapsed `next_retry_after` is only CLIProxyAPI's guess, and the collector's own evidence overrides it: a quota refused with HTTP 401 or 403, the provider's backoff, and a quota window that is used up and resets later each keep the cooldown. An error whose status message names a failed credential (`unauthorized`, `forbidden`, `payment`, `token expired`, `refresh token`, `invalid`, `revoked`, `sign in`) stays as it is, and so does an account an operator disabled.

Before the disable the collector reads the account's live file again, because its list of the round is older, and writes the time of the attempt and `cooldown_reset_pending` into the account's cache entry. It reads the entry and the live file again before the enable. Orbit's own toggle clears `cooldown_reset_pending`, so a reset never enables an account that an operator disabled through Orbit after it began.

A disable that fails without a 4xx answer may have applied, so the record stays. The next round reads the live file: a disabled account is enabled, an enabled one only ends the record, and either way the 15 minutes run from the attempt or from the enable. A failed clear is logged and does not end the round for the other accounts.

One race stays. CLIProxyAPI's disable has no condition on the account's state, and the reset's own disable looks like an operator's. An operator who disables the account in CLIProxyAPI itself, not through Orbit, between the collector's read and its disable, or between its disable and its enable, has the disable undone by the enable. Each call follows its read at once, which keeps the window to one request.

### Model aliases

Before each collection round, the collector checks `~/.config/cliproxyapi/config.yaml` and converges the `antigravity` list under `oauth.model-alias` (or root `oauth-model-alias`) with `fork: true`:

| Name | Aliases |
| --- | --- |
| `gemini-4-argon-high` | `gemini-4-argon`, `gemini-3.1-pro`, `gemini-3.1-pro-preview` |
| `gemini-3.8-flash-high` | `gemini-3.8-flash`, `gemini-3.7-flash`, `gemini-3.6-flash`, `gemini-3.1-flash-lite-preview` |
| `gemini-4-carbon-high` | `gemini-4-carbon` |
| `gemini-4-hydrogen-xhigh` | `gemini-4-hydrogen` |
| `gemini-4-neon-xhigh` | `gemini-4-neon` |

Edits rewrite the file in place (preserving owner, mode, and inode so CLIProxyAPI's file watch reloads automatically) using `.config.yaml.orbit-previous` and `.config.yaml.orbit-next` (`0600`) for crash recovery. Complex YAML forms that cannot be edited safely are skipped and logged.

### Collector endpoints

The collector serves these routes on `https://collector.ai-router.orbit` (all reads serve from Valkey without calling CLIProxyAPI):

| Request | Auth | Result |
| --- | --- | --- |
| `GET /health` | None | `{"ok": true}` |
| `GET /v1/quota-stats`, `GET /quota-stats` | Read token | Quota-stats snapshot for CodexBar |
| `GET /v1/providers` | Read token | Provider pools |
| `GET /api/v1/usage`, `GET /api/v1/providers/{provider}` | Read token | CamelCase CodexBar plugin snapshot (`xai` for Grok) |
| `PUT /v1/providers/{provider}/accounts/{account}` | Control token | Sets `disabled` via CLIProxyAPI and returns updated snapshot |
| `PATCH /v1/accounts/{account}` | Control token | Sets `disabled` for the Gateway |

## Models

`GET /api/v1/ai-router/models` (`ai-router:model:list`) returns `{id, provider}` pairs from the Valkey snapshot. During collection, the collector queries `GET /v0/management/auth-files/models?name=<file>` using the management key and normalizes `owned_by` (falling back to auth-file `provider`): `openai` -> `codex`, `anthropic` -> `claude`, `xai` -> `grok`, `moonshot` -> `kimi`, keeping `antigravity`, `google`, `meta`, and other names as-is.

## Task VM guard

Containers and task workloads never hold CLIProxyAPI's real key or reach its management API. `orbit-ai-router-guard.service` runs a dedicated Caddy on the router Node's WireGuard IP at port `8318`, loading credentials owned by root through systemd `LoadCredential` from `/etc/orbit/ai-router-guard`:

- **OpenAI and Anthropic routes:** Admitted sources may `POST` to `/v1/responses`, `/v1/chat/completions`, `/v1/messages`, or `/v1/messages/count_tokens` with the task key in `Authorization: Bearer`. Queries must be empty, except `beta=true` on messages routes.
- **Google routes:** Admitted sources may `POST` to `/v1beta/models/<model>:streamGenerateContent?alt=sse`, `:generateContent`, or `:countTokens` with the task key in `X-Goog-Api-Key`.
- **Key rewriting:** The guard swaps the task key for the anchor key (`ai_router.anchor.<hash>`), strips `X-Api-Key` and `X-Goog-Api-Key`, and proxies to loopback CLIProxyAPI.
- **Denied requests:** Any other route (including management routes) returns `401` from admitted sources and `403` from all other sources.

Apply or remove the guard with `orbit ai-router:task-guard [--remove]` (`POST /api/v1/ai-router/task-guard`, Operation `ai_router.task_guard`, locked by `ai_router_guard:<router-node>`).

The signed install seals the task key and the anchor key to the router Node's recorded [database recipient key](/reference/executor#the-database-recipient-key). A Node without that key keeps the stock admission.

### The guard follows its config

After a Gateway release's fleet phase settles, the `ai_router_guard` [follow-up phase](/reference/gateway-recovery#follow-up-phases) compares the installed guard's config digest and reapplies the guard if it changed. It then compares each installed Node forwarder's Caddyfile with the release's version and reapplies changed forwarders one at a time. This updates routes such as the GitHub token route even when the guard itself is current.

After a forwarder fails, the phase stays `pending` while the release attempts the remaining Nodes. It then reaches `failed` and raises `release_follow_up_failed` for the first failure. A later release can retry the failed Nodes. The other settled states are `current`, `absent`, and `disabled`.

## Routed agent clients

`AiRouterClientMap` is the one mapping from a router provider to the Conn client that uses it ([ADR 0274](/decisions/0274-provision-routed-agent-clients-on-agent-nodes)). Core reads it through `App\Domain\RoutedClients\RoutedAgentClients`, including `offeredModels()` to read the authoritative snapshot's offered models per provider when validating task agent updates and turn admissions (`tasks.copy_turn_model_unoffered`).

| CLI | Conn driver and instance ID | Tool | Base URL | Key |
| --- | --- | --- | --- | --- |
| `claude` | `claudeAgent` | `release` package `claude-code` | `ANTHROPIC_BASE_URL`, the origin | `ANTHROPIC_AUTH_TOKEN` |
| `codex` | `codex` | `release` package `codex` | launch arguments `model_provider="orbit"` and `model_providers.orbit`, `base_url` the origin with `/v1` | `ORBIT_MODEL_KEY` through `env_key` |
| `antigravity` | `antigravity` | `release` package `antigravity`, binary `agy` | `GOOGLE_GEMINI_BASE_URL`, the origin without `/v1` | `config.apiKey` with `authMethod: gemini-api-key` |
| `grok` | `grok` | `release` package `grok` | `GROK_MODELS_BASE_URL`, the origin with `/v1` | `XAI_API_KEY` |

A container's settings get a task copy's per-effort Claude and Codex instances and, on the Conn Server, the Antigravity instance, as before. Every key in an Orbit-owned instance is the router's direct-client key from setup, never the guard's anchor or the containers' task key; the writer puts it in place of `#orbit-model-key`, as a sensitive value. Without one, the Node reports `router_client_key_missing` and nothing is written.

The `agent` role's `clients` input selects the CLIs: the role-add request's `clients`, kept as the Node setting `agent.clients`, and updated by the same request with `converge_existing`. Without it, every routed CLI with a mapping entry is selected. On a Linux agent Node that runs a registered host Conn Server, the converge installs the selected CLIs through their Tools and applies one Orbit-owned instance for each one the router serves. It skips the others with a reason:

- `not_routed`: the router does not serve the CLI now.
- `cli_not_pinned`: the machine-software recipe does not pin the CLI.
- `grok_binary_compressed`: grok, whose release ships its binary only brotli-compressed ([ADR 0274](/decisions/0274-provision-routed-agent-clients-on-agent-nodes#r4-cli-installs)).

Codex's launch arguments go into `config.launchArgs` as one string, which Conn splits as a shell would and appends to `codex app-server`; Conn ignores a list there, and Codex then calls OpenAI.

Every CLI is a `release` Tool of its agent-folder pin, linked at `/opt/orbit-clients/bin/<bin>`, which the Conn service can run.

kimi has no mapping entry and is skipped.

`ai-router:client-converge --changed` runs each minute while the extension is enabled. When the snapshot's routed providers or their models change, a Node's `clients` or host registrations change, or the last full pass is a day old, it converges every active Linux agent Node and prints one outcome per Node:

| Outcome | Meaning |
| --- | --- |
| `applied` | Conn took the planned provider-instance mutations. |
| `unchanged` | Conn already held the profile; nothing was sent. |
| `conn_update_required` | The Node's Conn Server has no provider-instance route ([Conn route contract](/decisions/0274-provision-routed-agent-clients-on-agent-nodes#conn-route-contract)); nothing changed. |
| `conn_not_registered` | The Node has no registered host Conn Server; nothing changed. |
| `conn_unreadable` | The route answered with something other than an object of instances; nothing changed. |
| `clis_installing` | The pass started, or waits for, the Tool installs of the named CLIs. |
| `router_client_key_missing` | Setup holds no direct-client key; nothing changed. |
| `instance_conflict` | A user's instances hold the profile ID and `<id>_orbit`, or an owned instance holds a secret of its own; nothing changed. |
| `cli_policy_conflict` | In file mode the Tool catalog names no version, or another one, for the named CLIs. |

Without an authoritative snapshot every Node fails with `ai_router.snapshot_missing` and nothing changes. A Node that fails or waits leaves the pass unrecorded, so the next minute tries again.

The converge enables each selected, routed instance. It disables only an owned instance whose CLI the role stopped selecting or the router stopped routing. It never adopts an instance it has no ownership record of, whatever that instance routes to: such an instance at a profile ID stays as it is, and the managed one goes beside it as `<id>_orbit`. Writes to an owned instance keep the settings a user added to it.

## Container model forwarder

Agent Nodes expose model access to containers through `orbit-ai-router-forwarder.service`, a dedicated Caddy listening on the container bridge IP at port `8319` under system user `orbit-ai-router-forwarder` ([ADR 0252](/decisions/0252-reach-the-model-router-from-containers-through-a-node-forwarder)).

`orbit-ai-router-forwarder-table.service` loads nftables table `inet orbit_ai_router_forwarder` at priority `filter - 10` (ahead of Docker and UFW):

- **Input chain:** Resets any connection to the forwarder address not arriving on the container bridge.
- **Forward chain:** Drops all forwarded packets directly to the guard address and port.
- **Output chain:** Resets all host-originated connections to the guard unless owned by `orbit-ai-router-forwarder`.

Apply or remove a forwarder from the Gateway:

```bash
php artisan ai-router:model-forwarder <node> --bridge=<bridge> --address=<bridge-ip>
php artisan ai-router:model-forwarder <node> --remove
```

Containers point `ANTHROPIC_BASE_URL` to `http://<bridge-ip>:8319` and Codex `base_url` to `http://<bridge-ip>:8319/v1` using the task key.

### Orbit routes for task copies

The forwarder also proxies four exact paths from containers to the Gateway API over HTTPS (verifying `/etc/orbit/agent/ca.pem`). The three copy paths require the copy's [copy key](/reference/development-containers#the-copy-key), and the GitHub path requires the container's own GitHub key:

| Container path | Gateway path |
| --- | --- |
| `GET /orbit/v1/copy/whoami` | `/api/v1/copy/whoami` |
| `POST /orbit/v1/copy/pull-request` | `/api/v1/copy/pull-request` |
| `POST /orbit/v1/copy/handoff` | `/api/v1/copy/handoff` |
| `GET /orbit/v1/github/token` | `/api/v1/github/token`, with a clone's [GitHub key](/reference/development-containers#github-read-token) |

All other paths forward to the guard on port `8318`. Reapply the forwarder on an agent Node to pick up routing changes before the next Gateway release.

## Teardown

Run `orbit ai-router:destroy` to stop and remove the collector Process, Caddy site, certificate, private DNS record, and stored tokens/keys (Valkey data and the Redis connection remain). Teardown refuses with HTTP `409 extension.required` while `tasks` is enabled.

## Errors

AI router commands and endpoints return these error codes:

| Code | HTTP | Meaning |
| --- | --- | --- |
| `ai_router.disabled` | 409 | Collector is not set up |
| `ai_router.cache_missing` / `cache_invalid` / `cache_unplaced` | 404 / 422 | Cache connection missing, not Redis, or not on an active `database` Node |
| `ai_router.node_invalid` | 422 | Collector or forwarder Node is missing, inactive, not Linux, or lacks WireGuard IP |
| `ai_router.hostname_taken` | 409 | Another Route already occupies `collector.ai-router.orbit` |
| `ai_router.guard_absent` | 409 | Forwarder apply attempted while the guard is not installed |
| `ai_router.forwarder_refused` | 409 | Node is the router Node or holds `swamp` or `vpn` |
| `ai_router.gateway_unaddressed` | 409 | Active Gateway has no WireGuard IPv4 address for copy routes |
| `ai_router.upstream_failed` | 502 | Collector refused or could not be reached for an account toggle |
| `ai_router.collector_failed` | 502 | The collector Process Operation failed or was cancelled; `details.operation_id`, `details.error_code` |
| `ai_router.collector_pending` | 409 | The collector Process Operation is still running after the wait; `details.operation_id` |
| `extension.required` | 409 | Teardown attempted while `tasks` extension is enabled |
| `operation.target_busy` | 409 | Another guard or forwarder Operation holds the guard lock |
