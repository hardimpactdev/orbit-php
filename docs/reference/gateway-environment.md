---
title: "Gateway environment"
description: "Where the Gateway reads its own .env settings, how to apply a change, and what each key in the example file does."
covers:
  - apps/gateway/{.env.example,config/task_cancel.php}
  - apps/gateway/app/Domain/Nodes/GatewayRuntimeFiles.php
  - apps/gateway/app/Actions/*/*Swamp*Credential*Action.php
  - apps/gateway/app/Console/Commands/*Swamp*Credential*Command.php
  - apps/gateway/app/Console/Commands/{InstallNestedFleetClubKeyCommand,GatewayForgesCommand}.php
  - apps/{gateway/app/Domain/Forges/*.php,gateway-rust/src/forge_urls.rs}
  - apps/gateway/app/{Domain/Tasks/SwampReader*.php,Infrastructure/Tasks/SwampReaderEnvironment.php}
  - apps/gateway/app/Infrastructure/SwampCredentials/*.php
---

# Gateway environment

The Gateway is a Laravel application that reads its settings from a `.env` file. This page documents the Gateway's own environment file; [Instance environment variables](/reference/environment-variables) covers `.env` files managed for Instances.

## Rust development sockets

For observer-only Fleet Rollout, set `ORBIT_RUST_OBSERVER_ROLLOUT_NODES` to the comma-separated IDs of qualified Nodes whose executors run independently of the observer service. Include `fleet.rollout` in `ORBIT_RUST_RECEIPT_PLANS` and configure `ORBIT_RUST_ENGINE_SOCKET`.

`ORBIT_RUST_FAMILIES` selects API families by comma-separated name, such as `firewall,route`. The list defaults to empty. Set `ORBIT_RUST_SOCKET` to the private HTTP listener's path. Its default is `/run/orbit-gateway-rust/http.sock`. Rebuild the Gateway's cached configuration and reload its web workers to apply the change. Remove a family from the list to restore PHP routing.

`ORBIT_RUST_EXCLUDED_OPERATIONS` is a comma-separated list of Operation kinds that PHP handles inside a selected family. The default list is `ai_router.task_guard,instance.start,node.add,instance.fleet`. `ORBIT_RUST_ENGINE_SOCKET` identifies the separate worker for persisted Rust-owned Operations. [Rust development worker](/reference/gateway-engine#rust-development-worker)

### Rust record broadcasts

Set `ORBIT_RUST_DIRECT_BROADCAST=true` when switching a family to Rust after its Reverb parity rehearsal passes. The switch defaults to false. Refresh the Gateway configuration cache, restart both Rust units, and reload PHP ingress workers to apply the change. The publisher reads serving and retiring Reverb credentials and the Orbit CA from the same Gateway configuration that PHP uses. Keep PHP's relay running to drain the notices already queued there.

### Node Caddy builds

A Node Caddy build publishes through the native `route.caddy_converge` by default. It uses the Rust plan, which runs `config.apply` on the Node's executor, only under both of these settings:

- `ORBIT_RUST_FAMILIES` includes `route`.
- `SPIKE_ROUTE_CADDY_CAPTURE` names the Rust worker's Caddy capture script. PHP reads the same variable as `orbit.rust_caddy_capture`, and it defaults to empty.

### Task cancel writer

The Rust engine worker serves the private Task cancel writer. Its start script sets `ORBIT_RUST_TASK_CANCEL_SOCKET` to `task-cancel.sock` in the worker's runtime directory, for the worker only. PHP's `ORBIT_RUST_TASK_CANCEL_SOCKET` defaults to `/run/orbit-gateway-rust-worker/task-cancel.sock` when the worker unit is installed, and to empty otherwise. When nothing accepts that socket (the worker is not serving), PHP records the cancel itself. A writer that took the request and failed answers `tasks.cancel_writer_unavailable` (503); it reopens its database connection for the next request.

`ORBIT_RUST_TASK_CANCEL_STORE` defaults to empty. PHP then pins the writable SQLite file it has open by that file's own `device:inode`, and the writer refuses a pin that is not its own open file. Set it only to require one file, as `device:inode` from `stat -Lc '%d:%i'`. Both processes need the same account, canonical database path and `ORBIT_HOME`, as the worker and PHP have.

### Operation switches

Set `ORBIT_RUST_CONN_OPERATIONS_SOCKET` on both the PHP Gateway and the candidate `serve` process to select Rust for pairing creation, held-session creation, pairing revocation, and Gateway session cleanup. The process opens the existing Gateway SQLite store and serves those provider transitions on the private socket. PHP admits the caller and projects the result. Keep the listener available until its admitted work has settled.

Include `tasks.check` in `ORBIT_RUST_RECEIPT_PLANS` to qualify the signed clean-baseline check. The worker and selected Node must advertise the plan and its guest service and Git snapshot features. [Baseline check](/reference/tasks#baseline-check)

Include `tasks.publish` in `ORBIT_RUST_RECEIPT_PLANS` to qualify stable-base publication to a matching draft. Install the `operation-task-publish-read` workflow in the serving Swamp repository. The plan seals the push grant to the Node's recorded [database recipient key](/reference/executor#the-database-recipient-key). Each selected executor needs the matching private key at `/etc/orbit/executor/database.key` with mode 0600. A Node without that key keeps the stock publish. [Task publication receipt plan](/reference/gateway-engine#task-publication-receipt-plan)

Set `ORBIT_RUST_TASKS_SYNC=true` with `ORBIT_RUST_ENGINE_SOCKET` to select the Rust worker for eligible signed task-copy syncs. Admission uses the existing engine capability and copy checks. The flag defaults to false. [Task sync engine](/reference/gateway-engine#taskssync)

Use `ORBIT_RUST_RECEIPT_PLANS` with `ORBIT_RUST_ENGINE_SOCKET` to select the [receipt-bound plans](/reference/gateway-engine#receipt-bound-tool-and-router-plans). The switch accepts comma-separated Operation kinds and defaults to empty. `conn.environment_renew` always runs its plan and needs only `ORBIT_RUST_ENGINE_SOCKET`.

Set `ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET` on the Gateway and its local writer to enable [record-only Router removal](/reference/gateway-engine#record-only-router-removal). The setting defaults to empty.

For the [base Converge receipt plan](/reference/node-agent#agent-secret), set `ORBIT_NODE_CONVERGE_BUNDLE` to the absolute path of the deployed Swamp bundle. The Gateway runs the stock materializer with cached Deno dependencies. Include `node.converge` in `ORBIT_RUST_RECEIPT_PLANS` to select its plan. `node.agent_rekey` always runs on the Rust engine and needs no setting.

### Project worker

Include `database` in `ORBIT_RUST_FAMILIES` to route Database connection creation, registration, updates and removal to Rust. The private worker looks up the named Database Server and keeps credentials in the protected Gateway store. Managed creates and removals run on the executor and seal to the server Node's [database recipient key](/reference/executor#the-database-recipient-key), which its converge enrolls. A Node without one answers `database.executor_unavailable`; no variable sets it. Other managed changes keep their native Swamp workflows. [Managed database creation](/reference/gateway-engine#managed-database-creation) · [Managed database removal](/reference/gateway-engine#managed-database-removal)

Include `database` in `ORBIT_RUST_FAMILIES` to route SQL query Operations through Rust. Include `database_import` to route MySQL and PostgreSQL imports, including gzip dumps. An import runs on the server Node's executor, with no Swamp path ([Managed database import](/reference/gateway-engine#managed-database-import)). SQL query Operations run through the existing Swamp workflows.

Include `database_server` in `ORBIT_RUST_FAMILIES` to route Database Server creation, close and destroy through the Rust Gateway. The operations run on the target Node's executor through NATS when they need to act on the Node. With the family unselected, PHP refuses these requests with `409 database.executor_unavailable`. PHP serves Database Server lists and details.

Include `database_user` in `ORBIT_RUST_FAMILIES` to admit MySQL and PostgreSQL user creation and rotation through Rust. The executor uses the Node's [database recipient key](/reference/executor#the-database-recipient-key). Without the family or a qualified executor, admission returns 409 `database.executor_unavailable`. [Managed database user creation](/reference/gateway-engine#managed-database-user-creation)

Set `ORBIT_RUST_HOST_CONTROL=true` with `ORBIT_RUST_ENGINE_SOCKET` to opt in to eligible app-dev systemd Process controls and first activation of a retained Schedule timer. Add `process.start`, `process.stop`, `process.restart` or `schedule.enable` to `ORBIT_ENGINE_KINDS` for the controls you want to enable. The flag defaults to false. Keep the worker and PHP engine subscriber running until their admitted work settles after clearing the flag. [Rust development worker](/reference/gateway-engine#rust-development-worker)

Set `ORBIT_RUST_ENGINE_SOCKET` to the private worker listener and add `schedule.run` to both `ORBIT_ENGINE_KINDS` and `ORBIT_RUST_RECEIPT_PLANS` to select the receipt-bound worker for eligible host runs. Node converge enrolls each Node's [transient recipient](/reference/executor#the-transient-recipient-key) and installs the profile catalogue; the Gateway records the recipient on the Node. `ORBIT_SCHEDULE_TRANSIENT_RECIPIENTS`, a JSON object mapping Node IDs to base64 X25519 public keys, is only a fallback for a Node without a record, and a disagreement with the record refuses the Node. It defaults to an empty object. Keep the worker and engine subscriber available until outstanding work settles after removing the opt-in. [Host Schedule run](/reference/schedules#receipt-bound-host-runs)

To publish eligible Node-owned cron Schedules through the Rust owner, add `schedule.create` to `ORBIT_RUST_RECEIPT_PLANS` and enable `ORBIT_RUST_SCHEDULE_DUE=1` on the Rust worker. The [Schedule material key](/reference/gateway-recovery#the-schedule-material-key) defaults to `ORBIT_HOME/gateway.schedule-material-key`, which the Gateway makes on its first start. Set `ORBIT_SCHEDULE_MATERIAL_KEY_FILE` only to keep an existing key at another absolute path; it then wins. The file holds one base64-encoded 32-byte key, with mode `0600`, owned by the Gateway account.

Set `ORBIT_SCHEDULE_DUE_CONCURRENCY` to the number of automatic runs the Gateway may have active at once. The limit defaults to one. Keep the scope's receipt worker, cron lease and Gateway subscriber running until the existing native definitions are removed or transferred. Preserve the material key with the database because it wraps the private keys for those definitions. [Rust-owned cron Schedules](/reference/schedules#rust-owned-cron-schedules)

Add `tasks.pr_ready` or `tasks.pr_merge` to `ORBIT_ENGINE_KINDS` with `ORBIT_RUST_ENGINE_SOCKET` to select the corresponding Task pull request worker. Ready also requires the repository in `ORBIT_RUST_TASKS_PR_READY_REPOSITORIES`, a comma-separated list of repositories with a policy that serializes changes to automatic drafts. An empty list leaves ready admission with PHP. [Task pull request plans](/reference/gateway-engine#task-pull-request-plans)

Add `tasks.dependency_merge` to `ORBIT_ENGINE_KINDS` with `ORBIT_RUST_ENGINE_SOCKET` to opt in to the dependency merge worker. Install the read-only `operation-dependency-merge-read` workflow with ID `4822e726-4db4-4247-a400-97d45ab3f3cc` in the serving Swamp repository. PHP checks the deployed workflow and worker plan before choosing this path. [Task pull request plans](/reference/gateway-engine#task-pull-request-plans)

Include `project` in `ORBIT_RUST_FAMILIES`, configure `ORBIT_RUST_ENGINE_SOCKET`, and include the desired Project kinds in `ORBIT_ENGINE_KINDS`. Detection and observation use Gateway-local Rust plans. For `project.observe`, the worker reads the GitHub REST API at the configured [forge origin](#forge-and-registry-origins) and writes to the Gateway findings tables. An unavailable worker, invalid forge origins or a missing active Gateway Node refuse observation with `409 project.executor_unavailable`. Keep the engine listener and subscriber available until outstanding Rust-owned work settles.

The worker still supports Project PR merges with verified receipts and manual keyed routine runs with a fulfilled weekly slot. These selected admissions return `project.gateway_unavailable` if the listener cannot confirm the plan and the same SQLite store.

### Node worker first-pin fixture

Set `ORBIT_RUST_WORKER_KNOWN_HOSTS_PIN_NODE` and `ORBIT_RUST_WORKER_KNOWN_HOSTS_CALLER_NODE` to the target and caller Node IDs in the disposable first-pin fixture. Set `ORBIT_RUST_WORKER_KNOWN_HOSTS_SCOPE_FILE` to the absolute path of the fixture's qualification file. The PHP Gateway account must own the file and set its mode to `0600`. The selected request requires a qualified active worker, its matching signer and the private `ORBIT_RUST_ENGINE_SOCKET` on the same Gateway SQLite store. A failed qualification rolls back the pin with `node.worker_known_hosts_unqualified`. Keep the subscriber, worker and exclusive file access available until the admitted publication settles.

Set `ORBIT_RUST_NODE_SSH_CONTROL_NODE` on PHP and the Rust engine worker to the Node ID of the Swamp role identity holder. Run the worker on that holder with access to `/etc/orbit/swamp-role-worker/ssh-identity` and the same Gateway SQLite store and application key. This qualifies services inventory on Node 17. To qualify SSH access convergence, also set `ORBIT_RUST_NODE_SSH_ACCESS_NODE` on PHP to the pinned Linux Node with the `orbit` account, its standard home directory, and the authorized-key executor action. Both settings default to empty. Keep the identity holder and worker available until admitted work settles.

Set `ORBIT_RUST_NODE_ADD_NAME` on PHP to select one Node name for queued, roleless macOS enrollment with the same identity holder. [Read-only macOS enrollment candidate](/reference/gateway-engine#read-only-macos-enrollment-candidate)


### Vault, Analytics, and Metrics

Include `vault` in `ORBIT_RUST_FAMILIES` to opt in to keep-items teardown. Keep the Gateway engine subscriber running to relay the committed notices.

Set `ORBIT_RUST_ANALYTICS_DISABLE_SOCKET` on PHP to the listener configured by Rust's `SPIKE_ANALYTICS_DISABLE_SOCKET` to opt in to record-only Analytics detachment. Set `SPIKE_ANALYTICS_DISABLE_GATEWAY` on Rust to the deployed PHP Gateway directory so the private planner reads the same configuration. The Gateway engine subscriber relays the committed notices.

The [Metrics exporter Operations](/reference/gateway-engine#metrics-exporter-operations) require the PHP engine subscriber and Rust worker to share `ORBIT_RUST_ENGINE_SOCKET` and the Gateway database.

## Where the file lives

The environment file path depends on how the Gateway is deployed:

| Deployment | File path |
| --- | --- |
| Installed Gateway | `/home/orbit/shared/gateway.env` (linked by host releases, mounted read-only into container releases). |
| Local development | `apps/gateway/.env` (copy from `apps/gateway/.env.example`). |

Installed Gateways cache configuration, so edits take effect only after [Apply an env change](/reference/gateway-recovery#apply-an-env-change).

## Required Swamp SSH identity

Every deployment must set `ORBIT_SWAMP_SSH_PUBLIC_KEY` to the OpenSSH public key of the swamp role worker identity (`ssh-keygen -y -f /etc/orbit/node-proxy/id_ed25519` on the swamp Node). Without a valid key, SSH-backed operations refuse with HTTP 503 (`swamp.ssh_identity_unavailable`). Update this key whenever rotating that identity.

## Swamp task output and credentials

These settings configure Gateway reads from Swamp and the nested-fleet Club key:

| Variable | Meaning |
| --- | --- |
| `ORBIT_SWAMP_READ_TOKEN` | Read-only Swamp token (`workflow:*`, `data:*`) for [Swamp run output](/reference/tasks#swamp-run-output) and dependency views. Max 4,096 bytes; never exposed to browsers. |
| `ORBIT_SWAMP_RUN_TOKEN` | Swamp execution token used by the Gateway to start Operations. |
| `ORBIT_SWAMP_ADDRESS` | Swamp server address (default `swamp.orbit` on port 443; TLS always verifies `swamp.orbit`). |
| `ORBIT_SWAMP_READ_TOKEN_NAME` | Installed reader token name (`[A-Za-z0-9._-]+`), written by `gateway:swamp-credentials` or `gateway:swamp-reader:install`. |
| `ORBIT_SWAMP_READ_TOKEN_EXPIRES_AT` | Installed reader token UTC expiry, written by the installer and checked hourly. |
| `ORBIT_SWAMP_RUN_TOKEN_NAME`, `ORBIT_SWAMP_RUN_TOKEN_EXPIRES_AT` | Installed run token name and UTC expiry, written by `gateway:swamp-credentials`. |
| `ORBIT_SWAMP_CA_PATH` | Orbit root CA file (default `<ORBIT_HOME>/ca/root.pem`). |
| `ORBIT_NESTED_FLEET_CLUB_API_KEY` | Swamp Club key delivered to nested-fleet Gateways, written by `gateway:nested-fleet-club-key:install`. |

### Install the nested-fleet Club key

Run `gateway:nested-fleet-club-key:install` on the Gateway host as `orbit`, piping the key on stdin (at least 16 printable characters, no spaces or quotes):

```bash
set +x
<key on stdin> | php /home/orbit/orbit/apps/gateway/artisan gateway:nested-fleet-club-key:install
```

The installer holds the Gateway release lock, creates a mode-`0600` backup, atomically updates `shared/gateway.env`, and republishes the read-only container env mount. Because run starts read this key directly from the env file, it takes effect without reloading queue workers ([Club key of the nested Gateway](/reference/development-containers#the-club-key-of-the-nested-gateway)). If publication is interrupted, run `sudo /usr/local/libexec/orbit-gateway-environment refresh`.

### Renew the Swamp read and run tokens

The Gateway holds two 30-day Swamp access tokens: `ORBIT_SWAMP_READ_TOKEN` (`user:orbit-gateway-read`, workflow and data read grants only) and `ORBIT_SWAMP_RUN_TOKEN` (`user:orbit-gateway`). Each generation is named `<base>-<YYYYMMDD>` (or `<base>-<YYYYMMDD>-2` if that day's name is revoked or unusable); the active generation is the prefix before the first `.` of the env value (`_NAME` and `_EXPIRES_AT` are informative only).

`gateway:swamp-credentials` runs hourly (and during every Gateway release via `--release` / `--revoke`) from live facts only, calling `/usr/local/lib/orbit-swamp/gateway-token` on the Swamp Node over managed SSH:

1. Lists active tokens and consumer generations without returning secrets; any Gateway token expiring within 10 days or inactive is due.
2. Mints today's dated name (`mint read|run`, or reveals an already active generation of today so lost replies never mint twice) and streams the reveal on stdout without logging or passing secrets as arguments.
3. Verifies a workflow-history read, writes a mode-`0600` backup, atomically updates `shared/gateway.env`, and runs `gateway:release:configure`.
4. Revokes a predecessor generation once the serving config holds the new name and all long-running Gateway processes have restarted since the env changed.

A nested fleet's Gateway runs from a plain checkout: a real `current` folder, no `shared` folder and no release containers. There the command prints `gateway.swamp_credentials_plain_checkout` and exits 0 without calling the Swamp Node. The fleet that runs that Gateway renews its tokens.

Long-running Gateway processes checked for restart are `orbit-agent-view`, Horizon, engine, and the scheduler: on a host Gateway its `schedule:work` unit, in a release container a `schedule:run` that is still going. On a container Gateway they all run in the live release container, the engine included. On [release containers](/reference/gateway-recovery#move-the-gateway-to-release-containers), `swamp/scripts/gateway-swamp-token-install.py` and `orbit-gateway-environment refresh` publish the updated read-only mount. `swamp access token rotate` is never used because it ends active sessions immediately.

During a Gateway release, `Renew Swamp tokens` starts `orbit-swamp-token-renewal` on the Swamp Node ([Swamp token renewal](/reference/node-provisioning#swamp-token-renewal)), renews due Gateway tokens, and re-caches candidate config. It prints `gateway.swamp_node_renewal_not_installed` if the Swamp Node unit is absent, and fails with `gateway.release_swamp_token_expiring` if any live consumer still holds a token expiring within 3 days. After handover, `Revoke replaced tokens` runs `--revoke`. If hourly renewal fails and an installed Gateway token expires within 3 days, the Gateway opens an operator assistance request on the `orbit` Project.

`gateway:swamp-reader:install` remains available as the manual stdin installer for `ORBIT_SWAMP_READ_TOKEN` (max 16 KiB `swamp access token reveal --yes --json` with `--expires-at`). After manual install, apply config, verify a fresh `/api/v1/tasks/{task}/swamp-runs` read, and revoke the old name once no Gateway process holds it.

## Forge and registry origins

These settings name the outside services the Gateway reads. Every Gateway runtime client uses them: the PHP GitHub clients (the App, pull requests, reviews, Actions, releases and the CLI release catalog), the Rust worker's pull request and merge evidence reads, and Project dependency inspection and observation.

| Variable | Default | Used for |
| --- | --- | --- |
| `ORBIT_GITHUB_API_URL` | `https://api.github.com` | The GitHub REST and GraphQL API. Review pagination links are accepted only from this origin's scheme, host and port. |
| `ORBIT_PACKAGIST_URL` | `https://packagist.org` | Composer package data (`/p2/…`) and security advisories (`/api/security-advisories/`). |
| `ORBIT_NPM_REGISTRY_URL` | `https://registry.npmjs.org` | npm package data and the bulk security advisories. |

Each value is an origin:

- **HTTPS origins:** a value is `https://host[:port]` for any DNS host.
- **Loopback HTTP:** `http://` is allowed only on 127.0.0.0/8 or `[::1]`. A token never leaves the machine unencrypted.
- **Refused:** a path, query, fragment, credentials or trailing slash.

The Gateway reads the values like this:

- **Read at each use:** PHP and the Rust worker read these keys from the live env file, not from the configuration cache.
- **No restart:** a change takes effect on the next call. It needs no `gateway:release:configure`.
- **File owner:** the Gateway account owns the file. Group and others may not write it.

A bad value never redirects a call:

- **Fails closed:** an invalid or repeated origin makes every GitHub, Packagist and npm call fail.
- **Rust code:** the Rust pull request steps then fail with `tasks_pr.forge_unavailable`.
- **Status:** [`gateway:status`](/cli/gateway/status) then shows `forge_overrides: null`.

Convergence and status keep the values visible:

- **Converge:** `gateway` role convergence adds a missing key with its public default. It never changes a key that is present.
- **Visible:** `gateway:status` lists every non-default origin in `forge_overrides`.

### Set the origins

Run `gateway:forges` on the Gateway host as `orbit`:

```bash
php /home/orbit/orbit/apps/gateway/artisan gateway:forges                       # print the origins in use
php /home/orbit/orbit/apps/gateway/artisan gateway:forges --github-api=https://github.example.test --packagist=https://packagist.example.test
php /home/orbit/orbit/apps/gateway/artisan gateway:forges --reset               # back to the public services
```

It validates each origin, holds the Gateway release lock, writes a mode-`0600` backup and changes only these keys, in one atomic rename. It writes `shared/gateway.env`, republishing the read-only container env mount, or a plain checkout's own `apps/gateway/.env`. On a plain checkout the backup goes to `apps/gateway/storage/app/env-backups/` (mode `0700`, ignored by Git), never next to the `.env` in the checkout. A nested fleet's Gateway gets that `.env` as a bind mount, which `rename(2)` cannot replace (`EBUSY`): there it rewrites the same file in place, and a failed rewrite names the backup to restore. Proof jobs use it to point a nested Gateway at a local stub forge.

## Services dependency detection

Set `ORBIT_DEPENDENCY_DETECTION_SERVICES_NODE_ID` (mapped to `dependency_detection.services_node_id`) to the Services Node ID to enable `POST /api/v1/projects/{project}/dependency-read-token`. When unset or invalid, the endpoint stays disabled. See [GitHub App: Services dependency credentials](/reference/github-app#services-dependency-credentials) for activation steps.

## Keys in the example file

`apps/gateway/.env.example` lists the core settings a Gateway needs. All other keys follow standard [Laravel configuration](https://laravel.com/docs/configuration).

| Key | Meaning |
| --- | --- |
| `APP_NAME`, `APP_ENV`, `APP_DEBUG`, `APP_URL`, `APP_LOCALE`, `APP_FALLBACK_LOCALE`, `APP_FAKER_LOCALE`, `APP_MAINTENANCE_DRIVER`, `APP_MAINTENANCE_STORE` | Standard Laravel app settings. |
| `APP_KEY` | Encryption key. When empty, the Gateway reads `ORBIT_HOME/gateway.app-key`. |
| `ORBIT_HOME` | Durable Gateway state directory (default `$HOME/.orbit`). See [Preserve a complete state set](/reference/gateway-recovery#preserve-a-complete-state-set). |
| `ORBIT_GATEWAY_CHECKOUT` | Stable Gateway checkout path (default `/home/orbit/orbit/apps/gateway`). |
| `ORBIT_GATEWAY_CONTAINER` | Set to `1` by release containers (not in `.env`). See [Operation-version fence](/reference/operations#operation-versions-across-a-gateway-release). |
| `PHP_CLI_SERVER_WORKERS`, `BCRYPT_ROUNDS` | Local dev server workers and password hash cost. |
| `LOG_CHANNEL`, `LOG_STACK`, `LOG_DAILY_DAYS`, `LOG_DEPRECATIONS_CHANNEL`, `LOG_LEVEL` | Laravel logging ([Gateway request logs](/reference/gateway-recovery#gateway-request-logs)). |
| `DB_CONNECTION`, `DB_DATABASE` | SQLite database connection; empty `DB_DATABASE` uses `ORBIT_HOME/gateway.sqlite`. |
| `SESSION_*`, `FILESYSTEM_DISK`, `QUEUE_CONNECTION`, `CACHE_STORE` | Laravel session (`array` for stateless API), storage, queue, and cache drivers. |
| `ORBIT_GATEWAY_QUEUE_CONNECTION`, `ORBIT_GATEWAY_QUEUE_REDIS_DATABASE` | Redis Database connection and index for the [Gateway queue](/reference/gateway-queue) (Horizon). Tests set `ORBIT_GATEWAY_QUEUE_DRIVER=database`. |
| `ORBIT_HIBERNATION_IDLE_SECONDS`, `ORBIT_HIBERNATION_SWEEP_SECONDS`, `ORBIT_HIBERNATION_WAKE_TIMEOUT_SECONDS`, `ORBIT_HIBERNATION_CONTAINER_SLEEP`, `ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP` | [App-dev runtime hibernation](/reference/app-dev-runtime-hibernation) and [container sleep](/reference/development-containers#sleep-and-wake) settings. |
| `ORBIT_VISIT_WAKE_WAIT_SECONDS` | Seconds the Gateway holds an HTTP visit to a sleeping container Instance while waking (default `30`). |
| `ORBIT_NATS_WS_CERT`, `ORBIT_NATS_WS_KEY`, `ORBIT_NATS_WS_PORT` | [JetStream replay](/reference/events#jetstream-replay) over TLS on WireGuard. Both files enable the listener. The default port is `4223`. |
| `ORBIT_ENGINE_KINDS`, `ORBIT_NATS_SEED`, `ORBIT_NATS_PORT` | [Gateway engine](/reference/gateway-engine) Operation routing and NATS machine bus settings (default port `4222`). |
| `ORBIT_EXECUTOR_PUBLIC_KEYS`, `ORBIT_EXECUTOR_SIGNING_KEY`, `ORBIT_EXECUTOR_WAIT_MS`, `ORBIT_EXECUTOR_WAKE_ENABLED`, `ORBIT_EXECUTOR_POWER_ENABLED` | [Executor](/reference/executor) Ed25519 keys, wake budget (default `500` ms), and rollout switches. |
| `ORBIT_CONN_HELD_SESSION_PREMINT`, `ORBIT_CONN_MANAGED_TARGETS`, `ORBIT_CONN_PUSH`, `ORBIT_CONN_THREAD_INDEX_POLL` | [Conn](/reference/conn) held-session preminting, lab grant revocation routes, [iOS push notifications](/reference/conn#push-notifications), and container thread-index polling (all off by default). |
| `ANTHROPIC_BASE_URL`, `ORBIT_MODEL_KEY` | Orbit AI router model URL and model-route credential for the [Conn thread librarian](/reference/conn#the-thread-librarian). These are not Anthropic credentials. |
| `ORBIT_GITHUB_PUBLIC_READ_REPOSITORY` | The public repository, covered by Orbit's GitHub App, that scopes containers' [GitHub read token](/reference/development-containers#github-read-token). Default `https://github.com/hardimpactdev/orbit`. |
| `ORBIT_WEBSOCKET_REPOSITORY`, `ORBIT_WEBSOCKET_INSTALL_PATH`, `ORBIT_WEBSOCKET_PORT` | Defaults for the `websocket` role ([Reverb apps](/reference/websocket-apps#the-reverb-server)). |
| `TYPESAFE_API_KEY` | API key for the Jev classifier in [Tasks](/reference/tasks). |
| `ORBIT_TASKS_COPIES_MAX`, `ORBIT_TASKS_PR_MODE`, `ORBIT_TASKS_RESERVED_TIMEOUT_SECONDS`, `ORBIT_TASKS_REVIEW_REQUEST_LOGINS`, `ORBIT_TASKS_PULL_REQUEST_AUTHORS`, `ORBIT_TASKS_GITHUB_REVIEWERS` | [Tasks](/reference/tasks) nested-fleet copy cap, PR mode, claim timeout, and GitHub reviewer/author lists. Per-Node task limits across `automatic` and `manual` modes (`beast: 12`) are configured per Node ([ADR 0276](/decisions/0276-drive-every-task-from-todo-to-merged-by-itself)). |
| `ORBIT_TASKS_COPY_IMPLEMENTER_*`, `ORBIT_TASKS_COPY_REVIEWER_*` | Default `PROVIDER` (`claude`), `MODEL` (`claude-opus-5-5`), and `EFFORT` (`medium` / `high`) for [task copy threads](/reference/tasks#copy-turn-agents). |

### Feature and retention keys

Additional keys live in `config/orbit.php` and `config/retention.php` rather than `.env.example`:

- **Nested-fleet Projects:** `ORBIT_INSTANCES_NESTED_FLEET_PROJECTS` (JSON array of Project IDs, default `[]`) and `ORBIT_INSTANCES_DEFAULT_DESTROY_PROJECTS` (JSON array of disposable Project IDs whose default may be destroyed, default `[]`).
- **Nested-fleet maintenance:** `ORBIT_INSTANCES_NESTED_FLEET_REFRESH` (post-release refresh, default `false`), `ORBIT_INSTANCES_NESTED_DEFAULT_ROOT_SIZE` (`<n>GiB`, min `40GiB`, default `80GiB`), and `ORBIT_INSTANCE_REMOVAL_REAPER` (default `true`).
- **Analytics, releases, and agent delivery:** `ORBIT_ANALYTICS_PLAUSIBLE_VERSION`, `ORBIT_CLI_RELEASE_TRUSTED_ROOT` ([Release provenance](/reference/gateway-recovery#release-provenance)), `ORBIT_RELEASE_ALERT_WEBHOOK_*`, `ORBIT_AGENT_DELIVERY`, and `ORBIT_AGENT_CONTRACT` ([Node agent](/reference/node-agent#commands)).
- **Disk and record retention:** `ORBIT_FAILED_JOBS_HOURS`, `ORBIT_JOB_BATCH_HOURS`, `ORBIT_ACTIVITY_LOG_DAYS`, `ORBIT_JOURNAL_*`, and `ORBIT_LOG_ROTATE_*` ([Gateway disk retention](/reference/gateway-recovery#disk-retention)).

Fleet-owned settings such as `instances.mailpit` and `instances.fleet_projection` (default `/opt/orbit-gateway-environment` for container Gateways) need no `.env` key.

## Settings no code reads

During `gateway` role convergence, Orbit automatically strips unused settings listed in `GatewayRuntimeFiles::RetiredSettings` from `shared/gateway.env`, including `ORBIT_SWAMP_DIRECT_WRITERS`, `ORBIT_PI_PORT`, `ORBIT_SWAMP_PROOF_CLUB_API_KEY`, and all `ORBIT_TASK_VMS_*` keys. You can also remove unused `ORBIT_GATEWAY_RELEASE_SMOKE_TIMEOUT` and `ORBIT_GATEWAY_RELEASE_SMOKE_PROJECT` keys when editing `shared/gateway.env`.
