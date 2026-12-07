---
title: "Node agent"
description: "What orbit-agent observes on a managed Node, how the Gateway runs typed commands through it, how it connects and authenticates, how releases deliver it, and how Doctor checks it."
covers:
  - apps/agent/**
  - apps/gateway/app/{Infrastructure,Domain}/AgentView/**
  - apps/gateway/app/Infrastructure/Nodes/{NodeAgentSshExecutor,NodeAgentFootprint}.php
  - apps/gateway/{app/Infrastructure/AgentCommands/**,database/migrations/2027_01_02_000000_add_agent_failed_pin_to_nodes.php}
  - apps/gateway/app/{Http/Controllers/Api/AgentRealtimeController,Actions/Gateway/BootstrapGatewayAction}.php
  - apps/gateway/app/Http/Middleware/RequireNodeAgentSecret.php
  - apps/gateway/app/{Domain/Nodes/{NodeAgentRekey*,NodeAgentPendingKey,NodeConverge*,RustNodeAgentRekey,RustNodeBaseConverge},Actions/Nodes/StartNodeConvergeAction,Console/Commands/RekeyNodeAgentCommand}.php
  - apps/gateway/{database/migrations/{2026_12_03_000000_allow_cold_recipe_image_rebuilds,2027_01_11_120000_create_node_facts_table,2027_04_03_000003_create_node_agent_rekey_transfers,2027_04_06_000001_add_agent_rekey_pending_key}.php,app/Models/NodeFact.php,app/Data/Nodes/NodeAgentData.php,app/Domain/NodeFacts/**,app/Actions/NodeFacts/**}
---

# Node agent

The agent binary also serves signed executor orders in a separate service mode. It verifies those orders with the pinned Gateway keys in the shared `orbit-nats` crate. [Executor actions](/reference/executor#action-primitives), including `incus.instance.ensure`, `config.apply`, a task copy's `git.fetch` and the read-only `instance.work_read` [signed read](/reference/executor#signed-reads), are not observer commands. The signed host action interface also supports [conditional APT changes](/reference/executor#conditional-apt-change), [APT observations and conditional file actions](/reference/executor#conditional-files-and-apt-observations) and [host identity and network checks](/reference/executor#host-identity-and-network-checks). The WireGuard peer action can guard the live peer revision and reconcile the interface port and firewall mark in the same order.

The Git capability report includes `git.bundle.from_guest` for bounded guest exports and `git.ref.push_stable_base` for the expected-base read and private credential input. The Gateway checks both before selecting signed Task publication.

The Gateway selects the [receipt-bound Tool and Router plans](/reference/gateway-engine#receipt-bound-tool-and-router-plans) only for Nodes whose executor reports the actions and optional inputs each plan uses. A Conn Server dry run also needs the Node system bus to expose systemd’s loaded service command to the executor. See [the ExecStart read contract](/reference/executor#systemdunitread-and-restart-parity).

[Database Server creation](/reference/database-servers#create-a-server) checks the Node's Docker and host actions and the registered database recipient before it records an Operation.

The executor can check the first rule of a guest nftables output chain and add a local guest account to a supplementary group. It verifies the named account and group's numeric IDs before changing membership. [Action primitives](/reference/executor#action-primitives)

The executor's authenticated PostgreSQL and Valkey actions connect inside the named Docker run. They use a separate Node encryption key for inbound credentials. The Gateway signing key verifies order authority. The Valkey endpoint probe checks Docker's published TCP binding for the named run and sends PING over a fresh unauthenticated socket. [Database actions bound to a container run](/reference/executor#database-actions-bound-to-a-container-run)

Fresh Valkey provisioning requires the Docker and host actions for a dedicated volume, exclusive ACL creation, configured container health and both published endpoint checks. The Node reports each action in its executor capabilities. [Fresh Valkey provisioning](/reference/gateway-engine#fresh-valkey-provisioning-in-the-development-spike)

The opt-in Instance restore uses the enrolled database executor for an availability read and a separate journal update. The seed copy uses the Incus executor on the sending and receiving Nodes. [Database and Incus executor contracts](/reference/executor#action-primitives)

Managed MySQL and PostgreSQL removal requires `database.removal.read` and `database.removal.drop` from the host family, and a Docker family report that supports journaled container inspection with labels. Provision the executor recipient key before selecting the Rust handler. The host family reports `postgres.role.read` for preflight of a named role in the inspected PostgreSQL run.

For PostgreSQL reader creation, the host family also reports guarded role creation, credential assignment, ACL reads and grants, and fresh SCRAM login attestation. The executor checks the container PID and start time around these calls and suppresses PostgreSQL statement and parameter logging during credential assignment. [Database actions bound to a container run](/reference/executor#database-actions-bound-to-a-container-run)

Managed PostgreSQL creation also needs the database read and create actions and the ACL restriction action. The executor verifies the inspected container run, cluster identity and resource OIDs before applying database and schema permissions. The Incus family reports the bounded guest service start, read and stop actions for an identified guest generation and systemd invocation. [Executor action contracts](/reference/executor#primitives)

Database reads (`database.read`) require `database.sql.read` from the host family. A managed MySQL or PostgreSQL read also needs a Docker family report that supports journaled container inspection. An external database's read runs on the Gateway Node, and a SQLite read runs as the file's owner in a helper process. The read itself runs outside the journal and keeps no answer on the Node. A Node without them answers `database.executor_unavailable`. [Database reads](/reference/executor#database-reads)

SQL writes require the host family to report `database.sql.write` and `database.sql.write_receipt`. Managed writes also need the Docker family's exact-run inspection. The owner-dropped SQLite helper handles writes on the file's Node. An older executor receives no write order. [Database writes](/reference/executor#database-writes)

Managed PostgreSQL create recovery requires both `postgres.role.create_attempt` and `postgres.database.create_attempt` in the Node capability report. The executor checks the attempt and exact ownership before accepting a prior write as part of the current Operation.

A host executor reporting `config.caddy_staged_publication` can validate a staged Caddyfile, promote it under a revision guard, and reload the named service. [Staged Caddy publication](/reference/executor#staged-caddy-publication)

The stopped-copy executor reapplies the guest network wait mask during seed preparation. Existing cached seeds therefore get the mask before the copy boots. [Instance guest networking](/reference/development-containers#network)

The machine executor supports guarded sealed file ranges on the Node. The order names the expected numeric UID and whole-file size limit, and the executor checks both before it reads the file. See [guarded sealed reads](/reference/executor#row-2-options).

`orbit-agent` is a Rust binary installed on managed Linux Nodes. It operates in four modes:

- **Observer (`orbit-agent`):** A long-running systemd service that reports presence, Process states, facts, task workspaces, and live logs, and forwards `executor-order` events.
- **Executor (`orbit-agent execute serve` / `relay`):** Runs signed orders on the local socket and the [Gateway engine](/reference/gateway-engine) machine bus. It is pinned at `cli-v0.11115.0` / agent `0.56.0`.
- **Command mode (`orbit-agent command <name>`):** Runs one typed Node action over pinned SSH (or locally on the Gateway Node) and exits.
- **Service entry points (`orbit-agent service <name>`):** Fixed systemd helpers such as `schedules-run <uuid>` and `schedules-complete <uuid>` ([Schedules](/reference/schedules#node-timers)).

Recent agent versions changed the executor as follows.

- **Process restart:** Agent `0.33.0` adds `process.read_instance` and `process.restart`, the signed Process restart. ADR 0271 row 5 deletes them with `process.ensure_state` and `schedule.ensure_timer` ([the process family](/reference/executor#the-process-family)).
- **Route update:** Agent `0.34.0` keeps the Gateway's Route update fenced until `tls.ensure_csr` and `route.publish_site` return, and `route.publish_site` reads its installed Caddyfile back ([route.update](/reference/gateway-engine#routeupdate)).
- **Route withdrawal read-back:** Agent `0.35.0` makes `route.withdraw_site` read Caddy's admin API for up to about 5 s after the reload, until the Route is gone ([action primitives](/reference/executor#action-primitives)).
- **Host primitives:** Agent `0.36.0` turns on the [host family](/reference/executor#the-host-family) with `file.read` on app-dev, vpn and app-prod Nodes.
- **Account read:** Agent `0.37.0` adds `account.read`, which reads one account's uid, primary group and home through the host's NSS ([the host family](/reference/executor#the-host-family)).
- **ACL tree scope:** Agent `0.38.0` adds `scope: tree` to `posix.acl.ensure`, one entry over one folder tree, and reports the `posix.acl.tree` feature ([the host family](/reference/executor#the-host-family)).
- **Grafana password rotation:** The host family adds `grafana.admin_password.rotate` for the Metrics credential reset ([Grafana administrator password](/reference/executor#grafana-administrator-password)). Every managed Linux Node has the host family from agent `0.36.0`, whatever its roles.
- **ACL read-back:** Agent `0.38.0` makes `posix.acl.ensure` read and write each list through the path's own descriptor and take a `user` or a `group`. It answers its changes and skipped paths as output.

The Incus and Git families follow, each on app-dev Nodes only.

- **Incus instance:** Agent `0.39.0` turns on the [incus family](/reference/executor#the-incus-family) on app-dev Nodes with `incus.instance.ensure`, one Incus instance through the Incus API over its unix socket.
- **Git primitives:** Agent `0.42.0` turns on the [git family](/reference/executor#the-git-family) with `git.fetch`, `git.checkout`, `git.ref.ensure` and `git.worktree.read` on app-dev Nodes.
- **Git fetch through the relay:** a first `git.fetch` of a new tracking-heads repository uses the service's HTTPS relay (`HTTPS_PROXY` on the executor unit), like every other HTTPS fetch.
- **app-prod families:** converge enables `git`, `host` and `route` on app-prod for a production clone's signed plan, beside the `host` and `incus` of `env:import`.
- **Docker primitives:** Agent `0.42.0` turns on the [docker family](/reference/executor#the-docker-family) with `docker.container.ensure` and `docker.container.restart` on app-dev Nodes.
- **Strict units:** Agent `0.42.0` adds `strict` to `systemd.unit.ensure` in the [host family](/reference/executor#the-host-family) and reports the `systemd.unit.strict` feature.

Agents 0.43.0 to 0.47.0 add more host, git and docker primitives, and 0.44.0 removes the old Route and DNS actions.

- **Host primitives in 0.43.0:** Agent `0.43.0` adds `json.ensure` and `file.line.ensure` to the [host family](/reference/executor#the-host-family).
- **Inside an instance:** `file.ensure` and `account.read` can act inside an Incus instance (`at`).
- **New features:** the agent reports `posix.acl.tree_options` and `systemd.unit.strict_parity`. No family is new, so the Gateway's family gates stay as they are.
- **Git in 0.44.0:** Agent `0.44.0` adds `git.history.read` and `git.bundle.ensure` to the [git family](/reference/executor#the-git-family), and git actions can act inside an instance (`at`).
- **Removed in 0.44.0:** Agent `0.44.0` deletes `route.publish_site`, `route.withdraw_site` and `dns.publish_records`. The `route` and `dns` families stay known, so family gates are unchanged.
- **Container parity in 0.45.0:** `docker.container.ensure` takes `parity` and reports the `docker.container.parity` feature.
- **Git queries in 0.45.0:** `git.history.read` adds the `ref` and `common_paths` queries, and `git.fetch` works without `into`.
- **Git features in 0.46.0:** `git.worktree.read` takes `renames`. The agent reports `git.history.ref`, `git.history.common_paths`, `git.fetch.objects_only` and `git.worktree.renames`.

Agents 0.47.0 to 0.50.0 add restart, ACL and git primitives, and 0.50.0 removes the old copy sync actions.

- **Restart reads in 0.47.0:** Agent `0.47.0` adds `systemd.unit.read` to the host family and `docker.container.read` to the docker family.
- **Restart parity in 0.47.0:** `systemd.unit.restart` and `docker.container.restart` take `parity`. The agent reports `systemd.unit.restart_parity` and `docker.container.restart_parity`.
- **Hard links in 0.48.0:** `posix.acl.ensure` takes `hard_links` on a tree. The agent reports `posix.acl.tree_hard_links`.
- **Journaled reads in 0.48.0:** `systemd.unit.read` and `docker.container.read` take `"replay": "first"`. The agent reports `systemd.unit.read_replay` and `docker.container.read_replay`.
- **Worktree counts in 0.49.0:** `git.worktree.read` takes `counts_only`. The agent reports `git.worktree.counts_only`.
- **Removed in 0.50.0:** Agent `0.50.0` deletes `instance.sync_base` and `instance.clear_base`. The `instance` family stays known, so family gates are unchanged.

Agent 0.51.0 adds incus, git and discard inputs and removes the old Process and Schedule actions.

- **Incus in 0.51.0:** Agent `0.51.0` fences the incus writes, adds `incus.volume.list`, and gives `incus.instance.read` `expanded`, `incus.instance.ensure` a forced stop from Frozen and `incus.volume.ensure` `with_snapshots`.
- **Git and discard in 0.51.0:** `git.worktree.read` takes `lossy_names`, `untracked_except`, `stashes_except` and `heads_bound`, `git.history.read` takes `count_set` and `reached`, and `discard` is fenced and takes `legacy`. Each input has its own feature.
- **Removed in 0.51.0:** Agent `0.51.0` deletes `process.ensure_state`, `process.read_instance`, `process.restart` and `schedule.ensure_timer`. The `process` family stays known, so family gates are unchanged.

Agent `0.52.0` adds `content` to `file.read`: a byte range of the file (1 to 32768 bytes) with the whole file's `sha256` and `size`. The agent reports `file.read_content` with the host family, so family gates are unchanged.

Agent `0.16.0` introduces `ufw.ensure_rule` in the [firewall family](/reference/executor#the-firewall-family). Agent `0.53.0` adds the read-only `ufw.rule.list` action and extends `ufw.ensure_rule` with a full tuple owned by its exact comment (feature `ufw.ensure_rule_tuple`) and a receipt fence (feature `ufw.ensure_rule_fenced`).

The first agent release after `0.56.0` adds the [nftables policy](/reference/executor#the-nftables-policy): `firewall.policy.apply`, `firewall.policy.confirm` and `firewall.policy.read`, which load and read one whole nftables table over netlink with a lockout floor, and the boot mode `orbit-agent execute firewall-restore <table> <interface> <port>`. They change nothing on a Node until the Gateway migrates it. On a Node whose `/etc/orbit/firewall-backend` reads `nft`, the executor refuses `ufw.ensure_rule` with `firewall.backend_nft`.

The router profile of `node.base_inventory` adds three read-only netlink actions to the agent: `nft.ruleset.read`, `network.link.read` and `wireguard.device.read` ([Router network reads](/reference/executor#router-network-reads)). They change nothing on a Node, and `wireguard.device.read` zeroes every copy of the kernel's answer, which holds the private keys.

Agent `0.54.0` gives `git.history.read`'s `reachable` query `not_remotes` (feature `git.history.reachable_not_remotes`), `skip` paging with `next_skip` (feature `git.history.reachable_skip`), and `tips_refs` with blob lists for `tips` and `not` (feature `git.history.reachable_sets`). All are in the known git family, so family gates are unchanged.

Agent `0.55.0` gives `incus.instance.read` a `ready` wait (feature `incus.instance.read_ready`) and `incus.instance.read` and `incus.instance.ensure` a `socket_root` (feature `incus.socket_root`); gives `http.probe` `at`, `request`, `prefix` and `body` (features `http.probe.at`, `http.probe.request`, `http.probe.prefix`, `http.probe.body`); gives `file.read` and `systemd.unit` reads and restarts an instance `at` (features `file.read_at`, `systemd.unit.read_at`, `systemd.unit.restart_at`) and restart `reset_failed` (feature `systemd.unit.restart_reset_failed`); and deletes `instance.destroy`, which the Gateway now composes from catalogue primitives. All are in the known incus, host and instance families, so family gates are unchanged.

Agent `0.56.0` makes every git family call with `at` trust the order's own path (`safe.directory=<path>`, never `*`), so `agent` reads a copy whose `.git` another account owns (feature `git.at_safe_directory`), and sets up `git.history.read`, `git.worktree.read` and `git.checkout` inside an instance with fewer `incus exec` calls. Both are in the known git family, so family gates are unchanged.

The next agent delivery gives `laravel.config.cache` a Node form: without `at`, it refreshes a host release's existing cache on the Node as its account, for the production environment sync. The agent reports `laravel.config.cache_node` with the host family.

The same delivery adds two reads for the serving release's environment sync. `file.read` takes `dotenv_keys` with `at` and answers a guest file's key names, never a value (`file.read.guest_dotenv_keys`). `git.worktree.read` takes `tracked` and answers whether Git tracks each named path (`git.worktree.tracked`).

The next agent pin adds the row 2 incus primitives in one batch: `incus.pool.read` and `incus.volume.read`, `config` on `incus.instance.ensure` (feature `incus.instance.ensure_config`), `devices` on `incus.instance.read` (feature `incus.instance.read_devices`) and `take_from` on `incus.volume.ensure` (feature `incus.volume.ensure_take`). All are in the known incus family, so family gates are unchanged.

The same pin adds the row 2 host options: `at` on `systemd.unit.signal` (feature `systemd.unit.signal_at`) and on strict `systemd.unit.ensure` (feature `systemd.unit.ensure_at`), `filesystem` and `seal_to` on `file.read` (features `file.read_filesystem`, `file.read_sealed`), `at` on `hostname.ensure` (feature `hostname.ensure_at`), and a nested `at` on `systemd.unit.restart` (feature `systemd.unit.restart_at_nested`). All are in the known host family, so family gates are unchanged.

Agent `0.40.0` adds `incus.acl.ensure`, `incus.device.ensure` and `incus.volume.ensure` to the [incus family](/reference/executor#the-incus-family) on app-dev. They speak the Incus API over its socket.

The pinned executor has the host catalogue primitives `config.apply`, `file.ensure` (with a host-side `source_path`), `dotenv.ensure`, `posix.acl.ensure`, `ca.trust.ensure`, `systemd.unit.ensure` and `http.probe`.

An executor that supports the dedicated Ingress relocation inputs reports `http.probe.status_mode` for HTTP status modes, `ufw.ensure_rule_interface_ipv4_any` for the member trust rule and `apt.apply_local_archive` for a signed local Debian package pin. [Executor action contracts](/reference/executor#primitives)

A Docker-enabled executor that supports guarded removal lists `docker.container.read_presence` and `docker.container.expected_id` in its capability report. The Gateway uses those capabilities to confirm absence and bind deletion to an immutable container ID. See [the Docker family](/reference/executor#the-docker-family).

A Docker-enabled executor reports `docker.container.parity_expected_id` for start and stop by full container ID. It reports `docker.container.restart_by_id` for a restart fenced by the full ID and the observed start time. See [the Docker family](/reference/executor#the-docker-family).

A Node reports `directory.publish_if_absent` when its executor can publish a prepared directory without replacing an occupied destination. [Conditional file contracts](/reference/executor#conditional-files-and-apt-observations)

The `file.executable.version_typed_probe` capability identifies a Node that can check a pinned executable with one of its fixed version probes. [Executable version checks](/reference/executor#conditional-files-and-apt-observations)

For guarded unit installation and removal on the Node, check the capability report for `file.ensure.path_guard`, `file.read_root`, `systemd.manager.ensure_force` and `systemd.unit.read_runtime`. The report identifies support for these options on the selected Node. Reading a concrete host template instance requires the reported `systemd.unit.read_template` feature. A Process create requires `file.ensure.owner_line`, which replaces a unit file only when it holds the Process's own marker line. A Docker Process create also requires `docker.image.pull`, which pulls an image by tag and answers its pinned digest, `docker.container.expected_id` and `docker.container.stop_expected`; a managed environment requires `file.sealed.ensure`. [Host action contracts](/reference/executor#the-host-family)

The transient execution actions check the boot and launch identity of one systemd service. The executor advertises `systemd.transient.exec.protected_stdin` when the selected Node has a valid local profile catalogue and recipient key. [Transient service start and stop](/reference/executor#transient-service-start-and-stop)

The observer listens on no network port. To build and test the agent workspace, see [Bun and Rust projects](/reference/bun-and-rust-projects#node-agent).

Check a Node's report for the action or feature you need. Look for `file.download.ensure` to download a file and verify its digest, or `git.blob.read` to read part of a file at a specific commit. The `file.line.ensure_existing` feature lets you replace a line in a named section after checking the file's digest. The `file.line.ensure_first_key` feature replaces the first matching row or prepends a missing row under the same digest guard.

The `wireguard.link.read` action reports the administrative link state, installed public key, listen port and firewall mark. The `dns.private.query` action queries a private resolver over UDP and reports its response code, authoritative flag and exact-address match. An executor that runs the native DNS query advertises `dns.private.query_native`. The `firewall.policy.rules.remove` action checks retained rules and removes exact obsolete input rules on a Node with the native firewall. The `machine.kernel.read` action reports the running kernel release. Look for `systemd.unit.ensure_try_restart_at` to try-restart the observed service invocation inside a running guest. [Executor action contracts](/reference/executor#primitives)

The Instance executor bounds graceful container shutdown and forces a still-running guest off if the grace period expires. Its checkout action waits for guest exec before running Git. [Executor action contracts](/reference/executor#the-incus-family)

Host checkout cleanup uses `git.worktree.others_page` to observe ignored paths and directory boundaries. Each `git.cleanup_entry` order changes one untracked entry under the worktree lock.

The host executor advertises `file.stat` for a file’s modification time and `systemd.unit.failed_list` for the local system manager’s failed units. See [bounded host reads](/reference/executor#bounded-host-reads).

Check for `phpactor.index.ensure` to build an index under a non-root account in a local guest. The `file.read.guest_entries` feature lists a single guest directory or returns a symlink target for the named path. See [executor action contracts](/reference/executor#primitives).

Check for `file.stat.guest_permissions` to observe ownership, mode and ACL presence for a guest path. The Git executor advertises `git.worktree.index_flags` so the Gateway can check whether index flags hide tracked changes before recording a seed as clean. See [bounded host reads](/reference/executor#bounded-host-reads) and [Git worktree counts](/reference/executor#the-git-family).

The `systemd.manager.ensure_force_at` capability enables an explicit reload of the manager in a running local guest. See [the systemd manager](/reference/executor#the-systemd-manager).

Check for `git.checkout.guarded_rename` to move a guest branch under Git's native locks. The executor verifies the guest identity and its helper binary before running the helper as the workspace account. See [the Git family](/reference/executor#the-git-family).

The executor can issue a local guest server session with a recipient-bound receipt, including from the read-only agent folder of an unshifted guest. With `systemd.unit.read_guest_processes`, it reports the active invocation and process membership of a local guest unit. A guarded restart can require that invocation and the exact membership the Gateway observed. The host family reports these through its [action and feature lists](/reference/executor#the-host-family).

A Node that advertises `program.version.read` can read an executable's version from a verified read-only guest mount as the named account. The Gateway uses the reported version to check the pinned server during a live switch.

## Where it runs

The Gateway installs the observer on every active managed Linux Node with a WireGuard address and pinned SSH host key. Only those Nodes hold an agent secret.

When the Gateway repairs DNS on a WireGuard peer, it takes the peer fence before calling the native command. See [Repair one peer](/reference/private-dns#repair-one-peer).

macOS Nodes have no observer service, agent secret, or LaunchAgent; macOS releases ship command-mode binaries only (`macos-aarch64`, `macos-x86_64`).

### Requirements

A managed Linux Node needs a running system bus at `/run/dbus/system_bus_socket`. The observer, supervised commands and the executor's `systemd.unit.*` actions reach systemd only through it. There is no `systemctl` fallback. Ubuntu server images ship the bus, but a minimal image may not.

`node:add` and `node:converge` install the `dbus` package when neither `dbus` nor `dbus-broker` is installed. They then enable and start `dbus.socket` before the agent starts. A Node that has the package and an active socket sees no change.

Without the bus, the agent stops at startup with `systemd bus unreachable`. The converge fails at its system bus check with the same words. An executor systemd read logs that detail with its failure code, and Doctor reports the silent agent.

## What it observes

The observer watches systemd over D-Bus (`orbit-process-*.service`) and `/run/docker.sock` (`orbit-process-*` containers), reporting `runtime_state` values matching the Process API (`active`, `inactive`, `failed`, `running`, `exited`, `restarting`). On a container Gateway, the host watch list omits the Horizon and scheduler units inside the live container.

Without Docker, the observer reports `docker: "absent"` and checks for the socket every 10 seconds. Rapid changes to one unit merge over 250 ms. The observer sends a heartbeat every 5 seconds and a full snapshot at least every 60 seconds.

## Facts

The observer posts structured facts to `POST /api/v1/agent/facts` using its [agent secret](#agent-secret), independently of Reverb. Facts are sent on change and repeated every 10 minutes (failed deliveries retry at 1, 2, and 4 seconds, keeping the original `observed_at` timestamp). The Gateway stores one row per `(node, kind, subject)` in `node_facts` (max payload 1 MiB, HTTP 413 `agent.fact_too_large`; invalid data HTTP 422 `validation.failed`).

| Kind | Subject | Data | Cadence |
| --- | --- | --- | --- |
| `host` | none | `os`, `arch`, data filesystems (up to 64, `free` rounded down to 256 MiB), and `instance_bridge.error_code` on container hosts | 60 seconds |
| `metrics` | none | Per-core CPU busy ratios, memory/swap bytes, load averages, uptime, kernel pressure, and disk stats | 60 seconds |
| `units` | none | `docker` state, watched `orbit-process-*` and role units (`load`/`sub`/`state`), and existing `awake` markers | 10 seconds |
| `checkout` | path | Git metadata, `composer.json`, `artisan`, and `.env` stat for one checkout under `apps_root` | on change |
| `checkouts` | none | Index of all checkout paths found under `apps_root` (prunes removed `checkout` rows) | on change |
| `packages` | manager | Installed packages, sources, and keys for one Tool Manager; identical samples renew confirmation for Doctor | 60 seconds |
| `ufw` | none | `installed`, `enabled`, and parsed rules from `/etc/ufw/user*.rules` (no `ufw` subprocess) | 60 seconds |
| `firewall` | none | The backend (`ufw` or `nft`) and the executor's status of [Orbit's nftables table](/reference/firewall-nftables#the-live-view): state, generation, mode, hash and rollback; an absent table without a status file | 60 seconds |
| `env_keys` | path | `.env` file `kind`, sorted key names (never values), and `testing_tracked` | 60 seconds |
| `accounts` | none | Local `/etc/passwd` and `/etc/group` entries (up to 512) | 60 seconds |

`egress` facts are rejected on write with HTTP 422 (`agent.fact_not_expected`); any retained rows remain readable through [`task:egress`](/cli/task/egress).

Disk sampling shares one background pass with a 100 ms deadline per mount; timed-out mounts retain their last reading marked `stale: true`. If a `host` report omits `/`, the Gateway keeps the stored `/` reading for up to 180 seconds so Doctor checks stay valid across boot. [`node:metrics`](/cli/node/metrics) reads the stored `metrics` snapshot directly without contacting the Node.

### Packages

The observer reads each Tool Manager's local state files directly without invoking the package manager:

| Manager | State files read |
| --- | --- |
| `apt` | `/var/lib/dpkg/status`, `/etc/apt/sources.list*`, `/etc/apt/keyrings`, `/usr/share/keyrings` |
| `composer` | Global `composer.json` and `vendor/composer/installed.json` |
| `vp` | Vite+ home `bins/*.json` |
| `brew` | `Cellar/<formula>/<version>/INSTALL_RECEIPT.json`, the `opt/<formula>` link and `Caskroom/<cask>/<version>` |

The `apt` fact lists each `install ok installed` package and each `hold ok installed` package, a held one marked `"held": true`. The observer has no capability to read past file modes, so a `brew` formula appears only when others can read its Cellar folder; Orbit keeps the Linux prefix [readable](/reference/tools#readable-homebrew-prefix).

Each `brew` formula lists every Cellar folder in `versions`, since Homebrew keeps an old version after an upgrade until `brew cleanup`. When `opt/<formula>` links to `../Cellar/<formula>/<version>` and that version is in the list, the formula also carries it as `linked`:

```json
{"name": "fzf", "versions": ["0.74.3", "0.75.0"], "linked": "0.75.0", "tap": "homebrew/core", "on_request": true, "dependencies": []}
```

The linked version is the installed one. Doctor and adoption read it, and use the only entry of `versions` when there is no link. With several versions and no link, the installed version is unknown: Doctor reports `tool.inspection_failed` and adoption is blocked with `version_unreadable`.

[`tool:scan`](/reference/tools#discover-installed-packages) and [`tool:adopt`](/reference/tools#adopt-a-tool) read these stored facts without contacting the Node. The observer reports what is installed; the Gateway stores [Tool membership and desired versions](/reference/tools#tool-modes) separately.

### Environment key names

For each `.env` path in the watch list's `environments`, the observer reports `kind` (`absent`, `regular`, `symlink`, `other`), sorted `keys` (up to 2,000, `null` if unreadable, symlinked, or over 1 MiB), and `testing_tracked`. It never sends values. Managed `.env` files use mode `0640` with group `orbit-env`, which the observer unit joins via `SupplementaryGroups=orbit-env`.

### Checkouts

On active `app-dev` Nodes, the observer watches `apps_root` (two levels deep, skipping symlinks and hidden names) using inotify and reports one `checkout` fact per Git worktree: `owner`, `top_level`, `common_dir`, `linked`, `worktrees`, credential-masked `origin`, `branch`, `head`, `default_branch`, `application`, `artisan`, `composer`, and `.env` `stat` metadata. It debounces changes for 2 seconds and runs a full sweep every 10 minutes.

## Task workspaces

The observer reads Git metadata for watched task checkouts in-process via `libgit2` (running no hooks, filters, or `fsmonitor`), polling metadata files every 2 seconds and working trees every 30 seconds.

### Watch list

The observer fetches `GET /api/v1/agent/watch` at startup and every 60 seconds:

```json
{
  "data": {
    "services": ["caddy.service", "docker.service", "orbit-process-12-web.service"],
    "awake_markers": ["/dev/shm/orbit/hibernation/instance-31"],
    "apps_root": "/home/orbit/apps",
    "applications": { "operator": "server/web" },
    "tools": [{ "manager": "apt", "paths": ["/var/lib/dpkg/status"] }],
    "environments": ["/home/orbit/apps/operator/default/server/web/.env"],
    "workspaces": [
      { "instance_id": 31, "path": "/home/orbit/apps/orbit/task-58", "base": "main", "start": "9f2c4be0..." }
    ]
  }
}
```

`workspaces` contains up to 64 unfinished task checkouts on the Node. Each `client-workspace` / `client-workspaces` report includes `instance_id`, `base`, `start`, `branch`, `head`, `dirty`, `commits` (up to 1,000), and `diff` (`{ files, added, removed, truncated }`, capped at 5,000 files and 1 MiB per file).

## Log tails

The observer tails Instance, Process, or Schedule logs only while an active [live log stream](/reference/live-logs) requests them, publishing `client-log` and `client-log-end` on `presence-node-logs.{id}`.

### Stream list

The observer fetches `GET /api/v1/agent/log-streams` (up to 16 active streams) on channel join, on `log-streams.changed`, and every 15 seconds while streaming. If the list cannot be fetched for 60 seconds, all active streams end with `list_unavailable`.

Supported sources are `laravel` (`storage/logs/laravel*.log`, rejecting symlinks and root-owned files), `journal` (`journalctl --unit <unit> --output short-iso --utc` for `orbit-process-*` and `orbit-schedule-*` units), and `docker` (containers matching `orbit-process-{id}-{name}` with `orbit.managed=true`). Lines are redacted with the Gateway's secret patterns before transmission and bounded to 8 KiB per line, 256 KiB initial batch, 32 KiB/s per stream, and 256 KiB/s per agent. The same Node redactor also sanitizes signed removal diagnostics before the executor journals them.

The executor on app-dev runs [Instance sleep](/reference/executor#rust-sleep-and-discard) through signed NATS orders. The Gateway can read one order's result through the executor's signed journal read.

## Commands

The Gateway executes typed Node actions through `AgentCommandRunner`:

```text
[sudo -n] /usr/local/bin/orbit-agent command <name>
```

A Gateway architecture test blocks direct SSH or process execution outside `AgentCommandRunner`, Swamp transports, and narrow documented exceptions (container Process journal/state/workspace reads and [host-checkout admission checks](/reference/remote-programs)).

Standard input carries one JSON envelope line (`agent_sha256`, `deadline_ms`, optional `stream_bytes`, and typed `input`), optionally followed by exact raw binary bytes. Standard output returns one JSON result (`{"ok": true, "data": {...}}` or `{"ok": false, "error": {...}}`) with exit code `0`, even on declared refusals.

Before parsing input or reading binary bytes, the agent verifies its own executable's SHA-256 against `agent_sha256` and returns `agent.version_mismatch` if it differs. On Linux, mutating commands run inside isolated transient systemd services (`orbit-command-<name>-<random>`, `KillMode=control-group`) with `flock` locks in `/run/orbit-agent/locks/<uid>` and 30-day idempotent effect receipts (`effect_key`, readable via `agent.effect-receipt`).

Agent `0.56.0` uses standard UFW syntax before and after a Node upgrade. Once the Node installs the locked frontend, it records the ownership comments from the numbered status read by that agent command. Under the same firewall lock, a numbered delete must match the comment that the same systemd invocation observed. A missing observation or changed owner stops the delete. Retry the command if it read stock UFW just before the frontend was installed.

### The contract

Command names follow `<namespace>.<action>` and error codes follow `<namespace>.<reason>`. Rust definitions generate `apps/agent/contract/commands.json` and `apps/agent/contract/schemas.json`; at runtime the Gateway reads the pinned binary's contract from `apps/gateway/resources/agent/frozen-commands.json` (verified in CI by `bin/check-frozen-agent-commands`).

Common runner and agent errors include `agent.version_mismatch`, `agent.binary_input_invalid`, `agent.envelope_invalid`, `agent.unknown_command`, `agent.invalid_input`, `agent.identity_mismatch`, `agent.platform_unsupported`, `agent.deadline_exceeded`, `agent.supervisor_failed`, and `agent.runner_failed`.

### Transports

`AgentCommandRunner` selects the transport by Node:

| Node | Transport |
| --- | --- |
| Managed Node | Pinned SSH to its WireGuard address as its enrolled user |
| Serving Gateway Node | Local process execution |
| Node during admission | Pinned bootstrap SSH until WireGuard is ready |

### Install on mismatch

When a command returns `agent.version_mismatch`, the runner stages the pinned binary to a `0700` candidate file (`/var/tmp/orbit-agent-candidate-*` on Linux, `/tmp/orbit-agent-candidate-*` on macOS), runs its `agent.install` (holding `/run/lock/orbit-self-update.lock`, keeping `orbit-agent.previous`, and rolling back on health-check failure), and retries the command once.

Declared installation refusals (except `agent.update_busy` and `agent.install_time_short`) record the pin in `nodes.agent_failed_pin`, failing subsequent commands with `agent.install_failed` until `orbit node:converge` repairs the Node.

## How it connects

The observer connects directly to the Gateway's WireGuard IP (`https://gateway.orbit`) and Reverb's IP (`wss://reverb.orbit`), verifying certificates against `/etc/orbit/agent/ca.pem` without system DNS:

1. Calls `GET /api/v1/agent/realtime` to obtain the Reverb address, public key, and channel names (`presence-node.{id}` and `presence-node-logs.{id}`).
2. Connects to Reverb on port 443 with `TCP_NODELAY`, authenticates both channels via `POST /api/v1/agent/broadcasting/auth`, and publishes its initial snapshot.
3. Forwards server `executor-order` events on `presence-node.{id}` verbatim to `/run/orbit-executor.sock` and returns each reply line as `client-executor-result`.

All agent endpoints require an active WireGuard peer and valid bearer secret (`peer.identity_unknown`, `agent.secret_required`, `agent.secret_invalid`, `agent.node_ineligible`, `agent.channel_forbidden`, `realtime.not_configured`, `realtime.not_serving`). Reconnects use jittered exponential backoff capped at 30 seconds. An exclusive lock on `/etc/orbit/agent` ensures only one observer runs per Node inside `orbit-agent.service`. The executor locks the existing secret file during a guarded rekey, so the observer can keep running until the new credential is ready for its restart.

## Agent secret

Each managed Linux Node holds a 32-byte (64 lowercase hex character) random secret at `/etc/orbit/agent/secret` (`root:root`, `0600`). The Gateway stores only its SHA-256 hash and compares bearer tokens in constant time.

Standalone `node:converge` verifies the secret against the stored hash and never rotates it. To generate and install a new secret, run on the Gateway:

```bash
php artisan orbit:node-agent-rekey <node-id> [--attempt=N]
```

This starts `node.agent_rekey`. The Rust engine runs it through the Node's executor over NATS, not through the agent:

1. `file.sealed.ensure` writes the new secret, replacing only the recorded one.
2. `systemd.unit.restart` restarts `orbit-agent.service`.
3. `systemd.unit.read` checks that the agent is active.
4. `file.private.match` checks the SHA-256 of the file on disk.

The Gateway makes the secret, seals it to the Node's [executor database recipient](/reference/executor#the-database-recipient-key) and records only its SHA-256 verifier. The Node's converge makes and enrolls that recipient, so no other setup is needed. The secret never appears in an argument, a log, the Operation or its result. The sealed box waits in `node_agent_rekey_transfers`, one per Node, until the new secret settles.

A rekey changes only this secret. It leaves the Node's WireGuard key and peers, the executor's pinned Gateway keys and the executor's NATS connection alone. NATS admits the executor by its WireGuard address, so the steps still reach the Node while the agent restarts.

`--attempt` defaults to `1` and forms the Operation idempotency key (`node-agent-rekey-<node-id>-<attempt>`). The same Node ID and attempt number return the existing Operation without a new secret. Increment `--attempt` for every new rotation or retry.

The command fails with exit code 1 and records nothing in these cases:

| Code | When |
| --- | --- |
| `node.executor_unavailable` | The Node has no enrolled recipient, or its executor lacks one of the four actions or the `file.sealed.ensure_recipient_base64` or `systemd.unit.read_stability` feature. Run `orbit node:converge <node> --base`. |
| `node.agent_rekey_ineligible` | The Node is not an active, managed Linux Node with a recorded verifier. |
| `node.agent_rekey_transfer_unavailable` | A pending secret has no sealed transfer. Run `orbit node:converge <node>` to settle it. |
| `operation.target_busy` | Another Node operation holds the Node's lock. |

### The pending secret

From admission until it settles, the new secret is pending. The Gateway accepts the current and the pending secret, so the agent stays trusted whichever one is on the Node, including after a failure. The pending secret settles in one of these ways:

- **The agent logs in with it.** The pending secret becomes the only accepted secret, whatever the Operation's state.
- **The rekey succeeds.** The end check proved the secret on the Node, so the Gateway records it.
- **Another writer records a secret.** Enrollment, the agent converge and `orbit:bootstrap-control-plan` replace the record and drop the pending secret.

A failed rekey keeps the secret pending, because the write may have landed. The next attempt sends the same pending secret again instead of a new one. A file that holds it already is left as it is. A file that holds the current secret is replaced. Any other file fails the write and stays unchanged.

While a secret is pending, the base converge accepts either secret on the Node. Its agent phase writes the unit again and restarts the agent, whose first login settles the secret. So `orbit node:converge <node> --base --full` repairs a Node whose rekey failed at the agent restart. Before it starts the agent, the agent phase runs `systemctl reset-failed orbit-agent.service`: an agent that systemd kept restarting may have used up its start limit (5 starts in 10 s), and without the reset the converge's own start or restart would fail with `start-limit-hit`. The converge's Rust fast path stands aside while a secret is pending.

The manual base Converge receipt plan is also opt-in. The Gateway compares all five saved mutation-phase digests using the configured stock Swamp bundle (`ORBIT_NODE_CONVERGE_BUNDLE`). The plan requires a pinned CLI and agent and independently reads the platform, agent binary, agent unit, CLI link and CLI target. A failed end check fails the Operation even when the mutation phases were unchanged.

## Gateway view

The Gateway maintains an in-memory/file-cache view (`ORBIT_HOME/cache/agent-view`) of live agent reports via `orbit-agent-view.service` (`php artisan orbit:agent-view`), connected to Reverb as `gateway.{socket id}` on every managed Linux Node's channels.

### Liveness

`node:list`, `node:show`, and the Node API report an agent as `online` if an event arrived within the last 15 seconds, `offline` (with `since`) afterward, `not_seen` if never observed, or `unknown` while the subscriber is down.

### Freshness

A Node's view is **fresh** when a complete snapshot exists and an event arrived within 15 seconds, **stale** after 15 quiet seconds, or **missing** when no snapshot exists. Fresh views answer Process `runtime_state`, hibernation wake/idle checks, and task workspace commit/diff reads without SSH, falling back to Prometheus or SSH when stale or missing.

### Process usage

While at least one `viewer.*` member is present on a Node agent channel, the subscriber triggers a background `orbit:agent-view-publish` run every 15 seconds to read per-Process CPU and memory from Prometheus and broadcast [`process.usage`](/reference/events#process-usage) on `orbit`.

The subscriber also acts as the [executor result listener](/reference/executor#the-listener-and-the-hand-off) for `client-executor-result` and relays redacted live log chunks from `presence-node-logs.{id}`.

## Delivery

Gateway releases pin one verified delivery manifest in `apps/gateway/resources/agent/frozen-manifest.json` (currently `cli-v0.11115.0` / agent `0.56.0`, overrideable via `ORBIT_AGENT_DELIVERY`). Its format is:

```json
{
  "commit": "<full commit SHA>",
  "version": "0.22.0",
  "artifacts": {
    "linux-x86_64": {"sha256": "<sha256>", "path": "orbit-agent-linux-x86_64", "url": "https://github.com/hardimpactdev/orbit/releases/download/cli-v0.N.0/orbit-agent-linux-x86_64"},
    "executor-linux-x86_64": {"sha256": "<sha256>", "path": "orbit-executor-linux-x86_64", "url": "..."},
    "macos-aarch64": {"sha256": "<sha256>", "path": "orbit-agent-macos-aarch64", "url": "..."},
    "macos-x86_64": {"sha256": "<sha256>", "path": "orbit-agent-macos-x86_64", "url": "..."}
  }
}
```

Artifacts are cached in `ORBIT_HOME/agent-artifacts/<sha256>` and SHA-256 verified before every use.

## Install and upgrade

`node:add`, `node:converge`, and [fleet rollout](/reference/gateway-recovery#fleet-rollout) install `/usr/local/bin/orbit-agent` (`0755`), `/etc/orbit/agent/{config.toml,ca.pem,secret}` (`0700` dir), and `/etc/systemd/system/orbit-agent.service`.

The systemd unit runs as `root` with `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=tmpfs`, read-only binds for `apps_root`, Tool Manager paths, and production homes, `SupplementaryGroups=orbit-env`, `PrivateTmp=yes`, and `MemoryMax=128M`. Binary replacements synchronize on `/run/lock/orbit-self-update.lock`. Each channel auth reports `<cargo-version>+<16-hex-sha256>` so the fleet rollout detects binary drift. After it restarts `orbit-agent`, the Rust fleet rollout, like `node.agent_rekey`, reads the unit twice, 10 s apart: both reads must be `active` with the same systemd restart count, so an agent that crash-loops fails the Node.

## Doctor

[Doctor](/cli/doctor/doctor) evaluates stored `host`, `units`, and `ufw` facts and agent liveness without contacting Nodes, reporting `node.agent_missing` or `node.agent_view_stale` when an agent is absent or silent.

## Checks

Run the Rust workspace checks (`cargo test`, `cargo clippy`) as a normal user; see [Bun and Rust projects](/reference/bun-and-rust-projects#node-agent).

Pull requests and merge queue runs that select the agent checks also build the static Linux agent and executor with the release workflow’s `scripts/build-delivery` command. The four-minute lint and test jobs run in parallel with this delivery build. CI omits debug information from the test profile and keeps debug assertions enabled.

## Releases

A [CLI release](/reference/cli-binaries#published-releases) builds and publishes agent and executor binaries whenever `apps/agent` changes:

| Asset | Contents |
| --- | --- |
| `orbit-agent-linux-x86_64` | Static observer and command binary for Linux `x86_64` Nodes |
| `orbit-executor-linux-x86_64` | Static signed-order executor binary for Linux `x86_64` Nodes |
| `orbit-agent-macos-aarch64` | Command binary for Apple silicon Macs |
| `orbit-agent-macos-x86_64` | Command binary for Intel Macs |
| `manifest.json` | Delivery manifest with URLs and SHA-256 digests |

A new agent reaches the fleet only when a reviewed commit updates `frozen-manifest.json` and `frozen-commands.json` and is deployed. Schedule log following requires Cargo version `0.14.0` or newer.

## Limits

The agent has three platform and reporting limits:

- The observer runs on Linux `x86_64` only; macOS ships command binaries only (`macos-aarch64`, `macos-x86_64`). There is no `linux-aarch64` build.
- The observer reports host CPU, memory, and disk usage via `metrics` facts. Per-Process CPU and memory come from Prometheus via [`process.usage`](#process-usage).
- The agent never triggers `orbit self-update`; fleet rollout handles binary updates over SSH.

## Why it works this way

### Rejoin to ask for a snapshot

Reverb notifies all channel members whenever a new member joins, prompting the agent to send a fresh snapshot. When the Gateway subscriber sees events without a snapshot or a reset `sequence`, leaving and rejoining the channel triggers a snapshot without adding a separate control protocol.

### Typed commands over SSH

Compiling Node logic into a pinned Rust binary with validated JSON envelopes replaces ad-hoc shell scripts with testable, supervised commands that enforce their own privileges, locks, and deadlines.
