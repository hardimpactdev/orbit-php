---
title: "Executor"
description: "How orbit-executor verifies callers and signed orders, maintains its journal, connects to the machine bus, handles signed container sleep and wake, and rolls out across Nodes."
covers:
  - apps/agent/{crates/orbit-nats/**,crates/executor-core/**,crates/executor/**,crates/instance/**,crates/host/**,crates/power/**,crates/firewall/**,crates/route/**,clippy.toml,contract/fixtures/{executor-order,executor-instance-work-read}.json}
  - apps/gateway/app/{Domain/Nodes/NodeExecutorInput.php,Domain/Executor/**,Infrastructure/Executor/**,Console/Commands/ExecutorParityCommand.php}
  - tools/swamp-proof-guest/executor-order.php
  - apps/gateway-rust/swamp/tool/apt_repository_add/{baseline.py,nested/bus.php}
  - apps/gateway-rust/{src/families/instance_fleet/wake.rs,swamp/executor/gateway-parity/evidence/**}
  - bin/check-executor-actions
  - swamp/ansible/tasks/node-executor.yml
  - apps/gateway/database/migrations/{2027_04_06_000000_add_executor_database_recipient_to_nodes,2027_04_07_000000_add_schedule_transient_provisioning}.php
---

# Executor

`orbit-executor` runs fast, typed Node actions from orders signed by the Gateway ([ADR 0266](/decisions/0266-sleep-and-wake-containers-through-a-signed-order-executor), [ADR 0267](/decisions/0267-run-fast-node-actions-in-a-signed-order-executor)). It lives in the `apps/agent` Cargo workspace with `orbit-executor-core` handling verification, journaling, and transport, and each action family in its own crate.

## Where it runs

Convergence installs the executor on active Linux Nodes with a WireGuard address and a pinned SSH host fingerprint. Every such Node enables `proof` for signed proof orders, including Nodes with no role. Agent `0.16.0` adds the [firewall family](#the-firewall-family) to this baseline, and agent `0.36.0` adds `host`. Any Linux Node can be a Metrics exporter member, and [role removal](/reference/node-provisioning#remove-a-role) reads and withdraws units and files on it, so `host` doesn't depend on a role.

Roles add their own families, one row a role (`NodeExecutorInput::RoleFamilies`). A Node with no role, or only roles not listed here, uses the baseline.

| Role | Adds | Why |
| --- | --- | --- |
| `analytics` | `docker`, `host` | The [base inventory](/reference/rollout-base-inventory)'s services reads. |
| `app-dev` | `docker`, `git`, `host`, `incus`, `instance`, `power`, `process`, `route` | Processes, Instance checkouts and task sync, Route steps, Incus instances, sleep and wake. |
| `app-prod` | `git`, `host`, `incus`, `route` | [`env:import`](/cli/env/import) reads a production `.env` (`host`, `incus`). A production clone's signed plan writes, checks out and makes its preview request (`git`, `host`, `route`). [`env:sync`](/cli/env/sync) asks Git whether the serving release tracks `.env.testing` (`git`). |
| `ci-runner` | `incus` | Its removal uses the `orbit-ci` project. |
| `database` | `docker`, `host` | The base inventory's services reads. |
| `metrics` | `docker` | Prometheus and Grafana; its Grafana credential reset ([Grafana administrator password](#grafana-administrator-password)) uses the baseline's `host`. |
| `vpn` | `dns`, `host` | The private DNS records and Route steps. |
| `websocket` | `docker`, `host` | The base inventory's services reads. |

| Path | Content |
| --- | --- |
| `/usr/local/libexec/orbit-executor` | SHA-256 pinned binary from agent delivery (`executor-linux-x86_64`) |
| `/etc/orbit/executor/gateway.pub` | One or two base64 Ed25519 Gateway public keys (`ORBIT_EXECUTOR_PUBLIC_KEYS`) |
| `/etc/orbit/executor/node` | Numeric Node ID |
| `/etc/orbit/executor/enabled` | Enabled action families, one per line |
| `/etc/orbit/executor/nats.json` and `bus-guard.nft` | [Machine bus](#the-machine-bus) URL and root-only nftables guard (when NATS is enabled) |
| `/etc/orbit/executor/restore-threads` | Restore pool thread count (`32`; executor requires `16`–`256`) |
| `/etc/orbit/executor/database.key` | The [database recipient key](#the-database-recipient-key): an X25519 private key, made on the Node, root `0600` |
| `/etc/orbit/executor/transient.key` | The [transient recipient key](#the-transient-recipient-key): an X25519 private key for Schedule Run input, made on the Node, root `0600` |
| `/etc/orbit/executor/transient-profiles.json` | The fixed transient exec profiles, byte for byte the Gateway's `resources/agent/schedule-transient-profiles.json`, root `0600` |
| `/etc/systemd/system/orbit-executor.service` | Runs `orbit-executor serve` with `Restart=always` |
| `/etc/sudoers.d/orbit-executor-relay` | Allows the Node user to run `orbit-executor relay` as `orbit-executor-relay` |

### One agent binary

`orbit-agent` on Linux also embeds the executor entry points (`orbit-agent execute serve` and `orbit-agent execute relay`). Both binaries share the same executor library crate, allowing future converges to run the executor directly from `orbit-agent` without a separate binary.

### Rollout

Convergence skips executor installation until the pinned agent delivery includes `executor-linux-x86_64` (`executor.release_missing`) and `ORBIT_EXECUTOR_PUBLIC_KEYS` is non-empty (`executor.keys_missing`). Families newer than the pinned agent version stay disabled automatically. Run `orbit node:converge <node> --base --full` to install or refresh the executor without applying roles.

Configure the Gateway under `orbit.executor` in `config/orbit.php`:

| Setting | Environment | Default | Purpose |
| --- | --- | --- | --- |
| `public_keys` | `ORBIT_EXECUTOR_PUBLIC_KEYS` | empty | One or two comma-separated base64 Ed25519 public keys pinned on executor Nodes |
| `signing_key` | `ORBIT_EXECUTOR_SIGNING_KEY` | empty | Base64 64-byte libsodium secret key kept private on the Gateway |
| `wake_enabled` | `ORBIT_EXECUTOR_WAKE_ENABLED` | `false` | Route container wakes through signed executor orders |
| `power_enabled` | `ORBIT_EXECUTOR_POWER_ENABLED` | `false` | Route wakes and lifecycle power orders through signed executor orders |
| `wait_ms` | `ORBIT_EXECUTOR_WAIT_MS` | `500` | Wait bound in milliseconds for CLI/API executor order replies |
| `visit_wake_wait_seconds` | `ORBIT_VISIT_WAKE_WAIT_SECONDS` | `30` | End-to-end budget in seconds for holding a visitor HTTP request while an Instance wakes |

To rotate keys, add the new public key beside the old one in `ORBIT_EXECUTOR_PUBLIC_KEYS`, converge all executor Nodes, switch `ORBIT_EXECUTOR_SIGNING_KEY`, remove the old public key from `ORBIT_EXECUTOR_PUBLIC_KEYS`, and converge all executor Nodes again so each Node installs the single-key `gateway.pub` and restarts `orbit-executor.service`.

### Build parity

Before enabling `ORBIT_EXECUTOR_WAKE_ENABLED` or `ORBIT_EXECUTOR_POWER_ENABLED`, verify every executor Node from the Gateway:

```bash
php artisan orbit:executor-parity [--json]
```

The command inspects each executor Node over pinned SSH and exits `0` only when every Node runs the pinned binary on disk and in memory, has an active `orbit-executor.service`, and has no unrecorded frozen containers (`instance.frozen_unrecorded`). If an active or provisioning role installs Caddy (including `app-dev` and `app-prod`), or the Node has a configured Caddy site, parity also requires a readable Caddy configuration and checks each loaded [activation proxy](#activation-proxy).

| Problem | Fix |
| --- | --- |
| `executor.build_differs` / `executor.missing` | Finish fleet rollout or run `orbit node:converge <node> --full` |
| `executor.running_build_differs` | Restart `orbit-executor.service` on the Node |
| `executor.inactive` | Check `journalctl -u orbit-executor` and converge the Node |
| `instance.frozen_unrecorded` | With signed power flags off, run `orbit instance:wake <id>` for each listed Instance |
| `caddy.config_unreadable` / `caddy.activation_proxy_wrong` | Check `caddy.service` and run `orbit node:converge <node>` |

#### Activation proxy

A visit to a sleeping Instance hits Caddy's `forward_auth` proxy, which rewrites the request to `GET /api/v1/runtime-activations/app-instance/<id>` on `https://gateway.orbit`. Both the executor's pre-sleep Caddy guard (`instance.sleep_route_unready`) and `orbit:executor-parity` read Caddy's admin API (`http://127.0.0.1:2019/config/`). They verify that every route carrying the asleep-marker matcher (`try_files /app-instance-<id>.asleep`) reaches a `reverse_proxy` with method `GET`, the exact activation URI, `Host`/`SNI` `gateway.orbit`, and an upstream resolving only to the active Gateway's WireGuard address.

## The socket and the caller check

`orbit-executor serve` binds `/run/orbit-executor.sock` (`root:orbit-executor-relay`, mode `0660`) atomically inside a `0700` directory. It authenticates every connection via `SO_PEERCRED`, `SO_PEERPIDFD`, `/proc`, and signal-0 liveness and accepts only:

- `root` inside cgroup `0::/system.slice/orbit-agent.service` (the observer).
- User `orbit-executor-relay` executing the exact executor binary (the relay).

All other callers are dropped without a reply. The socket serves up to 64 concurrent connections with a 10-second read bound and replies with two JSON lines: `{"status":"accepted"}` immediately, followed by the result.

## The order

Orders use the wire format `base64(payload).base64(signature)` (max 4 KB). Payload fields are `action`, `node`, `target`, `operation`, `nonce` (32 lowercase hex chars), `expires_ms`, optional `power_check`, and optional `input`. The executor validates in strict order:

1. Wire size and format (`order_too_large`, `order_malformed`).
2. Strict Ed25519 signature against pinned keys (`bad_signature`) and payload schema (`bad_payload`).
3. Allowlisted action (`unknown_action`) and enabled family (`action_not_enabled`).
4. Matching Node ID (`wrong_node`) and valid target (`unknown_target`).
5. Expiry not past (`expired`) and at most 10 seconds ahead (`expiry_too_far`).
6. Unseen nonce across restarts (`replayed_nonce`, carrying the first result if available).
7. Existing done journal record for the same Operation, action, and target (returns the cached result with `"repeat": true`).

Orders for the same target execute serially under a per-target lock; different targets run in parallel.

`discard` accepts a canonical positive Instance ID even after Incus has removed its container. This lets a new order recover a lost receipt or finish cleanup without weakening the live-target check for sleep, wake, or graceful stop.

The executor journal belongs to the Node that ran the step. An Operation can target a departing Node record while its signed orders target the VPN Hub. To settle a missing receipt, the Gateway looks up the step identity and target in the Hub journal.

## Primitives

The executor holds primitives, and the Gateway holds Operations. A primitive changes or reads one resource on a Linux host. The Gateway composes primitives into the steps of an Operation ([Gateway engine](/reference/gateway-engine#steps-and-transitions)), so a new Operation kind normally needs no Rust and no agent release. [ADR 0271](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats#the-owners-decisions) decision N3 owns this rule.

For Rust-owned systemd controls, the Gateway can read a terminal journal record by Operation step, action and target. The same receipt validation applies to recovered results. [Rust development worker](/reference/gateway-engine#rust-development-worker)

`ufw.ensure_rule` is the model for the shape. `firewall:allow` is one step that sends one typed rule. The executor reads the Node's ufw table, changes only what differs, reads the table again, and answers how many changes it made.

### What a primitive may be

Every action in the executor's enum must meet these five conditions. A pull request that adds or changes an action states how it meets each one. A task that touches the executor names the five conditions as a deliverable, so a miss blocks under [the reviewer rule](/reference/tasks#the-reviewer-rule).

| Condition | What it means |
| --- | --- |
| One resource | It acts on one kind of resource that any Linux host can have: a file, a systemd unit, a firewall rule, an Incus instance, a Git repository, a service's configuration. |
| No Orbit concept | Its name and its input describe the resource. An Instance, a Route, a Process, a Schedule and a task copy exist only in the Gateway. |
| Explicit input | The Gateway sends every name, path, owner, mode and content. The Rust code builds no Orbit name and holds no Orbit path. |
| Desired state | It reads the resource, changes only what differs, reads it back, and answers the number of changes. A repeat changes nothing. |
| Typed input | It never runs a command, a script or an argument list that the order carries. The commands a primitive runs are fixed in its Rust code. |

The only exception to one resource is the tree scope of `posix.acl.ensure`: one user or group entry of the access or default list over one folder tree, the root and every folder and file below it ([The host family](#the-host-family)). Nick approved it on 2026-11-28 for one entry and one tree, nothing more. The Gateway does not know a checkout's file tree, so it cannot send one order per path.

On 2026-11-29 Nick widened it for hard links only. With `hard_links: change`, the tree walk changes a plain file that has more than one name, so the entry also reaches the file's names outside the tree. Main's `setfacl -R -m` over a checkout and its served roots does the same. Package managers such as bun and pnpm install `node_modules` as hard links, and a Route that refused them would fail where main succeeds. No other primitive acts on a tree, and the tree scope takes no other entry, root or command.

Nick approved one exception to typed input for host Schedule execution through `systemd.transient.exec.start`. It covers one transient service using the Node's root-owned profile catalogue, one verified non-root account, and at most 4,096 bytes of stdin sealed to that Node. The order selects a catalogue entry by name and digest. The executable and argument list come from that entry.

Desired state applies wherever the resource allows it; a restart, for example, is bound to its order instead. A workspace folder and a unit name pattern are examples of Orbit paths and names that arrive in the input. The order of the steps, the content of each file, and what a failure means for the Operation belong to the Operation's flow in the Gateway.

### The catalogue

The catalogue is the full set of primitives that the Operations on the engine need. A primitive marked planned replaces the actions named beside it, and the [rewrite list](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats#actions-that-predate-the-rule) in ADR 0271 gives the order.

| Primitive | Resource | State | Replaces |
| --- | --- | --- | --- |
| `account.ensure` | One local user account and its primary group, or one standalone group: present with a home and shell, a uid and gid or a system-assigned id, or absent | Built; [its contract](#the-host-family) | The app-account step of `instance.start` |
| `account.read` | The uid, primary group and home of one account on the Node or in one Incus instance (`at`), read only; never a password or shadow data | Built | The account home and group that `route.publish_site` resolves on the Node (`NodeConvergeInput::GroupToken`, `HomeToken`); a Route flow records them and renders from them; the copy's agent gid in `instance.sync_base` |
| `apt.apply` | Apply an exact conditional Debian package change under the frontend lock. | Built ([contract](#conditional-apt-change)) | |
| `apt.candidates_install` | Install named Debian package candidates in one APT transaction with removals forbidden. | Built ([contract](#conditional-files-and-apt-observations)) | |
| `apt.index_refresh` | Refresh the configured APT sources or one system source list. | Built ([contract](#conditional-files-and-apt-observations)) | |
| `apt.manager_version` | Read the host APT version. | Built ([contract](#conditional-files-and-apt-observations)) | |
| `apt.plan` | Read the APT candidate and simulated transaction for one Debian package. | Built ([contract](#conditional-files-and-apt-observations)) | |
| `archive.checkout.read` | One checkout directory's Git layout and identity, read only | Built; [its contract](#an-archive) | Read the physical checkout before a transfer |
| `archive.member.read` | One exact regular member of a digest-pinned gzip tar archive | Built | Conn Server rollout dry run |
| `archive.pack` | One archive file packed from one directory | Built | The archive a transfer writes on the source Node |
| `archive.unpack` | One directory unpacked from one local archive whose bytes hash to the order's digest | Built | The unpack of a release archive before its activation link, and of a transferred directory |
| `archive.unpack.new` | One new directory unpacked from a digest-checked local archive with the specified owner | Built; [its contract](#an-archive) | Publish the absent destination of a transfer and bind compensation to the installed inode |
| `bridge.link.read` | One Linux bridge with an exact local IPv4 address | Built | Qualify a bridge for a path observation |
| `ca.trust.ensure` | One certificate in a trust store | Built | The trust steps of `route.publish_site` and `instance.prepare` |
| `cgroup.busy.read` | Whether one cgroup path has a live member process, read only: busy, idle or absent | Built | Partial. A restart still needs the main PID, allowed workers, terminals and a readable child-cgroup layout. |
| `config.apply` | One set of configuration files that share a lock | Built | `dns.publish_records`; the Caddy and PHP-FPM parts of `route.publish_site` and `route.withdraw_site` |
| `conn.access.revoke` | One registered Conn provider’s selected sessions and links | Built ([contract](#the-conn-server-primitives)) | Gateway registration cleanup |
| `conn.guest_project.inspect` | One existing Conn project and provider catalogue in a verified local Incus guest | Built ([contract](#the-conn-server-primitives)) | No Gateway caller |
| `conn.guest_session.issue` | One Conn Server or T3 session in a verified local Incus guest | Built ([contract](#the-conn-server-primitives)) | The local session issue of `conn.environment_renew` |
| `conn.guest_thread.read` | The acceptance of one exact first message in a verified guest Conn thread | Built ([contract](#the-conn-server-primitives)) | No Gateway caller |
| `conn.guest_thread.send` | Submit one first message to a verified guest Conn thread | Built ([contract](#the-conn-server-primitives)) | No Gateway caller |
| `conn.pairing.issue` | One pairing link of a Conn Server | Built ([contract](#the-conn-server-primitives)) | `instance.t3`, whose T3 names go with it |
| `conn.project.ensure` | One project of a Conn Server | Built ([contract](#the-conn-server-primitives)) | `instance.t3`, whose T3 names go with it |
| `conn.session.issue` | One session of a Conn Server | Built ([contract](#the-conn-server-primitives)) | `instance.t3`, whose T3 names go with it |
| `database.admin.login.read` | Verify the built-in MySQL or PostgreSQL administrator login at the exact published run | Built | |
| `database.dump.load.read` | One dump load that `database.dump.load.start` began, read only: running, its final counts, or lost | Built ([contract](#managed-database-import)) | The poll of `database.import` |
| `database.dump.load.start` | Open a caller's dump as the Node's SSH user and start loading it as the owner into one empty PostgreSQL or MySQL database on one exact run | Built ([contract](#managed-database-import)) | The load of `database.import` |
| `database.login.read` | The password login of one owner over TCP on one exact PostgreSQL or MySQL run, which must refuse a wrong password first | Built ([contract](#managed-database-creation)) | The owner check of the `operation-database-create` workflow |
| `database.owner.create` | One locked-then-opened PostgreSQL role or MySQL account with its credential, tagged with the create attempt | Built ([contract](#managed-database-creation)) | The owner part of the `operation-database-create` batch |
| `database.owner.read` | The server identity and whether one owner and its planned databases are free on one exact PostgreSQL or MySQL run | Built ([contract](#managed-database-creation)) | The name guard of the `operation-database-create` batch |
| `database.removal.drop` | The databases and users a removal read found Orbit's, dropped by OID behind a journaled connection fence (PostgreSQL) or after a fresh check in the same session (MySQL) | Built ([contract](#managed-database-removal)) | The fence, drop, check and restore batches of the `operation-database-destroy` workflow |
| `database.removal.read` | The classification of one connection's owner, extra users and databases, and what still uses them, on one exact PostgreSQL or MySQL run | Built ([contract](#managed-database-removal)) | The blocker query of the `operation-database-destroy` drop batch |
| `database.role.ensure` | Ensure an owned SQL login and verify it on the exact PostgreSQL or MySQL run | Built ([contract](#managed-database-users)) | The apply and login checks of the database user batch |
| `database.role.read` | Read ownership of one live SQL login and PostgreSQL WAL qualification | Built ([contract](#managed-database-users)) | The role and WAL guards of the database user batch |
| `database.schema.create` | The planned databases of one owner and their grants on one exact PostgreSQL or MySQL run | Built ([contract](#managed-database-creation)) | The database and grant part of the `operation-database-create` batch |
| `database.sql.read` | One bounded read as the connection's user, answered as text: a managed or external server's `READ ONLY` transaction, or a SQLite file opened read only | Built ([contract](#database-reads)) | `database.read` (query, tables, schema, describe) |
| `database.sql.write` | One journaled SQL statement as the connection's user, with only a typed count in the receipt | Built ([contract](#database-writes)) | `database.write` |
| `database.sql.write_drain` | Read whether one earlier MySQL write's exact session stopped | Built ([contract](#database-writes)) | `database.write` recovery |
| `directory.create.private` | One vacant directory created with mode `0700` | Built; [its contract](#a-directory) | Stage a private archive |
| `directory.discard` | One directory removed by device and inode | Built; [its contract](#a-directory) | Discard an introduced checkout after a failed transfer |
| `directory.publish_if_absent` | Move one prepared directory to a vacant name on the same filesystem | Built; [its contract](#conditional-files-and-apt-observations) | Publish a checked release directory |
| `directory.read` | One directory's device and inode, read only | Built; [its contract](#a-directory) | Bind a checkout's identity to retirement or discard |
| `directory.retire` | One directory renamed to a vacant path by device and inode | Built; [its contract](#a-directory) | Preserve the previous host checkout during migration |
| `discard` | The frozen state of one container; fenced (feature `discard.fenced`); with `legacy` (feature `discard.legacy`) the legacy power helper's state too | Built; [stays one call each](#primitives-that-span-more-than-one-file-or-call) | The power helper call and the state removal of `instance.destroy` |
| `dns.private.query` | A or AAAA answer from an explicit private resolver | Built ([contract](#host-identity-and-network-checks)) | Private DNS checks of `node.role_relocate` and `node.remove` |
| `docker.container.configured.create` | Create and start one container at a vacant name using a digest, dedicated volume, private TCP publications, command and health probe | Built | |
| `docker.container.configured.health` | Wait for health of the exact configured container run and verify its specification | Built | |
| `docker.container.ensure` | One Docker container: running, stopped or absent; with `create` (feature `docker.container.create`) a missing container is created from a pinned image | Built; [its contract](#the-docker-family) | The container branches of the process family |
| `docker.container.oneshot` | One container from a pinned image, run to completion; answers only its exit code | Built; [its contract](#process-container-replacement) | `analytics.update`'s `createdb` and `migrate` |
| `docker.container.owned.read` | The containers of one name prefix and owner label, with their state, read only | Built; [its contract](#process-container-replacement) | `analytics.update`'s check for a one-shot of another Operation |
| `docker.container.process.create` | One Process container at a vacant name from a pinned image, its environment from a sealed box | Built; [its contract](#process-container-replacement) | `analytics.update`'s new `plausible` container; `process.create`'s container |
| `docker.container.process.remove` | Remove one container with a matching owner label and full ID, keeping volumes | Built; [contract](#process-update) | `process.update` |
| `docker.container.process.replace` | Converge one container from a pinned image and a verified definition | Built; [contract](#process-update) | `process.update` |
| `docker.container.read` | The run, status and image of one Docker container, read only; with `replay` (feature `docker.container.read_replay`) its first answer [journaled](#journaled-reads) | Built; [its contract](#the-docker-family) | The container branch of `process.read_instance` |
| `docker.container.rename` | One container, matched by its full ID, moved to another name, stopped before or started after | Built; [its contract](#process-container-replacement) | `analytics.update`'s move aside and restore |
| `docker.container.restart` | One run of one Docker container, restarted at most once per order | Built; [its contract](#the-docker-family) | The container branches of the process family |
| `docker.container.signal` | One reload signal to one running container, whose run must stay the same | Built ([contract](#the-docker-family)) | The Prometheus reload of the Metrics exporter changes |
| `docker.container.sweep` | The stopped one-shot containers of other Operations, removed by ID | Built; [its contract](#process-container-replacement) | `analytics.update`'s leftovers |
| `docker.image.ensure` | One Docker image at a named digest: present, or absent | Built; [its contract](#the-docker-family) | The pinned image of a container create |
| `docker.image.pull` | One Docker image pulled by tag or digest, answered as its pinned repository digest | Built; [its contract](#pull-by-tag) | `process.create`'s image for `docker.container.process.create` |
| `docker.promtool.validate` | One Prometheus configuration checked by a pinned local image | Built. [Its contract](#dockerpromtoolvalidate) | The staged configuration of `metrics.enable` |
| `docker.volume.dedicated` | Create or attest one unused local volume with exact labels, default options and a mountpoint under Docker’s data root | Built | |
| `docker.volume.ensure` | One named Docker volume: present with the order's labels, or absent when those labels match and it is unused | Built; [its contract](#the-docker-family) | The named volume a flow keeps or removes |
| `docker.volume.read` | One named Docker volume and its ordered ownership labels | Built. [Its contract](#dockervolumeread) | Retained-volume observation of `metrics.disable` |
| `dotenv.ensure` | Keys of one dotenv file, on the Node or inside one Incus instance (`at`, feature `dotenv.ensure_at`) | Built | The `APP_URL` edit of `route.publish_site`; the `.env` merge of `instance.checkout` |
| `dotenv.guest.merge` | Merge one private render into an observed guest dotenv file | Built | Preserve unrelated lines and report key names only |
| `executable.inspect` | Read a sanitized version token and self-update help capability from one named executable as a non-root account. | Built | Fleet CLI convergence |
| `executor.journal.read` | Read the exact result or acceptance of one order on the Node. | Built ([contract](#executor-journal-read)) | Recovery of published Instance sleep orders |
| `file.create_if_absent` | Publish one file at a vacant name. | Built ([contract](#conditional-files-and-apt-observations)) | |
| `file.delete_if_digest` | Delete one plain file matching a digest. | Built ([contract](#conditional-files-and-apt-observations)) |  The guarded peer-file deletion of `node.remove` |
| `file.download.ensure` | One absent or digest-pinned file from a digest-pinned HTTPS URL, with byte and time limits and explicit owner, mode and redirect hosts. An identical file reports zero changes. | Built | Versioned release assets |
| `file.ensure` | One file, folder or link on the Node or in one Incus instance (`at`): content from a blob or another file, owner, mode, a digest it must still hold, or absent | Built | Most of `instance.prepare`, `instance.club_key` and `instance.names`; the file removals of `instance.destroy`, `instance.clear_base` and `instance.sync_base`; its bundle push |
| `file.executable.version` | One digest-pinned executable run under its non-root owner to confirm a version | Built ([contract](#conditional-files-and-apt-observations)) | Check a prepared Process release |
| `file.line.ensure` | One line or one marked block of lines in a file, present or absent | Built ([contract](#one-line-of-a-file)) | The `/etc/hosts` and NSS edits of `instance.start` and `instance.prepare` |
| `file.overwrite_in_place` | One existing regular file rewritten through its own inode, guarded by its current digest | Built ([contract](#the-host-family)) | The Prometheus configuration publish under a single-file bind mount |
| `file.private.match` | One private file compared with an admitted digest | Built ([contract](#host-identity-and-network-checks)) | Independent file check of `node.agent_rekey` |
| `file.read` | The digest, type, owner and mode of one path, read only; content only when asked, by range (feature `file.read_content`) | Built | The unguarded Caddyfile, pool and dnsmasq catalog writes of `route.publish_site` and `dns.publish_records`: it reads the live digest that `config.apply` takes as `from_sha256` |
| `file.sealed.digest.ensure` | Publish one private immutable digest file from signed ciphertext | Built; [contract](#process-update) | `process.update` |
| `file.sealed.ensure` | One private file written from a signed sealed box | Built ([contract](#host-identity-and-network-checks)) | Private write of `node.agent_rekey` |
| `file.stat` | The modification time or absence of one regular file | Built; [its contract](#bounded-host-reads) | Fleet reboot assessment |
| `firewall.policy.apply` | A Node's whole firewall policy as one `inet` nftables table, loaded in one atomic netlink batch behind a fixed lockout floor; enforce or shadow; optionally pending until confirmed | Built; [its contract](#the-nftables-policy) | `ufw.ensure_rule` and the ufw writes of roles, Instances and converge, once the Gateway sends whole policies (phase 1, PR 1b and 2) |
| `firewall.policy.confirm` | One pending policy generation, promoted to applied | Built; [its contract](#the-nftables-policy) | |
| `firewall.policy.read` | That table read back: its identity, rule comments, would-drop flows and lifecycle state, read only | Built; [its contract](#the-nftables-policy) | `ufw.rule.list` and the agent's `ufw` fact |
| `git.blob.read` | A UTF-8 byte range from one regular blob at a full commit ID | Built ([contract](#read-a-blob-at-a-pinned-commit)) | Retained Gateway release compatibility reads |
| `git.bundle.ensure` | One bundle file of one ref, written on the Node from a local or guest repository | Built ([the git family](#the-git-family)) | The bundle export of `instance.sync_base` |
| `git.checkout` | The branch of one work tree: checked out, renamed, reset or cleaned | Built | `instance.checkout`, the branch rename of `instance.names` |
| `git.cleanup_entry` | One untracked worktree entry: remove it or make its directory writable | Built | Host checkout cleanup |
| `git.commit` | One guest work tree recorded as one commit, with the facts that carry an approval to it | Built ([contract](#handoff-check-writes)) | The candidate commit of a `tasks.check` handoff |
| `git.config.ensure` | One key of a user's global Git configuration, present with its values or absent | Built ([the git family](#the-git-family)) | The global `safe.directory` and the missing `user.name` and `user.email` of `instance.create`'s checkout |
| `git.config.read` | Whether one guest account has a nonblank global Git identity setting | Built ([the git family](#the-git-family)) | Verify the guest Git identity after Instance completion |
| `git.export.scan` | Whether one repository's outgoing objects hold a named source value or a private key, read only | Built ([the git family](#the-git-family)) | The outgoing-object check that runs before a publish token is minted |
| `git.fetch` | One ref fetched into one repository, from an https remote or a bundle file | Built ([the git family](#the-git-family)) | `instance.fetch_branch`; the bundle transfer of `instance.checkout` and `instance.sync_base` |
| `git.history.read` | Answers about one repository's commit graph, read only | Built ([the git family](#the-git-family)) | The graph reads of `instance.sync_base` and `instance.work_read` |
| `git.merge` | A fetched default head merged into one guest work tree when clean, through a private index | Built ([contract](#handoff-check-writes)) | The base merge of a `tasks.check` handoff |
| `git.ref.ensure` | One ref, set only from an expected old value, or absent | Built | The ref moves of `instance.sync_base` and `instance.clear_base` |
| `git.ref.push` | Fast-forward one HTTPS remote branch under an expected-head lease | Built ([contract](#push-one-remote-git-branch)) | |
| `git.tree.export` | One tree of a guest repository extracted into a new folder | Built ([contract](#task-check-base-runs)) | The start tree of a `tasks.check` `fails_on_base` run |
| `git.tree.read` | One commit’s directory paths as paginated hex-encoded bytes | Built ([contract](#the-git-family)) | The target tree read of `instance.deploy` |
| `git.worktree.read` | The state of one work tree, read only | Built | `instance.work_read`, the evidence reads of `instance.sync_base` |
| `git.worktree.snapshot` | The tree of one guest work tree as it stands, through a private index | Built ([contract](#task-check-reads)) | The snapshots of `tasks.check` |
| `grafana.admin_password.rotate` | The administrator password of one Grafana on the Node, rotated over loopback with both generations sealed to the Node | Built ([contract](#grafana-administrator-password)) | The Swamp curl steps and the Gateway-side HTTP of `metrics.credentials_reset` |
| `guest.dir.stage` | One staged folder of a task check: a base copy, the installed dependencies and an overlay | Built ([contract](#task-check-base-runs)) | The base folder of a `fails_on_base` run |
| `guest.file.write` | One file of a task check from a content-store blob | Built ([contract](#task-check-base-runs)) | The script file of a long `tasks.check` command |
| `guest.output.read` | The redacted tail of one check command's output file | Built ([contract](#task-check-reads)) | `tasks.check` output |
| `guest.path.clear` | Clear one check path as the check's account, optionally leaving a private folder | Built ([contract](#task-check-reads)) | `tasks.check` scratch and receipt |
| `guest.receipt.read` | The validated part table of one check's delivery receipt | Built ([contract](#task-check-reads)) | `tasks.check` part table |
| `guest.thread.read` | Read one guest thread and the run attributed to a selected message | Built ([contract](#guest-t3-thread-actions)) | |
| `guest.thread.run.stop` | Interrupt one run attributed to an exact thread message in an identified guest | Built ([contract](#guest-t3-thread-actions)) | |
| `guest.thread.send` | Dispatch one identified message to an idle guest thread at the admitted settings | Built ([contract](#guest-t3-thread-actions)) | |
| `hostname.ensure` | The host name of the machine the executor runs on: the kernel's and `/etc/hostname` | Built; [its contract](#the-host-name) | The host name steps of `instance.start` and `instance.names` |
| `http.local_bearer.read` | One status from a local IPv4 endpoint using a protected bearer credential | Built | Local credential-backed guard checks |
| `http.probe` | One HTTP answer, read with a bounded wait and a typed expectation, on the Node or in one Incus instance's network namespace (feature `http.probe.at`) | Built | The Caddy read-back of `route.withdraw_site`; the readiness waits of `instance.t3` and `instance.fleet_ready` |
| `incus.acl.ensure` | One network ACL | Built; [the incus family](#the-incus-family) | The rest of `instance.clone`, `instance.copy_volume`, `instance.spare_volume`, their removal in `instance.destroy` |
| `incus.acl.read` | One network ACL: its owner, description, configuration, rules, users and ETag, or its absence, read only | Built; [its contract](#incusaclread) | The read a flow takes before it writes that ACL |
| `incus.bridge_endpoint.ensure` | One network ACL endpoint and its confirmed generation record | Built | Shared bridge endpoint admission. Resolves exact IPv4 Docker TCP DNAT through nfnetlink on Nodes using iptables-nft. |
| `incus.config.ensure` | Sets the given keys on one existing instance and does not clear omitted keys | Built; [its contract](#incusconfigensure) | The `environment.NO_PROXY` and `environment.no_proxy` keys `instance.node_service_detach` sets on a running instance |
| `incus.device.ensure` | One device of one Incus instance | Built; [the incus family](#the-incus-family) | The rest of `instance.clone`, `instance.copy_volume`, `instance.spare_volume`, their removal in `instance.destroy` |
| `incus.image.read` | One local container image alias and its full fingerprint | Built; [its contract](#incus-image-launch) | Read the image identity before checkout migration |
| `incus.instance.ensure` | One Incus instance: copied from a snapshot, running, stopped or absent. Features: a forced stop from `Frozen` (`incus.instance.stop_frozen`), a socket inside a root (`incus.socket_root`), `config` (`incus.instance.ensure_config`), [the id-map shift](#the-id-map-shift) (`incus.instance.unshift`) | Built; [its contract](#the-incus-family) | The copy in `instance.clone`, `instance.start`, `instance.stop`, the removal in `instance.destroy`, the guest starts of `instance.fleet_ready` |
| `incus.instance.launch` | One stopped container from a pinned local Incus image | Built; [its contract](#incus-image-launch) | Create the destination container before checkout migration |
| `incus.instance.push` | One stopped Incus instance at a pinned remote | Built; [its contract](#incus-push) | The remote holder of `instance.seed_copy` |
| `incus.instance.read` | The state, configuration and snapshots of one Incus instance, read only; with `expanded` (feature `incus.instance.read_expanded`) its type, `ephemeral` and expanded disks; with `ready` (`incus.instance.read_ready`) after Incus is ready; with `devices` (`incus.instance.read_devices`); also inside a root (`incus.socket_root`) | Built; [its contract](#the-incus-family) | The seed choice of `instance.clone`; the machine id read of `instance.prepare` |
| `incus.listener.ensure` | One proof seed listener taken down: its listener address unset and its named trust entries removed | Built; [its contract](#incus-push) | The seed listener teardown of `node.role_remove` for a CI runner |
| `incus.listener.read` | One Incus listener's address and public TLS identity, read only | Built; [its contract](#incus-push) | Qualifying the destination of `instance.seed_copy` |
| `incus.network.ensure` | One managed bridge in one project, or its absence | Built; [its contract](#incusnetworkensure) | The container-host bridge: its address, DHCP range, NAT, disabled DNS and ACL defaults |
| `incus.pool.read` | The driver and configuration of one Incus storage pool, read only | Built; [its contract](#incuspoolread) | The pool driver check of `instance.clone`; the root size and the unshift's driver and `source` of `instance.start` |
| `incus.profile.ensure` | One profile's description, configuration and devices, or its absence | Built; [its contract](#incusprofileensure) | The container-host default profile, merging the keys and device properties named |
| `incus.profile.read` | One profile's description, configuration, devices and users, or its absence, read only | Built; [its contract](#incusprofileread) | A read of one profile, including keys the order leaves in place |
| `incus.project.ensure` | Selected configuration of one project, or its absence | Built; [its contract](#incusprojectensure) | The container-host project: its feature flags, restrictions and the disk-path key that stays unset |
| `incus.project.read` | One project's description, configuration and users, or its absence, read only | Built; [its contract](#incusprojectread) | The project read that precedes `incus.project.ensure` |
| `incus.remote.read` | One remote Incus connection's TLS identity and client trust, read only | Built; [its contract](#incus-push) | Verify the pin and client before renaming any destination snapshots |
| `incus.snapshot.ensure` | One snapshot of one instance, or its absence | Built; [its contract](#incussnapshotensure) | Creating and deleting one instance snapshot. The caller stages a retake under next- and keeps the old seed |
| `incus.snapshot.rename` | Rename one instance snapshot within its instance | Built; [its contract](#incussnapshotrename) | Promote a staged snapshot during a seed retake |
| `incus.volume.ensure` | One storage volume; on `absent`, with its snapshots and backups (`with_snapshots`, feature `incus.volume.absent_snapshots`); on `present`, a missing volume taken by a rename from another of the same source (`take_from`, feature `incus.volume.ensure_take`) | Built; [the incus family](#the-incus-family) | The rest of `instance.clone`, `instance.copy_volume`, `instance.spare_volume`, their removal in `instance.destroy` |
| `incus.volume.list` | The type and name of each storage volume of one pool in one project, read only | Built; [its contract](#incusvolumelist) | The volume inventory and read-back of `instance.destroy` |
| `incus.volume.push` | One custom volume at a pinned remote | Built; [its contract](#incus-push) | The remote holder volume of `instance.seed_copy` |
| `incus.volume.read` | The state, description, configuration, users and snapshots of one Incus storage volume, read only | Built; [its contract](#incusvolumeread) | The seed take of `instance.copy_volume`, the take of `instance.spare_volume`, the volume keys of `instance.start` |
| `incus.volume.snapshot.ensure` | One snapshot of one custom storage volume, or its absence | Built; [its contract](#incusvolumesnapshotensure) | Creating and deleting one custom volume snapshot. Rename and restore are separate operations |
| `incus.volume.snapshot.rename` | One custom volume snapshot name | Built; [its contract](#incusvolumesnapshotrename) | Renaming one custom volume snapshot while preserving its creation time |
| `ipv4.address.ensure` | One IPv4 host address on an owned veth in a pinned namespace | Built | Give a private network witness its source address |
| `ipv4.route.ensure` | One owned IPv4 route on an admitted bridge or namespace veth | Built ([contract](#network-observation)) | Route a private network witness |
| `json.ensure` | Keys of one JSON file, each present with a value or absent | Built | The JSON merges of `instance.prepare` |
| `laravel.config.cache` | One existing Laravel configuration cache in a running local guest | Built | Retained release preparation |
| `laravel.config.clear` | One Laravel application's configuration cache in a running local guest | Built | The best-effort configuration clear before refreshing a guest web unit |
| `machine.boot.read` | The kernel boot id of the machine the executor runs on | Built; [its contract](#the-machine-boot-id) | The boot-id read of `fleet.reboot` |
| `machine.kernel.read` | The running kernel release of the machine | Built; [its contract](#the-machine-boot-id) | Fleet reboot assessment |
| `machine.reboot` | One reboot of that machine, once for the step reference its order carries | Built; [its contract](#the-machine-boot-id) | The reboot of `fleet.reboot` |
| `mysql.dump` | One snapshot file of one MySQL database | Built | The database copy of `instance.clone` |
| `mysql.restore` | One MySQL database replaced from a snapshot file | Built | The database install of `instance.clone` |
| `netns.ensure` | One privately owned Linux network namespace pin, present or absent | Built | Isolate a network path observation |
| `network.link.read` | One link's kind, MTU, state, addresses and routes over rtnetlink, read only | Built; [its contract](#router-network-reads) | The router profile of `node.base_inventory` |
| `nft.chain.read` | Compare the base policy and first rule of one inet chain in a guest | Built; [its contract](#one-nftables-table) | The nested app-account guard |
| `nft.counter.read` | The anonymous counters on the rules of one nftables table, read only | Built; [its contract](#one-nftables-table) | The counter reads of the model forwarder |
| `nft.ruleset.read` | One digest of the whole `nf_tables` ruleset of every family over netlink, read only | Built; [its contract](#router-network-reads) | The router profile of `node.base_inventory` |
| `nft.table.ensure` | One inet nftables table: present with its typed sets, chains and rules, or absent | Built; [its contract](#one-nftables-table) | The nftables tables of the model forwarder and the instance egress proxy |
| `package.ensure` | One Debian package at one exact version, or absent | Built; [its contract](#one-debian-package) | The pinned apt install and removal of `tool.install`, `tool.update`, `tool.remove` and `tool.converge` |
| `package.read` | Read one Debian package coordinate and hold state. | Built ([contract](#conditional-files-and-apt-observations)) | |
| `php.extensions.read` | The loaded extensions of one pinned PHP CLI in a local guest | Built ([contract](#reading-a-guest-executable)) | The PHP verification of `instance.rollback` |
| `php.version.read` | Run the nominated PHP CLI with `-v` as a non-root account in one verified guest. | Built; [its contract](#bounded-host-reads) | Check the PHP runtime for composed Instance completion |
| `phpactor.index.ensure` | Build one Phpactor index in a verified local guest, with checked `user`, `uid`, `gid` and `home`, and the account's supplementary groups. | Built | The Phpactor build of `instance.php_index` |
| `platform.read` | Host OS release and machine architecture | Built ([contract](#host-identity-and-network-checks)) | Platform check of `node.converge` |
| `posix.acl.ensure` | One entry of the access or default list of one path, or of one folder tree with `scope: tree` (feature `posix.acl.tree`), its hard-linked files with `hard_links: change` (feature `posix.acl.tree_hard_links`) | Built | The `setfacl` calls of `route.publish_site` |
| `postgres.acl.ensure` | Direct privilege of one identified PostgreSQL resource | Built | |
| `postgres.acl.read` | Direct privilege read of one identified PostgreSQL resource | Built | |
| `postgres.acl.restrict` | Converge one PUBLIC or owner privilege on an identified PostgreSQL database or schema | Built ([contract](#database-actions-bound-to-a-container-run)) | |
| `postgres.catalog.read` | The table names of one PostgreSQL database in one exact container run | Built | |
| `postgres.database.availability.read` | The OIDs and availability of selected databases in one exact container run | Built | The availability check of `instance.restore` |
| `postgres.database.create` | Create one fresh database for an OID-bound owner in an identified PostgreSQL cluster | Built ([contract](#database-actions-bound-to-a-container-run)) | |
| `postgres.database.drop` | One OID-bound PostgreSQL database in one exact container run | Built | |
| `postgres.database.guard` | Identity and blockers of one PostgreSQL database and its login owner | Built | |
| `postgres.database.journal.clear` | Matching drop-fence journal entries for admitted live databases | Built ([contract](#database-actions-bound-to-a-container-run)) | Clear stale fences before a Gateway database upgrade |
| `postgres.database.read` | Read the OID or absence of one database in an identified PostgreSQL cluster | Built ([contract](#database-actions-bound-to-a-container-run)) | |
| `postgres.dump` | One snapshot file of one PostgreSQL database | Built | The database copy of `instance.clone` |
| `postgres.login.read` | Fresh SCRAM login on one identified PostgreSQL database | Built | |
| `postgres.plain.load` | One empty PostgreSQL database loaded from a bounded plain pg_dump | Built | |
| `postgres.restore` | One PostgreSQL database replaced from a snapshot file | Built | The database install of `instance.clone` |
| `postgres.role.create` | PostgreSQL fresh role and its issued OID | Built | |
| `postgres.role.credential.ensure` | PostgreSQL SCRAM credential of one identified role | Built | |
| `postgres.role.drop` | One OID-bound PostgreSQL login role in one exact container run | Built | |
| `postgres.role.read` | One PostgreSQL role in one exact container run | Built | |
| `postgres.row.update` | One integer column of one PostgreSQL row in one exact container run | Built | |
| `postgres.schema_acl.read` | One PostgreSQL schema and its bounded relation inventory | Built | |
| `process.environment.prune` | One Process environment directory on the Node, with an optional digest to keep | Built; [its contract](#the-process-family) | Remove old environment files after a Process update or destroy |
| `program.version.read` | The version of one executable on a read-only mount in a guest, read as the admitted account | Built | The pinned server version read of `instance.server_switch` |
| `proof.noop` | Nothing: it proves the order path | Built | |
| `resolved.link.ensure` | The DNS servers, routing domains and default-route flag of one link | Built; [its contract](#one-resolved-link) | The live resolver settings of `fleet.peer_dns` |
| `resolved.query.read` | The link used by one uncached DNS lookup | Built ([contract](#host-identity-and-network-checks)) | Verify split resolution of `fleet.peer_dns` |
| `sleep` | The frozen state of one container | Built; [stays one call each](#primitives-that-span-more-than-one-file-or-call) | |
| `ssh.authorized_key.ensure` | One public key entry in an SSH authorized keys file | Built ([contract](#host-identity-and-network-checks)) | File update of `node.ssh_access_converge`; with `state: "absent"`, the key revocation of `node.remove` |
| `symlink.digest.read` | One symlink bound to the digest of its resolved file | Built ([contract](#host-identity-and-network-checks)) | CLI link check of `node.converge` |
| `symlink.publish_if_absent` | Publish one symlink at a vacant name. | Built ([contract](#conditional-files-and-apt-observations)) | |
| `systemd.guest_service.observe` | The same observation as `systemd.guest_service.read`, read only, so a plan observes it again while it runs | Built ([contract](#transient-services-in-incus-guests)) | Waiting on a `tasks.check` command |
| `systemd.guest_service.read` | Observe the invocation and exit state of one transient systemd service in an identified Incus guest | Built ([contract](#transient-services-in-incus-guests)) | Bounded guest check observation for `tasks.check` |
| `systemd.guest_service.start` | Submit one bounded transient guest service as a non-privileged account | Built ([contract](#transient-services-in-incus-guests)) | Bounded guest check start for `tasks.check` |
| `systemd.guest_service.stop` | Stop and remove one matching transient guest service invocation | Built ([contract](#transient-services-in-incus-guests)) | Bounded guest check cancellation for `tasks.check` |
| `systemd.manager.ensure` | The systemd manager on the machine: its unit files are loaded, so no unit answers `NeedDaemonReload=yes` | Built; [its contract](#the-systemd-manager) | The explicit `daemon-reload` of schedule create, schedule destroy and an instance server switch |
| `systemd.transient.exec.read` | One transient service's invocation and main process result from the systemd manager | Built. [Its contract](#transient-service-observation) | Observe an admitted transient invocation |
| `systemd.transient.exec.start` | Submit one transient service with a local profile and protected standard input | Built. [Its contract](#transient-service-start-and-stop) | Submit one transient invocation |
| `systemd.transient.exec.stop` | Stop one exact transient service invocation and verify it stopped | Built. [Its contract](#transient-service-start-and-stop) | Cancel or retire an admitted transient invocation |
| `systemd.unit.active_list` | The local system manager’s active services that match one to eight service globs | Built; [its contract](#bounded-host-reads) | Active database and analytics services of `node.base_inventory` |
| `systemd.unit.ensure` | One unit: enabled, running or stopped. `reset_failed` clears a failed unit. `try_restart` restarts only the invocation read just before the command, and a stopped unit stays stopped | Built; [its contract](#the-systemd-manager) | `process.ensure_state` for units, `schedule.ensure_timer`, the pool units of `route.publish_site`, the unit starts of `instance.t3` and `instance.fleet_ready` |
| `systemd.unit.exec_start.read` | One loaded service command and a caller-named numeric address option | Built | Conn Server rollout dry run |
| `systemd.unit.executable.read` | SHA-256 of one active service MainPID executable, bound to its systemd invocation and process | Built; [its contract](#systemdunitread-and-restart-parity) | Observer delivery verification |
| `systemd.unit.failed_list` | The local system manager’s failed units | Built; [its contract](#bounded-host-reads) | Fleet reboot assessment |
| `systemd.unit.file.converge` | Activate or retire one owned systemd unit with a guarded file revision and invocation | Built; [contract](#process-update) | `process.update` |
| `systemd.unit.read` | The load, active and boot state of one unit and its run's `InvocationID`, read only; with `replay` (feature `systemd.unit.read_replay`) its first answer [journaled](#journaled-reads) | Built; [its contract](#systemdunitread-and-restart-parity) | `process.read_instance` for units |
| `systemd.unit.restart` | One run of one unit, restarted at most once per order; with `parity` (feature `systemd.unit.restart_parity`) once per order, as `process.restart` restarts a unit | Built | `process.read_instance` and `process.restart` for units; the reload of `instance.names` |
| `systemd.unit.signal` | One run of one unit, signalled at most once per order | Built | `process.read_instance` and `process.restart` for units; the reload of `instance.names` |
| `tcp.connect.read` | One TCP handshake from an explicit local address | Built | Witness-side reachability of a single endpoint |
| `tcp.listen.read` | The listeners on one address or one port, read only, at most 32 | Built | The listening socket a caller reads before it binds |
| `tcp.send_queue.read` | Queued send bytes on one local guest TCP port | Built ([contract](#reading-a-guest-tcp-send-queue)) | The former live response drain of `instance.rollback` |
| `tls.ensure_csr` | One private key and its signing request | Built; its folder, owner, modes and certificate subject arrive in the input (feature `tls.csr_input`) | |
| `tls.leaf.retire` | One verified TLS leaf scope and its account copy | Built | |
| `ufw.ensure_rule` | One ufw rule, port or route; with the tuple fields its full tuple, owned by its exact comment (feature `ufw.ensure_rule_tuple`); receipt-fenced (feature `ufw.ensure_rule_fenced`); with a deny, a CIDR and a position (feature `ufw.ensure_rule_placed`) | Built; [its contract](#the-firewall-family) | The `ufw route allow` call inside `instance.clone`; the rule removals of `instance.destroy` |
| `ufw.rule.list` | The ufw rules whose comment starts with one prefix, or which carry no comment when the prefix is empty. Results are typed or flagged unaddressable, read only | Built; [its contract](#the-firewall-family) | The rule list of `instance.destroy` |
| `user.tty.read` | Whether one session or one tty is active, read only | Built | The session and tty a restart reads on a service's processes |
| `valkey.acl_file.create` | Exclusively publish a sealed initial Valkey ACL in an empty dedicated volume | Built | |
| `valkey.acl_file.ensure` | Publish a managed Valkey ACL and reconcile its exact live run | Built | |
| `valkey.acl_user.ensure` | One Valkey default ACL user and its persisted entry | Built | |
| `valkey.config.read` | The database count of one exact Valkey run | Built | |
| `valkey.endpoint.authenticate` | Authenticate and require PONG at one exact run’s published Valkey TCP endpoint | Built | |
| `valkey.endpoint.read` | Passwordless PING on one published Valkey TCP endpoint | Built | |
| `veth.pair.ensure` | One owned veth pair across an admitted bridge and pinned network namespace | Built | Attach a private namespace for a bridge path observation |
| `vite.node.install` | Install one exact Vite+ Node version in the nominated guest account's private store. | Built | Fetch a missing captured Process runtime during composed Instance completion |
| `vite.node.select` | Resolve the Vite+ Node version and provenance for one guest account and working directory. | Built | Resolve a captured Process's Node demand during composed Instance completion |
| `wake` | The frozen state of one container | Built; [stays one call each](#primitives-that-span-more-than-one-file-or-call) | |
| `wireguard.device.read` | The public state of one WireGuard device over generic netlink, never a private key, read only | Built; [its contract](#router-network-reads) | The router profile of `node.base_inventory` |
| `wireguard.dns_hook.ensure` | One managed WireGuard hook under its peer writer lock | Built ([contract](#host-identity-and-network-checks)) | Persistent DNS hook of `fleet.peer_dns` |
| `wireguard.key.read` | The public key of one WireGuard key file | Built ([contract](#host-identity-and-network-checks)) | Key readiness check of `node.remove` |
| `wireguard.link.read` | The administrative state and public settings of one live WireGuard interface | Built ([contract](#host-identity-and-network-checks)) | Peer DNS preflight |
| `wireguard.peers.ensure` | The public settings and peer set of one live WireGuard interface | Built ([contract](#host-identity-and-network-checks)) | Hub peer update of `node.remove` |
| `wireguard.peers.read` | The public keys and allowed IPs of one live WireGuard interface, read only | Built ([contract](#host-identity-and-network-checks)) | Independent Hub peer check of `node.remove` |

Three notes apply to every row.

| Note | Rule |
| --- | --- |
| Where it acts | The input names the machine and the user: the Node, or one Incus instance on it. An Incus primitive can also address the Incus server inside an instance. |
| Starting and removing an instance | The id-map shift belongs to `incus.instance.ensure`: its `unshift` option ([The id-map shift](#the-id-map-shift)). The ZFS dataset repair of a refused delete has [no primitive](#no-zfs-dataset-repair). |
| Programs with their own interface | ufw, Incus, Docker, Git and the Conn Server are programs on the host, so each has typed primitives. A record that only the Gateway holds has none. |

A rewrite may refine a planned primitive's input. It may not weaken the five conditions.

### Primitives that span more than one file or call

These primitives hold work that splitting would break. Each names one resource, and each takes explicit input once its rewrite lands.

| Primitive | What it holds together | Why it stays one call |
| --- | --- | --- |
| `config.apply` | The files with the digest each must still hold, their validators from a fixed list (Caddy, PHP-FPM, dnsmasq, sudoers), the units to reload or restart, and a lock path | It holds the lock from the first check to the reload and restores the old files on failure. Separate steps would let two Operations interleave. |
| `sleep`, `wake`, `discard` | A container's frozen state, its memory plan and its marker | A wake runs inside a visitor's request and holds that state under one lock ([The wake inside the request](#the-wake-inside-the-request)). |
| `conn.session.issue`, `conn.pairing.issue` | The call to the Conn Server and the sealing of its answer | The answer is sealed to the Gateway's key on the Node, so a token never travels in a readable receipt. |
| `conn.guest_project.inspect` | One guest project observation and its database incarnation witness | The same guest and server identity must enclose session acquisition, the witness write, the observation and session revocation. |
| `conn.guest_thread.send`, `conn.guest_thread.read` | One first message in one guest thread | The same incarnation fences session acquisition, the send or acceptance read, and session revocation. |

### Add a primitive

Compose the Operation from the catalogue first. Add a primitive only for a resource that the catalogue lacks.

1. Write the Operation's steps as a flow in the Gateway from existing primitives, and update the command's chart in the same pull request.
2. For a missing resource, add one primitive with a typed input, a result bound and a row in the catalogue.
3. State in the pull request which resource it is and how the primitive meets the five conditions.
4. Never add a primitive for an Operation, for one step of one Operation, or to port a Swamp phase or script as a whole.

`bin/check-executor-actions` holds the catalogue and the code together. Every action in the Rust enum has a row marked Built, or a line in `docs/reference/executor-actions-predating.txt` until its rewrite deletes it. That list only shrinks: CI fails a line that the base commit lacks.

The Gateway's `ExecutorOrderSigner::Actions`, as PHP reads it, must name exactly the actions of the `actions!` table. The check also refuses a table line it cannot read, a table or catalogue out of name order, and a catalogue row that names more than one primitive. The Rust test `every_generated_list_matches_the_table_rows` compares `Action::ALL`, the names, their parse and each property with the table's rows. The check also fails a new action whose name starts with an Orbit concept, such as `instance` or `route`.

#### Where a new action goes

Each list of actions holds one entry per line in wire-name order, ending in its separator, so two pull requests that add actions in different places of that order insert separate lines and merge without a conflict. Two additions that sort into the same gap, between the same two neighbours, still conflict; the second to merge places its line beside the first. The enum, `Action::ALL`, the wire name, its parse, the family, the target kind and the five flags all come from the action's one line in the `actions!` table.

| Place | The one line to insert |
| --- | --- |
| The `actions!` table in `apps/agent/crates/executor-core/src/action.rs` | `Variant = "wire.name", Family, Target;` under its doc comment, with its flags after the target: `fenced`, `read_only`, `issues_once`, `at_most_once`, `once_per_order` |
| The dispatch in `apps/agent/crates/executor/src/lib.rs` | `Action::Variant => family(order, crate::primitive, answer),` in `Families::run`, which names each action's own primitive |
| `ExecutorOrderSigner::Actions` in the Gateway | `'wire.name',` |
| The catalogue above | Its own row, marked Built |
| `NodeExecutorInput::RoleFamilies` (or `LinuxFamilies` for a family every managed Linux Node needs) and `FamilySince` | Only for a new family: `'family',` under each role that enables it, and `'family' => 'x.y.z',` |

A new primitive ships in an agent release and reaches a Node through the pin. A flow that uses only existing primitives ships in a Gateway release alone.

#### No Orbit literal

`bin/check-executor-actions` also holds the executor's Rust to [explicit input](#what-a-primitive-may-be). A string literal in an executor crate's production code holds no Orbit word in any case or spelling, such as `orbit:`, `orbit-`, `/etc/orbit` or `ORBIT_`, no Instance or Node name such as `instance-{id}`, `app-instance-` or `node-{id}`, and no Gateway API path under `/api/v1/`. The check reads both the literal's source text and its decoded value, so `"\nORBIT_NODE="` counts.

The literal check follows ownership. The `orbit-executor*` crates implement host primitives and take resource names from signed orders. The shared transport crate, `orbit-nats`, defines the NATS subjects, streams, buckets and event names that peers must agree on. Its wire names, including `orbit.*`, fall outside the executor scan.

It reads every Rust file of every `orbit-executor` crate, `build.rs` and modules that `#[path]` loads from elsewhere included, except the `instance` crate of the predating actions and the crate's `tests/`, `benches/` and `examples/`. It skips comments, doc comments, and test items with their children only. A test item is an item under `#[test]`, `#[tokio::test(...)]`, or a cfg that holds only in a test build, such as `cfg(test)` or `cfg(all(test, unix))`. A module whose inner attribute is `#![cfg(test)]` is one too, and so are the files of a test module, by name or `#[path]`, with their child modules. A test may name Orbit's paths; its production siblings may not.

A legitimate word, such as the `orbit-agent` binary in the usage text, has one line with its reason in `docs/reference/executor-literals-allowed.txt`. It allows that exact whitespace-separated word only, so `/etc/orbit-agent/settings` is not allowed. A literal from before the check has one line, its file, the literal's word and how many times the file holds it, in `docs/reference/executor-literals-predating.txt`. That list only shrinks, as the list of predating actions does: a new line, a higher count, one more occurrence in the file, and a line or count above what the code holds all fail. Take a new name or path from the order instead.

## The machine bus

The executor uses `orbit-nats` for validated identifiers, signed payloads, pinned keys, sealed output, receipts and bus names. The executor owns action admission and journal recovery. [ADR 0275](/decisions/0275-share-nats-types-and-events-in-orbit-nats) describes how Conn will consume the shared contracts.

When `/etc/orbit/executor/nats.json` is present, `orbit-executor serve` also connects to the [Gateway engine](/reference/gateway-engine) NATS JetStream bus without credentials (admitted by WireGuard IP and guarded by `orbit_bus_guard` nftables so only `root` can connect).

On the bus, the executor reports `{actions, node_targets, features, version, clock_synchronized}` to `$KV.NODES.n<id>` every minute (`features` declares optional action inputs, [one table per family](#features)) and pulls orders from durable consumer `node-<id>` on `ORDERS` (2 slots per CPU, clamped to 2–8). For each order, it verifies signatures and journal rules identically to the socket and fetches referenced blobs from `KV_CONTENT` into `/var/lib/orbit/executor/blobs` with SHA-256 checks. While running, it sends progress acknowledgements every 2 seconds, publishes the receipt on `orbit.receipts.<id>`, and acknowledges the order only after JetStream stores the receipt.

### Features

A feature names an optional input that an action takes. An older executor refuses an input it does not know, so the Gateway sends one only to a Node that reports its feature. Each family's crate registers its features in one function, each under its block of the report; the report gathers them block by block, so its order stays fixed (`FEATURES` in `apps/agent/crates/executor/src/bus.rs`). Each family's section lists them in its own table: [proof](#features-of-the-proof-family), [dns](#features-of-the-dns-family), [power](#features-of-the-power-family), [route](#features-of-the-route-family), [firewall](#features-of-the-firewall-family), [host](#features-of-the-host-family), [git](#features-of-the-git-family), [incus](#features-of-the-incus-family), [docker](#features-of-the-docker-family), [instance](#features-of-the-instance-family) and [process](#features-of-the-process-family).

A new feature is one line in its family's function, one line in its family's block of `BLOCKS`, and one row in its family's table. `BLOCKS` is a test list in `apps/agent/crates/executor/src/bus.rs`. So two pull requests that add features to different families touch no shared line. A test builds the report's expected text at test time from the action table and `BLOCKS`. It compares the report with that text byte for byte, with sorted keys and with `preserve_order`, so no fixture of the report is committed.

### Action primitives

The executor implements these action families today. Only `proof.noop` meets the [five conditions](#what-a-primitive-may-be) in full. `ufw.ensure_rule` meets them except that its Rust code holds Orbit's rule order and comment prefix, because it places a rule from the table it reads in the same call. The power actions are a [named exception](#primitives-that-span-more-than-one-file-or-call). Every other action in this table and in the two family tables below predates the rule and is replaced through the [rewrite list](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats#actions-that-predate-the-rule). No new action follows their shape.

| Primitive | Family | Behavior |
| --- | --- | --- |
| `proof.noop` | `proof` | No-op diagnostic targeting the Node |
| `sleep`, `wake`, `discard` | `power` | Signed container freeze, memory restore/unfreeze, and plan cleanup |
| `firewall.policy.apply`, `firewall.policy.confirm`, `firewall.policy.read` | `firewall` | A Node's whole policy as one nftables table over netlink; pending, confirm and rollback; read-back |
| `ufw.ensure_rule` | `firewall` | Idempotent UFW rule add/remove with post-change table verification |
| `ufw.rule.list` | `firewall` | Reads the added rules under one comment prefix as typed rules; changes nothing |
| `tls.ensure_csr` | `route` | Creates the RSA 2048 key once and returns a CSR (`output`) for a domain, in-process (rcgen); folder, owner, modes and subject come from the input |
| `tls.leaf.retire` | `host` | Verifies one certificate scope and its account copy before retiring them under the configuration lock |

The `route` family holds `tls.ensure_csr` alone, and the `dns` family no action: a Route's files and a VPN Node's private DNS records and catalog are placed by the host family's primitives, which the Gateway composes. `route.publish_site`, `route.withdraw_site` and `dns.publish_records` were deleted; an Operation bound before that release fails a step that still names one with its chart step's code (`Engine::retire`).

### The proof family

The `proof` family holds `proof.noop` ([The proof Operation](#the-proof-operation)).

#### Features of the proof family

An executor with the `proof` family reports no feature ([Features](#features)). A feature it gains is one row of this table.

| Feature | Action | Input it admits |
| --- | --- | --- |

### The dns family

The `dns` family holds no action: a VPN Node's private DNS records are placed by the host family's primitives ([Action primitives](#action-primitives)).

#### Features of the dns family

An executor with the `dns` family reports no feature ([Features](#features)). A feature it gains is one row of this table.

| Feature | Action | Input it admits |
| --- | --- | --- |

### The power family

The `power` family holds `sleep`, `wake` and `discard` ([Rust sleep and discard](#rust-sleep-and-discard), [Rust wake](#rust-wake)).

#### Features of the power family

An executor with the `power` family reports these features (`orbit_executor_power::features`; [Features](#features)). One row per feature, in the report's order.

| Feature | Action | Input it admits |
| --- | --- | --- |
| `discard.fenced` | `discard` | A receipt-fenced discard |
| `discard.legacy` | `discard` | `legacy: true`: the legacy power helper's discard runs first |

### The route family

The `route` family holds `tls.ensure_csr` alone ([The catalogue](#the-catalogue)).

#### Features of the route family

An executor with the `route` family reports these features (`orbit_executor_route::features`; [Features](#features)). One row per feature, in the report's order.

| Feature | Action | Input it admits |
| --- | --- | --- |
| `tls.csr_input` | `tls.ensure_csr` | The folder, owner, modes and subject in the input |

### The firewall family

[`node:add`](/reference/node-provisioning) installs and enables ufw on every managed Linux Node. Enabling the `firewall` family makes the actions shipped in that delivery available. Before admitting work that lists rules, the Gateway checks that the target executor reports `ufw.rule.list`. Before admitting a firewall write (`firewall:allow`, `firewall:deny`, `firewall:remove`), it requires a current report that lists `ufw.ensure_rule` and otherwise answers `409 firewall.executor_unavailable` with `details.reason` `no_report` or `unsupported`; there is no Swamp fallback ([firewall errors](/cli/firewall#error-codes)).

| Action | Minimum agent |
| --- | --- |
| `ufw.ensure_rule` | `0.16.0` |
| `ufw.rule.list` | `0.53.0` |
| `firewall.policy.apply`, `firewall.policy.confirm`, `firewall.policy.read` | The first release after `0.56.0` (phase 1 branch) |

`ufw.ensure_rule` has two forms. An input that names any tuple field (`route`, `interface_in`, `interface_out`, `destination` or `position`) takes the exact form.

| Input | Form |
| --- | --- |
| No tuple field; `comment` `orbit` or `orbit <text>` | The port rule `allow\|deny in proto <protocol> from <source> to any port <port>`, matched by its tuple in `ufw status numbered` and placed by Orbit's rule order. It refuses an inactive ufw. |
| A tuple field | The exact form: the full tuple, owned by its exact `comment` (feature `ufw.ensure_rule_tuple`) |

The exact form's `comment` and the list's `comment_prefix` come wholly from the order. The Rust code holds no owner prefix. Both follow one grammar, so that ufw reads them as plain data:

| Rule | Why |
| --- | --- |
| 1 to 255 bytes | ufw sets no comment limit of its own; 255 is the limit of iptables' comment match |
| Only letters, digits, `.`, `_`, `:`, `/` and `-` | One token, with no space, quote, `#` or newline |
| No leading `-` | ufw reads `--rootdir=`, `--datadir=` and its other flags before the rule |
| Not one of ufw 0.36.2's command words or rule keywords, in any case | ufw reads `log`, `in`, `out`, `delete` and the like as syntax even in a comment's argv element; `UFW_WORDS` in `crates/firewall/src/owned.rs` lists them from ufw's `frontend.py` and `parser.py` |

Main's and the Gateway's comments, `orbit:instance-<id>-<suffix>`, follow it. The Gateway sends `orbit:instance-<id>-` as the prefix and `orbit:instance-<id>-<suffix>` as the comment.

The exact form writes and deletes one shape, the one Orbit's rules take. Each new field may be left out, but never sent as `null`. So the positional inputs of six and seven values read as before.

| Field | Value |
| --- | --- |
| `action` | `allow`, or `deny` on a rule that is not `route` |
| `route` | `true` for a `ufw route` rule; `false` when left out |
| `interface_in` | `in on <interface>`, an exact name |
| `interface_out` | `out on <interface>`, on a route rule that has `interface_in` |
| `source`, `destination` | `any`, one canonical IPv4 or IPv6 address, or one canonical CIDR; `destination` is `any` when left out |
| `port`, `protocol` | One port with `tcp` or `udp`. Both can be `any` for the IPv4 interface rule described below. |
| `position` | The 1-based place in `ufw status numbered`. An expanded application profile is one number. Left out, the rule is appended and not moved |

Any other field or value refuses `firewall.input_invalid` before any read or write. That covers a port range or list, an action other than `allow` or `deny`, another protocol, a log, a direction, an application and `retain`. A CIDR that is not the canonical network, a position of `0`, a position on a `route` rule, and a position on a rule from and to anywhere are refused the same way.

The `ufw.ensure_rule_interface_ipv4_any` capability admits `port: "any"` and `protocol: "any"` together on an exact inbound rule with a named interface and a specific IPv4 destination address. The source can be `any`, a canonical IPv4 address or a canonical IPv4 CIDR. The primitive omits the `port` and `proto` clauses and checks ownership against the stored IPv4 record. `ufw.rule.list` returns the record as an exact tuple. Require this capability on the serving Node before signing an order with these values.

#### The nftables policy

Phase 1 moves the Node firewall from ufw to one nftables table that the Gateway owns whole ([decision](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats)). The executor talks to `nf_tables` over raw netlink, from its own small encoder in `crates/firewall/src/{nl,nft,kernel}.rs`, written from the kernel UAPI headers. No `nft`, `ufw` or Python program runs on this path. Until a Node is migrated, these actions change nothing on it.

`firewall.policy.apply` takes the whole policy. A Node's policy outgrows an order's 4096 bytes, so the Gateway sends it as a blob: the input is `{"blob": {"sha256": …}}`, and the blob is the policy's JSON. The executor fetches and checks it like any other blob, and a blob that is not a policy refuses `firewall.input_invalid`. Every field is required unless the table says otherwise, and `null` is refused like an unknown field (`firewall.input_invalid`).

| Field | Value |
| --- | --- |
| `table` | The `inet` table the policy owns, such as `orbit_firewall`: a lower-case letter, then lower-case letters, digits and `_`, at most 32 bytes. Another name than the Node's refuses `firewall.table_conflict`. |
| `generation` | A positive number that grows with every policy the Gateway computes for the Node ([generations](#policy-generations)) |
| `mode` | `enforce` or `shadow` (below) |
| `confirm_seconds` | Optional, 5 to 900. The policy is pending until `firewall.policy.confirm` names its generation within that time. |
| `wireguard_interface` | The interface SSH is allowed on, and whose kernel listen port is opened |
| `wireguard_ports` | Optional, up to 8 more `WireGuard` ports to open, such as the hub's |
| `input`, `forward` | The Gateway's rules for each hook, in their final order, at most 1024 each |

A rule has a `comment` (1 to 96 printable bytes, no `"` or `\`; `nft list` shows it), an `action` (`accept` or `drop`), and optional matches; a match left out matches anything:

| Match | Value |
| --- | --- |
| `family` | `ip` or `ip6`, for a rule without addresses that must match one family only, such as DHCP on a bridge |
| `iifname`, `oifname` | An interface, 1 to 15 bytes of letters, digits, `_`, `.` and `-`; a trailing `*` matches a prefix such as `br-*`. `oifname` only in `forward`. |
| `not_iifname`, `not_oifname` | Interfaces the rule does not match, such as Docker's bridges for hairpin traffic; at most 8 together |
| `saddr`, `daddr` | One address or a canonical CIDR; both of one family |
| `protocol` | `tcp` or `udp`; needed for ports |
| `sport`, `dport` | A port or a range `first:last` |
| `original` | `forward` only: `{protocol, dport, saddr?}` of the connection before DNAT. It matches only DNATed connections, so a deny names a container's published port as the client used it. |

##### Policy generations

| Generation compared with the Node's newest | Answer |
| --- | --- |
| Older | `firewall.generation_stale` |
| The same, another policy | `firewall.generation_conflict` |
| The same, the same policy, already live | `0`, nothing changes |
| Newer | The table is replaced (`1`) |

The executor renders one table:

| | Enforce | Shadow |
| --- | --- | --- |
| `input` chain | Priority `filter` (0), policy drop | Priority `filter + 5`, policy accept |
| `forward` chain | Priority `filter - 1`, policy drop. It runs before Docker's iptables chains and incus: a drop is final, an accept only passes the packet on. | Priority `filter + 5`, policy accept |
| A `drop` rule | Drops | Jumps to `would_drop_<chain>`, which counts the packet, records `iifname . saddr . l4proto . dport` in a dynamic set (4096 entries, one day each), logs it at most 10 a minute with the prefix `firewall would-drop: `, and accepts |
| The end of a chain | The policy drops | The same would-drop record |

Before the Gateway's rules, the executor puts a lockout floor that no rule can precede. It is a floor, not a policy: everything else, `WireGuard` member trust included, is the Gateway's.

| Chain | Floor, in order (comment `floor:<name>`) |
| --- | --- |
| `input` | Loopback, established and related, invalid dropped, the ICMP and `ICMPv6` types below, the DHCP and `DHCPv6` clients, SSH on `wireguard_interface`, the `WireGuard` ports |
| `forward` | Established and related, invalid dropped |

In detail:

- ICMP types 3, 8, 11 and 12.
- `ICMPv6` types 1 to 4, 128, 130 to 137 (MLD, neighbour discovery, redirect) and 143.
- The DHCP client: UDP from port 67 to 68.
- The `DHCPv6` client: UDP from port 547 to 546, from `fe80::/10`.
- SSH: TCP 22 on `wireguard_interface` only, never on another interface.
- Each `WireGuard` port: UDP.

The `WireGuard` ports are the interface's listen port, which the executor reads from the kernel over generic netlink, with `wireguard_ports` added. An `enforce` policy whose interface has no kernel listen port is refused with `firewall.wireguard_port_unknown`: its floor would open no `WireGuard` port and allow SSH on an interface that does not exist. A `shadow` policy drops nothing, so it may load. At executor start, a table rendered without the interface's current kernel port is rendered again.

The batch is atomic: begin, add the table (a no-op when it exists), delete it, add it with its sets, chains and rules, end. The kernel applies all of it or none, and a refused batch leaves the old table as it was (`firewall.apply_failed`). Established connections survive a replace. The table's comment, `generation=<n> mode=<mode> sha256=<hash of the policy>`, is how the executor reads the policy back (`firewall.verify_failed` when it differs after a load); rule comments name each rule. It never decodes expressions.

Files in `/var/lib/orbit/executor/firewall` (beside the journal):

| File | Holds |
| --- | --- |
| `applied.json` | The last policy applied without a confirm, or confirmed, and the ports it was rendered with |
| `pending.json` | A policy applied with `confirm_seconds` and its deadline |
| `rolled-back.json` | The last rollback: the generation, the generation restored (0 when the table was removed), `confirm_expired`, `executor_restart` or `boot`, and when |
| `floor.json` | The table, interface and ports of the last apply, for the boot fallback |
| `status.json` | The state the agent reports: `absent`, `applied`, `pending`, `rolled_back`, `fallback` or `drift`, the generations, the would-drop count and whether ufw's chains are loaded |

A pending policy rolls back to `applied.json`. Without one, a ufw Node loses the table, since ufw is still its firewall, and an `nft` Node gets the floor alone with both chains' policy drop, never no firewall. It rolls back:

- at its deadline, checked every second by the executor;
- when the executor starts and finds it pending, because the confirm was sent to the old process;
- at boot.

`firewall.policy.confirm` takes `{"generation": n}`. It answers `1` when it promotes the pending policy, `0` when that generation is already applied, `firewall.confirm_expired` when it was rolled back, and `firewall.confirm_unknown` otherwise. The Gateway confirms only after a new connection works: a fresh TCP connection to SSH over `WireGuard` and a new executor connection (phase 1, PR 1b).

At executor start, a table that differs from `applied.json` is reloaded. At boot, a unit that the Gateway installs with the migration runs `orbit-agent execute firewall-restore <table> <interface> <port>` after `nftables.service` (whose `/etc/nftables.conf` flushes the ruleset) and before the network. It drops a pending policy and loads `applied.json`. On an `nft` Node without one, it loads the floor alone with both chains' policy drop, so forwarding stops but SSH over `WireGuard` stays open.

`firewall.policy.read` answers `{"status": {...}, "live": {"mode", "hash", "rules": {"input": [...], "forward": [...]}}, "would_drop": {"packets", "flow_count", "flows": [...]}}`, with at most 256 flows, each `{chain, iifname, saddr, protocol, dport}` (`dport` 0 for a protocol without ports).

The Node's backend flag is `/etc/orbit/firewall-backend`. The migration writes `nft` there after it disables ufw. Then the executor refuses `ufw.ensure_rule` with `firewall.backend_nft`, the locked ufw frontend (`swamp/ansible/files/node-ufw.py`) refuses every command but a read, `enable` included, and the Gateway's bootstrap (`gateway-swamp.yml`) neither adds ufw rules nor enables ufw. Until then ufw stays the Node's firewall and these actions are inert.

#### Placing one rule

An executor reports `ufw.ensure_rule_placed` when it accepts `deny`, a CIDR and `position` on the exact form. An older executor refuses `position` as a field it does not know, and refuses `deny` and a CIDR as a rule it does not write.

An executor that reports `ufw.ensure_rule_untagged_input` also accepts an empty `comment` on the exact form for an inbound TCP allow from a single IPv4 address to `any`. Supply `route: false` and omit interfaces and position. The primitive refuses a tagged rule with the same traffic as `firewall.rule_foreign`.

The order names the interface, the CIDR, the action and the position. The primitive builds `ufw insert` or an append from those fields and the fixed words `in`, `on`, `from`, `to`, `port`, `proto` and `comment`. It takes no command string. One rule stays one resource: an ordered pair is two rules, each with its own position.

`ufw status numbered` lists every IPv4 rule, then every IPv6 rule. An application profile that expands to several protocol and port tuples is one number, the way ufw's `get_rules_count` counts stored tuples. A position names that number, so a rule from and to anywhere, which has one record per family, takes no position. Position `1` on an empty family appends, which is where ufw places the first rule of that family.

A later place among the family's rules is `ufw insert`. The number is the stored position ufw 0.36.2's `set_rule` walks, and the read-back checks the logical number. Each extra stored tuple of an expanded profile adds one to that stored position.

The frontend calls `get_rules_count` before `set_rule`. It refuses a position past the logical IPv4 count plus the logical IPv6 count. With IPv6 in use, an IPv4 position past the IPv4 count is refused as well. A stored position the frontend refuses is not sent.

With a two-tuple profile and then two ordinary rules, the list has three logical rules. Logical place 3 needs stored position 4, and the frontend refuses 4. That place is `firewall.input_invalid` before any change. `insert 3` in that list lands at logical place 2.

With a two-tuple profile and then three ordinary rules, the logical count is 4. Logical place 3 is `insert 4`, which the frontend admits. The backend steps past a later tuple that repeats the application key of destination, source and application names.

The next place after a family's rules appends, at the end of that family. A rule already at its logical number is left alone.

An appended IPv4 rule lands at the end of the IPv4 rules, ahead of the IPv6 rules. An appended IPv6 rule lands at the end. The IPv6 numbers follow the logical IPv4 count, which skips a repeated application tuple. A repeat changes nothing.

A rule at another number is deleted by its specification and inserted at that admitted position. The read-back checks the logical number. The delete runs only when the previous place is also a position the frontend would admit on the list without the rule. An unreachable new place or an unreachable restore refuses `firewall.input_invalid` before the delete.

An absent rule is deleted by its specification wherever it sits. The executor checks the stored tuple before deleting an IPv4 interface rule for any port and protocol, or an untagged input rule. For either form it omits the `comment` argument from the delete command. A failed `ufw` change stops. Every other rule stays where it was.

When the insert fails after that delete, the primitive inserts the previous place again and reads the records back. When the records match the original order, the original failure is returned. When they differ, the result is `firewall.verify_failed`.

A logical place `set_rule` cannot reach refuses `firewall.input_invalid` before any change, and so does a place the frontend would not admit. Two application rules that share a destination, source and application name, and differ by port, leave the place between them unreachable.

#### Records the exact form reads

The exact form reads ufw's own records: the `### tuple ###` lines of `/etc/ufw/user.rules` and `/etc/ufw/user6.rules`. ufw keeps them whether or not the firewall is active. They hold each family apart and each comment hex-encoded, so a comment over several lines is read whole. The rule's own record matches it in traffic, action, log and comment.

ufw keeps one rule per traffic tuple and family. An add that differs only in action, log or comment replaces that rule. The next executor pin adds the ownership comment to the delete. The pinned 0.56.0 executor checks the comment at inventory time and deletes by traffic specification. Another record with the rule's traffic refuses `firewall.rule_foreign` before any change, for `present` and `absent` alike. A route rule and a plain rule are different traffic: the delete of one leaves the other.

| Ensure | Families | Change |
| --- | --- | --- |
| `present` | The address's or the CIDR's family. A rule from and to anywhere needs both where ufw uses IPv6. | Adds each needed family's missing record, or places that one record at `position`: `ufw [insert <n>] [route] <spec> comment <comment>`. Refuses an inactive ufw. |
| `absent` | Each family ufw manages that still holds the rule's record | Deletes each one: `ufw --force [route] delete <spec> comment <comment>`, on an active or an inactive ufw. A lone half goes alone. |

ufw uses IPv6 as its backend's `use_ipv6` decides: its `IPV6` setting is `yes`, read from `/etc/default/ufw` and `/etc/ufw/ufw.conf` as ufw reads it, and `/proc/sys/net/ipv6` exists. Where it does not, ufw manages IPv4 alone and does not read `user6.rules`, and neither does the primitive. So after `IPV6=no`, `absent` deletes the IPv4 half and is done, as `ufw delete` is. `ufw.rule.list` then answers no entry for that rule.

Addresses compare as parsed values, not as text: ufw keeps the IPv6 address `::c000:201` as `::192.0.2.1`, and both are one address to the ownership check, the read-back and the list. A CIDR compares as its canonical network text, the network address and the prefix.

A rule from and to anywhere writes `any` as `0.0.0.0/0` or `::/0`, so each family's record is added and deleted on its own. Each answers one change per family and reads the records back: `firewall.verify_failed` or `firewall.remove_verify_failed`.

#### Listing the rules under a prefix

`ufw.rule.list` takes `comment_prefix`, in a comment's shape. In `orbit:instance-12-`, the trailing `-` keeps `orbit:instance-120-` out. It is read-only: no journal record and no target lock. It answers `{"rules": [...]}` in ufw's order, one entry for both families of a rule. The `ufw.rule.list_untagged` feature accepts an empty prefix to read only rules that have no comment.

| Rule under the prefix | Entry |
| --- | --- |
| In the exact form's shape | Its input without `ensure`; the Gateway sends it back with `ensure: absent` |
| Another shape, or a comment that is not exact, such as one over two lines | `{"unaddressable": true, "comment": <comment>}`; the primitive never deletes it |

More than 256 rules, or an answer over the reply bound, refuses `firewall.output_too_large`.

`ufw.ensure_rule` is receipt-fenced (feature `ufw.ensure_rule_fenced`). An order that expires before its target lock settles nothing, and its result goes back only after its `done` record.

#### Features of the firewall family

An executor with the `firewall` family reports these features (`orbit_executor_firewall::features`; [Features](#features)). One row per feature, in the report's order.

| Feature | Action | Input it admits |
| --- | --- | --- |
| `ufw.ensure_rule_tuple` | `ufw.ensure_rule` | A rule's tuple, owned by its exact comment |
| `ufw.ensure_rule_fenced` | `ufw.ensure_rule` | A receipt-fenced rule |
| `ufw.ensure_rule_placed` | `ufw.ensure_rule` | A deny, a canonical CIDR and a position |
| `ufw.ensure_rule_interface_ipv4_any` | `ufw.ensure_rule` | A named inbound interface and IPv4 destination with any port and protocol |
| `ufw.ensure_rule_untagged_input` | `ufw.ensure_rule` | An exact inbound TCP allow with an empty comment |

### The host family

The `host` family (`crates/host`) holds the host-resource primitives of the [catalogue](#the-catalogue). App-dev and vpn enable it from agent 0.36.0 (`NodeExecutorInput::FamilySince`), because the Route steps run there. `route.create`'s, `route.destroy`'s and `route.update`'s flows compose them; `route.create` composes Caddy's access as `posix.acl.ensure` tree orders on a Node that reports `posix.acl.tree`, `posix.acl.tree_options` and `posix.acl.tree_hard_links` ([gateway engine](/reference/gateway-engine#routecreate)). The Route rewrite moves `route.create`, `route.destroy` and `route.update` onto them ([ADR 0271](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats#actions-that-predate-the-rule)).

Each targets the Node; `file.ensure`, `file.read`, `account.read`, `file.line.ensure`, `json.ensure` and `dotenv.ensure` may instead act inside one Incus instance on it ([Inside an instance](#inside-an-instance)), and `systemd.unit.read` and `systemd.unit.restart` may act on a unit inside one ([A unit inside an instance](#a-unit-inside-an-instance)). The Gateway sends every path, owner, mode, unit, lock and digest. Content arrives as a blob whose bytes must hash to its SHA-256 reference.

| Primitive | Input | Work |
| --- | --- | --- |
| `file.ensure` | `state` `file`, `metadata`, `directory`, `link` or `absent`, with path, owner and mode; a file takes exactly one of `content` (a blob) and `source_path` (an absolute path on the Node), and may carry `from_sha256`; with `source_path` it may carry `source_sha256` | Writes a changed file beside its final name and moves it in place, repairs owner and mode, and reads it back |
| `archive.pack` | `source`, `archive`, `format` of `tar` or `tar.gz`, and `mode` | Packs the directory into the archive file and answers its digest, entry count and changes. See [An archive](#an-archive). |
| `archive.member.read` | `archive`, `sha256`, and exact relative `member` | Verifies the pinned gzip tar archive and returns `{"member", "sha256"}` for one regular member. See [An archive](#an-archive). |
| `archive.unpack` | `archive`, `sha256`, `destination`, and `format` of `tar` or `tar.gz` | Checks the digest, then unpacks into the destination, or answers 0 when that tree is already there. See [An archive](#an-archive). |
| `file.line.ensure` | Path, `state` `present` or `absent`, exactly one of `line` (with an optional `key`, `existing` or `first_key`), `key` alone when absent, and `block`; optional `from_sha256` and `at` (feature `file.line.ensure_at`) | See [One line of a file](#one-line-of-a-file). |
| `dotenv.ensure` | Path, the user who must own the file, and key/value pairs; optionally `at` (feature `dotenv.ensure_at`) | Replaces each named key and copies a value as text. See below. |
| `json.ensure` | Path, owner and mode, and `keys`: each a `pointer` with `state` `present` and a `value`, or `absent`; optionally `at` (feature `json.ensure_at`) | Sets or removes each key, writes a changed file as `file.ensure` does, and reads it back. See below. |
| `laravel.config.cache` | Guest `at`, or without `at` on the Node (feature `laravel.config.cache_node`), absolute `application` and `php` paths, non-root `user`, and `timeout_seconds` from 1 to 120 | Refreshes an existing `bootstrap/cache/config.php` with `artisan config:cache --no-interaction` as that account. A missing cache returns zero changes. An unsuccessful refresh fails with `laravel.config_cache_failed`. |
| `laravel.config.clear` | Guest `at`, absolute `application` and `php` paths, non-root `user`, and `timeout_seconds` from 1 to 30 | Runs `artisan config:clear` as that account with its supplementary groups. Skips missing executables or artisan files. Reports zero changes and omits command output. |

A guest `at.identity` supplies the Incus UUID and `last_used_at` captured at admission. Guarded file, dotenv and account reads verify that identity through Incus REST and use the pinned guest root. Mail's guest systemd orders use fixed `systemctl` over the Incus exec API. Host systemd orders use D-Bus. For a pinned guest, `laravel.config.clear` checks the paths through the guest root and uses fixed `runuser` over Incus exec to start Artisan with the verified account’s supplementary groups.

| `machine.boot.read` | No fields | Reads `/proc/sys/kernel/random/boot_id` and answers `{"boot_id"}`. Changes nothing. See [The machine boot id](#the-machine-boot-id). |
| `machine.kernel.read` | No fields | Reads `/proc/sys/kernel/osrelease` and answers `{"release"}`. Changes nothing. |
| `machine.reboot` | `marker`, one absolute path | Writes the order's `operation` value and the current boot id, syncs that file, then runs `/usr/bin/systemctl reboot` once for that step. See [The machine boot id](#the-machine-boot-id). |
| `mysql.dump` | The session fields, `server`, `connection`, `database` and `path` | Writes one snapshot of that database and answers its digest and size. See [Databases](#databases). |
| `mysql.restore` | The session fields, `server`, `connection`, `database`, `source`, `path` and `sha256` | Replaces that database after the digest, engine, server, connection and source match. See [Databases](#databases). |
| `netns.ensure` | Absolute pin path, owner, state and optional prior identity | Claims or removes one owned namespace pin. See [Network observation](#network-observation). |
| `network.link.read` | `interface` | Returns `{"state": "absent"}`, or `present` with `kind`, `mtu`, `up`, sorted `addresses` and the sorted `routes` whose output is the link, from every table. See [Router network reads](#router-network-reads). |
| `nft.chain.read` | Guest `at`, inet `table`, `chain`, and the expected numeric `base` and `first_rule` lines | Reports `{"matched":true}` only when both lines match in order. Other rule text stays on the Node. |
| `nft.counter.read` | `family` `inet` and `table` | Reads the anonymous counters of that table and answers `{"counters": [{"chain", "rule", "packets", "bytes"}]}`. See [One nftables table](#one-nftables-table). |
| `nft.ruleset.read` | No input | Returns `sha256`, and the counts of `tables`, `chains`, `rules`, `sets` and `elements`. See [Router network reads](#router-network-reads). |
| `nft.table.ensure` | `family` `inet`, `table`, and `state` `present` or `absent`. Present adds `chains` and may add `sets` | Converges that one table, or deletes it. A repeat answers `0`. See [One nftables table](#one-nftables-table). |
| `package.ensure` | `package`, and `state` `present` with one `version` or `absent` | Reads the installed version with `dpkg-query`, installs or removes only that package, and reads it back. See [One Debian package](#one-debian-package). |
| `posix.acl.ensure` | One absolute path; exactly one of `user` and `group`; `rwx` permissions, where `X` is search on folders and executables; `default`; `optional`; `scope` `path` (the default) or `tree`; `mask` `widen` (the default), `keep` or `recalculate`; and, with `tree` only, `mask` `keep`, `owner`, `walk` `{special_files}` and `hard_links` `skip` or `change` (see the features below) | Reads each list through the path's own descriptor and sets the entry only where it or the mask differs. With `path`, nothing below the path changes. Answers `{changes, skipped_mounts, skipped_hard_links}`; `tree` adds `{skipped_links, skipped_special_files, skipped_foreign_owner, skipped_inaccessible, skipped_unreachable, skipped}`. |
| `postgres.dump` | The session fields, `server`, `connection`, `database` and `path` | Writes one snapshot of that database and answers its digest and size. See [Databases](#databases). |
| `postgres.restore` | The session fields, `server`, `connection`, `database`, `source`, `path` and `sha256` | Replaces that database after the digest, engine, server, connection and source match. See [Databases](#databases). |
| `program.version.read` | Guest `at`, `trusted_root`, executable `path`, account `home`, `uid`, `gid`, and `budget_seconds` from 1 to 30 | Runs `--version` as that account from the verified read-only mount. Returns one version line, up to 512 bytes. |
| `ca.trust.ensure` | A `<name>.crt`, exactly one PEM certificate and its owner and mode, or `absent` | Places a certificate that openssl reads in `/usr/local/share/ca-certificates/` and runs the plain updater after a change |
| `systemd.manager.ensure` | `reloaded: true` and `budget_ms` from 1 s to 300 s; optionally `files` (feature `systemd.manager.ensure_files`) | Reads `NeedDaemonReload` for units in memory, and one `yes`, or an unrecorded nonce for an omitted unit, runs `daemon-reload` once. A repeat answers 0. See [The systemd manager](#the-systemd-manager). |
| `systemd.unit.ensure` | Unit, `enabled`, `state` `running` or `stopped`, and `budget_ms` from 1 s to 300 s; with `strict` (features `systemd.unit.strict` and `systemd.unit.strict_parity`) also `report`, `final_stop` and an absent `state`, and `at` (feature `systemd.unit.ensure_at`, [Row 2 options](#row-2-options)); `reset_failed` (feature `systemd.unit.ensure_reset_failed`); `try_restart` with `from_invocation` (feature `systemd.unit.ensure_try_restart`) | Reads the unit with `systemctl show`, changes only what differs, reads it back; an unreadable unit fails. See below for `strict`, and [The systemd manager](#the-systemd-manager) for `reset_failed` and `try_restart`. |
| `systemd.unit.executable.read` | Plain service `unit`, total `budget_ms` from 1 s to 300 s, `max_bytes` from 1 to 268435456, optional nonzero hex `expect_invocation` | Answers `active_state`, `invocation_id`, `main_pid` and `sha256` for one running executable |
| `systemd.unit.read` | Plain `unit`, `budget_ms` from 1 s to 300 s for each call, and optionally `replay: "first"` and `at` (feature `systemd.unit.read_at`) | Reads the unit and changes nothing; answers `{"load_state", "active_state", "unit_file_state", "invocation_id"}` (`output`) |
| `systemd.unit.restart` | `unit`, optional `template`, and `budget_ms` from 1 s to 300 s; optionally `at` (feature `systemd.unit.restart_at`), a nested `at` (feature `systemd.unit.restart_at_nested`, [Row 2 options](#row-2-options)) and `reset_failed` (feature `systemd.unit.restart_reset_failed`); with `"parity": true` instead `enabled`, `expect_invocation`, `call_ms`, `polls` and `poll_ms` | Restarts the unit once per order and reads back a new active run within the budget; answers it as JSON (`output`). See [parity](#systemdunitread-and-restart-parity) |
| `systemd.unit.signal` | `unit`, optional `template`, `signal` from a fixed set, and `budget_ms` from 1 s to 300 s; optionally `at` (feature `systemd.unit.signal_at`) | Sends the signal to the unit's main process once per order; answers it as delivered (`output`) |
| `config.apply` | Lock path, `recovery_dir`, the whole rendered files with `from_sha256` and owner, validators, and units with `reload` or `restart` | See below. |
| `grafana.admin_password.rotate` | `address` (one of the Node's own), `port`, `user`, `pending_sha256` and `sealed` | Rotates that Grafana administrator's password over loopback and answers `{"verified"}`. See [Grafana administrator password](#grafana-administrator-password). |
| `http.local_bearer.read` | Local IPv4 destination, path, credential path and budget | Sends one credential-backed loopback POST and returns its status. See [Network observation](#network-observation). |
| `http.probe` | `http(s)` URL, a budget up to 60 s, `contains` and `lacks`; optionally `prefix`, `at`, `method`, `body`, `headers`, `insecure` and `answer: "body"` (see the features below) | Reads the URL with `curl` until an answer meets the expectation, within the budget, and answers no change or with `answer: "body"` the body as `{"body"}` (`output`). Reads only, outside the journal. See [`http.probe`'s options](#httpprobes-options). |
| `file.read` | `path`, absolute, and optionally `content` `{"offset", "length"}`, `at` (feature `file.read_at`), `filesystem: true` (feature `file.read_filesystem`) and `seal_to` (feature `file.read_sealed`, [Row 2 options](#row-2-options)) | Opens the path without following a final link and answers what it holds as JSON (`output`), with `content` one range of its bytes. Reads only, outside the journal. |
| `account.read` | `{"user": name}`, a user name, and optional `at` | Resolves the user through the host's NSS via `getent` (fixed argv), or with `at` from the instance's files, and answers it as JSON (`output`). Reads only, outside the journal. |
| `hostname.ensure` | `{"hostname": name}`, an RFC 1123 host name, and optionally `at` (feature `hostname.ensure_at`, [Row 2 options](#row-2-options)) | Sets the kernel's host name and `/etc/hostname` where each differs, reads both back, and answers its changes. Runs no command on the Node's own name. |
| `resolved.link.ensure` | `link`, `servers`, `domains` and `default_route` | Reads one link with `resolvectl`, changes only the servers, routing domains or default-route flag that differ, reads them back, and answers the number of changes. See [One resolved link](#one-resolved-link). |
| `account.ensure` | `present`: user, uid, group, gid, home, shell and `allow_id_change`, or with `assign` a uid or gid omitted. `group`: one standalone group, present or absent. `absent`: user and group | Changes only what differs with fixed shadow tools and reads it back through `account.read`'s lookup. See below. |
| `conn.access.revoke` | A provider URL, admitted selector and sealed admin credential | See [The Conn Server primitives](#the-conn-server-primitives). |
| `conn.session.issue`, `conn.project.ensure`, `conn.pairing.issue` | A Conn Server's binary, home and account, and the session, project or link | See [The Conn Server primitives](#the-conn-server-primitives). |
| `cgroup.busy.read` | `{"path"}`, one absolute cgroup path | Reads whether that cgroup has a live member. Answers `busy`, `idle` or `absent`. See below. |
| `tcp.connect.read` | A literal source IP, destination socket address and budget of 1–15000 ms | Reports `connected`, `refused` or `timed_out`. The source must bind locally. No application bytes are sent. |
| `bridge.link.read` | Interface name, local IPv4 `address` and optional positive `ifindex` | Returns `interface`, `address` and `ifindex` if the Linux bridge matches. An unreadable link fails with `bridge.link_read_failed`. A different link kind, address or index fails with `bridge.link_mismatch`. |
| `veth.pair.ensure` | Endpoint names, bridge identity, namespace identity, state and optional prior indexes | Attaches or removes one owned veth pair. See [Network observation](#network-observation). |
| `ipv4.address.ensure` | IPv4 `address`, `state` (`present` or `absent`), and `target` with `interface`, `ifindex` and the namespace pin | Adds or removes one global-scope /32 address with prefix-route creation disabled. Verifies the pinned endpoint's kind, index and ownership and observes the exact address before removal. |
| `ipv4.route.ensure` | Owner, state, destination or gateway, and target interface | Adds or removes one owned IPv4 route. See [Network observation](#network-observation). |
| `tcp.listen.read` | Exactly one of `{"port"}` and `{"address"}` | Reads listeners on that port or address. Answers `listening`, `idle` or `absent`. See below. |
| `user.tty.read` | Exactly one of `{"session"}` and `{"tty"}` | Reads whether that session or tty is active. Answers `active`, `idle` or `absent`. See below. |

`file.read` with `dotenv_keys: true` and `at` (feature `file.read.guest_dotenv_keys`) reads one plain guest file through the verified parent, as a sealed guest read does. It answers the file's `uid` and `gid` as the instance sees them, its `mode`, its SHA-256, and the names its dotenv assignments set, sorted. No value leaves the Node; the digest lets a later guarded write require that exact file. A link, folder or other entry fails `file.read_failed`.

`git.worktree.read` with `tracked` (feature `git.worktree.tracked`) takes 1 to 16 paths relative to the work tree and no other read option. It answers `{"state": "present", "tracked": {path: bool}}` from `git ls-files` with literal pathspecs, inside an instance with `at` too.

`laravel.config.cache` without `at` (feature `laravel.config.cache_node`) refreshes a host release's cache on the Node as its account, in its application folder. `php` is `/usr/bin/php` or `/usr/bin/php<major>.<minor>`, and `timeout_seconds` is 1 to 120. A missing application folder or cache returns zero changes. The production environment sync uses it for a production home.

With `state: "reverted"` and an absolute `unless_path` (feature `resolved.link.ensure_revert`), `resolved.link.ensure` runs `resolvectl revert <link>` only while the link exists and `unless_path` is absent, and answers `1`. Otherwise it answers `0` and runs nothing. A Gateway role's removal sends it for `orbit` with `/etc/wireguard/orbit.dns-link`.

On the Node, `file.read` runs no command. With `at`, the Node runs `incus file pull` ([file.read inside an instance](#fileread-inside-an-instance)).

`owner_line` (feature `file.read.owner_line`) reads a bounded Node file through a parent with no symlinks. It answers the file revision and whether exactly one line of the requested marker kind matches. No file bytes appear in the answer. Unregister uses it to establish the ownership of a scheduled unit, script or callback, or a Process unit and its managed environment files.

An absence order with `from_link: {sha256, uid, gid}` (feature `file.ensure.absent_link_revision`) removes the symlink only if its stored target and numeric owner match the observation. It never follows the link. An already absent path succeeds, and a replaced link or a regular file refuses. Pass the digest of the stored target text, including any relative components, as read by `file.read`.

`resolve: true` (feature `file.read_resolve`) reads one existing host path without other options. It follows each symlink component and returns `{"state":"present","resolved_path":"/absolute/path"}`. An unresolved component fails the read.

`ipv4.route.ensure` takes the bridge's `interface`, IPv4 `address` and `ifindex` for `bridge`, or the peer's `interface`, `ifindex` and `namespace` pin for `namespace_veth`. The latter requires the same owner as the pin. The route has numeric protocol 242 and a 32-bit metric derived from the supplied 64-digit lowercase hexadecimal owner. The action refuses competing routes at the same destination or a mismatched route's properties. A retried order can observe its exact existing route or confirm its absence. Keep the namespace and peer in place until their route and address cleanup settles.

The `file.read_root` feature accepts `path: "/"` for a metadata read on the Node. The root path requires a host read without `at`, `entries`, `content`, `seal_to` or `filesystem`.

`file.read` answers `{"state": "absent"}` only when nothing is at the path. Otherwise it answers `{"state": "present", "type", "sha256", "uid", "gid", "mode"}`: `type` is `file`, `directory`, `symlink`, `fifo`, `socket`, `char_device` or `block_device`, `mode` the octal permission bits such as `0644`, and `sha256` the digest of a plain file's bytes, absent for any other type.

It opens the path with `O_PATH | O_NOFOLLOW` and reads owner, group, mode and type from that descriptor, so a link answers `symlink` with the link's own owner, never the file it names.

`entries` (feature `file.read_entries`) is `{"limit"}` with `limit` from 1 to 64. Use `at` with feature `file.read.guest_entries` to list one path in a verified local guest. An entries read takes neither `content`, `filesystem` nor `seal_to`. The path must be absolute, with no empty, `.` or `..` component, each component at most 255 bytes and the path at most 4096.

A symlink answers `listing` `{"state": "target", "target"}`. The stored text comes from `readlinkat` on the open descriptor with an empty path, so a replaced name cannot supply a different target, and the path it names is not opened. A target longer than 4096 bytes answers `{"state": "truncated"}`. A directory answers `{"state": "names", "names", "truncated"}`: its own names, `.` and `..` left out, sorted, at most `limit`. A name is never joined onto the path. A plain file answers `{"state": "absent"}`. A missing path still answers `{"state": "absent"}` for the read. An older executor refuses `entries`.

The directory opens with `O_NOATIME`, so the listing leaves the access time unchanged. `entries` may also name `after`, the last name a previous answer returned. The next answer starts at the following sorted name. `after` on a symlink or a plain file is `host.input_invalid`. Names also stop before the encoded answer, escapes included, would pass the relay bound, and `truncated` is then true. A scan that passes 4096 names cannot be finished with `after`. A truncated listing is not the whole directory, so pruning sends `after` and reads again, and it stops when the scan itself was cut.

On the Node, a plain file opens again for its bytes with `O_NOATIME`, so the read leaves the access time as it was, and must still be the same file by device and inode. The kernel grants `O_NOATIME` to the file's owner or a holder of `CAP_FOWNER`, which the executor has as root. Any other caller fails `file.read_failed`, never a plain open, so a read never writes. It answers content only when asked, by range. A read that fails, such as a folder it cannot enter or a file it cannot open, answers `file.read_failed`, never absent.

`file.read` takes an optional `content: {"offset", "length"}`: `offset` a byte position from 0, `length` from 1 to 32768 bytes. An executor with the host family reports the `file.read_content` feature, and the Gateway sends `content` only to a Node that reports it; an older executor refuses it with `host.input_invalid`. It is read by name only, so a positional order holds the path alone as before. A `length` of 0 or above 32768, a missing or extra field, `null`, a list or any other value refuses `host.input_invalid` before the path opens.

For a plain file the answer adds `content: {"offset", "length", "base64"}`, the bytes of that range in standard base64, and `size`, the file's length in bytes. `offset` is the one asked; `length` counts the bytes answered: fewer at the end of the file, and 0 with an empty `base64` at or past it. `sha256` stays the whole file's digest, read in the same open and the same pass as the range, under the open rules above. A full range is about 43.7 KiB of base64, so its answer fits one reply under the relay's bound, also on the [signed read](#signed-reads) path.

The Gateway joins the ranges of a file larger than one reply and checks the join against one `sha256`. A file that changed between two ranges answers a different digest, so the join fails its check. `file.read` takes no blob, so the executor fetches none for it on either bus path: a bad `content`, a blob reference in it included, refuses `host.input_invalid` whatever the cache holds, and writes nothing to it. `content` on anything but a plain file, a link, a FIFO or a folder included, fails `file.read_failed`; a missing path still answers `{"state": "absent"}`. Without `content` the answer is byte for byte the one above.

`json.ensure` takes `{"path", "owner": {"user", "group", "mode"}, "from_sha256"?, "keys": [{"pointer", "state": "present", "value"} | {"pointer", "state": "absent"}]}` and, with feature `json.ensure_at`, the same `at` as `file.ensure`. It answers its number of changes, `0` on a repeat. A key is a JSON Pointer (RFC 6901) below the top object, through objects only: `/editor/fontSize`, with `~1` for `/` and `~0` for `~` in a name. An empty pointer, an empty token, a pointer of 128 tokens or more, a key named twice or a key inside another named key is `host.input_invalid`.

Each key set or removed counts one change, and an owner or mode repaired on a file whose keys already hold counts one. A present key that is missing is added at the end of its object, and a missing object on its path is made. A missing file is made as an object when a key must be present; a missing file stays missing when every key is absent.

The file is read by the primitive's own reader, never through a float. Every scalar keeps its exact text, so `1e-400`, a 30-digit integer and `0.10` stay as written, and keys the order does not name keep their text and their order.

A managed value matches when it is the same JSON value: numbers by exact decimal value (`1e2` and `100.0` in the file are `100`), strings by their text, objects in any order. A number in a value the order sets must be an integer the order decoder read exactly, as a 64-bit signed or unsigned integer. The decoder reads a fraction, an exponent, `-0` or a larger integer through a float, which can round the signed text, so such a value refuses `json.number_inexact`.

When anything changes, the file is written again two-space indented with a final line break: only the layout between values changes. Otherwise its bytes stay. Like `file.ensure`, it writes a new file beside the final name with the owner and mode and moves it in place, so an owner or mode repair also writes a new file, never through the old inode. It then reads the file back.

With `from_sha256`, a live file must still hold that digest or already the result, else `owned_revision_conflict`. A missing file holds neither, so a guard refuses it even when every key is absent; unguarded, such an order changes nothing.

These refuse before the destination is replaced:

- A link or anything but a plain file at the path: `json.ensure_failed`, and nothing behind it changes.
- A file with more than one hard link: `json.hard_linked`, so no other name's content, owner or mode changes.
- A file that is not UTF-8 JSON with one object at the top: `json.file_invalid`.
- A file with a repeated name in an object, or nested deeper than 128: `json.file_invalid`.
- A key whose path passes a value that is not an object: `json.path_conflict`.
- A managed number the order decoder may have rounded: `json.number_inexact`.
- A result that would nest deeper than 128, the depth the reader takes on a repeat: `json.too_deep`.

`at` (feature `json.ensure_at`) names the same file inside one local container. `owner` is numeric `{uid, gid, mode}` inside the instance, the shape `file.ensure` takes with `at`, and is never resolved through the Node's name service. A name or a list in `owner` fails `host.input_invalid`. The key counts and the validation are the ones above.

`owner`'s `uid` and `gid` are ids inside the instance. The container init's `/proc/<pid>/uid_map` and `gid_map` map each of them to the host id `fchown` sets, and the read-back compares those host ids. A missing, malformed, overflowing or unmapped id map fails `json.ensure_failed` before a write.

The entry is a regular file of at most 1 MiB, read from the guest inode before any byte is copied. A link, folder, device, FIFO or socket fails `json.ensure_failed`. A file with more than one hard link fails `json.hard_linked`. A larger file fails `json.ensure_failed` before a write.

A change is written to a new file beside the old one, with that host owner, mode and existing `system.posix_acl_access` attribute (removing any inherited default ACL when the old file had none), and synced. Immediately before the name is published, the live entry (including its access ACL) is read again. A mismatch removes the new file and answers `owned_revision_conflict`. The live file is never truncated.

A missing name is published with `renameat2` and `RENAME_NOREPLACE`. A file that appears after that read stays, and the order answers `owned_revision_conflict`. An existing name is renamed over with no further lock. The read and that rename are separate, as they are for `file.line.ensure` on the Node, so a name replaced in between can be overwritten. A missing file is made in a parent folder when a key must be present. An edit inside the container does not write the Node path. An older executor refuses `at`.

A Gateway flow sends the `sha256` it read as the `from_sha256` of the `config.apply` or `file.ensure` that follows, under the lock that guards the file, so a write that replaces a file the Gateway cannot render byte for byte is still guarded.

#### Host identity and network checks

These actions take signed orders targeted to the Node itself and require the host family. Writes are receipt-fenced and return the change count after read-back. Reads run outside the journal.

| Action | Signed input | Result and checks |
| --- | --- | --- |
| `ssh.authorized_key.ensure` | `path`, `owner` with `user`, `group` and octal `mode`, and one public `key` line | Adds an Ed25519, RSA or NIST ECDSA key by type and body. Existing entries, options, comments, owner, mode and access list stay in place. With `state: "absent"`, see [Remove an authorized key](#remove-an-authorized-key). |
| `file.sealed.ensure` | `path`, `owner`, `recipient_path`, base64 `sealed` box and plaintext `sha256`. Supply `from_sha256` for replacement or omit it for creation. | Opens a libsodium-compatible sealed box with the local recipient. An already matching file returns zero changes. |
| `file.overwrite_in_place` | `path`, `from_sha256`, `content` (a blob) | Rewrites the regular file through its own inode, so a single-file bind mount sees the new bytes. Answers 0 when it already holds them. Refuses links, missing files and changed files. |
| `file.private.match` | `path`, `sha256` | Returns only `matches`. Absence or a different digest or owner/mode gives false. |
| `platform.read` | `os_release`, the absolute path of a regular OS release file | Returns `id`, `version_id` and the kernel's `architecture`. The executor parses the file as data. |
| `symlink.digest.read` | `path`, absolute `target_path` and `sha256` | Returns the stored `target` text and verified `sha256`. The link must resolve to the regular file opened for hashing and still resolve to it after hashing. The file limit is 128 MiB. |
| `dns.private.query` | IP literal `server`, DNS `name`, expected IP `address` | Reports `rcode` and `authoritative`. The `matches` field requires one direct A or AAAA answer with the requested name and address. |

The `dns.private.query_native` feature accepts `forwarded_refusal: true` and reports `contains_address` for the expected address. An empty non-authoritative `REFUSED` is accepted for a withdrawn name when the private resolver refuses to forward it. Unregister also checks a known private name on the same resolver.
| `wireguard.device.read` | `interface` | Returns `{"state": "absent"}`, or `present` with `public_key`, `listen_port`, `fwmark` and `peers` by public key (sorted `allowed_ips`, `keepalive`, `endpoint`). See [Router network reads](#router-network-reads). |
| `wireguard.key.read` | `path` | Derives and returns only `public_key` from the root-owned mode-0600 WireGuard key file. Absence or a different owner/mode gives null. |
| `wireguard.dns_hook.ensure` | `interface`, `configuration`, `lock`, `recovery_markers`, expected live `public_key`, `from_sha256`, DNS `server` and ordered `domains` | Under the peer lock, checks for pending recovery and updates the managed hook or inserts it after the Interface header (feature `wireguard.dns_hook.insert`). Preserves other bytes and file metadata. |
| `resolved.query.read` | DNS `name` and comparison `link` | Resolves the name with caching disabled and returns `on_link`. A failed lookup fails the action. |
| `wireguard.link.read` | `interface` | Returns `up` from the administrative UP flag, the installed `public_key`, numeric `listen_port`, and numeric `fwmark`. |
| `wireguard.peers.ensure` | `interface`, expected interface `public_key`, `peers` with each `public_key` and `allowed_ips`, optional `settings` with `listen_port` and `fwmark`, and optional `from_peers` mapping keys to allowed IPs | Applies and verifies supplied settings and peers. With `from_peers`, live peers must match the admitted or desired set. Retains the installed key. |
| `wireguard.peers.read` | `interface` | Returns `peers`, a map from public keys to allowed CIDRs, from a fresh read of the live interface. |

`file.overwrite_in_place` keeps the file's owner, mode and inode. A missing path or a link fails `file.overwrite_missing`. A file that holds neither `from_sha256` nor the new bytes fails `file.overwrite_changed`.

The DNS query runs `/usr/bin/dig` with a three-second command limit. A negative response with answer records, a truncated reply, another response code, or a failed lookup fails with `dns.query_failed`.

The WireGuard link read returns zero for a disabled mark and null for `public_key` on a live interface without an installed key. Unavailable or malformed state fails with `wireguard.command_failed`.

The authorized keys file must belong to the named non-root account and allow writes only by that account. The parent must exist. Other writers share the caller's hold across the update. The executor locks the parent directory for the update and releases the lock before it returns.

The Gateway seals private input to an independently provisioned executor recipient, a root-owned mode-0600 file with an X25519 private key. The file holds either the 32 raw bytes or those bytes in padded standard base64 (44 characters) with at most one trailing newline, the format converge writes to the [database recipient key](#the-database-recipient-key). The executor refuses any other content with `file.sealed_failed` and never logs or returns the key. An executor that accepts the base64 format advertises `file.sealed.ensure_recipient_base64`; an older one opens only the raw bytes.

The signature binds the ciphertext and digest to the Node and operation reference. When the order names a user and group, the destination requires root ownership and mode `0600`. Both parents must be root-owned and allow writes only by their owner. A guarded replacement locks the existing file, so a service can hold a lock on the containing directory while the executor rotates its credential. The executor releases its file or directory lock before it returns, even when a process forked at the same time still holds the descriptor. A repeated order then finds the lock free.

Both private file actions accept `owner: {uid, gid, mode: "0400"}` for one non-root numeric reader. The executor advertises this input as `file.sealed.ensure_numeric_owner` and `file.private.match_numeric_owner`, respectively. The match returns a boolean for the digest, owner and mode together.

Private-file writes and match checks have a 1 KiB plaintext limit. Match checks fail on symlinks and unsafe or unreadable files. Keep plaintext out of arguments, logs, receipts, and operation state. The caller manages recipient provisioning, recovery and verifier promotion.

Private DNS queries accept private, loopback and shared-address IPv4 servers and unique-local and loopback IPv6 servers.

#### Conditional files and APT observations

`directory.publish_if_absent` takes absolute `source` and `path` names and the source directory's numeric `uid` and `gid`. Both parents must exist without symlink components. The caller validates the prepared contents and reserves the two names against other writers.

The executor journals the original directory identity before issuing a no-replace rename. A successful move returns 1. Recovery confirms the recorded directory at the destination and an absent source before returning 0. An occupied name or changed directory returns `owned_revision_conflict`. An unavailable parent, failed journal write or unverifiable rename returns `directory.publish_failed`. The executor locks both parents for the move and releases the locks before it returns.

These actions take object inputs on the Node. Signed reads run outside the journal. Writes are fenced and answer a change count.

| Action | Input | Result |
| --- | --- | --- |
| `package.read` | `package` | `present`, the exact installed `coordinate` (or null), and `held`. Installed architectures must agree on the coordinate. |
| `apt.manager_version` | Empty object | `version` is the first line of the APT version banner. |
| `apt.plan` | `package`, `state` (`present` or `absent`), and optional exact `version` for `present` | `candidate` is the exact Debian version or null. `install` lists package names and exact versions. `remove` lists package names. |
| `apt.candidates_install` | `packages`, 1 to 32 distinct objects with `name` and optional `minimum_version` | Uses APT candidates with no removals or recommended packages. Verifies presence and version floors after APT succeeds. Returns 1 for a successful transaction. |
| `apt.index_refresh` | `source_list` (a plain system source file or null) and optional `require_package_index` | Returns 1 on success. With a named source, APT retains the cached lists for other sources. With null, APT refreshes all configured sources and fails on any update error. |
| `file.create_if_absent` | `path`, blob `content`, and `owner` as for `file.ensure` | Publishes the complete file with its owner and mode. An existing regular file with those bytes, owner and mode answers 0. |
| `file.delete_if_digest` | `path` and lower-case SHA-256 `sha256` | Unlinks a regular file with that digest. Absence answers 0. |
| `symlink.publish_if_absent` | `path`, absolute `target`, `user` and `group` | Publishes a symlink with the requested owner. An existing symlink holding the exact target text answers 0. |

Pass `{"package":"curl","state":"present"}` to `apt.plan` to select the default candidate and simulate installation of that exact version. Adding `version` checks for the exact archive pin. An unavailable candidate produces empty action lists. The install list includes upgrades and downgrades. APT can qualify plan names with an architecture. The plan reflects the current package state, so it can change before a later order applies it. A plan that exceeds the executor reply limit fails with `apt.plan_too_large`. The Gateway requires a complete reply to select the Rust worker for an APT Tool mutation. The stock workflow keeps the request on an oversized reply. [Tool plan selection](/reference/gateway-engine#receipt-bound-tool-and-router-plans)

Refresh accepts `/etc/apt/sources.list` or a direct `.list` or `.sources` file in `/etc/apt/sources.list.d`. APT uses the host's configured trust and fails the refresh on any source error. With `require_package_index: true`, the source must also list at least one regular, nonempty Packages index in APT's lists directory. The executor advertises this input as `apt.index_refresh_require_packages`. The `apt.index_refresh_all_sources` feature supports `source_list: null`. Use a named source with `require_package_index`.

Conditional file and symlink actions require canonical absolute paths and refuse symlink parents. Publication claims a vacant name atomically. A conflicting entry returns `owned_revision_conflict`. Deletion holds the parent directory lock while it checks the inode and revision, unlinks the file and verifies absence. It releases the lock before returning. Writers outside the executor must coordinate changes to that name because Linux performs the last check and unlink as separate operations.

The `file.ensure.path_guard` feature adds two guarded forms for a Node path. Both hold the parent directory lock and verify the resulting path state.

| State | Guard | Result |
| --- | --- | --- |
| `file` | `expect_absent: true`, with blob `content` and `owner` | Publishes without replacing an existing entry and returns 1. An existing single-link regular file with the exact digest, owner and mode returns 0. |
| `file` | `owner_line`, one plain line the content also holds, such as `X-Orbit-Process-ID=<id>` | Writes a missing file, or replaces a live file that holds that whole line. Any other file fails `file.owner_mismatch` unchanged. Excludes `expect_absent` and `from_sha256`. |
| `absent` | `from_revision: {sha256, uid, gid, mode}`, with numeric UID and GID and an octal mode string | Unlinks only a single-link regular file matching the revision and returns 1. A path already absent returns 0. |

Both forms refuse a conflicting live entry with `owned_revision_conflict`. Combine neither form with another file guard. Guarded absence requires a nonrecursive unlink.

#### Conditional APT change

`apt.apply` takes `package`, an `expected` object with `coordinate` (an exact installed version or null) and `held` (a boolean), and a `desired` object with `state` (`present` or `absent`). Supply an exact `version` for `present`.

The executor takes the dpkg frontend and database locks before reading the installed coordinate and hold. It releases the database lock immediately before invoking dpkg and keeps the frontend lock through the final read. A changed prior state returns `apt.prior_changed`. A matching desired state returns zero changes, including for a held package. A held package that needs a change returns `package.held`.

The live APT simulation must select one unqualified package at the requested version for installation, or just that package for removal. A wider transaction returns `apt.plan_changed`. For installation the executor downloads the exact archive through APT, checks its package and version, and gives that archive alone to dpkg with `--force-confold`. For removal it uses `dpkg --remove`, which retains conffiles. Both use the sources already on the host.

The `apt.apply_local_archive` capability adds `desired.archive` with an absolute `.deb` path and its SHA-256. The executor checks the digest and uses a private snapshot for simulation, coordinate verification and installation. The same prior-state and single-package guards apply. The snapshot is limited to 64 MiB. The caller downloads the archive separately and requires the capability before signing the install.

A successful change returns one. An unavailable lock returns `apt.lock_unavailable`. The executor journals the receipt and settles an interrupted open order using the at-most-once rule.

#### One Debian package

`package.ensure` converges one Debian package on the Node: present at one exact version, or absent. It answers the number of changes, `0` on a repeat. The input is `{"package", "state": "present", "version"}` or `{"package", "state": "absent"}`. For `present`, pass `verify_only: true` to return 0 at the exact installed version or `package.version_mismatch` on drift. This mode issues only the package database read and requires `package.ensure_verify_only` in the executor report. Unknown fields, commands, argument lists and positional arrays return `host.input_invalid`.

`package` is a Debian package name of 2 to 255 characters: a lower-case letter or digit, then lower-case letters, digits, `+`, `-` and `.`. `version` is one Debian version of at most 255 characters, compared as text. An optional epoch is `0` or a number without a leading zero, then `:`, then an upstream version that starts with a digit and holds letters, digits, `.`, `+`, `~` and `-`. `1.0` and `1.0-1` are different pins.

It reads the package with `dpkg-query --show`, one row per installed architecture: the package, the three-word status and the version, separated by tabs. A row `install ok installed` or `hold ok installed` is installed, and the rows must agree on one version. A status of `deinstall`, `purge` or `unknown` with `config-files` or `not-installed` is absent, and so is the message `dpkg-query: no packages found matching <package>`. Any other status, a row it cannot read, or a failed command answers `package.ensure_failed` before a change.

| State | What is installed | Result |
| --- | --- | --- |
| `present` at that version | That version, held or not | `0` |
| `present` at another version, held | The held version | `package.held`. No `apt-get` and no `dpkg` |
| `present`, not held, pin missing from `apt-cache madison` | Anything, or nothing | `package.unavailable`. The installed package stays, and no other package is removed |
| `present`, not held, pin listed, and the transaction would install or upgrade another package | Nothing, or another version | `package.transaction`. The install does not run |
| `present`, not held, pin listed, and the transaction names only that package | Nothing, or another version | `apt-get install` of `<package>=<version>`, then a read-back |
| `absent` | Nothing, configuration files included | `0`. A repeat removal is this row |
| `absent`, held | The held version | `package.held`, before `dpkg` runs |
| `absent`, not held | The package | `dpkg --remove -- <package>`, then a read-back |

A read-back that is not the pin answers `package.version_mismatch`. The package manager's result stays, including a different version of this package and every other package. A removal whose read-back still shows the package answers `package.ensure_failed`.

The commands are fixed. Each starts with `/usr/bin/env` and `LC_ALL=C`. A query runs in an empty environment. An install or a removal also sets `DEBIAN_FRONTEND=noninteractive` and runs with `PATH` set to `/usr/sbin:/usr/bin:/sbin:/bin`.

| Call | Arguments | Limit |
| --- | --- | --- |
| `dpkg-query` | `--show`, the format above, `--`, the package | 30 s |
| `apt-cache` | `madison`, `--`, the package | 30 s |
| `apt-get` | `--simulate` before `install`, with the arguments of the next row | 900 s |
| `apt-get` | `-o DPkg::Lock::Timeout=300`, `-o Dpkg::Options::=--force-confdef`, `-o Dpkg::Options::=--force-confold`, `install`, `--yes`, `--no-install-recommends`, `--no-remove`, `--allow-downgrades`, `--`, `<package>=<version>` | 900 s |
| `dpkg` | `--remove`, `--`, the package | 120 s |

`--no-remove` makes `apt-get` refuse an install that would remove another package. It still allows another install or upgrade. The removal names only the one package. The install's 900 s covers the 300 s dpkg lock wait.

`apt-get --simulate` runs that install argument list before the host changes. Its `Inst` lines are the full transaction for the exact pin: one line for each package it would install or upgrade, and an upgrade line names the installed version in brackets. A line for any other package answers `package.transaction` and the install does not run. The install that follows uses the same argument list without `--simulate`. A removal line in that transaction answers `package.transaction` too. The simulation's 900 s covers the same 300 s dpkg lock wait.

A package `dpkg-query` reports as `hold ok installed` is the hold `apt-mark hold` sets. At the asked version a present order is already done, so it answers `0` and leaves the hold. At any other version the hold blocks the change, which is the same refusal a Tool converge makes for a held package, and the primitive answers `package.held`. A removal of a held package answers `package.held` before `dpkg --remove`, because dpkg does not remove a held package. The primitive leaves the hold as the Node set it.

Repository setup is outside this contract. A source entry is one file under `/etc/apt/sources.list.d`, which `file.ensure` writes or removes, and a preference file is one file of the same kind. `package.ensure` reads the indexes and sources the Node already holds: it places no source, signing key or preference, and it runs no `apt-get update`. Placing those files and refreshing the indexes belongs to the flow that calls this primitive.

It meets the [five conditions](#what-a-primitive-may-be):

- One resource: one Debian package.
- No Orbit concept: its name and its input describe one Debian package.
- Explicit input: the Gateway sends the package and, for a present package, the version.
- Desired state: it reads the package, changes only that package, reads it back, and a repeat answers `0`.
- Typed input: `dpkg-query`, `apt-cache`, `apt-get` and `dpkg`, and their arguments, are fixed in Rust. The order carries no command and no argument list.

It joins the host family and the Gateway's signable actions. No flow sends it yet. The Gateway admits it only on a Node that reports it.

`account.read` answers `{"state": "absent"}` only when `getent passwd` exits 2. Otherwise it answers `{"state": "present", "user", "uid", "gid", "group", "home"}`. `user` is the canonical name NSS answers, which a source such as sss or LDAP may resolve from an alias or another spelling. `gid` and `group` are the primary group's id and name, and `home` the home folder byte for byte as NSS answers it, such as `/var/www` for `www-data`. It never answers a password or shadow data.

It resolves through the host's NSS via `getent` (fixed argv): `/usr/bin/getent -- passwd <user>`, then `/usr/bin/getent -- group <gid>` with the gid it read, each within 10 s. The leading `--` makes the database and the key operands in either parsing mode, so each call queries exactly one key also under `POSIXLY_CORRECT`. `getent` uses the host's glibc NSS stack, so every source `nsswitch.conf` names (files, systemd, sss, ldap) answers in its order and with its actions; the static musl agent could not load those modules itself.

Exit code 0 is parsed as exactly one passwd line, then one group line. When the output is not valid UTF-8, the read fails, so no byte is ever replaced. Exit code 2 from `passwd` is the only absent answer. Exit code 2 from `group` fails `account.read_failed`, because the primary group cannot be resolved. Any other exit code, the time limit, a `getent` that cannot start, or a line it cannot parse also fails `account.read_failed`.

Known limit: `getent` also exits 2, with nothing on standard error, when a source fails without saying so. An `/etc/passwd` that is a folder (`EISDIR`) or a link loop (`ELOOP`), or an sss or LDAP source that is unavailable under the default actions, reads the same as a user NSS does not hold. glibc's own `getpwnam_r` reports these the same way, and a readability check of one file would cover only the files source. So absent means "not resolvable now". A flow must treat it as a refusal: it changes, removes and replaces nothing for that account. `account.read` itself only reads.

The input is exactly `{"user": "<name>"}`, and the name must be a plain user name (`[a-z_][a-z0-9_-]{0,31}`), as for every owner the family takes, before it becomes an argument. Any other shape, an array included, fails `host.input_invalid` and runs nothing.

`getent` is a command, but a fixed one chosen in the Rust code, as `setfacl` is for `posix.acl.ensure` and `update-ca-certificates` for `ca.trust.ensure`. The order supplies only the checked name, as one separate argument after `--` and the database. So `account.read` stays within the [five conditions](#what-a-primitive-may-be): one account, no Orbit name or path, the name from the Gateway, read-only, and typed input with no command from the order.

An executor reports `account.read` in its actions from agent 0.37.0, so the Gateway admits a flow that reads an account only on Nodes that report it.

`account.ensure` converges one account and its primary group, or one standalone group, and answers the number of changes. The input is typed and refuses unknown fields. `user` and `group` match the same name pattern as `account.read`, so a leading `-` is refused. A numbered `uid` or `gid` is below 4294967295. A refused input runs nothing.

`home` and `shell` are passwd fields, not folders. Each starts with `/` and holds no `:`, line break or NUL; `/` and a trailing `/` are accepted and kept byte for byte.

| Answer | When |
| --- | --- |
| `0` | The account and the group already hold the input, including an account another NSS source holds, or a standalone group that is already present or already absent |
| A count | One per group added or renumbered, account added, field `usermod` changed, and account or group removed |
| `account.unresolved` | NSS answers no entry for an account, group, uid or gid that `/etc/passwd` or `/etc/group` holds, at any lookup up to the read-back |
| `account.not_local` | An account or group to change whose `/etc/passwd` or `/etc/group` record lacks the name, uid and gid NSS resolves, or an alias of another name |
| `account.id_change_refused` | An existing account's uid or primary gid, or its group's gid, differs and `allow_id_change` is not `true` |
| `account.home_exists` | An allowed change of the account's uid or primary gid, also through `groupmod`, while the old or new home folder exists |
| `account.id_taken` | Another account holds the uid, or another group holds the gid |
| `account.group_in_use` | A group to renumber or remove that is another account's primary group, in `/etc/passwd` or in NSS's enumeration, or that lists another member |
| `account.group_conflict` | `absent` for an account whose primary group is not `group` |
| `account.in_use` | `absent` for an account that a process in `/proc` runs as, by real, effective, saved or file-system uid |
| `account.ensure_failed` | A lookup, a change command or the read-back fails, or `useradd` changed `/etc/subuid` or `/etc/subgid` |

It runs only these fixed commands, built in Rust:

- `groupadd --gid <gid> -- <group>` creates a missing group, including one the account already holds.
- `groupadd --system -- <group>` assigns the gid the order leaves out.
- `groupmod --gid <gid> -- <group>` renumbers a group.
- `useradd --uid --gid --no-user-group --home-dir --shell --no-create-home --key SUB_UID_COUNT=0 --key SUB_GID_COUNT=0 -- <user>` grants no subordinate ids. Both files are compared before and after.
- `useradd --system` assigns a uid the order leaves out. That command carries no `--uid`.
- `usermod` changes the fields that differ: `--uid`, `--gid`, `--home` and `--shell`. It never passes `--move-home`.
- `userdel -- <user>` never passes `--remove`.
- `groupdel -- <group>` removes a group that remains. `userdel` removes that group only through its `USERGROUPS_ENAB` setting.

Only an account or group that neither NSS nor its local file holds is absent and may be created. It manages the home field only. It never makes, fills, re-owns or removes a home folder. Each command is under `/usr/sbin`, runs within 30 s, and gets `--` before the name. It runs in a clean environment that holds only `PATH=/usr/sbin:/usr/bin:/sbin:/bin`. Every refusal comes before the first change. The read-back reads the account and the group again through `getent`, so a repeat answers `0`.

`assign` (feature `account.ensure_assigned`) is `true` exactly when `uid` or `gid` is omitted. The omitted id is not chosen in Rust: `groupadd --system` or `useradd --system` assigns it, and the read-back records the id the tool wrote. An order that names both ids and also sets `assign`, or that omits an id without `assign`, fails `host.input_invalid` before a change. An existing group whose gid the order omits keeps that gid. An existing account whose uid the order omits keeps that uid. A repeat of either answers `0`. An older executor refuses `assign`, and it refuses an order that omits `uid` or `gid`, so the Gateway sends `assign` only to a Node that reports the feature.

`state: group` (the same feature) converges one group that is not a user's primary group in this order. `presence` is `present` or `absent`. `present` with a `gid` uses `groupadd --gid` or, when the group already holds that gid, changes nothing.

`present` with no `gid` uses `groupadd --system` when the group is missing, and when the group exists answers `0` and leaves its gid. `absent` uses `groupdel` when the group is there and unused, and answers `0` when it is already gone. A group that is another account's primary group, or that lists another member, stays (`account.group_in_use`). A gid another group holds stays (`account.id_taken`). A gid that differs stays unless `allow_id_change` is `true` (`account.id_change_refused`).

An `absent` order that also names a `gid` fails `host.input_invalid`. An older executor refuses `state: group`. Accounts the order does not name, such as `root` and `www-data`, stay on every outcome: existing, absent and conflict.

So `account.ensure` meets the [five conditions](#what-a-primitive-may-be). It is one account and its primary group, or one standalone group. The name holds no Orbit path. The Gateway sends every name, path and numbered id. It reads, changes only a difference, and reads back. The shadow tools are fixed in Rust. When the order omits a number, the shadow tool assigns it and the read-back records that id.

### Guest T3 thread actions

These actions address a single thread in a running Incus instance. The input names the Incus project, instance and generation, the guest account, numeric UID and home, the workspace, and the paths of the installed Node and T3 programs. The executor checks the current generation and account before running a bundled client as that account. The client connects to the guest's loopback orchestration API with a scoped one-minute session and revokes it at exit. T3 still applies its managed runtime policy to every command.

| Action | Additional input | Result |
| --- | --- | --- |
| `guest.thread.read` | The request names the thread, message, provider instance, model, options and runtime mode. Set `capture` with a Gateway X25519 `seal_to` key to include the final reply. | Thread and run identity, status, idle state and whether the admitted settings match. A captured reply is sealed and bounded. |
| `guest.thread.send` | The same request and a `sealed_text` content blob opened with the enrolled `transient.key`. | A busy thread or changed settings decline before dispatch. The message ID is also the T3 command ID, so a replay reads the original run. |
| `guest.thread.run.stop` | The same request with the exact `run_id` and an interrupt `command_id`. | Interrupts only the run linked to the named message. The reply reports its observed status, including a run already over. |

The sealed message binds the signed action, step, Node and complete input with `sealed_text` set to null. The three actions use fixed API methods on one guest T3 resource. Inputs carry the target identifiers and desired message or run state. The send and stop receipts are journaled by order, and T3 uses the same durable command IDs if an executor restart causes a replay. The Gateway owns the Operation, its timing, its stop decisions and its projection. An invalid request answers `t3.thread_input_invalid`, a replaced guest answers `t3.thread_guest_changed`, and failed account or T3 readback answers `t3.thread_unavailable`.

#### Bounded host reads

| Action | Input | Answer |
| --- | --- | --- |
| `file.stat` | `path`, an absolute path of at most 4096 bytes with components of at most 255 bytes | `{"status":"present","mtime_unix_seconds":1750000000}` for a regular file. Returns `{"status":"absent"}` only when the opened parent has no entry at that name. An unavailable parent, a final symlink or a special file fails with `file.stat_failed`. |
| `systemd.unit.active_list` | `patterns`, one to eight service globs of letters, digits, `:_.@-` and `*` ending in `.service`, and `timeout_seconds` from 1 to 10 | `{"units":[]}` with the matching active service names, sorted. It runs `systemctl list-units --state=active --type=service` with the patterns after `--`. The read fails with `systemd.unit_active_list_failed` on timeout, command failure, malformed output, or a listing above 64 KiB or 128 units. |
| `systemd.unit.failed_list` | `timeout_seconds`, an integer from 1 to 10 | `{"units":[]}` with the failed unit names in manager order. The read fails with `systemd.unit_failed_list_failed` on timeout, a failed bus read, malformed output, or a listing above 64 KiB or 128 units. |

`systemd.unit.failed_list` reads systemd's `ListUnitsFiltered(["failed"])` over the system bus, not through `systemctl`. A failed bus read fails it like a command failure.

With `file.stat.guest_permissions`, send `at`, `revision: true`, and `permissions: true` to read one guest file or directory. The result adds `permissions` with the guest UID, GID, mode and booleans for access and default ACL presence. Final symlinks and special files are refused.

With `file.stat.guest_metadata`, send `at`, `revision: true`, and `metadata: true` to read the final guest entry without following a symlink. The result adds `metadata` with the guest UID, GID, mode, link count, and a `revision` containing the device, inode, and change time.

With `file.ensure.guest_metadata`, send `at`, `state: "metadata"`, `path`, and `from_revision` from that read, with a desired `uid`, `mode`, or both. The executor preserves the entry's group and contents. A mode change requires a regular file or directory. An owner change requires a directory or a link count of one. A difference in device, inode or change time returns `owned_revision_conflict`. Two changes to the same inode can share a filesystem clock tick and report the same revision.

With `file.ensure.guest_directory_copy`, send `at`, `state: "copy_directory"`, and `copy: {source, path, uid, gid}`. The source must be a real canonical directory and the destination must be absent in a directory owned by the guest account. The copy preserves interior symlinks. The caller owns cleanup of incomplete staging.

With `file.ensure.guest_directory_publish`, send `at`, `state: "publish_directory"`, and `publication: {path, staged, from_revision, uid}`. The executor publishes the staged sibling directory at an absent name or atomically exchanges it with the symlink identified by `replacing`. The old symlink remains at the staging name for cleanup.

`php.version.read` takes `at`, an absolute `php` path with that basename, an absolute `home`, and non-root numeric `uid` and `gid`. It initializes supplementary groups and returns only `{"version": "8.5.0"}` from the PHP CLI banner. A failed command, stale guest, or malformed banner returns `php.version_unavailable`.

`vite.node.select` takes `at`, non-root numeric `uid` and `gid`, absolute `home`, `store`, `cache`, `directory`, and `vite` paths, and an optional `version_hint`. The executor runs the nominated `vp env current node --json` in the guest account. It returns the numeric version, private store binary path, and the source of the selection. Invalid selections and unavailable executables return `vite.node_unavailable`.

`vite.node.install` takes that same account and working-directory input as `context` and one exact numeric `version`. It returns zero changes if the expected binary already exists. Otherwise it runs `vp env install <version>` under the guest account and checks that binary before reporting one change.

#### The machine boot id

`machine.boot.read` reads the kernel boot id and changes nothing. Its input is `{}`. It opens `/proc/sys/kernel/random/boot_id` without following a link and answers `{"boot_id"}`, the UUID on that one line. A missing file, a link, a folder, or any other bytes fail `machine.boot_read_failed`. It runs no command, writes no journal record, and takes no target lock.

`machine.kernel.read` accepts `{}` and returns the running release from procfs. The read requires one line of 1 to 255 printable ASCII characters without spaces. A missing, linked, oversized, or malformed release file fails with `machine.kernel_read_failed`.

`machine.reboot` requests one reboot of the machine, once for the step its order names. Its input is `{"marker"}`, an absolute path with one spelling. The line it writes first is the order's `operation` value: 1 to 128 characters of letters, digits, `.`, `_`, `:` and `-`.

When the marker does not already hold this reference, the primitive reads the current boot id. It writes the reference and that boot id as two lines, syncs the file and its folder, and reads the file back. Only then does it run `/usr/bin/systemctl reboot`, within 30 seconds, in the clean `PATH` every change command uses.

The receipt is `{"state": "requested", "boot_id"}` with the boot id written to the marker. When the marker already holds this step reference, the command does not run. The receipt is then `{"state": "already_requested", "boot_id"}` with the original boot id the marker holds. Either receipt means the reboot was requested, or that this step already requested it. It is not the Operation's success. A new boot id is `machine.boot.read` after the machine is back. A timeout with no new boot id is not success.

The action is fenced and once per order. A repeat while the executor still holds the order answers the stored receipt and does not run the command again.

The journal does not survive a reboot. The reboot stops the executor before the receipt is delivered, and the order expires, so a done record is not what a later boot reads. The marker file does survive. It is synced before the reboot command. A later send of the same step carries a new nonce and the same `operation` value, so it reads the marker and does not reboot again. A different step carries a different `operation` value, replaces the marker, and requests reboot.

A refused input runs no reboot command. The same is true when the boot id cannot be read, or when the marker write, sync, or read-back fails. That call leaves no marker. A link at the marker path is replaced, never followed. A reboot command that fails answers `machine.reboot_failed` and leaves the marker, so a repeat of this step does not reboot again.

`machine.boot.read` and `machine.reboot` meet the [five conditions](#what-a-primitive-may-be). Each acts on the machine, one boot id or one reboot. The names and the input describe that resource and hold no Orbit path. The Gateway sends the marker path, and the step reference is the order's `operation` value. The read only reads. The reboot is bound to that reference, because a reboot has no desired state a repeat can check. `/usr/bin/systemctl reboot` is fixed in Rust, and the order carries no command.

| Code | When |
| --- | --- |
| `host.input_invalid` | Not `{}` for a read, not one absolute `marker` for a reboot, or a step reference outside 1 to 128 of `[A-Za-z0-9._:-]`. Nothing is read or written. |
| `machine.boot_read_failed` | The boot id file is missing, a link, a folder, or not one UUID line |
| `machine.reboot_failed` | The reboot cannot read the boot id, cannot write, sync, or read back the marker, or `/usr/bin/systemctl reboot` fails |
#### A directory

`directory.read` takes one absolute `path`. It returns `state: absent` for a missing name under an existing parent, or `state: present` with `identity` containing the device and inode. Every ancestor and the named directory must be free of symlinks.

`directory.create.private` takes an absolute `path` and an optional `parent_identity`. With an identity it verifies the opened parent's device and inode. Without an identity the executor must own the parent, and a group- or world-writable parent must have its sticky bit set. The action requires a vacant name, creates the directory with mode `0700` under the executor's account, and returns its device and inode for cleanup. The signed order runs at most once and its reply is journaled.

`directory.retire` takes absolute paths `source` and `destination` with the observed source `identity`. The destination is either a sibling or a name inside a sibling directory. The latter requires `destination_parent` with the observed identity of an executor-owned directory with mode `0700`. The action opens that parent without following symlinks, moves the source atomically to the vacant name, and checks its identity there. When that directory already occupies the destination and the source is absent, a repeat answers zero changes.

`directory.discard` takes `path`, a private sibling `staging` path and the observed `identity`. It claims the matching directory in the private stage, checks its identity, and removes it without descending into other mounts. A retry can finish removing a matching staged directory. An already absent directory and stage answer zero changes.

#### An archive

`archive.member.read` checks the digest before scanning. It bounds the compressed input to 128 MiB, expanded data to 256 MiB and the scan to 4096 entries. It accepts GNU long names up to 4096 bytes and refuses duplicate matches or other extended tar metadata.

`archive.unpack` makes one directory from one local archive. The required inputs are `archive`, `sha256`, `destination` and `format`. `archive` and `destination` are absolute paths. `sha256` is 64 lower-case hex digits. `format` is `tar` or `tar.gz`. Invalid inputs fail with `host.input_invalid` before any write.

With `owner: {uid, gid}` (feature `archive.unpack_owner`), the archive and destination must be distinct names in one canonical directory owned by the executor and protected from group or other writes. Both entries must share that directory's mount. The executor assigns the positive numeric owner and group to the staged tree, including its root and links. An identical existing tree answers 0. A different existing tree is refused.

`archive.checkout.read` takes the absolute checkout `source` and an optional admitted `common_dir` for a linked worktree. It reads the Git layout controls without invoking Git or following a symlink ancestor. It verifies both sides of a linked worktree's registration, then reports its `source`, `git_dir`, `common_dir` and checkout `identity`.

`archive.unpack.new` takes the same fields as `archive.unpack`, plus `owner` with `user`, `group` and the root directory's octal `mode`. It applies that owner to the staged tree while keeping the modes of individual entries. It publishes only to a vacant name and answers `path` and `identity` with the installed device and inode. The signed order runs at most once and its reply is journaled.

With `at` (feature `archive.unpack.new.at`), the archive stays on the Node and the destination is inside the specified running guest. The owner gives numeric guest `uid` and `gid` plus `mode`. The executor opens the destination parent through the verified guest root, without crossing mounts or following links. It checks the guest and parent again at publication, and reads back the installed tree against the digest-checked archive manifest.

The guest order may set `replace_empty: true` (feature `archive.unpack.new.replace_empty`) for an empty workspace supplied by an image. The executor checks the empty directory's device and inode before the exchange and reads the displaced directory again before committing publication. A nonempty directory is refused.

`archive.unpack` makes one directory from one local archive. The input is `{"archive", "sha256", "destination", "format"}`. `archive` and `destination` are absolute paths. `sha256` is 64 lower-case hex digits. `format` is `tar` or `tar.gz`. Any other shape, an unknown field included, fails `host.input_invalid` and writes nothing.

The executor opens the archive file and the destination parent, and proves those descriptors disjoint. It refuses when the two are the same location or one lies inside the other, including a bind of a descendant and a mount on the archive file. Higher ancestors are read from the opened directories. If a higher ancestor or a mount source cannot be proved disjoint, the executor refuses before it writes. Staging and the exchange use the opened parent. When that parent changes before publication, the unpack publishes into the opened directory and the original source entry stays.

Place the local archive with `file.download.ensure` for an HTTPS asset or `file.ensure` for a blob or a host file. Use a separate `file.ensure` order for the activation link.

The opened archive is copied to a private snapshot, hashing the bytes as they are copied. The digest is checked against that snapshot. The manifest and the extraction read only the snapshot. The destination's parent must already be a directory.

| Answer | When |
| --- | --- |
| `0` | The destination, root included, already has this length, owner, mode and tree, so nothing is replaced |
| `1` | The staged tree was renamed into place |
| `host.input_invalid` | The input is outside the admitted shape, the locations overlap, or disjointness cannot be established |
| `archive.digest_mismatch` | The snapshot hash differs and nothing is written |
| `archive.entry_refused` | An entry is not a safe file, directory or link inside the destination |
| `archive.unpack_failed` | A read, write or read-back fails before commit and the previous tree is restored. Anything other than a directory at the destination is left as it is |
| `archive.restore_failed` | The previous tree could not be restored. That recovery copy stays beside the destination when the exchange back fails |
| `archive.cleanup_failed` | The new tree is committed and removing the previous tree failed |

Only regular files, directories, symlinks and hard links are accepted. An absolute path, a `..` component, a hard link that is not a regular file in the archive, a duplicate path, a device, a fifo or a sparse entry is refused. A symlink is resolved through the archive's other symlinks for at most 40 hops, and a chain that leaves the destination is refused. A path of `.` is the destination itself and is skipped. Pax and GNU long-name headers are metadata. More than 1,000,000 entries, or more than 8 GiB of entry bytes, is refused.

The walk stops at the first difference. A file matches by its length, its SHA-256, the executor's ownership and its full mode, with setuid, setgid and sticky clear. A different length is not hashed, and the opened file is read only up to that length. A directory matches by the executor's ownership and its full mode. The destination root is owned by the executor and is mode `0755`. A symlink matches by its target and the executor's ownership. A hard link matches as the file it names. A directory the archive does not name is mode `0755`.

A tree that differs is built in the opened parent from the snapshot. The stage is checked against the same manifest, its mode is set to `0755`, and one rename in that parent moves it into place. When the destination is absent, that rename is the only change of the name. When the destination is a different directory, the two directories exchange names in that parent.

The previous tree is kept until the destination reads back and the parent directory is synced. A failure before that commit restores the previous tree. If the exchange that puts it back fails, that recovery copy stays beside the destination and the result is `archive.restore_failed`. Removing the previous tree after the commit is `archive.cleanup_failed`, and the new tree stays.

So `archive.unpack` meets the [five conditions](#what-a-primitive-may-be). It is one destination directory. The name holds no Orbit path. The order sends the paths, the digest and the format. It reads the tree, changes it only where it differs, and reads it back. The format is a named field, and the primitive runs no command.

`archive.pack` writes one archive file from one directory. The input is `{"source", "archive", "format", "mode"}`. `source` and `archive` are absolute paths. `format` is `tar` or `tar.gz`. `mode` is four octal digits from `0000` to `0777`. The archive must sit outside the source. The primitive writes to the local path.

The optional `source_identity` binds a full-directory pack to the device and inode observed by `directory.read` (feature `archive.pack.source_identity`). A mismatch fails before packing. This form returns the archive's path and byte length with its digest.

The `archive.pack.checkout` feature accepts `checkout` with the absolute `git_dir` and `common_dir` and checkout `identity` from `archive.checkout.read`, plus the relative `environment` path to omit. A different device or inode causes the pack to refuse. The executor verifies the Git layout and refuses a standalone checkout that owns other worktrees or a repository that uses object alternates.

The archive places the common Git directory at `.git`, omits worktree registrations and lock files, and overlays the linked worktree's own HEAD, index, ORIG_HEAD and HEAD reflog when present. An archived file that aliases the excluded environment causes the pack to refuse. The receipt adds the `archive` path and length in `bytes` for transfer.

The pack opens the source directory and the archive parent and holds those handles. It proves those opened directories are disjoint before it creates the scratch file. A bind mount of a descendant is followed back to its source, the same proof `archive.unpack` uses. A directory that changes while the handles are acquired is not packed as the opened tree. Listing, the scratch file and publication use the handles. A later change to an ancestor leaves the published file in the directory that was checked.

It walks the directory without following a link. Names at each level are sorted while they are collected. The count includes names still waiting in outer directories, and an over-limit directory is refused before the rest of its names are held. A later name of the same file is a hard link to the first. Owners and times are cleared. Permission bits are the file's own, masked to `0777`. A socket, a fifo or a device is refused. The archive is written beside its final name and moved into place when the bytes or the full mode differ.

A repeat keeps the existing inode only when the bytes and the full mode both match. Setuid, setgid and sticky are part of that mode. A difference publishes the new inode in place of the name, so another hard link keeps the previous mode.

While a file is read, the pack checks that opened inode again. Its length and change times must still match the snapshot. The pack refuses growth or an in-place edit, and the archive is one generation of the source. Before the copy beside the destination replaces it, the source is listed again. Names, inode identity, link targets and change times must match that snapshot. Drift removes the copy and leaves the destination unchanged.

| Answer | When |
| --- | --- |
| `{"sha256", "entries", "changes": 0}` | The file already holds those bytes and the full mode |
| `{"sha256", "entries", "changes": 1}` | The bytes or the full mode differed, so the new file replaced that name |
| `host.input_invalid` | The input is outside the admitted shape, the archive sits inside the source, or disjointness cannot be established |
| `archive.entry_refused` | An entry is not a file, directory or link, or the tree is past 1,000,000 entries or 8 GiB of file bytes |
| `archive.pack_failed` | A read, a write or the read-back fails, or the source changes during the pack. A link at the archive path is left as it is |

`entries` counts the files, directories and links in the archive. `sha256` is the digest of the archive file. `archive.unpack` refuses that file when the digest does not match.

So `archive.pack` meets the [five conditions](#what-a-primitive-may-be). It is one archive file. The name holds no Orbit path. The order sends the paths, the mode and the format. It reads the directory, writes the archive only when the bytes or the full mode differ, and reads it back. The format is a named field, and the primitive runs no command.

#### A cgroup, a listener and a session

`cgroup.busy.read`, `tcp.listen.read` and `user.tty.read` report one host resource and change nothing. They run no command. The Gateway sends the path, address, port, session or tty, and decides what the answer means. A process that disappears during the read, and a path or name that is not the resource, answer idle or absent. The answer never carries a process environment, a command line or file contents.

| Primitive | Input | Answer |
| --- | --- | --- |
| `cgroup.busy.read` | `{"path"}`, one absolute cgroup path | `busy` for a listed process that is still a member on a second read; `idle` for none; `absent` for a path that is not a cgroup |
| `tcp.listen.read` | Exactly one of `{"port"}` (1 to 65535) and `{"address"}` (`127.0.0.1:80` or `[::1]:80`) | `listening` with at most 32 `{"address","port"}` listeners a live process still holds; `idle` for none confirmed; `absent` when the TCP tables cannot be read |
| `user.tty.read` | Exactly one of `{"session"}` (1 to 4194304) and `{"tty"}` (`pts/<n>`, `tty<n>`, `ttyS<n>`, `tty` or `console`) | `active` for a process that still has that session or controlling terminal on a second read; `idle` for none; `absent` when `/proc` cannot be read |

With `at`, `tcp.listen.read` reads the pinned guest init's IPv4 and IPv6 TCP tables and socket descriptors. Each returned row includes `init_owned` and separate sockets remain separate rows, even when they share an address. This lets the Gateway detect another listener alongside a systemd-owned socket.

Any other input answers `host.input_invalid` before a descriptor opens. A read that cannot finish answers `cgroup.busy.read_failed`, `tcp.listen.read_failed` or `user.tty.read_failed`.

`tcp.connect.read` binds the requested source with an ephemeral port and makes one TCP handshake to the destination. It closes the connection without application data. An unavailable source returns `tcp.connect.source_unavailable`. Network errors other than connection refusal or the probe deadline return `tcp.connect.read_failed`, so a missing route cannot look like a refused connection. The optional `at: {"instance": {"project", "name"}}` takes `connect_ms` at least two seconds shorter than the total budget. It requires `tcp.connect.read_at` and verifies that the local Incus container’s network namespace is distinct and held by the same init after the read.

The cgroup path compared with a process is the mounted subtree's root joined to the path under the mount point. Mountinfo field 4 is that root and field 5 is the mount point. A subtree bind therefore stays busy while a member is still in the mounted cgroup.

`user.tty.read` reads the session and terminal from the process stat file as bytes. The comm name need not be UTF-8, so one such byte does not drop a live session. A process that disappears during the read is idle. A stat that is unreadable or larger than the read bound fails `user.tty.read_failed`.

`cgroup.busy.read` is only a partial reading of the service cgroup a restart checks. The service's main PID alone answers busy. A direct `cgroup.procs` can be empty while a child cgroup holds members, and that answers idle. Before this result can decide a restart, the caller still has to separate that main PID and its allowed workers from a terminal or a command, and refuse a child-cgroup layout it cannot read.

Each meets the [five conditions](#what-a-primitive-may-be). It is one cgroup, the listeners of one address or one port, or one session or one tty. The name holds no Orbit path. The Gateway sends every path and number. The read changes nothing. The action runs no command from the order.

#### Databases

`mysql.dump`, `mysql.restore`, `postgres.dump` and `postgres.restore` each run one sqlx session in the executor's own process. No `mysql` or `psql` client and no other program starts. Each action is receipt-fenced and targets the Node. The Gateway names the session that reaches the server and the database.

The session is `host`, `port`, `user`, `password_file` and `catalog`. `host` is a host name or address of at most 253 bytes and does not start with `-`. `port` is from 1 to 65535. `user`, `catalog`, and every database are one unquoted identifier: a letter or `_`, then letters, digits or `_`. A MySQL name holds at most 64 bytes and a PostgreSQL name at most 63. Any other name, a second field, or an unknown field fails `host.input_invalid` before a session opens. The session opens on the named database. It uses TLS when the server offers it (`PREFERRED` for MySQL, `prefer` for PostgreSQL). Each session is limited to 30 seconds.

The password file is an absolute path. The executor opens it nonblocking, without following a link, and reads it only when that descriptor is a regular file, at most 4096 bytes, dropping one trailing newline. The password stays in the executor's memory: it is never an argument, never in a child's environment, and never in the receipt, the result or the log. A missing file, a link, a FIFO, an empty file, or any other kind fails `mysql.password_unreadable` or `postgres.password_unreadable` before a session opens.

Every statement is fixed in Rust and sent as text through the simple query protocol. A statement that fails ends the session, and the server rolls back any open transaction. The failure's detail names what failed and the server's SQLSTATE, never the server's text, which can quote a row.

The executor once had `mysql.database.ensure`, `mysql.role.ensure`, `mysql.grant.ensure`, `postgres.database.ensure`, `postgres.role.ensure` and `postgres.grant.ensure`, which ran the `mysql` and `psql` clients. No operation used them after `database.create` and `database.destroy` moved to the [actions bound to a container run](#database-actions-bound-to-a-container-run), and they are gone. An order that names one is an unknown action.

##### Snapshots

`mysql.dump` and `postgres.dump` each write one snapshot of one database through one session. MySQL sets that transaction to `REPEATABLE READ` before it reads, so a server whose default is `READ COMMITTED` cannot mix two commits in the file. PostgreSQL reads in one `REPEATABLE READ` transaction. The dump only reads, so the source database stays as it was.

The file begins `DBSNAP 1`, then the engine, the source server, the source connection, the source database, and each base table. `server` and `connection` are the slugs of the Database server and the connection the Gateway admitted. A slug is lowercase letters, digits and single hyphens, at most 63 bytes. A table records its collation, then each column's name, plain type and collation, then each row. A field is lowercase hex, or `\N` for null, and each row line starts with its field count, so an empty string is not an empty line.

The file mode is `0600`. The answer is the SHA-256, the size and `changes`: 0 when that same file already held those bytes at mode `0600`. The dump opens an existing path once, without following a link, and reads the type, the mode and the bytes from that descriptor.

A dump refuses a schema it cannot restore, before it writes the file, with `mysql.schema_unsupported` or `postgres.schema_unsupported`. A key, a constraint, a default, an identity, a domain, or a type modifier is refused. An admitted column is nullable and has none of those. MySQL keeps the source table collation and each text column collation. MySQL admits `tinyint`, `smallint`, `mediumint`, `int`, `bigint`, `text`, `tinytext`, `mediumtext`, `longtext`, `date`, `datetime` and `timestamp`, and only on InnoDB. PostgreSQL admits `smallint`, `integer`, `bigint`, `boolean`, `text`, `date` and `timestamp without time zone`, and only in `public`.

Every PostgreSQL read and write names `public`. A snapshot holds at most 8 MiB, 128 tables, 32 columns and 10000 rows. Removing the file is `file.ensure` with `state` `absent`.

`mysql.restore` and `postgres.restore` take `server`, `connection` and `source`. Those are the server slug, the connection slug and the database the dump read. The file is opened only after the SHA-256, the engine and those three match. A mismatch, a link, or a file that is not the snapshot fails before a session opens. Those failures are `mysql.source_mismatch`, `postgres.source_mismatch`, `mysql.engine_mismatch`, `postgres.engine_mismatch`, `mysql.digest_mismatch`, `postgres.digest_mismatch`, `mysql.artifact_corrupt` and `postgres.artifact_corrupt`.

Restore loads staging tables and checks the admitted schema before it replaces the destination. MySQL creates each InnoDB stage with the source collation and reads it back before one rename. PostgreSQL uses one transaction and rolls it back on failure. A failure before the MySQL rename, or a PostgreSQL rollback, leaves the destination as it was, and a later restore can replace it. A repeat that already holds the snapshot answers 0. A session failure reports what failed and the server's SQLSTATE. The log and the receipt copy no row text.

##### Database actions bound to a container run

Send these actions on the durable order stream. Each input names a `run` object with the full Docker `id`, its exact `started_at`, the container loopback `port` and the login `user`. The executor verifies the running container through the local Docker socket and connects from its network namespace. The executor needs access to the Docker socket and permission to enter the namespace. Host networking and joining another container's network namespace are refused. Each attempt has a 30-second budget.

The executor reads its X25519 secret from `/etc/orbit/executor/database.key`, the [database recipient key](#the-database-recipient-key). Seal the order's credentials with libsodium to the public key the Gateway records on the Node. Send the resulting box in `sealed`, encoded in standard base64. The box opens to JSON holding `binding` and `secret`. The binding contains the exact signed `action`, `operation`, `node`, `nonce` and `input` with `sealed` omitted.

###### The database recipient key

The Node's converge makes the key pair and enrolls it. The executor install in the agent phase (`swamp/ansible/tasks/node-executor.yml`) makes `/etc/orbit/executor/database.key` once: an X25519 private key, stored as its 32 raw bytes in standard base64, owned by root with mode `0600`. A file that does not decode to 32 bytes is made again. The private key never leaves the Node. It moves only through pipes, never in a command argument, a log or the Operation result.

The converge reports the public half in its result. The Gateway records it on the Node (`nodes.executor_database_recipient`) and leaves it out of the public Operation result. The Node holds the private key, so its report wins: a changed key replaces the record. The executor intent carries the recorded key, so a Node without one never skips the agent phase by its digest.

Every database operation that seals a secret for the executor reads the recipient from the Node record. A Node with no record answers `409 database.executor_unavailable` before anything is recorded. Run `orbit node:converge <node> --base` to enroll a Node. If the key file on a Node is lost while the record stays, sealed orders fail on the Node. Run `orbit node:converge <node> --base --full`, which makes a new key and records it.

`node.agent_rekey` seals the new agent secret to the same recipient. Its `file.sealed.ensure` names `/etc/orbit/executor/database.key` as `recipient_path`, and the Gateway sends it only to an executor that reports `file.sealed.ensure_recipient_base64` ([Agent secret](/reference/node-agent#agent-secret)).

| Action | Additional input | Box's `secret` | JSON receipt output |
| --- | --- | --- | --- |
| `postgres.acl.ensure` | `cluster`, `database`, `owner`, `schema`, `identity`, `role`, `role_oid`, and `resource` | `password` | `identity`, `role_oid`, and `present: true`. |
| `postgres.acl.read` | Same as `postgres.acl.ensure` | `password` | `identity`, `role_oid`, and `present`. |
| `postgres.acl.restrict` | `cluster`, `database`, `database_oid`, `owner`, `owner_oid`, optional `schema_oid`, and `restriction` | Administrative `password` | `cluster`, `database_oid`, `owner_oid`, and `schema_oid`. |
| `postgres.catalog.read` | `database`, `selector: "tables_current_schema"`, `seal_to` | `password` | `id`, `started_at`, `database` and `sealed`. The box opens to ordered `tables` and a boolean `truncated`, with at most 500 names and a 44,000-byte plaintext limit. |
| `postgres.database.availability.read` | `databases`, a list of up to 128 distinct names. `run.user` is `postgres`. | `password` | `databases` in input order. Each item has `name`, `oid` and `allow_connections`. An absent database has null `oid` and `allow_connections`. |
| `postgres.database.create` | `cluster`, `database`, `role`, `role_oid`, and optional `attempt` | Administrative `password` | `cluster`, `database_oid`, and `role_oid`. |
| `postgres.database.drop` | `database`, `owner`, `identity`, and `fence_journal: {schema, table}` | `password` | `absent: true` and the admitted identity. |
| `postgres.database.guard` | `database`, `owner`, optional `fence_before_check`, and optional `create_binding` | `password` | PostgreSQL system ID, postmaster start in microseconds, database OID and role OID. |
| `postgres.database.read` | `cluster` and `database` | Administrative `password` | `cluster` and `database_oid`, with null recording absence. |
| `postgres.login.read` | `database`, `schema`, `role`, `database_oid`, `owner_oid`, `schema_oid`, `role_oid`, and `epoch` | The named role's `password` | `database_oid`, `role_oid`, `epoch`, and `authenticated: true`. |
| `postgres.plain.load` | `database`, `owner`, `identity`, absolute `path`, Node login `file_account` | `password`, `owner_password` | `exit_code: 0`, `bytes_read`, `tables`. |
| `postgres.role.create` | `cluster`, `role`, and optional `attempt` | Administrative `password` | `cluster` and the OID assigned by this order as `role_oid`. |
| `postgres.role.credential.ensure` | `cluster`, `role`, and `role_oid` | Administrative `password` and SCRAM `verifier` | `cluster`, `role_oid`, and `assigned: true`. |
| `postgres.role.drop` | `database`, `owner`, and `identity` with optional `confirm_role_absence`, or `create_binding` | `password` | `absent: true` and the admitted identity or creation binding. |
| `postgres.role.read` | `role`. `run.user` is `postgres`. | `password` | `system_id`, postmaster `epoch` in microseconds, and `role_oid`. A null OID records absence at the time of the read. |
| `postgres.row.update` | `database`, `schema`, `table`, `key_column`, `value_column` | `password`, signed 64-bit integer `key` and `value` | `committed: true`, `row_count` of 0 or 1. |
| `postgres.schema_acl.read` | `cluster`, `database`, `owner`, and `schema` | `password` | `cluster`, `identity`, and at most 64 ordered `relations` with `oid`, `name`, and `kind`. |
| `valkey.acl_user.ensure` | `acl_file`, the absolute configured ACL file inside the container. `run.user` is `default`. `mode` is `close` or `verify_closed`. | `password`, `new_password` | `id`, `started_at`, `saved: true`. A fallback restart adds `restarted: true` with the new start time of the same ID. |
| `valkey.config.read` | `key: "databases"` | `password` | `id`, `started_at`, positive integer `databases`. |

The `valkey.acl_user.ensure_verify_closed` capability covers both close and repeat close. `close` checks for another `default` session before changing an open ACL. `verify_closed` reads the configured ACL file and checks the live and saved password hash. Matching ACLs need no write. The executor checks for other `default` sessions before repairing an open live ACL, writes the ACL file and tries `ACL LOAD`. A server without `ACL LOAD` can use a restart of the same container ID after checking for other `default` sessions. The separate `valkey.endpoint.read` action verifies that a fresh passwordless `PING` gets `NOAUTH`.

PostgreSQL creation actions take a `cluster` with the PostgreSQL `system_id` as a decimal string and the postmaster start time as `epoch` in microseconds. The ACL `identity` contains `database_oid`, `owner_oid`, and `schema_oid`. The `resource.kind` selects `database` for CONNECT, `schema` for USAGE, `relation` with a `relation` object for SELECT, or `default` with `object` set to `table` or `sequence` for default SELECT. The schema inventory requires owner-controlled tables and sequences and refuses PUBLIC grants outside the supported scope. Run these actions with quiescent DDL and exclusive administrative writers.

These actions use the exact container's service address inside its network namespace. Set `run.user` to `postgres`. The login action opens a fresh session as the named role and requires a SCRAM exchange. Credential assignment binds the issued role OID and takes its verifier only in the sealed order. The executor suppresses statement and parameter logging in that transaction and refuses configured preload libraries.

A role creation with `attempt` (feature `postgres.role.create_attempt`) records the 32-character lowercase hex identity as a role comment in the same transaction. An exact repeat reads the marked unprivileged role and its OID. Database creation with `attempt` (feature `postgres.database.create_attempt`) requires that marked role and its admitted OID. It accepts an existing database only when that role owns it. A timeout once the write has been submitted returns `postgres.write_outcome_unknown`.

The PostgreSQL guard, drops and plain load use the inspected container run. The guard checks the dedicated login role and live database ownership. With `fence_before_check: true`, it returns that identity before checking active connections, replication slots, prepared transactions, subscriptions and the role's dependencies outside the database. The database drop checks those blockers after it fences new connections.

The database drop journals the original `ALLOW_CONNECTIONS` setting under the exact database name and OID, disables new connections, and then checks blockers and runs PostgreSQL's native non-forced drop. On refusal it restores the journaled setting for the same database. Once the database is confirmed absent, it clears the journal row. The schema and table for the journal come from `fence_journal`.

Role drop locks the role catalogue and checks database absence. `confirm_role_absence` allows a fresh order to settle an already absent role after the Gateway has a prior database-drop receipt for the same identities. The order checks the role by both name and OID. For a definitively failed create, `create_binding` carries the attempt, optional cluster, and recorded role and database OIDs. A binding with a database OID goes to the guard (feature `postgres.database.guard_create_binding`). A binding without one goes to role drop (feature `postgres.role.drop_create_binding`), which verifies that the named database is absent and requires the recorded OID and attempt comment before dropping any role.

These primitives act on one named PostgreSQL database or role. The SQL journal records the setting of that database only. The inputs describe PostgreSQL resources and use no Orbit names. The Gateway supplies the names, identities and journal location. Each drop changes a present resource and confirms its absence, including a verified repeat. Each order carries typed data and the executor selects fixed SQL statements.

Journal clear locks the database catalogue in one transaction. It refuses missing databases with `postgres.database_missing` and closed databases with `postgres.database_closed`. It deletes only journal rows whose `oid` and `datname` match both the live database and the admitted name list. An absent journal clears zero rows.

Role drop checks database absence and locks the role catalogue during its own write. Each drop journals the admitted identity before it acts and checks absence by name and OID. These actions assume that any other administrator with PostgreSQL DDL privileges coordinates through the Gateway fence.

The plain loader opens the path as the named Node account and requires a regular file owned by that account. It reads up to 2 MiB of a plain dump from `pg_dump` in UTF-8. A dump can hold 1 to 128 ordinary `public` tables, with up to 32 columns per table and 10,000 rows in total. It accepts simple built-in column types and text COPY data. The executor reconstructs typed table creates and bound row loads. It rejects additional SQL shapes before opening the write transaction.

The load checks the dedicated owner login and holds the destination relation catalogue while checking emptiness and applying the parsed dump as that owner. The transaction refuses competing destination sessions and event triggers. Its journal stores the PostgreSQL transaction ID and the result counts before committing. A recovered order uses the recorded transaction status to confirm the result.

PostgreSQL requires an authenticated login to the named database. The update requires PostgreSQL 14 or newer and locks an owned permanent heap table for the shape check and write. The integer primary key and writable integer column must be distinct. The guard refuses inheritance, partitioning, triggers, rewrite rules, row security, generated columns, foreign keys, checks and secondary unique or programmable indexes. Server settings that may log bind parameters fail with `postgres.parameter_logging`. A matched row counts even when it already holds the assigned value.

Before COMMIT, the executor journals the transaction ID, database OID, postmaster start and affected count. Recovery of an open order with that evidence checks PostgreSQL transaction status on the pinned run. A committed transaction yields the original count. An aborted transaction fails `postgres.query_failed`. Missing authoritative status after a possible COMMIT fails `postgres.write_outcome_unknown`. Recovery never sends the UPDATE again.

The Valkey ACL change requires an enabled passwordless default user in both live state and the ACL file. It checks that its own session is the only default session. A competing session fails `valkey.acl_in_use`. It records intent, replaces the default user's password list with the new credential's SHA-256 hash, saves the ACL and reads back the live and persisted default entry. It then kills other default sessions while keeping its own. Recovery verifies the saved state and absence of other default sessions using the new login. An unconfirmed effect fails `valkey.acl_outcome_unknown`.

The fenced `valkey.acl_file.create` order takes a dedicated `volume` identity, an ACL `filename` and a sealed default-user password. It opens the local volume directory without following symlinks, requires it to be empty and publishes a mode-0600 file at a vacant name. The file contains the password hash. The receipt contains only `created: true`.

The fenced `valkey.endpoint.authenticate` order takes the same endpoint fields as `valkey.endpoint.read` in an `endpoint` object, plus a sealed default-user password. It checks the published binding before and after authentication and requires PONG on the authenticated socket. The receipt returns the exact run and address with `authenticated: true`.

The durable `valkey.endpoint.read` order takes the full Docker `id`, exact `started_at`, container TCP `port` and the published socket address as `endpoint`. It checks the TCP binding before and after sending PING on a fresh socket without AUTH. The result repeats `id`, `started_at` and `endpoint` and reports `requires_password: true` only for NOAUTH. PONG reports `false`. Other replies or a changed run fail the order. The probe has a five-second budget.

###### The transient recipient key

The Gateway's native Schedule runs seal their command to this key, through `systemd.transient.exec.start`'s protected input. The executor install in the agent phase makes `/etc/orbit/executor/transient.key` exactly like the [database recipient key](#the-database-recipient-key): once, as 32 raw bytes in standard base64, root `0600`, made again only when it does not decode to 32 bytes. It also installs the profile catalogue `/etc/orbit/executor/transient-profiles.json` from the executor intent, root `0600`, and checks its SHA-256 against the Gateway's. A changed key or catalogue restarts the executor, which then reports `systemd.transient.exec.recipient.<sha256 of the public key>` and `systemd.transient.exec.catalogue.<sha256>`.

The converge reports the public half, and the Gateway records it on the Node (`nodes.executor_transient_recipient`), out of the public Operation result. The executor intent carries the catalogue and the recorded key, so a release that changes the catalogue, or a Node without a record, never skips the agent phase by its digest.

A Schedule Run goes to a Node only when the executor reports the recorded recipient's digest and the Gateway's catalogue digest. The Gateway reads the Node record first. `ORBIT_SCHEDULE_TRANSIENT_RECIPIENTS` is only a fallback for a Node that has no record yet; a Node whose record and map disagree is not certified. Run `orbit node:converge <node> --base` to enroll a Node.

##### Managed database creation

`database:create` runs four driver-neutral actions on one exact PostgreSQL or MySQL container run. They log in with sqlx at the server's published endpoint, not through a client program. Send them on the durable order stream, sealed to the Node's database recipient as above. Each attempt has a 30-second budget.

Each input names `driver` (`pgsql` or `mysql`) and a `run` object: the full Docker `id`, its exact `started_at`, the `container_port` (5432 or 3306), the published `host` (an IPv4 literal) and `port`, and the login `user`. Before any SQL, the executor reads the container from the local Docker socket. It refuses unless that run publishes `container_port` at exactly `host:port`, and it reads the run again after the work.

| Action | Additional input | Box's `secret` | JSON receipt output |
| --- | --- | --- | --- |
| `database.owner.read` | `owner`, `databases` (up to 34 distinct names: the primary, its test database and 32 workers), optional `attempt`, optional `test_prefix` (MySQL), optional `adopt_owner` | Administrative `password` | `server`, `owner` (`absent` or `own`), and `databases` in input order, each with `name` and `state` (`absent` or `own`). |
| `database.owner.create` | `server`, `owner`, `attempt`, optional `adopt_owner` | Administrative `password` and `credential`: the owner's SCRAM verifier for PostgreSQL, its password for MySQL | `server`, `owner`, and `open: true`. |
| `database.schema.create` | `server`, `owner`, `attempt`, `databases`, `test_prefix` (MySQL only, or null), `locale` (PostgreSQL `C` or `C.UTF-8`, or null), optional `adopt_owner` | Administrative `password` | `server`, `owner`, and `databases`. |
| `database.login.read` | `database`. `run.user` is the owner. | The owner's `password` | `authenticated: true`, `password_required: true`, `user` and `database` of the session. |

`server` is the server identity the read returns: `pgsql:<system id>:<postmaster start in microseconds>` or `mysql:<server UUID>`. The writes refuse another server with `database.identity_mismatch`. A name that the server holds for someone else fails with `database.name_conflict`.

The owner create makes the account locked and opens it only after its credential reads back installed. On PostgreSQL that is one transaction: `NOLOGIN`, the verifier through a session setting with statement logging off, then `LOGIN`. On MySQL the account starts with `ACCOUNT LOCK` and gets its password over TLS before it is unlocked.

The 32-character lowercase hex `attempt` tags the owner: a PostgreSQL role comment or a MySQL user attribute. A repeat with the same attempt answers the owner and databases it made. That lets the Gateway resume an unknown outcome (`database.write_outcome_unknown`).

`adopt_owner: true` marks an owner the Gateway recorded before: an Instance's shared owner, or a repair's. The read and the writes then accept any plain owner of that name, whatever attempt tagged it. The owner create installs the recorded credential again: an open owner stays open, so the Instance's other databases keep working, and a closed one opens only after the credential reads back.

On MySQL the test prefix grant covers every database under the prefix. The read and the schema create refuse with `database.name_conflict` when the server holds a database under the prefix that the order did not plan.

The schema create makes each database for the owner and reads its grants back. On PostgreSQL it sets the owner and locale, revokes `PUBLIC` and grants the public schema to the owner. On MySQL it grants the owner each database and the test prefix first, then creates the databases.

The login read first offers a wrong password and requires the server to refuse it (`database.login_unverified` otherwise), then logs in as the owner on its first database. Capability features `database.owner.create_attempt` and `database.schema.create_attempt` report attempt tagging. Failures carry a code only: `database.connect_failed`, `database.query_failed`, `database.run_unavailable` or `database.owner_login_failed`.

##### Managed database users

`database:user:create` uses the same `run` and `driver` as managed database creation. Both actions take `database`, `owner`, `username`, `attempt`, `adopt` and a `grants` object with `read_only`, `replication`, `recorded_replication` and `recorded_read_only`. The Gateway sets `adopt` only for a user recorded on that connection and supplies that user’s recorded grant mode for restoration. Live ownership otherwise requires the exact attempt tag. The executor verifies logical WAL before a replication write.

| Action | Additional input | Box's `secret` | JSON receipt output |
| --- | --- | --- | --- |
| `database.role.read` | The scoped role request | Administrative `password` | The server identity and role state (`absent` or `own`). A foreign role returns `database.name_conflict`. |
| `database.role.ensure` | The `server` identity from the read and a `private_secret` content reference | Administrative `password`, user `credential` and PostgreSQL SCRAM `verifier` | The server identity, username, attempt and successful TCP login and grant checks. |

`database.role.ensure_attempt` advertises the attempt-tagged write. `database.role.ensure_restore_grants` advertises restoration of recorded grants on a failed rotation. The content reference points to a credential box sealed to the Node and signed order. The executor fetches it into memory. For rotation it keeps the previous verifier in memory until the new credential passes or the old verifier is restored.

##### Managed database removal

`database:destroy` runs two driver-neutral actions on one exact PostgreSQL or MySQL run, with the same `driver` and `run` input, the same sealed administrative `password` and the same exact-run checks as [Managed database creation](#managed-database-creation). The drop has a 60-second budget; the restore after a failed drop has 15 more.

| Action | Additional input | JSON receipt output |
| --- | --- | --- |
| `database.removal.read` | `owner`, `users` (the connection's extra users, each `name` and recorded `replication`), `drop` (the users to drop), `databases`, optional `test_prefix` (MySQL), `attempts`, optional `adopt_owner`, `strict`, `journal` | `server`; `databases` and `users` in input order (the owner first), each with `name`, `state` (`absent`, `own` or `foreign`) and the PostgreSQL `oid`; `foreign`, the foreign names. With `strict` and a foreign name: `refused: database.ownership_unproven` and `foreign` instead. |
| `database.removal.drop` | `server`, `owner`, `owner_oid` (PostgreSQL), `users`, `databases` and `drop` (each `name` and PostgreSQL `oid`), `keep` (Orbit's users that stay), optional `test_prefix`, `attempts`, optional `adopt_owner`, `journal` | `server`, and the names of the dropped `databases` and `users`. |

A user is Orbit's when it is plain: not reserved, no superuser, create-database, create-role or row-security bypass rights, and on MySQL only `name@'%'` with no account of the name at another host. The owner has no REPLICATION and carries one of `attempts` as its tag, unless `adopt_owner` is true. An extra user may have REPLICATION only when its record says so. A database is Orbit's only when the owner is Orbit's and holds it: PostgreSQL's database owner by OID, or MySQL's grant on the database or on `test_prefix%`.

The read fails with `database.in_use` when something uses the Orbit's databases or the users to drop. On PostgreSQL that means sessions, replication slots, prepared transactions, subscriptions, or `pg_shdepend` rows of a user to drop outside those databases. On MySQL it means processlist sessions, metadata locks, definers of a user to drop outside those schemas, or foreign keys from other schemas.

On PostgreSQL the drop checks each database's OID and owner. It inserts the database's original `ALLOW_CONNECTIONS` into the `journal` table (`schema` and `table`, two plain identifiers) keyed by OID (`ON CONFLICT DO NOTHING`), sets it false, checks blockers again and runs `DROP DATABASE` without FORCE. It then drops each user by OID after another dependency check. On MySQL it repeats the whole classification in its session right before each `DROP DATABASE` and `DROP USER '<name>'@'%'`, and revokes a kept user's grants on the dropped names and the test prefix. A name already absent counts as dropped; one that changed fails with `database.identity_mismatch`.

Any failure with a known outcome, a timeout included, gives each surviving fenced database its journaled value back and clears its journal row. A failed restore answers `database.write_outcome_unknown`, which the Gateway resumes as `resume-drop`. A drop that leaves a name fails with `database.destroy_incomplete`.


##### Database reads

`database:query` (without `write`), `database:tables`, `database:schema` and `database:describe` start a `database.read` that runs `database.sql.read`. A managed server's read runs on the server Node's executor, after the usual exact-run container read. A registered external database's read runs on the Gateway Node's executor, and a SQLite file's read on the file's Node. No `psql`, `mysql` or `sqlite3` client runs.

`database.sql.read` (read only, sealed to the database recipient) takes `driver`, `run` (as above, with the connection's user as `run.user`), `database`, `mode` (`query`, `tables`, `schema` or `describe`) and `table` (for `describe`). The sealed secret holds the connection's password and, for a query, the caller's SQL. The Gateway stores that SQL only encrypted, so it never enters the order input. The action:

1. checks the input again:
   - the database name follows the registration rule: a letter or underscore, then letters, digits, `_` or `$`;
   - a `describe` table follows the table rule;
   - a query is one non-empty statement of at most 16,384 bytes;
2. attaches to the exact run and logs in as the connection's user at the published port: PostgreSQL with TLS preferred, MySQL over TLS;
3. runs the read inside a `READ ONLY` transaction with a 30-second statement limit, then rolls it back;
4. answers `columns`, `rows` and `truncated`. It stops at 500 rows or 64 KiB of values.

Values are the server's text: PostgreSQL's simple query protocol and MySQL's text protocol. A MySQL value that is not UTF-8 has each invalid byte sequence replaced by U+FFFD. SQL NULL is `null`. An empty PostgreSQL result still names its columns: the action prepares the statement without running it. The Gateway shapes the answer into the Operation's result and redacts the password and credential-shaped text from it. A refused or failed read fails the Operation with `database.query_failed`, and an unknown table with `database.table_missing`.

A registered external PostgreSQL or MySQL database takes `external` (its `host`, `port` and the connection's `user`) in place of `run`, and no container read comes first. The sealed secret holds the stored password. The action checks that the host is one name or address, then logs in the same way, with TLS preferred for both drivers, inside a 40-second limit. The password never enters an argument list, an environment or a log.

A SQLite file takes `file` (its `path` and the `owner` account) in place of `run`, and its sealed secret holds only the SQL. The executor reads the file in a helper: its own binary started as `<binary> sqlite-read`, single-threaded, with an empty environment. Both `orbit-agent` and the legacy `orbit-executor` route that argument to the helper. The executor itself never changes its user, since it runs many threads. The helper:

1. becomes the owner: no supplementary groups, the owner's group, then its user, and refuses uid 0 or a way back to root;
2. opens the path with `openat2`, refusing a symbolic link anywhere in it, and requires a regular file;
3. opens it read only with SQLite and checks that it is the same file, by device and inode;
4. sets `query_only`, a 10-second busy timeout and a limit of no attached databases;
5. runs the statement under an authorizer that allows only reads and the read pragmas the Gateway allows. It refuses writes, `ATTACH`, `DETACH`, `VACUUM`, extensions and file functions;
6. answers as the other drivers do, within the same limits, and exits.

Because the helper is the owner, SQLite makes any side file it needs, such as a `-shm` for a WAL file, with the owner's account, as the application would. A file that is missing, unreadable or not the owner's fails the read with `database.query_failed`. SQLite is bundled in the executor (rusqlite, MIT; SQLite is public domain).

Each read takes its own fence (`database_read:<id>`), so reads of one connection run side by side.

The action runs outside the journal and the target lock: the Node keeps no answer, and a resend is a fresh read. The rows travel only in the in-flight receipt, which the receipts stream (WorkQueue) deletes once the Gateway acknowledges it. The step row keeps only the counts (`row_count`, `truncated` and the number of columns). The rows are stored only in the Operation's result.

##### Database writes

`database.sql.write` requires the host family and the `database.sql.write_receipt` feature. The order binds `driver` and one placement. Managed writes take `run` and `database` after a journaled Docker container read on the server Node. External writes take `external` and `database` and run on the Gateway Node. SQLite writes take `file` and run on the file's Node. SQL and the connection's own password travel only in the sealed secret. A SQLite file has no database password.

PostgreSQL and MySQL run one statement through sqlx. The SQLite helper drops to the named non-root owner before opening the checked file and its sidecars. It can create a missing file in the checked parent and rejects symbolic links, attachments, extensions and file functions. The helper uses rusqlite and reads no result columns.

The executor journals the claim before execution and the outcome before sending the receipt. The claim omits the sealed SQL and login. An identical Operation, step and target can recover the receipt without executing the statement again. A proven receipt contains only the bound target evidence and a typed count. The Gateway projects `backend: active`, `row_count` and `truncated: false`.

PostgreSQL uses a 25-second server-side statement timeout. MySQL uses 25-second row and metadata lock timeouts. Before it sends SQL, the executor syncs the connection ID, server UUID, server start time and session marker to the journal. If MySQL loses the result or hits the client deadline, the executor uses the same login to cancel the marked session's query and waits for the session to leave the server.

After the drain deadline for an interrupted or unconfirmed MySQL write, `database.sql.write_drain` checks the original journal identity and process list. It accepts a sealed login and returns the verdict and the recorded session identity when available. The Gateway retries the read with bounded backoff and releases the fence once it has proof the session stopped or the SQL was never sent. The Operation reports `database.write_outcome_unknown` when the original result is missing. An operator can request the same typed check for a held fence. See [Direct SQL writes](/reference/database-connections#direct-sql-writes).

##### Managed database import

`database:import` loads a caller's dump into one empty managed database as its owner, with sqlx at the server's published endpoint. No `psql` or `mysql` client runs. A load can take up to an hour, so it is two actions: a short start that never holds the executor's target lock for the load, and a read the Gateway polls.

`database.dump.load.start` (at most once, sealed to the database recipient) takes `driver`, `run` (as above, with the owner as `run.user`), `database`, `path`, `file_account` (the Node's SSH user, as the Node record names it) and `load`, 32 lowercase hex digits that name the load. Its box's `secret` is the owner's `password`. In order, it:

1. checks the path rule again: absolute, `.sql` or `.sql.gz`, only letters, digits, `.`, `_`, `-` and `/`, no `.` or `..` part;
2. opens the file as the SSH user (see the file rules below);
3. attaches to the exact run and logs in as the owner over TCP at the published port: PostgreSQL with SCRAM, MySQL over TLS;
4. proves the database is the recorded one: the session's user and database are the owner and the recorded database (see the identity rules below);
5. counts the tables: PostgreSQL relations of kinds `r`, `p`, `v`, `m` and `f` outside `information_schema` and `pg_*`, MySQL tables and views with `TABLE_SCHEMA` the recorded name. More than 0 refuses.

The file rules of step 2:

- The open runs on a thread with the SSH user's uid and gid and no supplementary groups. An account with uid 0 is refused.
- `openat2` refuses a symbolic link anywhere in the path.
- The open does not block, so a named pipe never holds it.
- The open file must be a regular file that this user owns.

The identity rules of step 4:

- On PostgreSQL the database's owner (`datdba`) is that role.
- The role has no superuser, create database, create role, replication or row-security bypass right.
- The role is a member of no role, so no `SET ROLE` reaches `pg_execute_server_program` or `pg_read_server_files`.
- On MySQL the session is `owner@%`, with no active role and no granted role.
- The MySQL owner has no global privilege but `USAGE`. sqlx never offers MySQL's `LOCAL INFILE`.

A refusal in steps 2 to 5 answers at once with `outcome` `file_refused`, `login_failed` or `not_empty`, `database_state: unchanged` and, for `not_empty`, `tables`. Otherwise the start answers `{"state": "loading"}` and the load goes on on its own thread.

The load streams the file (gunzipped for `.sql.gz`) through a statement splitter that follows the client's own rules (`apps/agent/crates/host/src/sql_dump.rs`):

PostgreSQL:

- The whole load runs inside one transaction.
- `COPY … FROM stdin` data goes through sqlx's copy-in as bytes.
- Only the header `\restrict <key>` and its matching `\unrestrict <key>` (pg_dump 17.6 and later) are dropped.
- Any other psql meta-command stops the load. So do transaction control, a `COPY` that is not from `stdin`, and a client encoding other than UTF-8.
- Before the commit it checks the database OID, the postmaster start and the run again.

MySQL:

- Each statement runs as the client would send it. `/*!…*/` reaches the server.
- The client's `DELIMITER` line is followed.
- The splitter reads `@@SESSION.sql_mode` at the start and after every statement that names `sql_mode`. So `NO_BACKSLASH_ESCAPES` decides how literals end.
- A statement above `max_allowed_packet` stops the load. So do a client command (`\…`, `system`, `source` and the rest) and a `USE` of another database.
- A `_binary '…'` literal whose bytes are not UTF-8 is sent as `_binary X'…'`, the same bytes. Any other text that is not UTF-8 stops the load.

The load has a hard limit of 3600 seconds from the start, its rollback and recount included, so it always ends with a result. On a failure PostgreSQL rolls back. Then the load counts the tables again: `database_state` is `empty` with none, `partial` with some (MySQL commits as it goes), or `unknown` without a count. The result keeps the server's error as code and line only: `ERROR 1146 (42S02) at line 3` for MySQL, `ERROR 42P01 at line 3` for PostgreSQL, or the splitter's reason, such as `meta command at line 2`. It never carries a message, a name or data.

`database.dump.load.read` (read only, outside the journal) takes `load` and answers `{"state": "running"}`, `{"state": "finished", "result": {…}}` or `{"state": "lost"}`. The result has `outcome` (`ok` or `failed`), `database_state` (`done` on success), `exit_code` (0, or 1 on a failure), `bytes_read` (bytes of the file itself, before gunzip), `tables` and, on a failure, `error`. A finished result stays in `/var/lib/orbit/executor/database-loads/` (root only) for a week, so a read after an executor restart still answers it. A load that a restart cut short reads as `lost`.

#### One nftables table

`nft.table.ensure` converges one nftables table in the `inet` family, or deletes it. `nft.counter.read` reads the anonymous counters on the rules of that same table and changes nothing. The order names the table. Neither action reads or writes ufw, and neither changes any other table.

The order's target is `<node>:<scope>`, the Node's part for that caller. The Gateway signs both actions only for that scope's table. The model forwarder signs as `ai-router-forwarder` and may name only `orbit_ai_router_forwarder`. The instance egress proxy signs as `instance-egress` and may name only `orbit_instance_egress`. Another scope's table, a bare node id, and any other name, such as `neighbor` or `filter`, are refused before the order is signed, so removal never deletes it.

`nft.table.ensure` takes `{"family": "inet", "table", "state"}`. `state` is `present` or `absent`. Present also takes `chains`, and may take `sets`. Absent takes neither, not even an empty list. The family is exactly `inet`. A name is 1 to 64 characters: a letter or `_`, then letters, digits or `_`, and not a keyword of the nftables language (`table`, `flush`, `fwd` and the rest the executor refuses). An unknown field, or `null` where a value is required, is `host.input_invalid`.

A set is `{"name", "type": "ipv4_addr", "interval"?, "elements"}`. An element is an IPv4 address or a prefix `a.b.c.d/len`. The prefix must name its network address, so `10.1.2.3/8` is refused. A prefix shorter than 32 requires `"interval": true`.

A chain is `{"name", "rules"}`. A base chain also takes `"type": "filter"`, `hook` of `input`, `output` or `forward`, `priority: {"base", "offset"}` and `policy` of `accept` or `drop`. A regular chain takes none of those four. `base` is `raw`, `mangle`, `dstnat`, `filter`, `security` or `srcnat`. `offset` runs from -100 to 100. The executor compares the resulting priority number, so a repeat does not depend on how that number was spelled.

A rule is `{"match"?, "counter"?, "statement"}`. `counter` defaults to false and `match` defaults to empty. A table holds at most 16 sets and 16 chains, a set at most 64 elements, a chain at most 32 rules, and a rule at most 8 matches.

| Match | Shape |
| --- | --- |
| IPv4 destination | `{"ip": {"daddr": {"address": "a.b.c.d"}}}` or `{"ip": {"daddr": {"set": "name"}}}` |
| TCP port | `{"tcp": {"dport": n}}`, `n` from 0 to 65535 |
| Transport port | `{"th": {"dport": n}}` |
| Interface | `{"iifname": {"op": "==" or "!=", "name"}}` or the same with `oifname`. The name is 1 to 15 characters, a letter then letters, digits, `_`, `.`, `:` or `-` |
| Account | `{"meta": {"skuid": {"op": "==" or "!=", "user"}}}` |
| Layer 4 protocol | `{"meta": {"l4proto": ["tcp", "udp"]}}`, one or two of `tcp` and `udp`, each once |
| Network family | `{"meta": {"nfproto": "ipv4" or "ipv6"}}` |
| Connection state | `{"ct": {"state": {"op": "==" or "!=", "value"}}}` with `new`, `established`, `related`, `invalid` or `untracked` |
| Local destination | `{"fib": {"daddr": "local"}}` |

`statement` is `"drop"`, `"return"`, `{"reject": "plain"}`, `{"reject": "tcp reset"}` or `{"jump": "chain"}`. The jump names a chain of this same table. A `meta` object holds exactly one of `skuid`, `l4proto` and `nfproto`. An address object holds exactly one of `address` and `set`, and the set is one of this table.

A user name is an account name. The executor resolves it with `getent` and writes the numeric uid. An account the host does not resolve is `nft.user_unknown`, and `nft` does not run.

Present reads the named table. Sets, chains and rules that already match are left in place, so the counters and the table handle stay, and the answer is `0`. Any other present table is replaced by one `nft` transaction that deletes that table and writes it again, then reads it back. The answer is `1`. A replace starts the counters from zero. The read-back must be the table asked for. A table that holds an object this action does not model, such as a map or a verdict outside the statements above, is replaced.

The comparison includes the table's flags. No flags and an empty list are the same, and that is what this action writes. A flag such as `dormant`, which leaves the base chains unregistered, means the table differs even when its sets, chains and rules match. Install then replaces it and answers `1`.

Absent deletes that table and answers `1`, or answers `0` for a table that is already gone. A repeat of absent is `0`. The delete names that table only. The signer has already admitted that this caller owns the name.

`nft.counter.read` takes exactly `{"family": "inet", "table"}` and answers `{"counters": [{"chain", "rule", "packets", "bytes"}]}`. `rule` is the rule's index in that chain, from 0. A rule with no counter is omitted. Two counters on one rule are two entries with the same index. The read lists only the named table, so a neighboring table's counters are absent from the answer. More than 256 counters is `nft.counter_read_failed`.

A named counter reference is a string and is skipped. An anonymous counter is an object and is returned with that rule's index. A named reference leaves the anonymous counters in place, at the same rule indexes.

Both actions validate the typed input before the first `nft` command. Invalid input leaves the named table and every neighboring table as they were.

| Code | Meaning |
| --- | --- |
| `host.input_invalid` | The input is outside the shape above |
| `nft.user_unknown` | A rule names an account the host does not resolve |
| `nft.ensure_failed` | `nft` or `getent` fails, or the check refuses the script |
| `nft.not_converged` | The table read back is not the one asked for, or a deleted table is still there |
| `nft.table_absent` | `nft.counter.read` names a table that is not there |
| `nft.chain_read_failed` | The executor could not read a complete numeric listing of the named guest chain |
| `nft.counter_read_failed` | The counter read fails, or the table has more than 256 counters |

The commands are fixed in Rust. The order carries no script, no `nft` argument and no ruleset text. Each `nft` command runs within 10 seconds on `PATH=/usr/sbin:/usr/bin:/sbin:/bin`.

- `nft -j list tables`
- `nft -j list table inet <name>`
- `nft --check --file -`, with the built script on stdin
- `nft --file -`, with that same script
- `nft delete table inet <name>`
- `/usr/bin/getent -- passwd <user>`

The script is one transaction for the named table: it creates the table, deletes it, and writes its sets and chains. It never contains `flush ruleset`.

So `nft.table.ensure` meets the [five conditions](#what-a-primitive-may-be). It is one inet nftables table. The name holds no Orbit path. The Gateway sends every set, chain and rule. It reads, replaces the table only where it differs, and reads it back. The script is fixed in Rust. `nft.counter.read` meets the same conditions for the counters of that table, and it only reads.

#### Inside an instance

`file.ensure`, `file.read`, `account.read` and `dotenv.ensure` take an optional `at`: `{"instance": {"project", "name"}}`, one Incus instance on the Node. The resource is the path inside that instance. `file.ensure`, `file.read` and `account.read` reach it through the fixed `incus --project <project> file` subcommands alone, never `incus exec`, so nothing runs inside the instance: the Incus daemon reads and writes the path itself, and no user inside it is named.

`file.line.ensure` and `json.ensure` take that same `at`. Each edits one file through the verified root of a local container and runs no command inside it. `incus file` is not used. An older executor refuses `at`.

Only an omitted `at` selects the Node. An `at` of `null`, and a positional array for `at`, `instance`, `owner`, `content` or `blob`, fails `host.input_invalid` before any lookup or write. The names must be ones Incus admits.

An instance name, as Incus 7.0.2 admits it, holds 1 to 63 ASCII letters, digits or `-`. It has no `-` at either end, and it is not a decimal number that fits u64.

A project name, as Incus 7.0.2 admits it, holds 1 to 64 bytes. Its first and last byte is ASCII alphanumeric. It holds no Unicode white space anywhere, and none of `_`, `/`, `$`, `?`, `&`, `+`, `"`, `'`, `*` or a backtick. `:`, control characters and DEL are admitted.

Apart from the naming rule, a project name with a NUL fails too, because no command argument can carry one. The executor passes each name as one argument of `incus`.

`dotenv.ensure` with `at` (feature `dotenv.ensure_at`) takes the same `at`, path, user and values as on the Node. The user is resolved from that instance's `/etc/passwd` and `/etc/group`, as `account.read` with `at` does, and the file's uid inside the instance must be that uid. A guest-only account is admitted. A numeric id that names a different account on the Node is not.

The entry is opened in the verified local container before any byte is read. It must be a regular file of at most 1 MiB, the same bound as `file.read` with `at`, and the bytes are read from that inode. A later check, the one before publication included, continues only while that path still names the same inode.

A missing path, a link, a folder, a device, a FIFO, a larger file, another user's file, or an `at` that is not this object fails before a write (`dotenv.ensure_failed`, or `host.input_invalid` for the shape). The owner is the open file's uid and gid, translated through the init's `uid_map` and `gid_map`. The mode is that file's permission bits. An id the map does not translate fails `dotenv.ensure_failed` before a write.

A value is written as text, so `$VAR` and `${VAR}` stay those characters. An existing assignment whose text holds an unescaped `${` stays, every ordinary duplicate of a named key is updated, and every other byte stays, line endings included. A bare carriage return, or a multiline value of a named key, fails `dotenv.ensure_failed` and the file is unchanged.

The new bytes are written beside the file. That copy must hold the same owner, mode, access list and other extended attributes as the verified inode. A different inode at the staged name is not published, and the original file stays.

Publication holds an extra link to the original inode, then renames a new link of the opened copy over the path. The extra link stays until the path is checked. It is dropped only after that path names the copy, or the original inode is back there. When the path does not name the copy, the original inode is put back, including when the replaced name was that inode's only directory entry, and the call fails.

An attribute set larger than 61,440 bytes, or one that cannot be copied onto the new file, refuses the replacement and leaves the original file unchanged. A transfer that stops is discarded, so the original bytes, owner, mode and attributes survive.

No `incus exec` runs. The bytes move through `incus file`. The type check, the owner and the rename use the verified root. A repeat answers 0. An older executor refuses `at`.

Each state first reads what the entry at the path is, itself, without following a final link ([how](#how-the-entry-is-read)).

| State with `at` | Input | Work |
| --- | --- | --- |
| `file` | `path`; `content` a blob or `{"node_file": path}`, an absolute plain file on the Node, opened without following a link; optional `source_sha256`, which a `node_file` must hash to; `owner` `{uid, gid, mode}`, numeric ids inside the instance | See [A file](#a-file) |
| `directory` | `path`, `owner` `{uid, gid, mode}` | See [A folder](#a-folder) |
| `absent` | `path`, optional `recursive` | See [Absent](#absent) |

`node_file` is valid only with `at`; on the Node, `source_path` names a Node file. `link` and `from_sha256` are not admitted with `at`. The answer keeps its shape: the number of changes.

##### A file

A file that is there is pulled with `incus file pull --archive`, which keeps its uid, gid and mode, into a private folder under the Node's `/tmp`. It is hashed and compared, and the folder is removed.

When the digest, uid, gid and mode all match, the answer is 0 and nothing is written. Otherwise, and for a missing file in a parent folder, `incus file push` writes the bytes the executor read and hashed, from standard input, with the owner and mode. A read-back of the same four facts must match, else `file.ensure_failed`, and the answer is 1. A link, a folder or a parent that is not a folder fails `file.ensure_failed`, and nothing is written.

##### A folder

A folder that is there answers 0 without an owner or mode check, because no `incus file` command reads a folder's own owner and mode. That limit is accepted. It never repairs an existing folder's owner or mode: a flow that needs them known removes the folder first, as `tasks.sync` does.

A missing folder is made with `incus file create --type directory` and the owner and mode, only in a parent that is a folder, because Incus would also make the missing parents. Its owner and mode are then read back from a `--archive` copy of the new, empty folder. Incus sets an owner it cannot map as `0:0` and reports success, so a read-back that differs fails `file.ensure_failed`. A link or a file in the folder's place fails too, because `incus file create` would follow the link.

##### Absent

A missing path answers 0. A file or a link is removed itself with `incus file delete`; a link's target stays. A folder is removed with its tree by `incus file delete --force` only when `recursive` is set; without it, `file.input_invalid`. `--force` follows a final link, so it is only used on an entry read as a folder. The path is read again and must be gone.

##### How the entry is read

`incus file pull --archive` keeps a final link as a link. Into a Node folder that does not exist, it fails before it copies anything, on its client's first local call for the entry: `mkdir` for a folder, `symlink` for a link, `open` for anything else. The client exits 1 for every failure, so its messages are the only signs, as `file does not exist` is for a missing path.

Known limits of `incus file`, which no subcommand can lift:

- A device or a pipe reads as a plain file. The client opens it as one, and `--archive` copies it as an empty file.
- So a device or a pipe at the destination can satisfy a matching `file` order, which then answers 0, or receive a push.
- No subcommand reads the link count. A file with another hard link cannot be told from one without, and a write changes every name of the file.
- `incus file push` truncates and writes the file in place. No subcommand renames, so an interrupted push can leave a partial file.
- After a partial push, the next run reads a digest that differs and writes the file again.

`file.line.ensure` and `json.ensure` with `at` do not use these calls. They stat the guest inode, refuse a device or a second hard link, and replace the name only after the staged bytes are synced. `json.ensure` maps the order's guest ids through the instance id map before it sets the owner. `json.ensure` publishes a missing name with `RENAME_NOREPLACE`.

The entry is read in one call and changed in the next, so an entry swapped in between is not seen.

##### file.read inside an instance

`file.read` with `at` (feature `file.read_at`) reads what the entry at the path is, itself, as [above](#how-the-entry-is-read). The Node runs `incus file pull`, or for a FIFO, socket or device only `fstat`s the entry, and nothing runs in the instance.

Its content stays as it was, but the Incus daemon opens a plain file in the instance plainly, so that entry's access time advances on the read. A final link's target is never opened, so its access time stays.

It answers `{"state": "absent"}` for a missing path, or `{"state": "present", "type"}` with `type` `file`, `directory`, `symlink`, `fifo`, `socket`, `char_device` or `block_device`. A final link is never followed.

A FIFO, socket or device in a verified local container (verified as [Row 2 options](#row-2-options) describes) is never opened for reading. Its entry opens `O_PATH | O_NOFOLLOW` from the container's root with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` and is only `fstat`ed. It answers `uid`, `gid` and `mode`, the numeric owner and permission bits inside the instance, and no `sha256`. A host id that the instance does not map reads as `65534`, as `stat` inside the instance shows it. A nested Node's `/run/orbit-executor.sock` reads `socket` this way. Any other entry, and a container that cannot be verified, is read through `incus file` as follows.

Real check, 2026-12-06, in a migration clone against its nested Node `nested-app-dev` with the production `NodeSystem`: `/run/orbit-executor.sock` read `socket` with `uid` 0 and `mode` `0660`, where `incus file pull` fails `no such device or address`; the bind-mounted `/dev/null` read `char_device` owned by 65534; `/etc/hostname` read as before.

A plain file is copied once with `incus file pull --archive` into a private folder under the Node's `/tmp`, which is removed again. That copy gives `sha256`, `uid`, `gid` and `mode`, the file's numeric owner and permission bits inside the instance, and the asked `content` range and `size` under the rules of `content` above. A folder or a link answers its type alone, because no `incus file` subcommand reads its own owner or mode.

Every pull of the read, the probe of the entry's type included, runs as `prlimit --fsize=1048577:1048577 -- incus …`, so the kernel stops the client's write on the Node at 1 MiB and one byte.

A copy that reaches that bound fails `file.read_failed` as larger than the read bound, with or without `content`, and its partial copy goes with the private folder. So a file read with `at` holds at most 1 MiB, and a device that keeps producing bytes, such as `/dev/zero`, never fills the Node's `/tmp`.

`content` on anything but a plain file fails `file.read_failed`, and so does a failed `incus file` call, such as for an instance that is not there. Only a path that is gone answers `absent`, also when it goes between the probe and the copy. A refused or broken transport at either call, a folder in the file's place at the copy, or a staged copy whose owner or bytes cannot be read fails `file.read_failed`. A refused `at` or path fails `host.input_invalid` before any call. Without `at`, the answer is byte for byte the Node's read above.

Named limits, beside those of `incus file` above: a folder or a link has no owner or mode in the answer. Some limits apply only in an instance that cannot be verified as a local container. There, a device within the bound reads as a file, and a socket fails `file.read_failed`. A FIFO reads as a file at the probe, and its copy fails `file.read_failed`: Incus answers `illegal seek`, or, with no writer, the pull waits until its 300 s limit.

A link at the path answers `symlink`. A reader that follows the link, such as `grep` on the path, would read its target instead. Driver decision, 2026-11-30: this divergence is accepted, because only a hand-made link of that name meets it. A Gateway flow that looks for a marker in the file reads `symlink` as no marker.

`account.read` with `at` pulls the instance's `/etc/passwd` and `/etc/group` with `incus file pull` and answers the same shape as on the Node. It takes the line of the user's name, then the group line whose gid, read as a number, is the primary gid. Only these files are its source inside the instance. No line of the name answers absent. A missing file, bytes that are not UTF-8, a line it cannot parse, or no group of the gid fails `account.read_failed`. The Gateway uses the uid and gid it answers as the numeric owner of a `file.ensure` or `json.ensure` with `at`.

#### A unit inside an instance

`systemd.unit.read` (feature `systemd.unit.read_at`), `systemd.unit.restart` (feature `systemd.unit.restart_at`) and `systemd.unit.signal` (feature `systemd.unit.signal_at`) take the same optional `at`, `{"instance": {"project", "name"}}`, with the same naming rules and refusals as [Inside an instance](#inside-an-instance). The unit is then the unit of that instance's system manager. Only an omitted `at` selects the Node. An `at` of `null`, an array, or an extra field fails `host.input_invalid` before any call.

With `systemd.unit.read_guest_diagnostics`, pass `diagnostics: true` and `at` to read one guest service's `active_state`, `sub_state`, `result`, `exec_main_status`, and `n_restarts` from the same systemd query.

Each call runs the same fixed `systemctl` argv as on the Node, as root inside the instance with an empty environment:

`incus --project <project> exec --disable-stdin <name> -- /usr/bin/env -i /usr/bin/timeout <limit> /usr/bin/systemctl <fixed verb and properties> -- <unit>`

`<limit>` is the call's own limit, in seconds and milliseconds: the read's `budget_ms`, or what is left of the restart's budget. The outer `incus` runs under the same limit. Driver decision, 2026-11-30: this is targeting under decision (a) of [Git inside an instance](#git-inside-an-instance). The argv is fixed, the unit name is checked, and no field of the order names a user. It runs as root, unlike Git's `at`, because the system manager needs root for a restart.

Before the first `systemctl` call, `GET /1.0/instances/<name>/state?project=<project>` on the Node's own Incus REST API reads the instance's state, with the project percent-encoded in the request. No `incus` CLI process starts. It never starts the instance. A state other than `Running`, an instance or project that is not there, or a state that does not read fails `unit.read_failed` for the read, `unit.restart_failed` for the restart and `unit.signal_failed` for the signal, before any call inside. The answers, codes, limits and order of calls are the same as on the Node.

A restart or a signal with `at` is at most once per order, as on the Node, and a signal reaches the main process the instance's systemd names; its answer's `main_pid` is the instance's own. The parity restart runs on the Node only: `at` with `parity` fails `host.input_invalid`.

`systemd.unit.restart` takes an optional `reset_failed` (feature `systemd.unit.restart_reset_failed`), a boolean. With `true`, when the first `show` reads `ActiveState=failed`, the restart runs `systemctl reset-failed -- <unit>` before `systemctl restart --no-block -- <unit>`, under the same deadline. This is the order of calls `instance.fleet_ready` makes. A unit in any other state is not reset. A reset that fails, or that answers at or after the deadline, fails `unit.restart_failed` or `unit.restart_timeout`, and no restart runs.

`false` or an omitted field restarts exactly as before. `null` or a value of another type fails `host.input_invalid`, and so does `reset_failed` with `parity`. It also applies with `at`. It matters for a unit at its start limit, whose plain restart systemd refuses ("Start request repeated too quickly") until the failed state is reset.

They meet the [five conditions](#what-a-primitive-may-be). Each acts on one unit, in one named instance or on the Node. They hold no Orbit name: the Gateway sends the instance, the unit and every limit. A read only reads, and a restart is one per order as before. The input is typed: `incus`, `env`, `timeout`, `systemctl` and every verb are fixed in Rust, and the order carries no command or argument list.

#### Row 2 options

ADR 0271 row 2 (`instance.create`, `instance.complete`, `instance.finalize`) composes from these options. Each is optional, has its own feature in the host family's `features()`, and has no `FamilySince` entry or version gate. Without it, the action runs and answers byte for byte as before, and an earlier executor refuses the field with `host.input_invalid`, so the Gateway sends it only to a Node that reports the feature. No flow sends them yet.

`file.ensure` `state: "link"` with `at` (B7 of the row 2 list) is split out to a follow-up task. `file.ensure` is as on main and refuses `at` with `link` as `host.input_invalid`.

**Inside a verified local container.** `file.read` `filesystem` and `seal_to`, its metadata read of a FIFO, socket or device with `at`, and `hostname.ensure` with `at` act through one mechanism, and never through `incus file`. `dotenv.ensure` with `at` uses the same verification for its type check, the read of that inode, the owner of that open file and its rename. Before any action, the executor establishes the container. It reads Incus through the Node's own REST API over its unix socket (`GET`, the project percent-encoded in the request), so no `incus` CLI process starts:

1. `/1.0/instances/<name>` must read `type: container`; a virtual machine's state names the Node's QEMU process.
2. `/1.0` reads this server. A clustered server must name the instance's `location` as its own `server_name`. Incus forwards a state request to the member that holds the instance.
3. The state must read `Running`, with an init pid above 1.
4. `/proc/<pid>` is opened once as a directory. Its cgroup v2 path must start with the instance's payload cgroup (below).
5. Its `mnt` and `uts` namespaces must differ from the executor's own.
6. Its `root`, opened through that same descriptor, is the root every path walks from.

Incus names the payload cgroup `lxc.payload.<name>` in the `default` project and `lxc.payload.<project>_<name>` in any other. Anything that does not match fails before any action. At the end the pid is read again, and the process is read through the `/proc/<pid>` descriptor opened at the verification. A pid that changed, a process that ended, or a process outside the payload cgroup fails. A process that ended answers nothing through that descriptor, even when its pid number now names another process.

Every path inside walks from the root descriptor with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV)`. No link on the way is followed, inside the root or out of it, and no mount is crossed. `filesystem` alone crosses mounts, because the mount is what it reports. The entry itself is then read or renamed through the descriptor of its parent:

- A read opens the entry `O_PATH | O_NOFOLLOW` with the walk's `openat2` flags and checks it with `fstat`.
- An entry on another mount fails, such as a file bind-mounted at the leaf.
- Only a regular file is then opened for reading, through `/proc/self/fd/<n>`, and checked again. Nothing else is ever opened for reading.
- A read stops at its cap plus one byte. A larger file is refused.
- A write creates a fresh entry in the parent with `O_CREAT | O_EXCL | O_NOFOLLOW`. A name that is there fails, whether it is a link or another hard link of some file.

**Owner of a sealed guest read.** `file.read` with `seal_to` and `at` answers the file's `uid` and `gid` as the instance sees them (through its `uid_map` and `gid_map`, as `account.read` with `at` answers an account) and its `mode`, from the descriptor whose bytes it read. [`env:import`](/cli/env/import) requires that owner to be the Instance user.

**Path bounds.** The path of `filesystem` and of `seal_to` is absolute in its one spelling, each component at most 255 bytes and at most 4096 bytes in all. Anything else fails `host.input_invalid` before any I/O.

**`file.read` `filesystem: true`** (feature `file.read_filesystem`): `{"path", "filesystem": true}`, alone, with an optional `at`, and with no `content` or `seal_to`. It answers `{"state": "present", "filesystem"}`, where `filesystem` is the type that `fstatfs` reports for the path itself, opened `O_PATH | O_NOFOLLOW`. The names are `tmpfs`, `ext4`, `btrfs`, `xfs`, `zfs`, `overlayfs`, `fuse`, `proc`, `sysfs`, `cgroup2`, `devtmpfs` or `ramfs`, else the magic number in hex. A missing path answers `absent`.

A final link answers `{"state": "present", "type": "symlink"}` and no file system, so a link is never taken for the folder it points to.

With `at`, inside a verified local container as above, the path resolves from the root descriptor with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`. A link on the way fails `file.read_failed`, and the mounts crossed are the instance's own. Nothing runs inside the instance. `instance.create`'s `club_key` step reads `/run` and the key folder this way and refuses anything but `tmpfs` (`instance.nested_club_key_not_tmpfs`, the Gateway's code).

**`file.read` `seal_to`** (feature `file.read_sealed`): an X25519 public key in standard base64, checked as the Conn primitives check theirs (32 bytes, contributory), and only with `content`. It answers `content: {"offset", "length", "sealed"}`, the range's bytes sealed to that key (a sealed box) in place of `base64`. The digest of the whole file stays in the answer as the guard of the write that follows.

**Guarded sealed reads** (feature `file.read_sealed_guard`) take `guard: {"uid", "max_size"}` with a sealed range on the Node. The byte limit must be between 1 and 1048576 inclusive. The opened regular file must belong to that numeric UID and fit the whole-file limit before reading. An unsuitable file or a change during the bounded read returns `file.read_guard_unmet`. Match the size and SHA-256 across range receipts before joining their contents.

On the Node the range is read as without the option. With `at`, inside a verified local container as above, the parent opens with no link or mount on the way, and the entry is read once as a regular file of at most 1 MiB. A link, folder, device, FIFO or larger file at the path fails `file.read_failed`, and nothing else is read. That answer holds no `uid`, `gid` or `mode`.

The clear bytes appear in no answer, receipt, journal or log. `file.read` is a read outside the journal. A failed sealed read answers its code with the fixed detail `the sealed read failed at <step>`, where the step is the guest read, the Node read or the seal, so no guest diagnostic reaches the log. `seal_to` without `content`, `null`, or a key that is not a contributory X25519 key fails `host.input_invalid`. `instance.create`'s checkout reads the default's `.env` this way.

**`hostname.ensure` with `at`** (feature `hostname.ensure_at`): `{"hostname", "at"}`, inside a verified local container as above. The name rules are the Node's. `/etc` opens with no link or mount on the way, and `/etc/hostname` is read in it as a regular file of at most 256 bytes. A link, folder, device, FIFO or larger file refuses `hostname.state_ambiguous` before any change. An `/etc` reached through a link fails `hostname.ensure_failed`.

Where the file differs, the new content is written as follows:

1. A fresh entry is created in that `/etc` descriptor with `O_CREAT | O_EXCL | O_NOFOLLOW`.
2. The bytes are written. `fchown` and `fchmod` set the old file's owner and mode, or the owner of `/etc` and `0644` for a new file. `fsync` syncs it.
3. `renameat` moves it over `hostname`, and the folder is synced. A failed write or rename removes the new entry.

Only the named entry is replaced. Another hard link of the old file, or what a link pointed to, is never written.

The init's UTS namespace is opened once, at the verification, as `ns/uts` through the init's `/proc/<pid>` descriptor. It is never reopened by its pid number, so a pid that a Node process reuses cannot name the Node's namespace. A namespace with the device and inode of the executor's own `/proc/self/ns/uts` fails `hostname.ensure_failed`.

Before each write, of the file or of the kernel name, the pid is read again and the pinned process must still be in the payload cgroup. The namespace must still differ from the executor's own. Otherwise the call fails `hostname.ensure_failed` before that write.

The kernel name is read and, where it differs, set through that descriptor by a thread of its own. The thread checks again that the namespace is not the executor's own, joins it with `setns`, calls `sethostname` and ends. The executor's other threads keep the Node's namespace.

Both are read back. The file's bytes, uid, gid and mode must all be the ones written, and the kernel name the one asked. The read-back opens the entry again without following it. A read-back that differs fails `hostname.not_converged`; a pid that changed, a failed write, rename or `sethostname` fails `hostname.ensure_failed`. It answers the number of the two that changed.

**`systemd.unit.ensure` with `at`** (feature `systemd.unit.ensure_at`): only with `strict`; `at` without it fails `host.input_invalid`. The Incus REST API first reads the instance as running, else `unit.apply_failed`. Each strict call then runs as [A unit inside an instance](#a-unit-inside-an-instance) runs it, under `budget_ms`, and each read also asks `--property=NeedDaemonReload`.

With `systemd.unit.ensure_activity_at`, a strict guest order can omit `enabled` and set `state` to `running` or `stopped`. The executor changes only the unit's activity and checks that its boot policy stayed the same.

Each read must answer `NeedDaemonReload` as `yes` or `no`; a missing or other value fails the read's code. When the first read answers `yes`, `systemctl daemon-reload` runs once inside the instance and counts one change, and the read after it is taken as found. A reload that fails is `unit.apply_failed`. The final read must answer `no`, else `unit.state_mismatch`. The rest is the strict form's.

**`systemd.unit.restart` with a nested `at`** (feature `systemd.unit.restart_at_nested`): `at: {"instance": {"project", "name"}, "socket_root", "socket"}` names an instance of an inner Incus, such as the one a nested-fleet copy runs. The project and name follow the rules of [Inside an instance](#inside-an-instance). `socket_root` and `socket` are absolute in their one spelling, with no `.` or `..` component and the same bounds as above.

`socket_root` is opened once, `O_PATH | O_DIRECTORY | O_NOFOLLOW`, and that descriptor serves the status, the restart and every read-back. `socket` resolves under it with `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)` and `O_NOFOLLOW`, and must be a socket. A root that is a link, such as Incus's own `/var/lib/incus/containers/<name>`, fails `unit.restart_failed`; the Gateway sends the path below it.

The inner Incus first reads the instance (`GET /1.0/instances/<name>?project=<project>`, the project percent-encoded in every request): one that is not there or not `Running` fails `unit.restart_failed` before any call inside.

Each `systemctl` call then runs through that Incus's exec API, `POST /1.0/instances/<name>/exec` with `/usr/bin/env -i /usr/bin/timeout <limit> /usr/bin/systemctl <fixed verb> -- <unit>`. It runs with an empty environment, no standard input, no terminal and recorded output. The executor waits for the operation within what is left of the budget.

Incus names the records `exec_<operation id>.stdout` and `.stderr`. The executor reads only these two, and only when the operation's answer names exactly them. It then deletes both, whatever else failed, and a deletion Incus does not confirm fails the call.

The answers, codes and limits are those of the restart with `at`; it is at most once per order, and takes no `parity`. `instance.create`'s `club_key` step restarts the nested Gateway's serve unit this way, and the Gateway maps any failure to `changed_serve_pending`, as main does.

They meet the [five conditions](#what-a-primitive-may-be). Each acts on one resource: one path's file system, one file's range, one machine's host name, or one unit. Every name and path comes in the order. The Rust code holds `/etc/hostname`, part of every Linux host, and the fixed `incus`, `env`, `timeout` and `systemctl` paths. It also holds Incus's own `lxc.payload.` cgroup prefix.

A read only reads; a change is desired state with a read-back; a restart or a signal is once per order. The input is typed with `deny_unknown_fields`, and no order carries a command or an argument list.

Real check, 2026-11-30, on a nested fleet with Incus 7.0.2: every option ran with the production `System` against its guests, and its commands and answers were recorded. `/run` read `tmpfs`, and a link in `/run` answered `symlink`. A hard link of `/etc/hostname` kept the old name and inode. A changed unit file read `NeedDaemonReload=yes` and was reloaded. The inner Incus kept no recorded exec output.

Real check after the round-3 review, 2026-11-30: the host primitives ran on the nested Node `nested-app-dev` against its guest `instance-2`, through `file_read` and `hostname_ensure` with the production `NodeSystem`, as the executor dispatches them. Each of these was refused, or left unaffected:

- a link, a FIFO, a folder or a character device at `/etc/hostname` or at a sealed path;
- a file past 1 MiB, and `/dev/null`;

Over 200 sealed reads, while a link and a file were swapped at the path, every sealed answer held the file's digest and none held the link target's. A hard link of the old `/etc/hostname` kept its bytes.

Real check after the round-4 review, 2026-11-30, on the same guest: a regular file bind-mounted inside the container at a sealed path failed `file.read_failed`, and the same path read sealed once unmounted.

#### Transient services in Incus guests

Send all three guest service actions to the Node hosting the Incus guest. The shared `service` object names the Incus `project`, container `name`, exact `generation` from `volatile.uuid`, a unique 32-digit hexadecimal `token`, and a transient `unit` ending in `-<token>.service`. The executor checks the guest generation at admission and readback.

Start also accepts numeric `uid` and `gid` of at least 1000, an absolute working `directory`, a bounded `argv` beginning with an absolute executable, and `seconds` from 1 to 3600. The order can submit the service at most once. Systemd bounds the service runtime and discards all three standard streams.

Read accepts an optional `invocation` for recovery after an ambiguous start. It reports null for absence when the caller supplied no invocation. Start and read return the systemd invocation, service state, result and exit code when available. Stop requires the matching invocation and confirms the unit is gone.

Start also takes `environment` (feature `systemd.guest_service.environment`): at most 32 variables. Each name is an upper-case shell identifier. Each value is one line of at most 1 KiB. Systemd sets them as they are: it expands no `$`, and the executor escapes `%`.

`systemd.guest_service.observe` takes the read's input and answers the same. It is read only. A receipt plan with `poll_while` reads it again while the service runs. Past the step's budget the step fails with `engine.poll_timed_out`.

#### Task check reads

These actions serve `tasks.check` in a task copy. Each takes `at` (the guest), the check account's numeric `uid` and `gid`, and an absolute `path`:

- The `uid` and `gid` are at least 1000 and never the overflow id.
- The path has no `..` part.
- A read reaches the path from the guest root with no link on the way, and reads only an entry the check account owns.
- A clear runs inside the guest as the check account itself. No action runs on the Node itself or as guest root.

`guest.output.read` reads the last 1 MiB of one command's output file. It answers `{"state": "present", "output", "truncated"}`:

- The output holds whole redacted lines, at most 16 KiB. Redaction also removes every standalone run of exactly 64 hex digits, as a likely credential.
- A first partial line is dropped.
- An over-long line becomes `[a line of N bytes omitted]`.
- A missing file answers `{"state": "absent"}`. No raw output leaves the Node.

`guest.receipt.read` reads a delivery receipt of at most 64 KiB. It answers `{"parts": [...]}`, each part with its redacted `name`, its `result` and its `seconds`. A missing, oversized or malformed receipt answers `{"parts": null}`.

`guest.path.clear` runs `rm -rf` on the path inside the guest as the check account. A link is removed, never followed. With `then: "directory"`, it then makes a new 0700 folder as that account. It answers `{"cleared": true}`.

`git.worktree.snapshot` takes `worktree`, `at` with the user, and an optional `diff_from` tree. It copies the real index into a private one and adds every change and untracked path there. It answers `{"head", "tree", "git_dir"}`. The repository's own index never changes. With `diff_from` it also answers `changed` and `changed_count`. `changed` holds name-status rows, at most 1,000 paths and 48 KiB.

#### Task check base runs

`guest.file.write`, `git.tree.export` and `guest.dir.stage` write only as the check's account (`at` and its numeric `uid` and `gid`), inside the verified guest. Host root cannot create files on the guest's user-namespace mounts, so each write is a fixed program run as the account through the Node's Incus exec API, with no shell and nothing streamed through the executor.

- `guest.file.write` takes `folder`, `name` and `content`, a content-store blob of at most 64 KiB. The account runs `dd of=<folder>/<name> status=none` with the blob on stdin.
- `git.tree.export` takes `worktree`, `at`, `tree`, `archive` and `target`. As the instance's user it runs `git archive --format=tar --output=<archive> <tree>`, `mkdir <target>` and `tar -x -f <archive> -C <target>`, then removes the archive.
- `guest.dir.stage` takes `root`, `base`, `target`, `directory` and `paths`. It copies `base` to `target` (`cp -a --reflink=auto`), then copies in the copy's installed dependency closure and overlays `paths` (`cp -p --parents`).

The dependency closure is found round by round. Each round asks one `git check-ignore --stdin -z`, finds `vendor` and `node_modules` up to the work tree, and resolves them and each link inside them with one `realpath -m`, run as the account. A resolved path outside the work tree's prefix is outside the copy. Links are read natively beneath the guest's root (`RESOLVE_IN_ROOT`), which only keeps the read inside the guest. Only links with an absolute target are rewritten, with one `xargs -0 -n 2 ln -sfn`. A dependency that resolves outside the work tree, or more than 10,000 links, answers `{"refused": "guest.stage_outside" | "guest.stage_links"}`. The stage answers `overlay` and whether the deliverable's `directory` is there.

#### Handoff check writes

`git.merge` and `git.commit` write one guest work tree, as the instance's non-root user named in `at`, with the crate's fixed settings. Both take the commit `identity` (`name`, `email`) and messages from the order.

`git.merge` takes `worktree`, `at`, `default_ref` (a full ref), `identity`, `message`, `merge_message` and an optional `start`:

- It copies the real index into a private one, adds every change and untracked path, and writes the tree.
- A work tree that already holds the default head answers `{"state": "held"}`. Nothing changes.
- Otherwise it records uncommitted work with `commit-tree`, then runs `merge-tree --write-tree`. A conflict answers `{"state": "conflict", "conflicting_paths", "conflicting_more"}`, at most 100 paths in 3,000 bytes. Nothing changes.
- An added path that lands on an untracked or ignored entry refuses the merge with `git.merge_refused`.
- Otherwise it updates the work tree with `read-tree -m -u` on the private index and swaps that index in.
- Last it moves `HEAD` with `update-ref <new> <old>` and answers `{"state": "merged", "commit"}`.
- `%(default_commit)` in `merge_message` becomes the default head's commit. With `start`, `start_tree` is the start with the default head merged in.

`git.commit` takes `worktree`, `at`, `identity`, `message`, `recorded_prefix` and an optional `default_commit`:

- It adds every change to the index. A clean tree whose `HEAD` a ref under `recorded_prefix` names makes no commit.
- Otherwise it commits with `--allow-empty --allow-empty-message --cleanup=verbatim` and `commit.gpgSign=false`.
- It answers `committed`, `commit`, `tree` and `parent`.
- With `default_commit` it adds `merge_facts`, read with `--no-replace-objects`. A shallow or grafted repository answers none.
- The facts name the wrapped commit, its parents and those the default head holds. They add `git_merge`, `tree_changed`, `merge_base` and the `patch_id`.

#### The systemd manager

The `systemd.manager.ensure_force` feature accepts `force: true` with `reloaded: true` and `budget_ms`. It runs one explicit `daemon-reload` without inspecting the loaded units and reports one change on success. Use `force` without `files`.

`systemd.manager.ensure` converges the one systemd manager on the machine. The input is `{"reloaded": true, "budget_ms"}`, and optionally `files` (feature `systemd.manager.ensure_files`). `budget_ms` is from 1 s to 300 s, and each `systemctl` call may take that long. `reloaded: false`, `null`, a missing field, a null `files` or any other shape fails `host.input_invalid` before a call.

The read is `systemctl show --property=Id --property=NeedDaemonReload -- '*'`. It lists units the manager already holds. Every unit's `NeedDaemonReload` is `yes` or `no`. `yes` means that unit's file changed since the manager loaded it, or that an enable or disable left the manager's unit-file state outdated, which systemd then reports on every unit. Any other line, or a show with no such line, fails `manager.ensure_failed`.

With `force: true` and `at` naming a local Incus guest (feature `systemd.manager.ensure_force_at`), the action verifies that the guest is running, runs a bounded `systemctl daemon-reload` inside it, and requires a successful exit. The `files` marker mode is available on the host.

| Answer | When |
| --- | --- |
| `0` | Every returned unit answers `no`, and any `files` nonce is absent, already recorded, or names only units the show holds. `daemon-reload` does not run |
| `1` | A unit answers `yes`, or `files` names an omitted unit whose nonce is new. `daemon-reload` runs once, the read-back is all `no`, and the nonce is recorded |
| `manager.ensure_failed` | A call fails or outlasts `budget_ms`, the show is not `yes` or `no` for each unit, or the marker cannot be recorded |
| `manager.state_mismatch` | A unit still answers `yes` after the reload |

A repeat with no `files` request is the `0` row. `daemon-reload` takes no unit and never starts a service. The commands are that show and, when a reload is still required, `daemon-reload`.

With `systemd.manager.ensure_force_at`, pass `force: true` and `at` to reload the manager inside one running Incus instance. The executor verifies that the guest is running and requires the fixed reload command to exit successfully. Omit `files` for this explicit reload.

`show '*'` expands names already in memory. A unit file written since the last reload can be absent while every returned unit answers `no`. The Gateway sends `files` for that change. `nonce` is 32 lowercase hex digits, one per file change, and the same value on every delivery of that change. `marker` is one absolute path. `units` names those files, from one to eight.

When any named unit is absent and the marker does not hold that nonce, `daemon-reload` runs once. The read-back must be all `no`, or the result is `manager.state_mismatch` and the nonce is not recorded. The handler then writes the nonce to the marker and syncs the file and its folder. A repeat with the same nonce answers 0 and does not reload, including when the show still omits the unit. A different nonce is a new change. Named units already in the show, with every answer `no`, do not cause a reload. The nonce is recorded then too.

##### Clearing a failed unit

`systemd.unit.ensure` takes `reset_failed` (feature `systemd.unit.ensure_reset_failed`), a boolean. `true` runs `systemctl reset-failed -- <unit>` when `ActiveState` is `failed`, and counts one change. `false` or an omitted field keeps the action as it was. `null` fails `host.input_invalid`.

A unit whose `LoadState` is other than `loaded` is left unloaded. The order sends `enabled: false` and `state: stopped`, or in strict form no `state`. The read-back must keep `ActiveState` off `failed`, `active`, `activating` and `reloading`, and on `inactive` when `state` is `stopped`. An inactive loaded unit with `state: stopped` stays inactive. A loaded unit with `state: running` still starts, which is that order's desired activity. A repeat finds no `failed` state, so it resets nothing and starts nothing.

A loaded unit follows the same final rule. Whenever `reset_failed` is `true`, the final read is off `failed`, including a strict order that omits `state` and converges the boot policy only. A reset that exits 0 and leaves `ActiveState=failed` is `unit.state_mismatch`.

##### Try-restart of one run

`try_restart` (feature `systemd.unit.ensure_try_restart`) is `true` together with `from_invocation`, the `InvocationID` of the run to replace. One without the other, `strict`, `state`, `report` or `final_stop` fails `host.input_invalid`. With `at` (feature `systemd.unit.ensure_try_restart_at`), the executor first checks that the specified Incus instance is running, then runs the same systemctl calls inside it. `enabled` stays on the order and is left as it is: this order does not change the boot policy. The read asks `LoadState`, `ActiveState` and `InvocationID`.

`systemctl try-restart` takes the unit name only. It cannot be conditional on `InvocationID`, so this order does not claim a pin across that command. When the unit is loaded and `active` with `from_invocation`, the handler reads the run again immediately before the command. A different invocation fails `unit.state_mismatch`, `try-restart` does not run, and the order does not report success.

When that read is still the requested run, `try-restart` runs and counts one change. The read-back must be loaded and `active` with a different invocation, or the result is `unit.state_mismatch`. An inactive, failed, missing or already replaced unit stays as it was, and the read-back must match that read. A repeat of the same `from_invocation` sees the new run and answers 0. `reset_failed` may be set as well: a failed unit is cleared first, and because it is not active, `try-restart` does not run.

`systemctl reload` has no field here. A reload keeps the invocation, so the same `from_invocation` would reload on every delivery. A caller that signals a running main process once uses `systemd.unit.signal`. A caller that restarts a running unit and leaves a stopped unit stopped uses `try_restart`. `systemd.unit.restart` restarts a unit and starts one that is stopped.

These meet the [five conditions](#what-a-primitive-may-be). `systemd.manager.ensure` acts on one systemd manager, and the unit fields act on one unit. The Rust code holds no Orbit name: the Gateway sends the reload, the `files` nonce and marker, the unit, the invocation and every limit. The manager reloads when a unit answers `yes`, or once for an unrecorded `files` nonce whose units the show omits.

A failed unit is cleared only while it is `failed`, and the final read must be off `failed`. `try-restart` runs only when the read immediately before it is still `from_invocation`. It is not conditional on that invocation. Each reads the resource back, and a repeat answers 0. `systemctl` and its verbs are fixed in Rust.

#### Download an immutable file

`executable.inspect` takes an absolute `path`, a non-root `user` and an alphanumeric `banner` label. It runs only `--version` and `self-update --help` without privilege elevation. Each probe has a one-second timeout and a 16 KiB output limit. The receipt contains a bounded version token or null, whether the version line was the entire trimmed version output, and whether help succeeded.

For `file.ensure` with `state: link`, the optional `expected` guard accepts `{"state":"absent"}` or `{"state":"symlink","sha256":"…"}` (feature `file.ensure_expected_link`). Read the stored target digest with `file.read` and `link_revision: true`. The caller holds its publication lease across these orders. The executor verifies the revision, atomically renames a sibling link with the requested ownership, and checks the published link. An already matching link reports zero changes.

`file.download.ensure` takes `path`, an HTTPS `url`, `sha256`, `max_bytes` (1–268435456), `budget_ms` (1–90000), `owner` and `expected`. Use `"absent"` to require an absent destination or `{"sha256":"…"}` to replace an existing revision (feature `file.download.ensure_expected_digest`). For replacement, the caller holds its publication lease across the signed orders. The executor checks the old digest before the transfer and again before the atomic rename. The executor owns the file and its parent directory. Their modes disallow writes by other users, and the file mode disallows special bits.

The fixed client follows up to three HTTPS redirects to the original host or an explicit host in `redirect_hosts`. It validates the digest before publishing the name atomically. The result reports `changes`, `sha256`, `uid`, `gid` and `mode`. An existing entry with unexpected content or metadata returns `owned_revision_conflict`.

The executor fetches the file in process, without `curl`. The client speaks HTTPS only, trusts the host's certificate store, asks for no content encoding and follows no redirect before the policy check. It uses one proxy setting from the executor's environment, read as curl reads it: `https_proxy`, then `HTTPS_PROXY`, with exclusions from `no_proxy`, then `NO_PROXY`. The proxy must be a plain `http://host:port` relay without credentials, as for Git fetches; any other value is ignored. A Node whose executor unit sets a proxy (the nested fleet) downloads through it. `HTTP_PROXY` and `ALL_PROXY` play no part.

The artifact host must serve a leaf (end-entity) certificate, as rustls requires: a certificate marked `CA:TRUE` fails the download, even when the host trusts it directly. A self-signed test certificate therefore needs `basicConstraints=critical,CA:FALSE`.

`file.executable.version` takes absolute `path` and `working_directory`, a SHA-256 digest, positive numeric `uid` and `gid`, a typed `probe`, a `version` string and `seconds` from 1 to 10. The probe is one of `long_version` (`--version`), `short_version` (`-V`), `version_subcommand` (`version`) or `help` (`--help`). Nodes advertise `file.executable.version_typed_probe` for this input contract.

The executable must be beneath the working directory. The executor checks owner, mode and digest before starting it with the requested identity, then checks the file again. The transient service has a bounded runtime, runs without capabilities and cannot gain privileges. The command must succeed and write the requested version within the output limit. The fenced order runs at most once and exposes only the verdict.

#### One line of a file

`file.line.ensure` changes one line, or one block of lines between a begin and an end marker, in one existing plain file. The default selectors preserve other lines, their order, their whitespace, their line endings and whether the file ends with a newline. The file keeps its owner and mode. It answers `1` when the file changed and `0` when it already held the state, so a repeat answers `0`.

`at` (feature `file.line.ensure_at`) names the same file inside one local container. The render and the change count are the ones above. The file keeps the owner and mode `fstat` reports in the executor's user namespace. On a shifted root those are host ids, so the guest still sees the same owner. The instance id map is not applied, and the Node's name service is not asked.

The entry is read from the guest inode, and only a regular file of at most 1 MiB is accepted. A link answers `file.line_link`. Anything else that is not a regular file answers `file.line_not_file`. More than one hard link answers `file.line_shared`. Each of these is decided before a write. A larger file answers `file.line_failed` and is left unchanged. A missing file answers `file.line_missing` when the line must be present.

The new bytes go to a new file beside the old one with its owner, mode and `system.posix_acl_access` attribute (removing any inherited default ACL when the old file had none) and are synced. Immediately before that name replaces the old, the live bytes, owner, mode, access ACL, inode and link count must still match the read, or `owned_revision_conflict` and the new file is removed.

The rename of an existing name has the same window as on the Node: a name replaced after that read can be overwritten. An interrupted write leaves the live file as it was. An edit inside the container does not write the Node path. An older executor refuses `at`.

| Input | Present | Absent |
| --- | --- | --- |
| `line` | Appends the exact line unless a line equals it | Removes every line that equals it |
| `line` and `key` | The one line whose first field is `key` becomes `line`, keeping its line ending; with no such line, `line` is appended | Refused |
| `line` and `existing` | Uses the guarded section edit described below. | Refused |
| `line` and `first_key` | Requires `from_sha256` and UTF-8. Replaces the first line whose first whitespace-delimited field is `first_key`, or prepends `line` if there is no match. A changed file uses LF endings and a final newline. | Refused |
| `key` alone | Refused | Removes every line whose first field is `key` |
| `block`: `begin`, `end` and `lines` | Replaces the lines from `begin` to `end` with `begin`, `lines` and `end`; with no markers, the block is appended | `begin` and `end` only: removes the block from `begin` to `end` |

A guarded section edit matches one literal `existing.prefix` inside the single named `existing.section`. It requires `from_sha256` and a line with the same prefix. A Node reporting `file.line.ensure_section_insert` can accept `existing.insert_if_missing` to insert the line immediately after the section header.

A line's first field is its bytes after any leading spaces and tabs, up to the next space or tab, such as `127.0.1.1` in `/etc/hosts` or `hosts:` in `/etc/nsswitch.conf`. With a key, the line's own first field must be the key. Lines and markers match whole lines, byte for byte, without the `\n`. Appended lines each end with `\n`. A last line without one gains it first, so it stays its own line. The end marker of a replaced block keeps the ending it had.

Lines end with `\n` only. A file with CRLF endings keeps its `\r` as part of each line, so a line or marker sent without it does not match.

Every value is one line: a `\n`, `\r` or NUL refuses. The line, key and markers must not be empty, the markers must differ, and no line of a block may be a marker. An unknown field or any other combination refuses `host.input_invalid`. Content outside UTF-8 stays byte for byte.

On the Node it refuses before any write:

- `file.line_ambiguous`: two lines with the key for a present `line` and `key`.
- `file.line_ambiguous` too: markers that do not make exactly one block, such as a marker named twice or a begin marker without its end.
- `file.line_link`: a link at the path. The file opens with `O_NOFOLLOW`, so a link swapped in later fails too.
- `file.line_not_file`: a folder or anything else that is not a plain file.
- `file.line_shared`: a file with more than one hard link. The new file moves in place of the old one, so the other names would keep the old bytes.
- `file.line_missing`: a missing file for `present`. For `absent`, a missing file holds no line and answers `0`.
- `owned_revision_conflict`: a live file that holds neither `from_sha256` nor already the result, as for `file.ensure`.
- `owned_revision_conflict` too: a file that changed after the read, checked again right before the rename.

That last check runs after the replacement is synced. It compares the bytes, owner, mode, inode, link count and access list. It opens the file with `O_NOFOLLOW | O_NONBLOCK` and checks its type with `fstat` before any read, so a FIFO or link put in its place is a change and never makes it wait.

A live file that cannot be opened or read at that check answers `file.line_failed`, not a conflict. When the open fails, it runs `lstat` on the path. A socket or any other type in the file's place, a missing path, or another inode answers `owned_revision_conflict`. Either way the live file stays as it is and the new file is removed.

The new bytes go to a file it creates beside the old one, through `file.ensure`'s scratch name. That file takes the old owner and mode and exactly the old access list (`system.posix_acl_access`). When the old file had none, an access list inherited from the folder's default list is removed. A new file that does not hold them answers `file.line_failed` before the rename.

It then syncs the folder and reads the file back through `O_NOFOLLOW`: the bytes, owner, mode and access list it wrote, and one link. Any failed read, write, sync or read-back answers `file.line_failed`. Other extended attributes of the old file are not carried.

It meets the [five conditions](#what-a-primitive-may-be):

- One resource: one line or one marked block of one file.
- No Orbit concept: the Rust code holds no path, marker or line.
- Explicit input: the Gateway sends the path, the line, key or markers, and the content.
- Desired state: it reads the file, changes only the named line or block, reads it back, and a repeat answers `0`.
- Typed input: it runs no command.

It joins the host family and the Gateway's signable actions. No flow sends it yet. The Gateway admits it only on Nodes that report it.

#### One resolved link

`resolved.link.ensure` converges the DNS servers, the routing domains and the default-route flag of one link. The order names the link, the servers, the domains and the flag. It reads that link, changes only the setting that differs, reads the link back, and answers how many of the three changed. A repeat answers `0`.

`fleet.peer_dns` uses `wireguard.dns_hook.ensure` to persist the boot hook under the peer writer lock and `file.ensure` to write the DNS marker. It uses `resolved.link.ensure` for the live settings and checks uncached private and public resolution with `resolved.query.read`. The Gateway selects this plan on Nodes that report the required actions and `wireguard.dns_hook.insert`.

The input is an object `{"link", "servers", "domains", "default_route"}`. `link` is an interface name of 1 to 15 bytes. It starts with a letter or digit, holds only letters, digits, `_`, `.`, `:` and `-`, and is not all digits. `servers` holds up to 8 IP addresses, in order, with no duplicate. `domains` holds up to 512 routing domains, in order, with no duplicate. Each domain is `~.` or `~` plus a lower-case DNS name of at most 253 bytes. `default_route` is a boolean. Any other shape, an array included, refuses `host.input_invalid` before a command runs.

The read and the change use three fixed commands, each with the link as its own argument: `resolvectl dns`, `resolvectl domain` and `resolvectl default-route`. A line `Link <index> (<name>): <values>` names one link, and the words after the colon are the values. The primitive takes the line whose name is the order's link and ignores every other line, including `Global:` and every other link. Servers match as plain IP addresses, so `2001:db8::1` and `2001:0db8::1` are the same server. Domains match as text, in order. The flag is `yes` or `no`.

A server `resolvectl` prints with a port, a TLS server name or an interface index is a different endpoint. The primitive replaces that endpoint with the requested plain address.

A setting that already matches is left alone. A setting that differs is replaced by one command:

| Setting | Command |
| --- | --- |
| Servers | `resolvectl dns <link> <server>…`, or `resolvectl dns <link> ""` for an empty list |
| Domains | `resolvectl domain <link> <domain>…`, or `resolvectl domain <link> ""` for an empty list |
| Flag | `resolvectl default-route <link> yes`, or `no` |

The empty argument is fixed in the Rust code. It is how resolvectl clears a list. The order carries no command and no shell string. Each call has a 10 s limit. A change runs in a clean environment whose `PATH` is `/usr/sbin:/usr/bin:/sbin:/bin`.

A command that fails stops the order. No later command runs, and no argument names another link. The three settings are read back. A read-back that differs fails `resolved.not_converged`. A command that cannot run, a link the output does not name, a link named twice, a server that is not a plain or extended address, or a flag that is not `yes` or `no`, fails `resolved.ensure_failed`. A retry changes only what still differs.

It meets the [five conditions](#what-a-primitive-may-be):

- One resource: the DNS servers, routing domains and default-route flag of one link.
- No Orbit concept: the Rust code holds no link name, server or domain.
- Explicit input: the Gateway sends the link, the servers, the domains and the flag.
- Desired state: it reads the link, changes only what differs, reads it back, and a repeat answers `0`.
- Typed input: `resolvectl` and its three verbs are fixed, and the order carries no command.

#### The host name

`hostname.ensure` converges the host name of the machine the executor runs on, in two places: the kernel's name, read with `uname` and set with `sethostname`, and `/etc/hostname`, which the next boot reads. It changes nothing else: not `/etc/hosts`, not the pretty name, and it calls no `hostnamectl` and no D-Bus service. It runs no command.

The input is exactly `{"hostname": "<name>"}`. The name is an RFC 1123 host name in its one spelling: dot-separated labels of 1 to 63 lower-case letters, digits and inner hyphens, with no trailing dot, at most 64 bytes in all, the kernel's limit. Any other name, an upper-case one included, or any other field or shape, an array included, fails `host.input_invalid` before anything is read or written.

It reads both first. An `/etc/hostname` that is a link, a folder or anything else but a plain file refuses `hostname.state_ambiguous` before any change, so a link is never followed or replaced. A missing file is written. The file must hold exactly the name and one line break; any other content is replaced whole, beside its final name and moved in place. An existing file keeps its owner and mode; a new one is `0:0` `0644`, with no name lookup.

After the move it syncs `/etc`, for a new file as for a replaced one, so the change survives a crash. Then the kernel's name is set if it differs.

It reads both back and answers `applied` with the number of the two that changed, 0 on a repeat. A read-back that differs fails `hostname.not_converged`. A write or `sethostname` that fails answers `hostname.ensure_failed`, its detail only in the log. A retry after a partial failure changes only what still differs and counts only that, so it never answers a change it did not make.

It meets the [five conditions](#what-a-primitive-may-be). It acts on one resource, the host name of one machine. Its only fixed path is `/etc/hostname`, part of every Linux host, and it holds no Orbit name. The Gateway sends the name. It is desired state with a read-back. Its input is one typed name, never a command. It acts on the machine the executor runs on, or with `at` on one Incus instance on it ([Row 2 options](#row-2-options)).

An executor reports `hostname.ensure` in its actions from agent 0.42.0, so the Gateway admits a flow that uses it only on Nodes that report it. No flow sends it yet.

#### The Conn Server primitives

`conn.access.revoke` acts on the signed provider URL using an admin credential sealed to the Node for that order. It reads a bounded v2 `subscribeAuthAccess` WebSocket snapshot, verifies the authenticating session and sends native HTTP requests to revoke exact selected IDs. Requests use neither redirects nor a proxy.

The `gateway_cleanup` selector names the revision and exact label. Its public receipt contains the environment ID, revision and revoked session count. The pairing selector names subject, pairing windows and admitted link IDs. Its receipt records the session count, answered link slots and any error. The executor journals the result and runs the same step at most once.

`conn.guest_project.inspect` takes the Incus guest in `at`, the absolute `workspace`, and a `server` with its pinned `binary`, state `home`, non-root numeric `uid` and `gid`, expected `environment_id`, and a leaf `witness_folder`. It connects to the server's literal loopback origin inside the verified guest and uses a one-minute session with orchestration read access. It creates an empty mode-0600 marker named for the probe session in the supplied witness folder. The marker is part of the incarnation fence and lives with the database state through recovery. The result returns the existing unarchived project's identity and the witness. The requested `seal_to` key encrypts the bounded provider catalogue.

`conn.guest_thread.send` and `conn.guest_thread.read` take the same guest and server fields, the expected `incarnation`, and one sealed request. The envelope binds the action, target, Operation and expected incarnation. The open journal record omits the envelope, so recovery answers an interrupted send as uncertain. The read checks the exact project, thread, message ID and message digest in the Conn thread projection. If the projection omits the message, Conn 0.7.0’s bounded history window is read by its turn-item ID. The transport caps each reply at 1 MiB under the same deadline. Both actions return the accepted timestamp and incarnation.

These guest actions address one Conn project or one message in one Conn thread. The signed input names the guest, account, binary, workspace, witness folder and message identities. The RPC methods and session commands are fixed. The Gateway owns provider selection, workspace policy and recovery decisions. Inspect creates one marker for its probe session and reads it back. A repeat of the same order returns its recorded outcome, and a new inspect establishes a new witness. Send is also bound to its order, and read observes acceptance without changing the thread.

The executor opens the envelope with the Node's `conn.key` beside its pinned Gateway public key. The file contains the raw 32-byte X25519 private key and belongs to root with mode 0600. The capability report names `conn.guest_thread.recipient.<sha256>` for the public key fingerprint.

`conn.session.issue`, `conn.project.ensure` and `conn.pairing.issue` act on one Conn Server on the Node. Each takes `server`: `{"binary", "home", "user", "group"}`. The binary and the state home are absolute paths, and the account owns the home. They run the server's own local control plane, the commands `instance.t3` runs, with a fixed argv: `/usr/bin/setpriv --reuid <uid> --regid <gid> --clear-groups -- /proc/self/fd/<n> <command…> --base-dir <home>`. Each call runs under `timeout` 15 s with an empty environment.

The binary must be a regular file named `conn-server`, owned by root and not group- or other-writable. Every folder from `/` down to it must be a real folder, owned by root and not group- or other-writable. The executor opens it once without following a link, checks it through that descriptor, and runs it through the same descriptor. Any other binary fails `conn.binary_untrusted` and runs nothing.

The server's CLI takes no `--`, so every value is checked first and none may start with `-`. An unknown field, a relative path, or a label, title, subject, scope, lifetime or `seal_to` outside its contract fails `host.input_invalid` and runs nothing.

| Primitive | Input besides `server` | Fixed commands | Answer |
| --- | --- | --- | --- |
| `conn.session.issue` | `label`; `subject`; `scopes` (1 to 64, `[a-z:-]+`); `ttl`; `seal_to` | `auth session list --json`, then `auth session issue --label <label> --subject <subject> --ttl <ttl> --scope <scope>… --json` | Output `{"session_id", "scopes", "sealed"}`; `sealed` opens to `{"token"}` |
| `conn.project.ensure` | `workspace`, a folder at its real path; `title`, with no leading or trailing space | `project add <workspace> --title <title>`, only when the server's `userdata/projects.json` lacks that folder under that title, then a read-back | Changes: 0 or 1 |
| `conn.pairing.issue` | `label`; `scopes`; `ttl`, how long the code works; `session_ttl`, how long a redeemed session lasts; `seal_to` | `auth pairing list --json` and `auth session list --json`, then `auth pairing create --label <label> --scopes <a,b> --ttl <ttl> --json` | Output `{"pairing_id", "expires_at", "sealed"}`; `sealed` opens to `{"credential"}` |

`conn.guest_session.issue` takes `at: {instance: {project, name}}`, `binary`, `home`, `uid`, `gid`, `environment_id` and `session: {label, subject, scopes, ttl, seal_to}`. The guest must be a running local container. The binary path names a regular file called `conn-server` or `t3` through real directories owned by guest root. An unshifted, read-only mount can carry files and directories owned by host root. The file and directories reject group and other write permission.

The executor verifies the guest init and reads `<home>/userdata/environment-id` against the requested environment around the fixed session calls. It finds and rechecks the guest through the Node's own Incus REST API over its unix socket, and runs each call through the Incus exec API with websockets (`record-output: false`), so no `incus` CLI process starts on the Node.

Each call's standard output, which holds the token, travels over its websocket into the executor's memory and is never written to a file on the Node, as `record-output` would write it under the instance's log folder. Incus runs each call as the non-root numeric account from the order, as `/usr/bin/env -i <binary> …` in the guest: Incus always adds its default and the instance's `environment.*` variables, and `env -i` is the only way to give the server an empty environment. A call still running at its 15-second limit is killed with signal 9 through the exec's control websocket.

`conn.guest_project.inspect`, `conn.guest_thread.read` and `conn.guest_thread.send` reach the guest the same way. The list and issue commands use the same arguments as `conn.session.issue`. The executor checks that the issuer returned the requested subject and scopes. The output gives the session UUID, the confirmed scopes, and a sealed result that opens to `{"token", "expires_at"}`. An ambiguous issue returns `conn.issue_outcome_unknown`.

A `ttl` is a count with no leading zero and a unit `s`, `m`, `h`, `d` or `w`, from 1 s to 3660 days, such as `3660d`. The server stores a longer lifetime, and `until-revoked`, as 3660 days, so both are refused rather than shortened. `auth pairing create` takes no lifetime for the session a device redeems: Conn Server 0.5.6 grants 30 days. So `session_ttl` must be `30d`. `conn.pairing.issue` makes no session itself.

The server stores a title trimmed and a folder by its real path. So `conn.project.ensure` refuses a padded or blank title, and a workspace that is not a folder, is a link, lies below one, or is missing. Every accepted input reads back as sent. A repeat answers 0, and a new title for a listed folder is one change.

`seal_to` must be a 32-byte X25519 key in base64 that contributes to the key agreement, checked before the server makes anything. A fresh secret's shared secret with it must not be all zeros, so all zeros and the other low-order points are refused. A token and a pairing code leave the Node only sealed to it, inside the receipt's output, as `instance.t3` returns its sessions ([Primitives that span more than one file or call](#primitives-that-span-more-than-one-file-or-call)). The journal holds that receipt, so it too holds only the sealed bytes.

A failure logs its code and a fixed detail: a fixed operation name and its status, such as `conn.project.add exited 1` or `conn.pairing.create timed out`. It never logs an argument, a path, what the server wrote or the input parser's message.

Each issue makes one item per order. The journal's open record, written before the command runs, is the order's issuing intent. A repeated delivery of a finished order answers its stored receipt, so the same sealed item. Crash recovery that finds an open issue with no result never runs it again: it records `conn.issue_outcome_unknown`, and a repeat of the order answers that.

The server lists also guard a retry: a session whose `subject` the server lists fails `conn.session_issued`, and a link whose `label` it lists fails `conn.pairing_issued`. A redeemed link leaves the pairing list, so a session whose client label is the link's label also fails `conn.pairing_issued`. The Gateway therefore sends a subject or label of the order's own. `conn.project.ensure` is desired state.

Other failures are `conn.session_failed`, `conn.project_failed` and `conn.pairing_failed`: a server that cannot run, the time limit, a refusal, or an answer with no token, code or project.

They meet the [five conditions](#what-a-primitive-may-be):

- One resource: one Conn Server's session, project or pairing link.
- No Orbit concept: the Rust code holds only the server's own binary name, file layout, lifetimes and scope syntax.
- Explicit input: the Gateway sends the binary, home, account, folder, labels, scopes and lifetimes.
- Desired state: the project converges, and each issue makes one item per order.
- Typed input: the commands are fixed in the Rust code, and the order supplies only checked values.

They join the host family and the Gateway's signable actions. No flow sends them yet, and none answers `conn.pairing_create`. The Gateway admits a kind only on Nodes that report it, from agent 0.42.0.

With feature `file.ensure_metadata`, state `metadata` takes an absolute Node path and `owner` with `user`, `group` and `mode`. The path must resolve without symlinks to an existing regular file owned by the named user. The executor changes group and mode through the open file descriptor and checks that the live entry still has the same device, inode and UID and the requested group and mode. File content and hard links stay in place. The action answers 1 for a repair and 0 when the metadata already matches. An absent path, symlink, other file type, wrong owner or failed read-back answers `file.ensure_failed`.

A `file.ensure` file with `from_sha256` that holds neither that digest nor the desired content refuses `owned_revision_conflict` and changes nothing.

A `file.ensure` file with `source_path` copies a file that is already on the Node, such as a key that never leaves it. The destination is the one resource it changes; it only reads the source, and opens it without following a link.

Each of these refuses with its own code. A missing source answers `file.source_missing`, a link `file.source_link`, and a folder or any other file that is not plain `file.source_not_file`. The destination itself under any name answers `file.source_alias`: the opened destination is compared with the source by device and inode before any change and at the read-back. Bytes that do not hash to `source_sha256` answer `file.source_mismatch`. A source it cannot read answers `file.ensure_failed`, never missing.

`posix.acl.ensure` runs no command from the order: it resolves the subject with a fixed `getent`, and only once the path is found and the entry applies to it. An optional missing path, a final link with `scope: path`, and a default entry on anything but a folder answer `0` without that lookup. A tree root that is a link is reported in `skipped` with reason `link` and never followed, whether or not its target exists.

It opens the system root and every ancestor of the path with `O_NOFOLLOW`, each relative to the one before, and then the path itself. A link among the ancestors fails `acl.ensure_failed`. A path that is a link changes nothing: with `scope: path` it answers `0`, and a tree root that is a link answers one skip with reason `link`. It reads and writes the list as the `system.posix_acl_access` or `system.posix_acl_default` attribute of that descriptor, in the kernel's version 2 format, and reads it back through the same descriptor.

A folder the tree walk lists opens for reading. Every other path opens as `O_PATH`, which needs no permission on the path and opens no FIFO, socket or device; its lists are read and written through `/proc/self/fd`. So with `scope: path`, a FIFO, a socket or a file with mode `0000` takes the access entry, and a default entry on them answers `0`.

It writes the mask explicitly. With `mask: widen`, the default, it only widens it, by the bits the entry needs. The first default entry of a folder seeds the default list from the access list: owner, group and other, with the group-class bits as the mask. With `scope: path`, it widens the mask only where no other entry holds a bit the mask cut, and acts on exactly one path of any type but a link.

`mask: keep` leaves the mask as it is, as `setfacl -n` does. A list without a mask, and a new default list, which starts from owner, group and other alone, gets the owning group's bits. So on a mode-`0600` file the entry is recorded but effectively `---`. `mask: recalculate` sets the mask to the union of every group-class entry, as `setfacl -m` without `-n` does, and refuses nothing: it may narrow the mask or widen another entry. A passage grant, `setfacl -m u:caddy:--x` as root, matches it.

Both compare the whole list, so a cut entry that is recorded answers `0` on a repeat. With either, `X` also grants search where any entry of the access list, the mask included, holds execute, even where the mask hides it, as `setfacl` resolves it; `widen` reads the mode alone. `mask: keep`, `owner` and `walk` take `scope: tree` and refuse `host.input_invalid` on one path; `recalculate` serves the one-path passage grant.

`owner` names the user every changed path must belong to. A path of another owner is left as it is and reported, as `setfacl` run as the checkout account fails on it.

Before anything changes, the account must have search on the system root and every ancestor of the tree root, by each one's mode and access list. An ancestor on a file system without ACLs, such as ramfs, whose read answers "not supported", is checked by its mode alone; any other read error fails the order.

A root it cannot reach, such as one below its own `0600` folder, changes nothing and answers one skip with reason `unreachable`, as `find` and `setfacl` run as it change nothing there. A typed skip, not a failure, so the caller refuses on the count as for every other skip.

The walk lists a folder only when that account, with its primary and supplementary groups, may read it and may search it after the change.

Read and search are checked on their own, each as the kernel's `acl_permission_check` decides it for an account without capabilities. The owner gets the owner bits. A list whose mask, the mode's group bits, is empty is not read: the owning group's bits, or else other's, decide, so `user:orbit:--x` under `mask::---` grants nothing and `other::--x` grants search. Otherwise the order is named user, then the owning and named groups, where any matching group that holds the bit under the mask grants it, then other. So a foreign folder it reads through one group and searches through another is walked.

A folder it cannot open, such as a foreign `0700` folder or its own `0000` or `0111` folder, may itself change, and is reported with reason `inaccessible`; nothing below it changes. Where the account is not in a changed path's group, the access write clears setgid, as the kernel does for that account, so `2644` becomes `0644` and `2755` becomes `0755`. Without `owner`, a privileged order such as passage changes any path and keeps setgid.

With `scope: tree`, it converges the one entry on the root and every entry below it, the [single exception](#what-a-primitive-may-be) to one resource. An access entry applies to every folder and plain file, and a default entry to every folder. It applies the same exact compare and first-default seeding to each path and answers the number of paths it changed.

A tree order sets the mask by its mask mode and never changes owner bits or other bits. `widen` widens it so the entry takes effect, and `recalculate` sets the union, as `setfacl -R -m` does, so other entries' effective rights can widen. `keep` does not recalculate it, as `setfacl -R -n -m`, Swamp's Caddy grant in `route.create`, does not.

The tree walk opens each folder and plain file relative to its parent's descriptor with `O_NOFOLLOW` and reads each entry with `AT_SYMLINK_NOFOLLOW`. Names stay the bytes the folder holds. A link is skipped and never followed, also when it points out of the tree.

A folder or file on another mount than the root is neither entered nor changed. The walk compares the device and the `statx` mount ID, so a bind mount from the same file system counts too. 

By default, anything but a folder with more than one name is left as it is and reported with reason `hard_link`: a plain file, a FIFO, a socket or a device node. Another of its names can be outside the tree. `setfacl -R -P` changes such files, so the default walk does not match it there, and a caller that needs the whole tree refuses on the count.

`hard_links: change` changes a plain file with more than one name as `setfacl -R -m` does, and counts it in `changes`, not in `skipped_hard_links`. The list belongs to the file, not to a name, so every other name of it shows the entry, also one outside the tree: this is the [widened exception](#what-a-primitive-may-be). The exception covers plain files only. A FIFO, socket or device node with more than one name is still left and reported as `hard_link`, also one the order's owner owns, where `setfacl -R -P` changes it. A hard-linked file on another mount, such as a bind-mounted file, is still left with reason `mount`.

Every other walk rule stays: the root's file system and mount, no link followed, the owner guard, desired state and read-back, one descriptor per changed path, and the restore on failure, which puts a shared file back too.

A file with two names in the tree is met twice. `setfacl -R` reads the list at both names and writes it once, at the first, since the second already holds it. The walk does the same: it writes at the first name and reads the entry as held at the second, so the file counts once in `changes`.

The lists end byte for byte as `setfacl -R` leaves them with `mask: keep` against `setfacl -R -n -m` and with `mask: recalculate` against `setfacl -R -m`. `mask: widen` only widens the mask. Take a file with two names whose list gives another subject `rw-` under mask `r--`: `widen` keeps that subject's effective `r--`, where `setfacl -R -m` recalculates the mask and gives it `rw-`. The mask rules are the same as for every other path.

`hard_links` is read by name only, so an order without it, also a positional one, decodes as before. It takes `scope: tree` and exactly the string `skip` or `change`. Any other value, `null` included, and any `hard_links` with `scope: path` refuse `host.input_invalid` before anything changes.

By default FIFOs, sockets and device nodes are left too; `setfacl -R -P` gives them the access entry, and `walk.special_files` does as well, for those with one name. Each left-out path counts under one reason. A FIFO, socket or device node with more than one name is reported as `special_file` without `walk.special_files`, and as `hard_link` with it. A default entry applies to folders only.

The output counts every left-out path by reason: `skipped_mounts`, `skipped_hard_links`, `skipped_links`, `skipped_special_files`, `skipped_foreign_owner`, `skipped_inaccessible` and `skipped_unreachable`; the counts are exact. `skipped` names the first of them in walk order, each as `{path, reason}`, with `reason` one of `mount`, `hard_link`, `link`, `special_file`, `foreign_owner`, `inaccessible` and `unreachable`. It holds at most 32, and at most 16,384 bytes once escaped twice, as the receipt's output string escapes it, so the receipt stays under the relay's 65,536 bytes. A caller that needs the whole tree refuses an answer with a nonzero count.

The root of a tree must be a folder. A plain file or anything else refuses `host.input_invalid`, and so does a root with the device and inode of `/`, whatever its spelling or bind mount. The path spelling refuses `/` and its aliases, such as `//`, `/.` and `/srv/..`, as for every path.

Before it writes a path, it keeps the path's prior attribute bytes, in a buffer of exactly their size, and its mode beside the open descriptor. A read error anywhere in the walk, or a failed write or read-back, puts every changed path back to those bytes and that mode through the same descriptors and fails `acl.ensure_failed`, so a failed order leaves no write behind.

Each changed path holds one descriptor until the order ends, so one order can change at most as many paths as the executor may keep open. Caddy's deny over a checkout changes every path below it, `vendor/` and `node_modules/` included, so the unit sets `LimitNOFILE=1048576` (`NodeExecutorInput::unit`) instead of systemd's soft limit of 1,024. A larger tree fails `acl.ensure_failed` and puts every changed path back. Only a missing root with `optional` answers `0`. An executor with the host family reports the `posix.acl.tree` feature, so admission can require it. It also reports the `posix.acl.tree_options` feature, and the Gateway sends `mask`, `owner` or `walk` only to a Node that reports it.

An executor that takes `hard_links` reports `posix.acl.tree_hard_links`, and the Gateway sends `hard_links` only to a Node that reports it; an older executor refuses it with `host.input_invalid`.

`ca.trust.ensure` takes the certificate for `present` and `absent` alike, and refuses anything but exactly one PEM certificate before any change. Route creation needs it: it installs the managed root CA, as `route.publish_site` does today. After a change it runs the plain `update-ca-certificates`, never `--fresh`. It then checks with `openssl verify -no-CApath -no-CAstore -CAfile /etc/ssl/certs/ca-certificates.crt`, so only the named bundle counts, that the certificate is trusted and has a subject-hash link (`present`), or is not trusted (`absent`). Only a conclusive answer counts: a timeout, a command that cannot start or another failure answers `trust.ensure_failed`.

`absent` removes the named source only when it holds the given certificate; other bytes fail `trust.source_mismatch` and nothing changes. When the plain updater leaves the trust other than asked, for example after the last source's removal or a rotation it does not converge, the primitive fails `trust.not_converged` and changes nothing more. It never rebuilds the whole store.

Without `strict`, `systemd.unit.ensure` never counts `activating` or `deactivating` as running or stopped. It starts and stops with `--no-block`, bounds every `systemctl` call by the time left of `budget_ms`, and waits for a settled state within it, or fails.

Without `strict`, `systemd.unit.ensure` accepts a unit systemd has not loaded, counts `failed` as stopped, `reloading` as running and `enabled-runtime` as enabled, and fails every phase `unit.ensure_failed`. Its answer is `applied` with the count. A `report` or `final_stop` without `strict`, or a missing `state`, fails `host.input_invalid`. An explicit `null` for `state`, `report` or `final_stop` is not an omitted field and fails `host.input_invalid`, strict or not. The positional form keeps its four fields (`unit`, `enabled`, `state`, `budget_ms`); a longer array fails `host.input_invalid`.

`"strict": true` keeps the unit rules of `process.ensure_state` and `schedule.ensure_timer`. An executor with the host family reports the `systemd.unit.strict` feature, so admission sends a strict order only to a Node that names it. An executor whose strict order runs as this section says also reports `systemd.unit.strict_parity`. Agent `0.42.0` reports only `systemd.unit.strict`: its strict order waits for a settled state within one deadline, so a flow that replaces those actions sends a strict order only to a Node that reports `systemd.unit.strict_parity`.

A strict order reads the unit once, changes only what differs, and reads it once more. It never waits for a transition. Every call is its own `systemctl <verb> -- <unit>` in the executor's own environment, as the old actions' calls were, so `SYSTEMD_OFFLINE` and `TZ` reach it alike. Each call runs under `timeout` with the whole `budget_ms` as its limit, as each of the old actions' calls had `timeout 20`. No deadline spans the order, so the Gateway sends `budget_ms: 20000` to keep the old limits.

Only `timeout`'s exit says a call ran out: exit 124, or 137 when it had to kill the call. A call that exited `0` is its answer, however late the executor sees it.

| Step | Call | Failure |
| --- | --- | --- |
| First read | `show --property=LoadState --property=ActiveState --property=SubState --property=UnitFileState --property=NextElapseUSecRealtime` | `unit.apply_failed` when it fails or leaves out `LoadState`, `ActiveState`, `SubState` or `UnitFileState`, or, with `report`, `NextElapseUSecRealtime`; then `unit.missing` when `LoadState` is not `loaded` |
| Boot policy | `enable` or `disable`, when `UnitFileState` is not exactly `enabled` or `disabled` as asked | `unit.apply_failed` |
| State | a blocking `start` or `stop`, when `state` is named and `ActiveState` is not exactly `active` or `inactive` as asked | `unit.apply_failed`, also when the job outlasts `budget_ms` |
| Final stop | with `final_stop: true`, a blocking `stop` on every run, which counts no change | `unit.stop_failed`, also when the job outlasts `budget_ms` |
| Read-back | the first read's `show` | `unit.read_failed` as the first read; then `unit.state_mismatch` unless `loaded`, the exact `UnitFileState` and, with `state`, the exact `ActiveState` |

The states are exact. Running is `active`, stopped is `inactive`, enabled is `enabled` and disabled is `disabled`. A unit that is `activating`, `deactivating`, `reloading` or `failed` runs the start or stop at once. A stop of a `failed` unit runs `stop` and then fails `unit.state_mismatch`. A start of an `enabled-runtime` unit runs `enable`. A start whose job leaves the unit `activating` fails `unit.state_mismatch`.

Only an omitted `state` selects the boot policy alone. Then only `enabled` converges, and the read-back reports `ActiveState` as found.

A present `final_stop`, `false` included, needs `strict` and `state: stopped`.

`report` answers `output` with `{changes, load_state, active_state, unit_file_state, next_elapse}`. `next_elapse` is `NextElapseUSecRealtime` as systemd answers it, or `""`. Only timers use `report`. Without `report` the answer stays `applied` with the count, and `NextElapseUSecRealtime` is read but not required.

`systemd.unit.restart` and `systemd.unit.signal` act on one run of one unit. A restart or a signal is not a desired state, so each is bound to its order: it acts at most once per order.

The executor's open journal record for the order marks it as spent. For these two actions, the executor syncs that record to disk before the first `systemctl` call, so it survives a power loss. A journal that holds only the order's accept record proves that it never acted.

A resend after the `done` record gets the recorded result and never acts again, as for every fenced action. When the `done` record cannot be written, the order still fails `journal_write_failed`, but the executor keeps its result in memory. A resend, also with a fresh nonce, gets that result and never acts again.

Start-up recovery never runs an open order of either action again, because it may already have acted. It ends the order `executor.run_interrupted` (`Action::at_most_once`). The Gateway then reads the unit to learn what happened.

The input refuses an unknown field. `unit` is one systemd unit name: name characters `[A-Za-z0-9_.:\-]`, at most 255 bytes, and a type `service`, `socket`, `target`, `timer`, `path`, `mount`, `swap` or `scope`. A leading `-` or `.`, a `/`, a space and a bare template (`name@.service`) fail `host.input_invalid`. A template instance such as `worker@1.service` passes only with `"template": true`. `signal` is one of `SIGHUP`, `SIGINT`, `SIGQUIT`, `SIGTERM`, `SIGKILL`, `SIGUSR1` and `SIGUSR2`.

Every call is a fixed argv with `--` before the unit, run through `timeout` with an empty environment. `budget_ms` sets an absolute deadline at the order's start. Each call may take exactly what is left of it, in whole milliseconds rounded down. An answer that comes back at or after the deadline is not used:

| Action | Calls |
| --- | --- |
| `systemd.unit.restart` | `systemctl show --property=LoadState,ActiveState,InvocationID,ActiveEnterTimestampMonotonic,MainPID -- <unit>`, then `systemctl restart --no-block -- <unit>`, then the same `show` every 250 ms |
| `systemd.unit.signal` | The same `show`, then `systemctl kill --kill-who=main --signal=<signal> -- <unit>` |

A restart succeeds once the unit is `active` in a new run: its `InvocationID` differs from the one before, or, when either run has none, its `ActiveEnterTimestampMonotonic` is later. It answers `{"state": "restarted", "invocation_id", "active_enter_timestamp_monotonic"}`. A new run that ends `failed` fails `unit.restart_failed`, and no new active run by the deadline fails `unit.restart_timeout`, as does a `show` or `restart` that answers only at or after it. It never restarts twice.

A signal answers `{"state": "delivered", "signal", "main_pid"}` once systemd has delivered it to the main process it read. A unit with no main process (`MainPID=0`) fails `unit.not_running`, and a failed `kill` fails `unit.signal_failed`. A `show` or `kill` that answers at or after the deadline fails `unit.signal_timeout`.

Both fail `unit.not_loaded` when the `LoadState` is not `loaded`, before they act, and their read fails `unit.restart_failed` or `unit.signal_failed`.

They meet the [five conditions](#what-a-primitive-may-be). Each acts on one run of one unit and holds no Orbit name. The Gateway sends every name, signal and budget. A restart or signal has no desired state, so it is bound to its order. The input is typed, and `systemctl` and its verbs are fixed in Rust. An executor reports both in its actions from agent 0.42.0. In its parity form below, `systemd.unit.restart` replaces `process.restart` for units, after `systemd.unit.read`; the reload of `instance.names` moves in its own rewrite.

`systemd.unit.restart` with `expect_invocation` and local `at` takes a nonzero 32-digit lowercase hexadecimal invocation ID. It verifies the local guest and checks that the unit is active in that invocation before journaling the attempt. It reads the invocation again before `systemctl try-restart --no-block`. A stale invocation fails `unit.invocation_changed`. Recovery with a matching note reads for a new active invocation in the recorded host boot and guest init, identified by its PID, start time and UTS namespace. A missing or mismatched note fails `unit.restart_unresolved`. The Gateway supplies the expected invocation, the unit, and the budget. The feature is `systemd.unit.restart_guest_guard`.

With local `at` and `processes: true`, `systemd.unit.read` returns the active unit's `invocation_id`, `main_pid` and sorted `processes` rows with `pid`, `ppid`, `sid`, `tty` and `comm`. It verifies the local guest and requires the same invocation, main PID and membership across the read. A missing process row, child cgroup or changed invocation fails `unit.members_unreadable`. The Gateway classifies these facts and can pass their invocation and member IDs to the guarded restart. The feature is `systemd.unit.read_guest_processes`.

A guarded guest restart can also take `expect_members`, a sorted list of 1 to 256 distinct nonzero guest PIDs. The executor re-reads the active unit’s cgroup before the restart and requires the exact members with zero child cgroups. A changed membership or any child cgroup fails `unit.members_changed`. An unreadable cgroup fails `unit.members_unreadable`. The Gateway decides which members can be interrupted. The feature is `systemd.unit.restart_guest_members`.

#### Transient service observation

`systemd.transient.exec.read` takes one plain service `unit`, expected `boot_id`, `launch_id`, optional `invocation_id`, and `budget_ms` from 1,000 to 300,000. It reads the manager over the system bus (`LoadUnit` and `GetAll`), not through `systemctl`. IDs are 32 lowercase hexadecimal digits. The service must be transient and have the manager description `transient execution <launch_id>`. A supplied invocation ID must match exactly.

The read reports `pending`, `running`, `quiescent`, `exited`, `signalled`, or `timed_out` and includes the identity and manager active state. A quiescent service is still loaded but inactive with no job or invocation. Terminal evidence includes `exit_monotonic_us` and the exit code or signal where available. `boot_changed` means the previous boot ended. `absent` means the manager currently shows an unloaded, inactive service with no job. The caller needs its durable launch record to determine the outcome of an earlier request. A mismatch or incomplete observation fails the read.

#### Transient service start and stop

Each transient action targets one generic systemd service. The Gateway supplies the unit identity and launch inputs. Start is fenced and journaled once per launch, read observes that launch, and stop verifies quiescence of the same invocation. The manager calls are fixed. Start's Node-sealed stdin is the approved typed-input exception described above.

`systemd.transient.exec.start` takes the service and boot and launch IDs, a local `profile` and `profile_sha256`, the exact runtime `account` with `user`, `uid`, `gid`, and `shell`, a `working_directory`, `journal_identifier`, and `runtime_seconds` from 1 to 86,400. It takes a `budget_ms` from 1,000 to 300,000 for the manager submission. The Node must resolve the admitted non-root account.

The executor uses the root-owned profile catalogue at `/etc/orbit/executor/transient-profiles.json` and the recipient key at `/etc/orbit/executor/transient.key`. Both files require mode `0600`. Each catalogue key names a fixed profile with an absolute `executable` and an `arguments` array. The executable must be owned by root and executable. The key file holds one base64 X25519 private key. After it validates both files, the host executor advertises `systemd.transient.exec.protected_stdin`, `systemd.transient.exec.catalogue.<sha256>` for the catalogue bytes, and `systemd.transient.exec.recipient.<sha256>` for the derived public key. The Gateway enrolls the Node public key through trusted provisioning.

The `stdin` object names the `recipient` public-key digest, `command_sha256`, and a `ciphertext` blob reference. Seal a JSON object with `command` and `context`. The context contains the signed `action`, logical `step`, target `node`, and `input` with `stdin.ciphertext` set to null. The command can be up to 4,096 bytes. The executor passes its bytes to systemd through a sealed anonymous file descriptor. The journal stores the pre-submit identity and prevents another submission after recovery. The executor submits once over the private manager socket and confirms the exact launch with an independent, bounded manager read. The receipt contains that observation. The caller reads the invocation separately to determine its terminal result.

`systemd.transient.exec.stop` takes the same identity as the read, with a required invocation ID and a budget of 3,000 to 300,000 ms. It refuses to stop a pending or mismatched invocation. It verifies quiescence after the manager completes the stop. Each launch must have its own service name and keep that name under the same fence through retirement.

#### Reading a guest TCP send queue

`tcp.send_queue.read` takes `at`, `port` and `budget_seconds` from 1 to 10 seconds. It answers `pending` when a connected or closing socket holds queued send bytes and `drained` when the complete read finds none. The read excludes listening and time-wait sockets. An unreadable table fails with `tcp.send_queue.read_failed`.

#### Reading a guest executable

`program.version.read` and `php.extensions.read` each take `at`, `trusted_root`, `path`, `home`, `uid`, `gid` and `budget_seconds`. The bound is 1 to 30 seconds. The path must resolve within a root-owned, read-only guest mount. The executor verifies the guest and executable before and after the call. The account must have a nonzero UID and GID.

`program.version.read` runs `--version` on `conn-server` or `t3` and returns one line in `version`. `php.extensions.read` runs the pinned `php -m` and returns the loaded module names in `extensions`. Names are lowercase, sorted and unique. An unverified answer fails with `program.version_unreadable` or `php.extensions_unreadable`, respectively.

For a host service or timer, the `systemd.unit.ensure_expected_identity` feature admits `expected_identity: {fragment_path, drop_in_paths}` on a stop-and-disable or an invocation-pinned restart. The executor checks both effective paths and applies the change through the systemd bus.

#### systemd.unit.read and restart parity

`systemd.unit.exec_start.read` takes `unit`, `address_option` such as `--host`, and `budget_ms` up to 20,000. It reads the loaded systemd service's typed `ExecStart` property over the system bus and requires one command with exactly one numeric IP argument matching that option. It returns `{"program", "address"}` and keeps other arguments private.

`systemd.unit.executable.read` reads an active service on the Node. It hashes the executable through a held procfs process directory, then checks the unit invocation, MainPID and executable identity again. The optional expected invocation must be 32 lowercase hexadecimal characters with at least one nonzero digit. The reply contains the digest and identity fields. Invalid input fails with `host.input_invalid`. An inactive, unreadable, changing or oversized executable, or an expired read, fails with `unit.executable_unreadable`.

On the Node, `systemd.unit.read` with `runtime: true` (feature `systemd.unit.read_runtime`) returns `load_state`, `active_state`, `sub_state`, `unit_file_state`, numeric `main_pid` and `control_pid`, `control_group` and `job` from one successful systemd observation. An unloaded unit can return `load_state: "not-found"` with all eight properties. Missing or duplicate properties and invalid PIDs fail with `unit.read_failed`. Send separate orders without `replay` for independent observations.

On the Node, `systemd.unit.read` with `stability: true` (feature `systemd.unit.read_stability`) returns `active_state` and numeric `n_restarts` from one successful observation of a service. With `at` (feature `systemd.unit.read_stability_at`), it reads one service inside a running guest; a guest that is not running fails the read with `unit.read_failed`, and the read never starts it. Schedule each observation as a separate read. One read cannot prove that a service runs: a service that exits at once with `Restart=` set reads `active` right after its start or restart. To prove a stable service, read it, wait, and read it again; both reads must be `active` with the same `n_restarts`.

`systemd.unit.read` and `systemd.unit.restart` with `"parity": true` keep the unit branch of `process.read_instance` and `process.restart` call for call. Each call is `systemctl <args> -- <unit>` in the executor's environment with its own limit, as each of the process family's calls had its own `timeout`; no deadline spans the order. Only `timeout`'s exit (124 or 137) marks a call as outlasting its limit. The read takes a plain unit name by default. For one concrete host template instance, pass the instance name and `template: true` (feature `systemd.unit.read_template`). The restart keeps its own rule for `template`.

`systemd.unit.read` reads the unit with `systemctl show --property=LoadState --property=ActiveState --property=SubState --property=UnitFileState --property=NextElapseUSecRealtime`, then its run with `systemctl show --property=InvocationID --value`, each within `budget_ms`. It answers `{"load_state", "active_state", "unit_file_state", "invocation_id"}`; the invocation is `""` while the unit runs none. A failed `show`, or one that leaves out `LoadState`, `ActiveState`, `SubState` or `UnitFileState`, fails `unit.read_failed`; a unit whose `LoadState` is not `loaded` fails `unit.missing`. It is read-only: it runs outside the journal and the target lock, and a repeat is a fresh read. The Node admits it through its actions list, so it needs no feature. With `"replay": "first"` (feature `systemd.unit.read_replay`) the journal keeps its first answer for every later delivery of its order ([Journaled reads](#journaled-reads)).

On the Node every read of this action (also `template`, `stability`, `effective` and `runtime`) goes through systemd's D-Bus API on the system bus (`/run/dbus/system_bus_socket`): `LoadUnit`, then `Properties.GetAll` of every interface, printed exactly as `systemctl show` prints the same properties, so no `systemctl` process starts. An unreachable bus fails the read like a failed `show`; there is no `systemctl` fallback. systemd's private socket is not used for these reads: zbus 5.19 refuses the sender field of its replies. Inside a guest (`at`) the same `systemctl show` runs there.

On the Node the writes go through the same D-Bus API: `systemd.unit.ensure`, `systemd.unit.restart` and `systemd.unit.signal`, `systemd.manager.ensure`, the reads of `systemd.unit.executable.read`, `systemd.transient.exec.stop` and the reload or restart of `config.apply`. Each `systemctl` verb maps to the manager method of the same job (`StartUnit`, `StopUnit`, `RestartUnit`, `TryRestartUnit`, `ReloadUnit`, `ResetFailedUnit`, `KillUnit`, `EnableUnitFiles` or `DisableUnitFiles` and a reload, `Reload`).

A call that `systemctl` makes without `--no-block` waits for its job: the executor subscribes to the manager's `JobRemoved` signals, filtered by a match rule, before it queues the job, and the job must end `done` or `skipped`. Any other result fails the call, as it fails `systemctl`. `systemd.manager.ensure` reads `NeedDaemonReload` from the units `systemctl list-units` shows (not inactive, or with a pending job), by primary name, as `systemctl show '*'` does. `machine.reboot` keeps `systemctl reboot`, which goes through logind and honours its delay inhibitors. Inside a guest (`at`) every call still runs `systemctl` there.

A parity restart takes, besides `unit` and `budget_ms` (the limit of each read and of the boot policy's call):

| Field | Meaning |
| --- | --- |
| `enabled` | The boot policy: `true` for `enabled`, `false` for `disabled` |
| `expect_invocation` | The run `systemd.unit.read` pinned: its `invocation_id`, any string, compared verbatim; `""` allowed |
| `call_ms` | The limit of the blocking `systemctl restart`, 1 s to 300 s |
| `polls`, `poll_ms` | At most `polls` reads in the settle, `poll_ms` apart; `polls` ≥ 1, `poll_ms` ≥ 1, and (`polls` − 1) × `poll_ms` at most 300 s |

Each is required with `parity` and refused without it: a parity field, `parity: false` and an explicit `null` fail `host.input_invalid`, as an unknown field did, and the positional form keeps its three fields. Without `parity` every input answers as above.

Its phases, each with its own code:

| # | Call | Failure |
| --- | --- | --- |
| 1 | The `show` of the read | `unit.apply_failed`; not `loaded`: `unit.missing` |
| 2 | `systemctl enable` or `disable`, only when `UnitFileState` is not exactly `enabled` or `disabled` as asked | `unit.boot_failed` |
| 3 | The `show` and the `InvocationID` read of the run | `unit.apply_failed` |
| 4 | With an earlier execution's note: `recovered`, nothing sent. Else, a run other than `expect_invocation`: `already`, nothing sent | |
| 5 | The note `{"unit", "invocation_id"}`, journaled and synced | `unit.apply_failed` |
| 6 | Blocking `systemctl restart` within `call_ms`; a failed job exits non-zero | `unit.apply_failed` |
| 7 | The settle: the `show` and the `InvocationID` read, at most `polls` times, `poll_ms` apart, while no new run shows or the new run is `activating`, `reloading` or `deactivating` | `unit.read_failed` |
| 8 | No new run: `unit.restart_unverified`, or `unit.restart_unresolved` after a note | |
| 9 | A new run not ready | `unit.state_mismatch` |

A new run has a non-empty `InvocationID` other than `expect_invocation`; an empty one is no run yet, and the settle waits for one. It is ready when it is `loaded`, `active` and at the exact `UnitFileState` asked. It answers `{"invocation_id", "restarted"}`, `restarted` being `now`, `already` or `recovered`.

A parity order is once per order (`Action::replay`), as `docker.container.restart` is, instead of at most once. Its open record and its note are synced before it acts, and a result whose `done` record failed stays in memory. Start-up recovery runs an open parity order again: with its note it never restarts and waits for the new run, `recovered` or `unit.restart_unresolved`; without one, it never reached the restart and runs as a fresh order. An executor that runs this reports the `systemd.unit.restart_parity` feature, so the Gateway sends `parity` only to a Node that names it.

The read and the parity mode meet the [five conditions](#what-a-primitive-may-be). Each acts on one unit and holds no Orbit name: the Gateway sends the unit, its boot policy, the pinned run and every limit. The input is typed, the new run is read back, and the `systemctl` verbs are fixed in Rust.

`config.apply` takes the lock the input names, for example `/etc/caddy/.orbit-publish.lock` or `/run/lock/orbit-dnsmasq.lock`, so it shares the lock with Swamp's writers of the same files. Under it, each live file must hold its `from_sha256` or already the desired bytes, or be absent when the input names no digest. Otherwise it refuses `owned_revision_conflict` before any write. It writes the changed files, runs each validator, and reloads or restarts each unit on every run. The executor reports `config.apply_native_reload` when it runs the systemd jobs over D-Bus and waits for their result. A validator comes from a fixed list, and Rust builds its command:

| Validator | Command |
| --- | --- |
| `caddy` (`config`, `user`) | `caddy validate --config <config> --adapter caddyfile` under the admitted account |
| `php-fpm` (`version`, optional `fpm_config`, `ini_scan_dir`) | `php-fpm<version> -t`, with `--fpm-config` and `PHP_INI_SCAN_DIR` when given |
| `dnsmasq` (`conf_file`, `conf_dir`, `skip_suffixes`) | `dnsmasq --test --conf-file=<conf_file> --conf-dir=<conf_dir>,<suffixes>`, the configuration the service loads |
| `sudoers` (`file`) | `visudo -c -f` on the staged candidate set, before any live write |

`sudoers` (feature `config.apply_sudoers`) stages every file of the order under `recovery_dir` at the path it has on the host, then checks each named file with `/usr/sbin/visudo -c -f` within 60 seconds, before any live write. A relative include resolves beside that staged copy, so a sibling in the order is the proposed file. An absolute include of another managed path sees those proposed bytes through a private mount that ends with visudo and never changes the live file.

The order names an absolute `file` from `files` and no command. A `command`, an `argv`, any other field, a relative `file`, or a `file` outside `files` fails `host.input_invalid` before a write. An include of a path outside that set, or one that cannot be resolved, fails `config.validate_failed` before visudo and before a write. An older executor refuses `kind: sudoers` the same way, so the Gateway sends it only to a Node that reports the feature.

A check that fails removes the staged copy and fails `config.validate_failed` without touching any live file. The log keeps at most 512 bytes of visudo's message, and a longer one ends with the marker `[truncated]`. A repeat of settings the file already holds answers 0.

Paths have one spelling: no `.`, `..` or empty part. A file named twice, also through a linked folder, or as the lock refuses.

Before the first write, the executor records each file's prior state in the order's `recovery_dir`, an absolute folder outside every managed path, under `<sha256 of the lock path>/`: absent, or its bytes with owner and mode. The record carries the order's identity (the SHA-256 of its input) and the units the run reached.

A unit is recorded as reached before it loads; when that write fails, the unit is not loaded. After any unit has loaded, a failure restores the files and loads them again in every reached unit, and the record goes only once both hold. A replay of the same order restores the prior state, loads it again in those units, then applies.

Any other order that finds a pending record refuses `config.recovery_pending` and touches nothing, so it never restores over a later writer; the Gateway retries the same step with the same input. Nothing is kept beside a managed file. Temporary files take a new name the run creates exclusively, so scratch work never touches a file it did not make.

A failed write, read-back or validation puts every file back to its recorded prior state: its exact bytes, owner and mode, or absence (`config.write_failed`, `config.validate_failed`). A failed reload or restart puts the files back and loads again the units the run reached (`config.load_failed`). A restore or reload that fails during recovery answers `config.restore_failed`. A scope-by-scope pool merge is the Gateway's: it renders the whole file.

#### Retire a TLS leaf scope

`tls.leaf.retire` takes the absolute certificate directory, the account and its relative copy directory, a hostname, the trusted public root, and the admitted Caddyfile path, digest and publication lock. Under the lock it checks the exact file revision. It resolves the account on the Node, verifies each version's certificate signature and SAN against the supplied root and hostname, and matches each private key to its certificate. It checks file and link identity again at removal. A foreign file or changed configuration returns `owned_revision_conflict`. An already absent scope returns zero changes.

#### Staged Caddy publication

A Node that reports `config.apply_guarded_link` accepts one `guarded_link` in the configuration set. Supply its absolute `path`, desired `target`, the prior link-text digest `from_link_sha256`, and the numeric owner `uid` and `gid`. The executor checks the configuration lock’s owner and inode before it reads the existing link. After the files validate, it replaces the link before loading the units. The recovery record keeps the prior link target with the prior file bytes, so a failed load or replay restores both before reloading the previous configuration.

A Node that reports `config.caddy_staged_publication` accepts a `config.apply` order with a single member, `caddy_publication`. This form manages one Caddyfile. The order supplies the absolute live `path`, an absolute sibling `lock`, a `content` blob, an `owner` with mode `0640`, a `validator_user`, a service `unit` and a `replace` policy. The containing folder must belong to the requested file owner and allow writes only by its owner.

The `guard` is `{"state":"absent"}`, `{"state":"present","type":"file","sha256":"…"}` or `{"state":"present","type":"symlink","link_sha256":"…"}`. A Node that reports `file.read_link_revision` accepts `link_revision: true` with only the Node `path` to `file.read` to obtain the digest of a symlink's stored target. This read leaves the link and its referent untouched.

Under the lock, publication accepts the guarded revision or a regular file that already has the desired digest, owner and mode. It validates a reserved sibling with the fixed Caddy validator, checks the candidate and live revision again, and promotes by rename. `replace: "if_different"` preserves an already matching inode. `replace: "always"` promotes the validated file even when its bytes and metadata match. Both policies reload the named unit and verify the installed inode, bytes and metadata. The answer counts promotions.

A validation failure leaves the live entry in place. A reload failure leaves the validated file installed and returns `config.load_failed`. A later delivery can accept the installed revision and retry the reload. A changed live revision fails with `owned_revision_conflict` before promotion, and drift detected after reload fails with `config.verify_failed`.

An executor with the `route` family reports the `tls.csr_input` feature. With it, `tls.ensure_csr` takes `directory`, `key`, `user`, `group`, `directory_mode`, `key_mode` and `subject`; the Gateway sends `<directory>/key.pem`, root, `caddy`, `0750`, `0640` and `/CN=Orbit`.

The action runs in-process and starts no program: the folder through the file system, the key and the request through rcgen on aws-lc-rs. It makes the version folder (its parents as `install -d` did) and sets its owner and mode through a descriptor that never follows a link. A missing key is a new RSA 2048 key in PKCS #8 PEM, written through a file the action creates exclusively, never through a link, then moved in place. The request is PKCS #10, signed with SHA-256 (`sha256WithRSAEncryption`), with the input's subject (`CN`, `O`, `OU`, `C`, `ST` and `L`; any other attribute refuses the input with `route.input_invalid`) and exactly one subject name, `DNS:<domain>`.

An existing RSA key is kept, with its owner and mode put right: PKCS #8 or PKCS #1 PEM (a certificate before it is skipped), or DER. A file that holds no RSA key the action can read (empty, broken, encrypted, a certificate only, or another key type) fails the request with `app-dev.certificate_request_failed` and is never replaced: replacing it could destroy a key that a signed certificate matches. Orbit never writes such files. A Route whose leaf Node lacks the feature runs on Swamp.

#### `http.probe`'s options

An order in main's shape runs main's `curl` command line and wait, byte for byte, but for one exception the next paragraph describes: `-q`, `--proto` and `--proto-redir` on its command line, and a cleared environment. Main's shape is a positional array `[url, budget_ms, contains, lacks]` of two to four members, or an object with only `url`, `budget_ms`, `contains` and `lacks`. The options exist only in the object form. Every name, header and body comes from the order.

On the Node itself (no `at`), a probe of main's shape on an `http://` URL reads natively, without `curl`. It sends one `GET` with no proxy and no redirect followed, retried every 250 ms within the same budget. A status below 400 is curl `--fail`'s success, and its body is read as the same lossy text.

Every other `http.probe` call runs `curl` with `-q` as its first argument, so no `.curlrc` is read, and with `--proto =http,https --proto-redir =http,https`. It runs in a clean environment that holds only `PATH=/usr/sbin:/usr/bin:/sbin:/bin`, so no `HOME`, `CURL_HOME` or proxy variable reaches it. For main's shape these three flags and the clean environment are the one intended difference from main, a security change; its timing and expectations stay main's.

An object with any other member is a request. curl keeps `--fail`, and adds `--max-redirs 0`, `--max-filesize 61440` (the body cap below) and `--write-out %{http_code}`, so a larger body ends the probe with `http.probe_too_large` on that read, without another. A request succeeds only on a 2xx final status, so a 3xx, a 304 or a status of 400 or above is a miss within the budget. One deadline covers the Incus state reads and each `curl` read, and `curl` gets only what is left of it as `--max-time`. An answer whose checks end after the deadline is a miss.

A request's members have one shape each. Only an omitted `at` selects the Node. `"at": null`, a positional array for `at` or `instance`, a header given as an array, an enum given as an object, and an explicit `null` for `method`, `body`, `prefix`, `answer`, `headers` or `insecure` fail `host.input_invalid` before any command runs.

`at: {"instance": {"project", "name"}}` (feature `http.probe.at`) reads the answer inside the network namespace of that one Incus instance. The Node's own `/usr/bin/curl` runs under `nsenter --net=/proc/<pid>/ns/net` with `--noproxy '*'`, so nothing runs inside the instance. The pid is the instance's init, from the Node's own Incus REST API (`/1.0/instances/<name>/state`, no `incus` CLI process), and must be above 1. The names are checked as `file.ensure`'s `at` checks them.

Both `http.probe` (feature `http.probe.namespace`) and `tcp.connect.read` (feature `tcp.connect.read_namespace`) take `namespace: {path, owner, device, inode}` for a private pin created by `netns.ensure`. The executor opens the owned pin before observing, enters the held namespace for the connection, and checks its identity again before reporting a result. The request names either a private pin or an Incus Instance. A TCP request sets `connect_ms` and reserves at least two seconds of its total budget for identity checks.

With `at` and `account: {uid, gid}` (feature `http.probe.guest_account`), a credential-free GET to `http://127.0.0.1:<port>/<path>` runs the guest's curl as that numeric account. This lets a guest's loopback policy admit the read without changing its firewall. The same budget and identity checks apply.

The probe reads that state again after each read that would answer. When the instance stopped, the read failed or the pid changed, the pid may have named another process's namespace. That answer is a miss, and the next read uses the new pid. An instance that does not run, or that Incus does not know, is a miss within the budget, and no `curl` runs.

`method`, `body`, `headers` and `insecure` (feature `http.probe.request`) shape the request. `method` is `GET`, the default, or `POST`. A `POST` sends `body`, at most 1 KiB of raw bytes, with `--data-binary @-` on curl's standard input, never on its command line. Without `body`, a `POST` sends an empty one. `body` with `GET` or without `method` refuses. An order with a 1 KiB body fits the 4096 bytes that `ExecutorOrderSigner` signs, which a Rust test checks; the `instance.fleet` flow sends `{}`.

`headers` holds at most 8 `{"name", "value"}` pairs, each sent as `--header "<name>: <value>"`. The name is an RFC 9110 token. `Content-Length`, `Transfer-Encoding` and `Connection` refuse, because curl owns them. The value is not empty, has no leading or trailing white space, and holds no ASCII control byte (0x00 to 0x1F, tab included) and no DEL (0x7F). curl reads an empty value as the removal of its own header. `insecure: true` adds `--insecure`.

`prefix` (feature `http.probe.prefix`) is text the body must start with, beside `contains` and `lacks`. Each `prefix`, `contains` and `lacks` text must not be empty. A request matches them against the raw bytes of the body.

`answer: "body"` (feature `http.probe.body`) returns `{"body"}` as `output`: the body of the first successful answer that meets the expectation. The encoded body must fit 61,440 bytes (`MAX_OUTPUT_BYTES`, what dispatch admits): the output `{"body": "…"}`, encoded once more as the JSON string the relay's reply carries.

`method: "HEAD"`, `status`, `ca` and `resolve` (feature `http.probe.expect`) add a HEAD request, an expected final status, a trusted CA file and one address. `status` is an integer from 100 to 599, including 403. With a numeric `status`, the final status must equal it and curl gets no `--fail`. Without it, `--fail` still requires a final 2xx. An explicit `null` for `status`, `ca` or `resolve` fails `host.input_invalid` before curl runs. An older executor refuses the new fields.

The `http.probe.status_mode` capability extends `status` with `"any"` for final codes 100 through 599 and `"non5xx"` for final codes 100 through 499. Both modes omit curl's `--fail` and require curl to complete successfully. A request that only checks the status discards the body. Requests with body checks or `answer: "body"` keep the body limit. Require this capability on the serving Node before signing either mode. A signed HEAD request with an address pin and a CA file also requires `http.probe.expect`.

`ca` is an absolute PEM path, sent as `--cacert`. `ca` with `insecure: true` fails `host.input_invalid` before curl runs, because curl would skip certificate and hostname verification. Neither `ca` nor `resolve` adds `--insecure`, so TLS hostname checking stays on.

`HEAD` sends `--head` and no body. Curl writes the response headers on stdout ahead of the status digits. The probe keeps that status and drops the header bytes. `contains`, `lacks`, `prefix` and `answer: "body"` then see an empty body, so a header cannot meet them or come back as the body. A `GET` or `POST` still uses the body it read.

`resolve` is `host:port:address`, sent as `--resolve`. The address is an IPv4 address, or an IPv6 address in one pair of brackets, and a malformed address fails `host.input_invalid`. `host` and `port` name the connection curl opens. The port is the URL port, or 80 for `http` and 443 for `https`. Curl compares the host without ASCII case, after rewriting a parsed IPv4 form and decoding a percent-encoded host. A pin for another host or port fails `host.input_invalid` before curl runs, because curl would ignore it and use the URL's own destination. A bracketed IPv6 URL host cannot be pinned.

`http.probe` answers these codes:

| Code | When |
| --- | --- |
| `host.input_invalid` | The input is outside its shape, before any command runs |
| `http.probe_unmet` | No answer within the budget met the expectation |
| `http.probe_too_large` | A request's body passes `--max-filesize` (curl's exit 63), on that read and without another; or with `answer: "body"`, the encoded body does not fit 61,440 bytes |
| `http.probe_body_invalid` | With `answer: "body"`, the body is not UTF-8; it is never converted |

#### Grafana administrator password

`grafana.admin_password.rotate` changes one Grafana administrator password on the Node, from the active generation to the pending one. The resource is that administrator's password in the Grafana that serves on `address` and `port`.

The input names `address`, `port`, `user` and `pending_sha256`. The `address` must be one of the Node's own interface addresses. The field `sealed` holds the active and pending passwords, sealed to the Node's recipient key (`/etc/orbit/executor/database.key`). The seal binds them to the order's action, operation, Node, nonce and input, as the database actions bind theirs.

The action refuses a pair that does not open for this order with `grafana.credential_invalid`. It also refuses a pending password that does not match `pending_sha256` with that code. A missing or unsafe key file fails with `grafana.recipient_unavailable`.

First the action logs in with the active password (`GET /api/user`). Only when that login shows the administrator does it change the password (`PUT /api/user/password`). The change uses the active password as the credential and as Grafana's old-password guard. Then the action logs in with the pending password. Every request leaves from the loopback address on the loopback interface, takes no proxy and follows no redirect.

The normal path makes no failed login. Grafana locks a user after a few failed logins in a short time, so a failed login on every reset could lock the administrator out. When the active password is refused, an earlier reset may have changed it without confirming. The action then only tries the pending password and changes nothing. An answer the action cannot read never leads to a change. The action never sends the change twice.

The answer is `{"verified": true}` only when the pending password logs in as `user` with Grafana administrator rights. Otherwise it is `{"verified": false}`. No password appears in the answer or the log.

The action runs at most once per order. Its open journal record leaves out `sealed`, so the journal never holds the ciphertext beside the key that opens it. A recovery answers `executor.run_interrupted`, and the Gateway's next reset settles the outcome from the pending login.

#### Features of the host family

An executor with the `host` family reports these features (`orbit_executor_host::features`; [Features](#features)). One row per feature, in the report's order.

| Feature | Action | Input it admits |
| --- | --- | --- |
| `account.ensure_assigned` | `account.ensure` | `assign` when a uid or gid is omitted, and `state: group` for one standalone group |
| `laravel.config.cache_node` | `laravel.config.cache` | Without `at`: one host release's existing cache on the Node, as its non-root account |
| `account.ensure_guest_member` | `account.ensure` | `state: member` adds one local guest user to a group. The executor pins both IDs against NSS and reads back the membership. |
| `posix.acl.tree` | `posix.acl.ensure` | `scope: tree`, one entry over one folder tree |
| `posix.acl.tree_options` | `posix.acl.ensure` | The tree options `mask`, `owner` and `walk` |
| `posix.acl.tree_hard_links` | `posix.acl.ensure` | `hard_links: change` |
| `config.apply_sudoers` | `config.apply` | A `sudoers` file checked with visudo against the candidate set before any live write |
| `systemd.unit.strict` | `systemd.unit.ensure` | `strict`, with `report`, `final_stop` and an absent `state` |
| `systemd.unit.strict_parity` | `systemd.unit.ensure` | A strict order that runs the process family's calls |
| `systemd.unit.restart_parity` | `systemd.unit.restart` | `parity`, the unit branch of `process.restart` |
| `systemd.unit.read_replay` | `systemd.unit.read` | `replay: "first"` |
| `systemd.unit.read_template` | `systemd.unit.read` | `template: true`: one concrete host template instance |
| `systemd.unit.read_runtime` | `systemd.unit.read` | `runtime: true`: one complete runtime observation, including unloaded units |
| `systemd.unit.read_stability` | `systemd.unit.read` | `stability: true` reads service activity and restart count |
| `systemd.unit.read_stability_at` | `systemd.unit.read` | `stability: true` with `at` reads one guest service's activity and restart count |
| `file.read_content` | `file.read` | `content: {offset, length}` |
| `file.read_root` | `file.read` | `path: "/"`: metadata on the Node root |
| `file.read.guest_dotenv_keys` | `file.read` | `dotenv_keys: true` with `at`: a plain guest file's owner, mode and dotenv key names, never a value |
| `file.ensure.path_guard` | `file.ensure` | Expected-absent file creation and revision-guarded unlink on the Node |
| `http.probe.at` | `http.probe` | `at: {instance: {project, name}}` |
| `http.probe.guest_account` | `http.probe` | `account: {uid, gid}` runs a loopback GET as the guest account |
| `http.probe.request` | `http.probe` | `method`, `body`, `headers` and `insecure` |
| `http.probe.prefix` | `http.probe` | `prefix` |
| `http.probe.body` | `http.probe` | `answer: "body"` |
| `http.probe.expect` | `http.probe` | `method: "HEAD"`, `status`, `ca` and `resolve` |
| `http.probe.status_mode` | `http.probe` | Final HTTP status policy `"any"` or `"non5xx"` |
| `file.read_at` | `file.read` | `at`: the path inside one Incus instance, read through `incus file`, or a FIFO, socket or device `fstat`ed through its `O_PATH` entry |
| `file.read_guest_prefix` | `file.read` | `at` with `prefix` returns the prefix match and metadata of the exact entry, without file content |
| `file.ensure.owner_line` | `file.ensure` | `owner_line` replaces a live plain file only when it holds the order's own marker line, and writes a missing one |
| `file.ensure.expected_revision` | `file.ensure` | With `state: absent`, require the revision of the regular file or symlink before unlinking it. An empty revision requires absence. |
| `file.read.owned_revision` | `file.read` | Read a regular file with one matching marker line or a known legacy digest, or a symlink with an allowed target. Journal the opaque revision without returning contents. |
| `file.ensure.guest_path_guard` | `file.ensure` | `at` with `expect_absent` or `from_revision` guards plain-file mutations by the digest and numeric guest owner and mode |
| `file.ensure.link_guard` | `file.ensure` | `guard: {link_sha256, lock}` replaces an owned host symlink under the named publication lock. The old target must match the digest. The desired target is a no-op. |
| `systemd.unit.read_at` | `systemd.unit.read` | `at`: the unit inside one running Incus instance, read as root through `incus exec` |
| `systemd.unit.read_effective` | `systemd.unit.read` | `effective: true` reads one service, socket or timer's loaded paths, listener, running state and invocation |
| `systemd.unit.read_unit_drop_ins` | `systemd.unit.read` | Effective reads include `unit_drop_in_paths`, which excludes type-wide drop-ins such as `service.d/` and keeps unit, template and prefix drop-ins. `drop_in_paths` reports every effective drop-in. |
| `tcp.listen.read_at` | `tcp.listen.read` | `at` reads matching TCP listeners inside one running local guest |
| `systemd.unit.restart_at` | `systemd.unit.restart` | `at`: the unit inside one running Incus instance, restarted as root through `incus exec` |
| `systemd.unit.restart_reset_failed` | `systemd.unit.restart` | `reset_failed: true`: a `failed` unit is reset before its restart |
| `systemd.unit.signal_at` | `systemd.unit.signal` | `at`: the unit inside one running Incus instance, signalled as root through `incus exec` |
| `file.line.ensure_first_key` | `file.line.ensure` | `first_key` replaces the first match or prepends a missing line |
| `file.line.ensure_existing` | `file.line.ensure` | `existing`: guarded replacement of one literal prefix inside a named section |
| `file.line.ensure_section_insert` | `file.line.ensure` | `existing.insert_if_missing` inserts after the section header |
| `wireguard.dns_hook.insert` | `wireguard.dns_hook.ensure` | Inserts a missing DNS hook after the Interface header |
| `file.line.ensure_at` | `file.line.ensure` | `at`: one regular file in a local container, bounded, staged, then renamed |
| `json.ensure_at` | `json.ensure` | `at`: one JSON file in a local container; numeric guest owner |
| `systemd.unit.ensure_uuid` | `systemd.unit.ensure` | `expect_uuid` guards a strict guest unit change with the Incus guest incarnation |
| `systemd.unit.ensure_at` | `systemd.unit.ensure` | `at` with `strict`: the unit inside one running Incus instance, with `daemon-reload` there on `NeedDaemonReload=yes` |
| `systemd.unit.ensure_preserve_enabled` | `systemd.unit.ensure` | `preserve_enabled: true` with `strict: true` and `enabled: false` keeps the observed boot policy during an activity change or a failed-state reset |
| `systemd.unit.ensure_reset_failed` | `systemd.unit.ensure` | `reset_failed: true`: a `failed` unit is cleared, and a missing or inactive unit is not started |
| `systemd.unit.ensure_guarded_stop` | `systemd.unit.ensure` | `guarded_stop` pins the fragment and boot link revisions for a stop, or requires both paths absent to clear the failed state of an unloaded unit. |
| `systemd.unit.ensure_try_restart` | `systemd.unit.ensure` | `try_restart` with `from_invocation`: the read just before `try-restart` must still be that invocation, and a stopped unit stays stopped |
| `systemd.unit.ensure_try_restart_at` | `systemd.unit.ensure` | `try_restart` with `from_invocation` for one unit inside a running Incus instance |
| `file.read_filesystem` | `file.read` | `filesystem: true`: the file system type of the path (`fstatfs`), also with `at` |
| `file.read_sealed` | `file.read` | `seal_to` with `content`: the range sealed to an X25519 key, never in clear |
| `file.read_sealed_guard` | `file.read` | Guard the opened Node file by numeric UID and whole-file size before reading a sealed range |
| `file.read_entries` | `file.read` | `entries: {limit, after}`: a symlink target or directory names, continued with `after` |
| `file.read_resolve` | `file.read` | `resolve: true` reads the canonical host path |
| `archive.unpack_owner` | `archive.unpack` | `owner: {uid, gid}` sets tree ownership in protected sibling staging |
| `file.read.guest_entries` | `file.read` | `entries: {limit, after}` with `at` for one path in a verified local guest |
| `file.read_guest_entries` | `file.read` | `guest_entries: {pattern}` and `at` return sorted immediate names matching one glob. The read fails after 10 s, above 32 KiB, or on a directory read error. |
| `file.ensure.guest_stopped` | `file.ensure` | `require_stopped: true` on a guest file or directory checks its local Incus state before changing it. Revision guards and expected-absent file writes require a running guest and cannot combine with this option. |
| `file.ensure.guest_link` | `file.ensure` | Guest `state: "link"` takes `target`, `uid`, and `gid`. A null target removes a link. An existing entry of another kind is kept. |
| `incus.device.grow_only` | `incus.device.ensure` | `grow_only: true` raises an existing local root disk to a whole GiB minimum. Other fields must match, and growth requires a current Incus revision. |
| `systemd.manager.ensure_environment_at` | `systemd.manager.ensure` | `environment: {name, value}`, `at` and `budget_ms` converge `NO_PROXY` or `no_proxy` in the guest manager and verify it after a change. |
| `resolved.link.ensure_revert` | `resolved.link.ensure` | `state: "reverted"` with `unless_path`: `resolvectl revert` behind its two guards |
| `ssh.authorized_key.ensure_absent` | `ssh.authorized_key.ensure` | `state: "absent"`: every line holding the key goes; every other byte, the owner and the mode stay |
| `file.read_entries_at` | `file.read` | Set `entries.allow_stopped: true` to read bounded directory names or a symlink target through Incus file access, including on stopped instances |
| `file.ensure.link_at` | `file.ensure` | One symlink created through Incus file access, with its exact target read back |
| `file.ensure.private_at` | `file.ensure` | A `0600` guest file with `private: true`, supplied to the Node without writing the content to the executor cache |
| `ca.trust.ensure_guest_bundle` | `ca.trust.ensure` | A certificate appended to one existing guest bundle under a digest guard, with numeric ownership preserved |
| `ca.trust.ensure_guest_nss` | `ca.trust.ensure` | One NSS module block in a stopped guest with the admitted package version |
| `json.ensure_stopped` | `json.ensure` | One stopped guest JSON file merged through Incus file access, optionally carrying its intended keys in private content |
| `conn.project.guest` | `conn.project.ensure` | One workspace registered in the verified guest environment under its admitted numeric account |
| `conn.guest_session.verify` | `conn.guest_session.issue` | `verify_port` verifies the issued session against the guest’s loopback endpoint with its bearer on stdin |
| `hostname.ensure_at` | `hostname.ensure` | `at`: one running Incus instance's `/etc/hostname` and its kernel name in its init's UTS namespace |
| `dotenv.ensure_at` | `dotenv.ensure` | `at`: one file of at most 1 MiB; owner from the open file; the original stays linked until verified |
| `dotenv.ensure_guest_report` | `dotenv.ensure` | `content`: a private blob of rendered lines, with a receipt of key names and status |
| `dotenv.ensure_guest_literal` | `dotenv.ensure` | `literal_exchange`: exact alternatives for one dotenv key after a safe assignment prefix |
| `dotenv.ensure_guest_revision` | `dotenv.ensure` | Guest literal exchange with `preview: true`, or a guarded edit with `from_sha256`. Preview reports the render revisions for the Gateway’s internal journal. |
| `account.read_guest_memberships` | `account.read` | `memberships: true` reads the guest’s supplemental group names from bounded account files. |
| `tcp.listen.read_guest_init` | `tcp.listen.read` | The guest TCP tables and init’s socket descriptors identify each listener and whether init holds it. |
| `systemd.unit.read_guest_processes` | `systemd.unit.read` | `processes: true` with local `at` returns facts for one active invocation |
| `systemd.unit.read_guest_runtime` | `systemd.unit.read` | `runtime: true` with `at` returns the unit runtime properties from one bounded guest call, including `active_state` and `job`. |
| `systemd.unit.read_guest_active_services` | `systemd.unit.read` | `active_services: "prefix-*.service"` with `at` returns up to 64 sorted names of loaded active services. Budget is 1–10 seconds. |
| `systemd.unit.restart_guest_guard` | `systemd.unit.restart` | `expect_invocation` with local `at`: journaled restart of the expected active invocation |
| `systemd.unit.restart_guest_members` | `systemd.unit.restart` | `expect_members` on a guarded guest restart |
| `systemd.unit.restart_at_nested` | `systemd.unit.restart` | `at: {instance, socket_root, socket}`: a unit of an instance of an inner Incus, through its exec API |
| `systemd.manager.ensure_files` | `systemd.manager.ensure` | `files`: one nonce for unit files `show '*'` omits, reloaded once and recorded on the marker the Gateway names |
| `systemd.manager.ensure_force` | `systemd.manager.ensure` | `force: true`: one explicit reload without checking for changed units |
| `systemd.manager.ensure_force_at` | `systemd.manager.ensure` | `force: true` with `at` reloads the systemd manager inside a running local guest |

### The git family

The `git` family (`crates/git`, agent 0.42.0, app-dev Nodes) holds the Git primitives of the [catalogue](#the-catalogue). Each acts on one repository, one work tree, one ref or one configuration file on the Node, and every path, ref, URL and credential reference comes from the order. Each answers JSON in the receipt's `output`; `git.worktree.read`, `git.history.read` and `git.export.scan` read only, outside the journal, on the signed-read path, and the five others are receipt-fenced like the actions they replace.

| Action | Input | Answer |
| --- | --- | --- |
| `git.fetch` | `repository`, `ref`, optional `into`, `source`, `create`, and optional `layout` | `{"commit", "changes"}` |
| `git.checkout` | `worktree`, optional `branch`, `start`, `rename_from`, `reset`, `clean`, `destructive`, `recreate`, `excludes_file`, `detach`, and `add` or `remove` with `repository` | `{"changes"}`, plus `branch` and `head` when the work tree is left on a branch or at a commit |
| `git.config.ensure` | `scope` (`global` or `file`), `key`, `state`, `values`, `at` required for `global`, `file` with `scope` `file` (feature `git.config.file`), optional `keep_existing` | `{"values", "changes"}`, and `"reason"` on a `keep_existing` no-op |
| `git.config.read` | Guest account `at` and `key` set to `user.name` or `user.email` | `{"present": true}` for a nonblank value. No value bytes are returned. |
| `git.ref.ensure` | `repository`, `ref`, `state`, `commit` with `present`, and the required `expect` | `{"commit", "changes"}` |
| `git.cleanup_entry` | `worktree`, pinned host `account`, observed `branch` and full `head`, `entry_hex`, and `change` of `make_writable` or `remove` | `{"changes": 1}`. An already absent removal returns `{"changes": 0}`. |
| `git.tree.read` | `repository`, a full `commit` ID, `budget_ms`, `limit` from 1 to 128, optional `skip` and `account` | Lists directories in tree order as `directories_hex`, with `next_skip` null at the end. An incomplete listing or a scan above 8 MiB fails. |
| `git.worktree.read` | `worktree`, optional `against`, `budget_ms`, `renames` (feature `git.worktree.renames`), `counts_only` (feature `git.worktree.counts_only`), `lossy_names`, `untracked_except`, `heads_bound` and `stashes_except` (features `git.worktree.lossy_names`, `git.worktree.untracked_except`, `git.worktree.heads_bound`, `git.worktree.stashes_except`), `excludes_file` (feature `git.worktree.excludes_file`) | `{"state": "absent"}`, or the state of the work tree, or with `counts_only` its counts |
| `git.bundle.ensure` | `repository`, `ref`, `exclude`, `path`, `mode` | `{"path", "sha256", "bytes", "heads", "prerequisites", "changes"}` |
| `git.history.read` | `repository`, `budget_ms`, `queries`; the `ref`, `common_paths`, `count_set` and `reached` queries need features `git.history.ref`, `git.history.common_paths`, `git.history.count_set` and `git.history.reached`, and `reachable`'s `not_remotes`, `skip`, and `tips_refs` with blob lists need `git.history.reachable_not_remotes`, `git.history.reachable_skip` and `git.history.reachable_sets` | `{"answers"}` |
| `git.export.scan` | `root`, `repository`, `head`, `start`, `user`, `objects_sha256`, `sources`, optional `body`, optional `discover` | `{"verdict", "count"}` |

With features `git.fetch.host_user` and `git.checkout.host_user`, a host fetch or checkout can name a non-root identity as `user: {uid, gid}`. Git runs with those IDs and without the account's global Git configuration. This option takes no `at` and applies to an existing work tree for checkout.

With feature `git.fetch.private_credential`, an HTTPS source can use `private_credential` in place of its ordinary `credential` blob reference. The Node verifies the digest and holds the bytes in memory for the signed order. The fetch checks the credential against the requested HTTPS host and delivers it through Git askpass.

`tracking_heads: true` (feature `git.fetch.tracking_heads`) mirrors the HTTPS remote's heads atomically into `refs/remotes/origin/` and prunes missing tracking refs. It takes a host `user` and a matching selected `ref` and `into`, and returns the selected commit after the mirror. With `create` it initializes a work tree in the remote's object format.

`git.config.file_origin` permits a file-scoped `present` order for `remote.origin.url`. It takes one plain HTTPS URL, `keep_existing: true` and a host `user` to initialize the missing key. A different existing value refuses without exposing that value.

`git.fetch`, `git.checkout`, `git.config.ensure`, `git.ref.ensure`, `git.worktree.read` and `git.history.read` also take an optional `at`, described in [Git inside an instance](#git-inside-an-instance).

Use `git.cleanup_entry` to change one entry below the worktree root from the `others_page` listing. Keep the trailing slash for a directory. Each call takes the nonblocking worktree lock, checks the branch, HEAD and tracked state, and rechecks the exact untracked entry. A held lock returns `git.checkout_busy`. The action opens the entry's parent without following links and runs the fixed mutation as the pinned account within 10 seconds. Split a directory cleanup into `make_writable` followed by `remove`.

Set `others_page: {"limit": 128, "skip": 0}` on `git.worktree.read` with a pinned host `account` and `budget_ms`. The executor reports this mode as `git.worktree.others_page`. It returns `{"state": "others", "entries_hex", "next_skip"}` for one page of untracked entries, including ignored entries. The entry bytes retain Git's trailing slash for directories. Keep the same work tree and options and use the returned `next_skip` until it is null. The limit accepts 1 through 128, and a complete scan must fit within 8 MiB.

An executor with the git family reports the `git.history.ref`, `git.history.common_paths`, `git.history.count_set`, `git.history.reached`, `git.history.reachable_not_remotes`, `git.history.reachable_skip`, `git.history.reachable_sets` `git.fetch.objects_only` and `git.at_safe_directory` features. Earlier agents do not report them, and refuse `reachable`'s `not_remotes`, `skip`, `tips_refs` and blob lists with `git.input_invalid`. An agent whose `git.fetch` requires `into` answers `git.input_invalid` for a fetch without it, and an agent without `git.history.read` answers `unknown_action`. So the Gateway sends such a query or fetch only to a Node that reports the feature.

`git.fetch` fetches `+<ref>:<into>`, both full refs, from a `source` that is either `{"url": {"url", "credential"}}`, with the credential optional, or `{"bundle": {"path"}}`. It reads the source's ref first, with `ls-remote` or `bundle list-heads`. A source that lacks `ref` answers `commit: null`, changes nothing and makes no repository.

For HTTPS fetches on the Node, Git can use the executor service's `HTTPS_PROXY`. The value must name a plain `http://host:port` relay without credentials. A repository's own HTTP or credential settings still refuse before contacting the remote.

`into` may be left out with a bundle source, on the Node or with `at`. An explicit `"into": null`, a URL source or `create: true` then fails `git.input_invalid`. Without `into`, the fetch imports the bundle's objects for `ref` into the existing repository and writes no ref and no `FETCH_HEAD`. It runs `fetch --quiet --no-tags --no-write-fetch-head --no-recurse-submodules -- <bundle> <ref>`, with no destination. That call also sets `gc.auto=0` and `maintenance.auto=false`, beside the fixed settings and the bundle transport.

Before any answer, `bundle verify --quiet` checks the bundle's prerequisites against the repository. A repository that lacks one fails `git.fetch_failed` with no change, also when the bundle lacks `ref` or the repository already holds its commit. A bundle that lacks `ref` then answers `commit: null` with no change, and a missing repository fails `git.repository_missing`.

The object `ref` names must peel to a commit (`<id>^{commit}` resolves): a commit, or an annotated tag of one. A tree or blob fails `git.fetch_failed` and no ref is written: before the fetch when the repository already holds the object, and after it otherwise. The answer's `commit` is the advertised object for `ref`. `changes` is 1 when the repository lacked that object before (`rev-parse --verify --quiet <id>^{object}`), else 0, so a repeat answers 0.

An existing repository is checked before that first call. A repository path exists as `Path::exists` answers it: a dangling link, a link loop and a path below a regular file are missing. A missing one is read for and made from a private empty folder under the system temporary folder, so no other repository's configuration applies. `create` makes it in the source's object format (SHA-1 or SHA-256, by the length of the id the source answers), and a repository this order made is removed again when its fetch fails.

Without `layout`, or with `layout` `bare`, the new repository is bare (`init --quiet --bare`). `layout` `worktree` (feature `git.fetch.init`) runs `init --quiet --template=` so the new repository has a work tree and is not bare. `layout` without `create: true` fails `git.input_invalid`. The fetch still checks out no files. Without `create`, a missing repository fails `git.repository_missing`. Leaving `into` out needs feature `git.fetch.objects_only`.

`git.checkout` puts `HEAD` on `branch`, which must exist as `refs/heads/<branch>`: a `HEAD` that names an unborn branch refuses `git.checkout_refused`. It reads the branch `HEAD` names itself, one level (`symbolic-ref --no-recurse`), so a `HEAD` on an alias refuses `git.ref_symbolic` and the alias's referent is never certified, reset or renamed. It renames `rename_from` when the work tree is on it and `branch` does not exist yet. Otherwise it switches to an existing `branch`, or makes it at `start`, an object id or a full ref.

With `git.checkout.guarded_rename`, send `worktree`, destination `branch`, a guest `at` account, and `guarded_rename: {source, expected_commit, transaction, instance_uuid}`. The guest must hold a standalone repository using Git's files backend. The executor verifies a read-only mount of its running binary and invokes the rename helper as the guest account.

The helper takes Git's native locks and checks the symbolic HEAD, expected commit and destination before publishing. It preserves branch configuration and reflogs. Replay uses the same transaction ID to recover an interrupted publication. A replay already at the expected destination and commit returns zero changes.

`reset`, an object id, resets hard, and `clean` removes untracked files that are not ignored. Each runs only when the work tree differs, and both need `destructive: true`, else `git.destructive_not_allowed`. A clean is an order of its own, on the branch `HEAD` is already on: with `reset`, `start` or `rename_from`, or on another branch, it fails `git.input_invalid`. So the flow sends it after the switch or reset, and its candidates follow the tree's current ignore rules. A repeat answers 0 changes.

`git.checkout` refuses every state it cannot prove safe with `git.checkout_refused`, before anything changes. A branch switch, rename, reset or clean passes no `--force` or `--discard-changes`.

Before a switch or a reset it checks the target tree and the index against the disk. Each of these refuses:

- a folder at a path the index or the target holds;
- a file the index lacks at a path of the target;
- an untracked file where the target needs a folder;
- a submodule in the target or the index.

Paths that only share a folder are no collision.

Before any switch, reset or clean, `git.checkout` walks the whole work tree on disk, tracked, untracked and ignored paths alike. It refuses `git.nested_repository` when any folder below the root holds a `.git` entry of any type, or a plain `HEAD` with `objects` and `refs` folders, as a bare repository does. The walk never follows a link, skips only the root's own `.git`, and refuses a tree of more than 1,000,000 entries. So no step removes or overwrites another repository.

These differences from main's `checkout -B` remain for every switch:

- another repository below the work tree, in a tracked, untracked or ignored folder, refuses `git.nested_repository` where main went on;
- a case or Unicode collision refuses;
- a submodule refuses;
- a tree of more than 1,000,000 entries refuses;
- a switch never removes anything.

A Project whose copies hold nested repositories keeps the predating `instance.checkout`.

`recreate: true` (feature `git.checkout.recreate`) needs `start` and takes no `rename_from`, else `git.input_invalid`. Before anything changes it reads `refs/heads/<branch>`, whichever branch is current: a symbolic destination, dangling or not, refuses `git.ref_symbolic`. It peels `start` with `rev-parse --verify --quiet --end-of-options <start>^{commit}`, so an annotated tag names its commit; a start that names no ref or no commit fails `git.checkout_failed`. A `reset` to another commit than that refuses `git.input_invalid`.

It then makes `branch` at `start` with `switch --quiet --no-guess --force-create <branch> --end-of-options <start>`, as main's `checkout -B`, also when the branch exists. It passes no `--no-track`, so a remote-tracking start sets the upstream as Git's default does, and no `--discard-changes`, so a local change carries over or Git refuses (`git.checkout_failed`) and nothing moves. The target tree is checked against the disk first, as for any switch. `HEAD` on `branch` at the peeled commit is a repeat and answers 0.

`git.checkout` takes no `budget_ms`: a deadline that fired during a Git write would strand the repository. It keeps main's bounds, the walk's entry cap and the executor's own order handling.

`excludes_file` (feature `git.checkout.clean_excludes`), an absolute path, goes only with `clean`, else `git.input_invalid`. Every call of the order then adds `-c core.excludesFile=<path>` after the fixed settings, so the clean keeps, and its count leaves out, what that file hides. `git.worktree.read` takes the same `excludes_file` (feature `git.worktree.excludes_file`) for every call of the read. Without it neither action adds a setting.

`detach` (feature `git.checkout.detach`) checks `HEAD` out at one revision and leaves every ref where it is. The revision is a full object id or a full ref (`refs/...`). A full ref is resolved one level and peeled, and a symbolic ref refuses `git.ref_symbolic`. The order takes no `branch`, `start`, `rename_from`, `reset`, `clean`, `recreate`, `excludes_file`, `add` or `remove`, else `git.input_invalid`.

It peels the revision to a commit first. Already detached at that commit is a repeat and answers 0, unless `destructive` is set and tracked files differ: then it resets hard after the same collision guards as a switch and answers 1. Otherwise, without `destructive`, it runs `switch --quiet --detach --no-guess --no-recurse-submodules --end-of-options <commit>`, so a local change Git cannot carry fails `git.checkout_failed` and the branch stays.

With `destructive` it runs `checkout --quiet --force --detach --no-recurse-submodules --end-of-options <commit>` after those guards. Afterwards `HEAD` is detached at that commit, `refs/heads` is unchanged, and the answer leaves `branch` out and sets `head` to the commit. A second run answers 0.

`add` (feature `git.checkout.worktree`) registers `worktree` as one linked work tree of `add.repository`, detached at `add.start`. `add.repository` is a different path from `worktree`. The repository may be bare: its main record has no commit, and add and remove still run. The start peels as `detach` does. The order takes no `branch`, `start`, `rename_from`, `reset`, `clean`, `recreate`, `excludes_file`, `detach` or `remove`. A path that exists and is not already this repository's work tree refuses `git.checkout_refused` and is not deleted. A registration at another commit or on a branch refuses the same way.

Otherwise, when the path is not registered, it runs `worktree add --quiet --detach --no-checkout -- <path> <commit>` and answers 1. A registration already detached at that commit answers 0 before any checkout, and only when the live path still belongs to the repository. No other work tree is added or removed, and no ref moves. `add.checkout: true` then populates the tracked files. The nested-repository walk and the collision guards run first.

Before that repeat, before checkout and before removal, the live git directory must be the owner's listed registration for that path. Identity is the administrative directory after every link resolves. The common directory and the registration backlink must still name each other. A missing tree, another checkout, or a different administrative directory refuses `git.checkout_refused` and is left as it is. A destructive removal does not delete a path that fails this check.

A failure after the new registration has been named removes that registration. Removal checks that its administrative directory is still the one this order created. When the path exists, the live git directory must be that same directory. A refusal from the submodule guard, before checkout, is included. Registrations that were already there stay. When removal fails, the order returns that failure and leaves the new registration in place. A successful removal then reads that registration as gone.

The read that names the new registration runs after Git has created it. When it cannot name that registration, the order removes it only when one new administrative directory of this repository is the live git directory and its backlink names this path. Older registrations stay. When that recovery cannot finish safely, the result names that unfinished recovery.

A tree that differs runs `checkout --quiet --detach --no-recurse-submodules --end-of-options HEAD` when this order just added the work tree, or `reset --hard` when `destructive` is set on one that already existed. Without `destructive`, local changes on an existing work tree refuse `git.checkout_refused` and the registration stays. A nested repository found after the files land removes a work tree this order just added. The answer's `head` is the commit and `branch` is left out.

`remove` (feature `git.checkout.worktree`) drops the registration of `worktree` from `repository`, a different path. The belonging check runs before `worktree remove`, so a path that fails it refuses `git.checkout_refused` and is not deleted. The repository's own work tree refuses the same way. A path that is not registered and is absent answers 0. A path that exists and is not registered refuses `git.checkout_refused` and is not deleted.

Otherwise it runs `worktree remove -- <path>`, or `worktree remove --force -- <path>` when `destructive` is set. A dirty work tree without `destructive` fails `git.checkout_failed` and stays. Other registrations and every ref stay. The answer leaves `branch` and `head` out. A second run, once the path is gone, answers 0.

A reset or clean also refuses a work tree with assume-unchanged or skip-worktree entries. The check before a reset, the reset and the read-back measure the same tracked state: `status --untracked-files=no --ignore-submodules=all`. A supported repeat answers 0 changes. No option clears those marks, so the composed create's task-copy clean refuses such a copy, and that copy stays on the predating create.

`git.config.ensure` puts one key of the `at` user's global Git configuration inside an instance into its state. `at` is required for `scope` `global`. `scope` `global` names no file: Git itself picks the user's global file. `key` is exactly `safe.directory`, `user.name` or `user.email`; any other key fails `git.input_invalid`.

`values` holds one or more paths for `safe.directory`, and exactly one value for `user.name` or `user.email`, with either state. `keep_existing: true` goes only with `present` and an identity key. Any other shape fails `git.input_invalid` before anything runs.

Each value is checked before anything runs, and a refused value fails `git.input_invalid`. A `safe.directory` value is an absolute, normal path with no `*` anywhere. So `*`, `/srv/*`, a relative path and an empty value refuse, as Git reads `*` and a final `/*` as trusting every repository. A `user.name` or `user.email` value holds at most 256 bytes and no control byte. A leading `-` stays literal data.

The user's home directory is what the guest's own `getent passwd -- <user>` answers, run as the order's user; it must be an absolute, normal path. Git may write `$HOME/.gitconfig` or `$HOME/.config/git/config`. The action runs Git with no `XDG_CONFIG_HOME`, so those are the only global files.

Before any write, a fixed `find` reads every component from the home directory down to each file, never following a link. The home directory must be a folder, `.config` and `git` must be folders, and each file a plain file. A link anywhere on those paths fails `git.config_link`, even when the final file is missing. So a write never goes through a link. A missing component ends that path's walk.

Git reads each `safe.directory` value through `real_pathdup`, and a canonical path that ends in `/*` trusts every repository below it. A lexical check is therefore not enough: a value with no `*` that reaches a folder named `*` through a link would trust that folder's siblings.

So with `present`, before any write, the same `find` reads every component of every value from `/` down as the order's user, never following a link. Each component must be a folder. A link anywhere, a missing path or a component that is no folder fails `git.input_invalid`. Then the guest's `realpath -e -z -- <path>` must answer the value itself, or it fails `git.input_invalid`. A refused value refuses the whole order before any value is written. `absent` resolves nothing, as it only removes the exact value.

Every Git call then runs as the order's user with `HOME` set to that directory and no `GIT_CONFIG_GLOBAL`. A read is `config --includes --show-scope --null --get-all -- <key>` at `/`, with the system file off, keeping only the `global` values. That is the key as Git reads it: both global files and their includes, in Git's order. `config --global` alone reads only the one file it writes. Each answer splits at NUL, so an empty value stays a value.

`safe.directory` never removes an entry it was not given. `present` adds each value with `config --global --add -- safe.directory <path>`. It skips a value that Git already trusts, one that comes after the list's last empty entry. An empty entry cancels every entry before it, an inherited `*` included.

So an empty entry and every other entry survive, and a value held only before the empty entry is added after it. `absent` removes only the exact value, with `config --global --unset-all --fixed-value -- safe.directory <path>`. Git exits 5 when the file it writes holds no such value; that is 0 changes. `values` reads back every entry in order.

An identity key's effective value is the last one Git reads. `present` makes no write when that value is the given one. With `keep_existing`, any effective value, an empty one included, makes zero writes, so a user's identity from either global file or through an include stays.

Git reads each `includeIf` condition (`gitdir`, `gitdir/i`, `onbranch`, `hasconfig:remote.*.url`) against the repository it runs in, and `/` is none. So a missing value at `/` does not prove the identity missing in a work tree. Before a `keep_existing` write, one `config --includes --show-scope --null --get-regexp -- '^includeif\.'` at `/` reads both global files and their includes. Any `global` `includeIf` section makes zero writes and answers `"reason": "include_if"`, so an identity such a section may set is never overwritten. Without an `includeIf` section, the effective-value check decides. Otherwise one `config --global --replace-all -- <key> <value>` sets it, and the effective value must read back as the given one. `absent` removes only the exact value, as for `safe.directory`. `values` reads back the effective value, or none.

Each write is Git's own, under Git's lockfile, so another Git writer's edit of another key is never lost. Git writes `$HOME/.gitconfig`, or the XDG file when only that one exists. The file's owner and mode are what Git's own config write gives them. A value that Git reads only from a file it does not write, such as an include, fails `git.config_failed` on `absent`, as the read-back still holds it.

Each run reads first and writes only what is missing, so a run after an interruption completes the set and a repeat answers 0. `changes` counts the writes. A held lock or a failed write leaves the file as Git left it, and the next run completes it.

The intended differences from main's writes, which were also global, are two. A `global` order has no repository-file target and no `file` input. Main's `safe.directory` write was `--replace-all`, which dropped every other entry, an empty cancel entry included. `git.config.ensure` keeps every entry it was not given.

`scope` `file` (feature `git.config.file`) removes values of one key from the plain file `file` names. It takes no `at` and no `keep_existing`, and `state` is `absent`, else `git.input_invalid`. `key` is `safe.directory`, `user.name`, `user.email`, `core.worktree` or `core.bare`. `values` names one or more exact values, each at most 4096 bytes and with no NUL, CR or LF. For `core.worktree` and `core.bare`, an empty `values` removes every value of that key. That is the removal a copied repository uses for those two keys. Any other key still names each value.

The walk reads every component from `/` without following a link. A link, a dangling link or a link loop fails `git.config_link`, and so does a link above a file that is missing. Only a missing file whose existing prefix has no link answers 0, with `values` empty.

Each named value is removed with `config --file <file> --unset-all --fixed-value -- <key> <value>`. An empty `values` for `core.worktree` or `core.bare` uses `config --file <file> --unset-all -- <key>`. Git exits 5 when the value is already absent; that adds 0 changes. Every other key's entries stay, a valueless boolean included, and a change to one fails `git.config_failed`. `values` reads back what remains of the key. A repeat answers 0.

`git.ref.ensure` takes `state` `present` with `commit`, or `absent`. `expect` is the object id the ref must hold first, or `null` for a ref that must not exist. Every object id must be 40 or 64 lowercase hex digits and is never the null id, so only `absent` deletes. A ref that already holds the desired state answers 0 changes.

Otherwise `git.ref.ensure` runs `update-ref --no-deref <ref> <new> <old>` or `update-ref --no-deref -d <ref> <old>`, Git's compare-and-swap under the ref's lock. A ref that holds neither value fails `git.ref_conflict` and stays as it is.

No primitive acts through a symbolic ref. Each ref it reads is checked with `symbolic-ref --quiet` first: `into`, a branch, `HEAD`'s branch, `against`, every local branch, the ref of `git.ref.ensure` and every ref of `git.history.read`. A symbolic one refuses `git.ref_symbolic`, and its referent is never touched or certified. Only the implicit `--remotes` of `not_remotes`, in `count_set` and `reachable`, reads through one: it names no ref, and excludes what every ref under `refs/remotes/` reaches, a symbolic `refs/remotes/origin/HEAD` included. A symbolic ref named in a list, under `refs/heads/` for `tips_refs`, or at `refs/stash`, still refuses.

`source_identity` (feature `git.worktree.source_identity`) requires `counts_only`. It takes the expected repository identity as `host/path` and adds `origin_matches` and `has_gitlinks` to the receipt. An absent, invalid or credential-bearing origin returns `origin_matches: false`. The receipt contains neither the configured URL nor its Git diagnostics. Any index entry for a submodule sets `has_gitlinks: true`, including an uninitialized submodule.

`git.worktree.read` answers `{"state": "present", "head", "branch", "staged", "unstaged", "unmerged", "modified", "untracked", "stashes", "heads"}`. `ahead` and `behind`, against the full ref `against`, are added when asked. `modified` and `untracked` each hold the full `count`, the `paths` exactly as Git names them in Git's order, and `truncated`. The paths stop where the answer, as the receipt embeds it in a JSON string, would pass 48 KiB, which leaves 16 KiB of the relay's 64 KiB. `stashes` lists each stash entry newest first, with its `commit` and its reflog `label`. `heads` maps every ref under `refs/heads/` by its full name to its commit, so no two branches share a key. The Gateway compares these with its recorded baseline and decides whether the work is dirty or published.

`"renames": true` detects renames and copies as `git status --porcelain=v1` does. The status call then passes no rename flag instead of `--no-renames`, so Git applies the repository's own `status.renames`, then `diff.renames`, then its default: renames, and no copies. Neither key is refused, and the [configuration scan](#git-inside-an-instance) still runs first.

So a staged rename is one path of `modified`, its new path, and `modified.count`, `staged` and `unstaged` count it once, as porcelain v1 lists it in one `R` entry. Where the repository sets `false`, a rename stays a deleted and an added path. Where it sets `copies`, a copy is one entry with its source. Either way the count is porcelain v1's. Unmerged and untracked paths read the same with and without the option.

With `renames`, the answer adds `renamed_from`. It maps each renamed or copied path that `modified.paths` lists to the path it came from. A path is listed only together with its entry there, and both take their bytes from the same 48 KiB bound. Without `renames`, or with `false`, the answer is exactly as before, with no `renamed_from`.

A rename or copy only in the work tree reads as one path with its source in `renamed_from`. `git add -N` of a moved or copied file makes one, a copy only where the repository detects copies; the index side is unchanged. Porcelain v1 lists it as one ` R` or ` C` entry followed by its source.

Main's `tasks.sync` counter skips the source only after a leading `R` or `C`, so there the source reads as an entry of its own, and its count depends on the source's name. That is a parse defect in that counter, and this read does not copy it. This is a known difference that affects only work-tree-only renames and copies (`git add -N`).

An executor with the git family reports the `git.worktree.renames` feature. Agent 0.45.0 does not, and refuses the field with `git.input_invalid`, so the Gateway sends it only to a Node that reports the feature. With `at`, every rule of [Git inside an instance](#git-inside-an-instance) holds: the configuration is read for refused keys first, and the call takes the fixed settings and reaches no transport.

`"counts_only": true` answers `{"state": "present", "head", "branch", "branch_exists", "toplevel", "modified", "untracked", "stashes"}` and lists no name. `modified`, `untracked` and `stashes` are numbers: `modified` and `untracked` are the counts `modified.count` and `untracked.count` would hold, `renames` included, and `stashes` is the number of entries in the stash's reflog. `head` is as above, and `toplevel` is the work tree's top folder as `rev-parse --show-toplevel` prints it.

`branch` is the branch `HEAD` names as `symbolic-ref --quiet --short HEAD` abbreviates it, and `null` when `HEAD` is detached. Where another ref holds the short name, such as a tag named like the branch, Git answers `heads/<name>`. `branch_exists` says whether the exact ref `HEAD` names, `refs/heads/<name>`, exists, so it is `false` on an unborn or detached `HEAD`.

`branch` is raw: only Git's line terminator is dropped, so a name such as U+2003 `task-1` U+00A0 keeps both. `branch_exists` is about that exact, untrimmed ref. Main's `sync.rs` trims Unicode white space from Git's answer before it compares the branch (`Copy::text`, Rust's `str::trim`). A caller that wants main's comparison trims `branch` the same way.

The read decodes no path and reads no branch but `HEAD`'s own. So a path or another branch whose name is not UTF-8, a symbolic ref under `refs/heads/` that `HEAD` does not name, and any number of branches never refuse it. The answer holds no list, and one whose branch and top folder pass 48 KiB fails `git.read_failed`.

The configuration scan, the split index check, `budget_ms` and every rule of [Git inside an instance](#git-inside-an-instance) apply as to the full read. `HEAD` on a symbolic branch still refuses `git.ref_symbolic`, and a `HEAD` branch name that is not UTF-8 fails `git.read_failed`. `against` with `counts_only` fails `git.input_invalid`. Without the option, or with `false`, the answer is exactly as before.

These are the facts main's `tasks.sync` reads of a copy in `instance/src/sync.rs`, and `counts_only` covers each but one:

| Fact in `sync.rs` | Its Git call there | `counts_only` |
| --- | --- | --- |
| The copy's top folder (`kept`) | `rev-parse --show-toplevel` | `toplevel` |
| HEAD's branch, compared with the task branch (`kept`) | `symbolic-ref --quiet --short HEAD`, trimmed of Unicode white space | `branch`, the same call, untrimmed: the caller trims it |
| HEAD's commit (`kept`) | `rev-parse HEAD` | `head` |
| Uncommitted and untracked work (`work`) | `status --porcelain=v1 -z --untracked-files=all`, counted | `modified` and `untracked` with `renames`, except a rename or copy only in the work tree |
| Stashed work (`work`) | `for-each-ref refs/stash`, then `reflog show refs/stash`, counted | `stashes` |
| Every local branch and its commit, unchanged by the import (`kept`) | `for-each-ref --format=%(refname) %(objectname) refs/heads` | Not covered: only `branch_exists` and `head` |

`modified` does not give main's count for a rename or copy only in the work tree (`git add -N`). Main's counter reads that record's source as one more entry, and with `renames` this read counts it once. That is the known difference of the `renames` option above, accepted with it in #4312. Every other record counts as main counts it.

The last fact is the whole of `refs/heads/`, and no count stands for it: two reads can match in number while a branch moved. So it needs the listing, which the full read gives within its bound. `counts_only` answers only whether `HEAD`'s branch exists and the commit it names.

`head_tree: true` (feature `git.worktree.head_tree`) extends a `counts_only` answer with the committed tree object ID of the observed head. The executor resolves the tree from that head’s full object ID. An unborn branch omits the tree.

An executor with the git family reports the `git.worktree.counts_only` feature. Earlier agents refuse the field with `git.input_invalid`, so the Gateway sends it only to a Node that reports the feature.

On a Node advertising `git.worktree.index_flags`, send `index_flags: true` alongside `counts_only` to include `hidden_index_flags`. It reports whether any tracked index entry uses skip-worktree or assume-unchanged. The counts include submodule changes even if the repository normally ignores them. The read returns no path names.

`"lossy_names": true` decodes every path, branch name and stash label as UTF-8 with U+FFFD for each invalid sequence, as main's `instance.work_read` decodes them. `HEAD`'s branch reads the same way. Such a branch is not resolved by its decoded name, which would name another ref. Git checks the raw ref instead: when `symbolic-ref HEAD` through every level names another ref than `--no-recurse` does, the ref `HEAD` names is symbolic, existing or dangling, and the read refuses `git.ref_symbolic`.

Two raw branch names can decode to one, such as `x-` with byte `ff` and `x-` with byte `fe`. So with `lossy_names`, `heads` is a list of `{"ref", "commit"}` pairs in Git's order of the raw names, and both stay, as main keeps both (name, commit) pairs. A map would keep one of them, and without the option such names fail the read instead.

`"untracked_except"` names paths that `untracked` leaves out: a list of at most 10,000, or a blob reference to a JSON list of them. Each untracked path is compared after the read's own decoding, so with `lossy_names` a baseline name that main recorded with U+FFFD matches. `untracked.count` is then the exact count of the rest, and `paths` lists the first of them within the bound, in Git's order. Main also leaves out the root `.env` and `.env.testing`. The primitive knows no such name, so the caller adds them to the set.

`"heads_bound": {"first", "heads", "stashes"}` answers `heads` and `stashes` each as `{"count", "first", "named"}`, so a work tree with 700 branches answers within the bound. `count` is every entry, `first` the first `first` of them in Git's order (0 to 100), and `named` every entry the order names, wherever it stands.

`heads` names up to 16 full refs under `refs/heads/`, such as `HEAD`'s branch and its target, and `stashes` up to 256 stash commits. A selector is only compared with the listing and never reaches Git, so it takes the listing's rule: any name under `refs/heads/`. Every full name the read lists round-trips, a name with U+FFFD, a 251-byte nested name or `project.LOCK` included. Branch entries are `{"ref", "commit"}` pairs, so a decoded name that two branches share names both.

`"stashes_except"` names stash commits that `stashes` leaves out before any bound: a list of at most 10,000, or a blob reference to a JSON list of them, each a full object id. So `stashes.count` is the exact count of the rest, and `first` holds the first of them with their labels; no excluded entry or label is answered. A work read passes the baseline's stashes here. It finds the commit of `HEAD`'s branch in `heads.named`, or in `head`. An answer that still passes 48 KiB, from very long names or labels, fails `git.read_failed` as before.

With any of these options, modified paths take porcelain v1's order, which main reads: sorted by their raw bytes before decoding, so a conflict stands among the other paths, where porcelain v2 lists it last. And the first 5 untracked paths, as many as main names, keep their room in the bound before modified paths take the rest, so 1,000 modified paths never hide the 2 untracked paths left after `untracked_except`.

None of the four goes with `counts_only`, which fails `git.input_invalid`. The configuration scan, the split index check, `budget_ms` and every rule of [Git inside an instance](#git-inside-an-instance) apply unchanged. An executor with the git family reports the four features; earlier agents refuse the fields with `git.input_invalid`. Without them, or with `"lossy_names": false`, the answer is exactly as before. An empty `untracked_except` or `stashes_except` is not the same as leaving it out: any option given, even an empty set, takes porcelain v1's order and the untracked paths' room above. So a modified `z` and `a` that the plain read lists as `["z", "a"]` read as `["a", "z"]` with `"untracked_except": []`.

The read parses Git's NUL-separated output as bytes. A path or a branch name that is not UTF-8 fails `git.read_failed` instead of being changed, unless `lossy_names` asks for U+FFFD. Every call runs with `--no-optional-locks` and `core.untrackedCache=false`. A work tree whose index is split refuses. The read finds it in the index file itself, read in Rust: a `link` extension whose shared index id is not null. It runs no Git command for it, so the read writes no file under `.git`. A leftover `sharedindex.*` file or `core.splitIndex=false` alone does not refuse.

Git always runs as `/usr/bin/git` with an argument list fixed in Rust, through `timeout`, never through a shell. The environment is cleared and then set to a fixed `PATH`, `HOME=/nonexistent`, `LC_ALL=C`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_TERMINAL_PROMPT=0` and `GIT_ASKPASS=/bin/false`. `GIT_CEILING_DIRECTORIES` is the named folder's parent, and the folder must be the repository's or work tree's own top, so a path inside another repository never resolves to it.

On the Node the folder is checked as before `at` existed. A work tree is what `rev-parse --show-toplevel` names, and a bare repository is its Git folder. For `git.fetch` and `git.ref.ensure`, a repository with a work tree must keep its Git folder in the named folder's own `.git`. So a linked work tree or a `.git` file refuses there. Git's answer is trimmed, so a folder whose name ends in a space is no work tree's own folder.

`git.history.read` and `git.bundle.ensure` also accept a linked work tree's root as its top. Inside an instance the same tops are compared as exact bytes, with only Git's line terminator dropped.

Every call sets these on the command line: `core.hooksPath=/dev/null`, `core.fsmonitor=false`, `core.sshCommand=/bin/false`, `core.askPass=/bin/false`, an empty `diff.external` and `credential.helper`, `http.followRedirects=false`, `protocol.allow=never`, and no submodule recursion. A URL fetch allows only `https`, and a bundle fetch only the `file` transport that reads the bundle, after the path is checked to be a plain file. So `ext::`, `file://` and `ssh` URLs never run.

A repository's own configuration can name keys that no fixed setting covers for every name. So the primitive reads the repository's configuration with its includes: on the Node right after the named folder is checked, and inside an instance before any other Git call. Both read the same scopes (`config --list --show-scope --includes`, with no system or global file). On the Node a key that moves the top, such as `core.worktree`, fails the folder check first, with the action's own code. It refuses the repository with `git.repository_refused` when that configuration sets any of these keys:

- `url.*.insteadOf` or `pushInsteadOf`, `protocol.*`, `credential.*`, `http.*`;
- `filter.*`, `merge.*.driver`, `diff.*.command`, `diff.*.textconv`, `diff.external`;
- `remote.*.uploadpack`, `receivepack` or `proxy`, and `uploadpack.*`;
- a partial clone: `extensions.partialClone`, `remote.*.promisor` or `remote.*.partialCloneFilter`;
- a bundle URI or list: `fetch.bundleURI` or any `bundle.*` key, and `promisor.acceptFromServer` or `core.alternateRefsCommand`;
- `core.gitProxy` or `core.worktree`, and any longer name that starts with `core.hooksPath`, `core.fsmonitor`, `core.sshCommand` or `core.askPass`, such as `core.fsmonitorHookVersion`;
- an `include` or `includeIf`.

A repository may set exactly these four keys, in any case: `core.hooksPath`, `core.fsmonitor`, `core.sshCommand` and `core.askPass`. Every call sets each of them on the command line, and Git takes the command line's value over the repository's, so the repository's hooks, filesystem monitor, SSH command and askpass program never run. An executor that reads such a repository reports the `git.at_overridden_keys` feature. An earlier one refuses it with `git.repository_refused`, on the Node and inside an instance alike, as it refuses a work tree with Vite+'s hooks (`core.hooksPath=.vite-hooks/_`). So the Gateway sends a git order with `at` only to a Node that reports the feature.

Every operand is checked before anything runs or changes. Paths are absolute and normal. A ref is a full name under `refs/` that `check-ref-format` accepts, and a branch is a name that cannot start with `-`. A URL is `https://` with a host and no user information, query, fragment, percent sign, space or control byte. Operands follow `--` or `--end-of-options`. An unknown field fails `git.input_invalid`, and the message never echoes a value from the input.

A URL fetch's credential is a blob reference to a `store` credential line, `https://<user>:<password>@<host>`, never an inline value. The executor fetches the blob and checks it by its SHA-256, as for `instance.fetch_branch`. The line must name the URL's own host.

Git's askpass is the fixed `/usr/bin/printenv`, and the answers sit in two environment entries named exactly as Git's prompts, `Username for 'https://<host>': ` and `Password for 'https://<user>@<host>': `. So Git sends the credential only when the server asks for it, never as a header up front. Nothing reaches the argument list or a file. A credentialed call keeps none of Git's own messages, and every failure detail masks the password, its encoded form and all URL user information.

On the Node, Git refuses a repository that the executor's user does not own (`safe.directory`), and the family never relaxes that, so a repository or work tree it acts on on the Node belongs to root. Inside an instance, each call trusts only the order's own path; see [Git inside an instance](#git-inside-an-instance).

#### Read a blob at a pinned commit

`git.blob.read` takes the local `repository`, a full `commit` ID, a repository-relative `path`, optional byte `offset` (default 0), `max_bytes` (1–4096) and `budget_ms` (1–10000). The regular blob may be at most 1 MiB. The result gives `text`, the full blob's `sha256` and its byte `size`. Select a range that begins and ends on UTF-8 character boundaries. Git ignores replacement refs and reads only local objects.

#### Writing a bundle

`git.bundle.ensure` writes the bundle of `ref`, a full ref, minus every commit that `exclude` reaches. `exclude` names at most 16 full object ids, and one the repository lacks is dropped first, so the receiver's last known commits can be passed as they are. `mode` is four octal digits up to `0777`.

With `guest` (feature `git.bundle.from_guest`), send `at`, `expected_head`, `max_bytes` (1 to 16777216), and `budget_ms` (1 to 10000). Use Node file mode `0600`. Git runs in the named guest as the declared user and streams a bounded bundle to the executor. The executor verifies the exact ref and head before publishing the Node file and returns its SHA-256 digest.

The executor stages the new bundle in a private folder (mode 0700), sets its final `mode`, and renames it over `path`. A Node-local export also runs `git bundle verify` before the rename.

When `path` already holds the same bytes, the new file is removed, `path` takes exactly `mode` (any setuid, setgid or sticky bit is cleared), and the answer has `changes: 0`: `changes` counts bytes only. The header is read as bytes, and only its object ids and ref names are decoded, so a prerequisite whose subject is not UTF-8 is read. The answer names the file's `sha256` and `bytes`, the `heads` it carries (each `{"ref", "commit"}`) and the `prerequisites` a receiver must hold. A missing repository fails `git.repository_missing`, a symbolic `ref` `git.ref_symbolic`, a missing one `git.ref_missing`, and any other failure, such as an empty bundle, `git.bundle_failed`. `git.fetch` with a bundle source reads it back.

#### Reading the commit graph

`git.history.read` answers 1 to 64 `queries` on one repository, in order, as `{"answers": […]}`. The minimum is part of the contract (driver decision, 2026-11-28): an empty batch, and a `reachable` with no tip, fail `git.input_invalid`, and the Gateway never sends either. Each query is one of a closed set:

| Query | Answer |
| --- | --- |
| `{"holds": [commits]}` | The commits of the list that the repository holds, in the list's order |
| `{"count": {"from", "to"}}` | How many commits `to` reaches that `from` does not |
| `{"merge_base": [X, Y]}` | Their best common ancestor, or `null` |
| `{"is_ancestor": [X, Y]}` | Whether X is an ancestor of Y |
| `{"changed_paths": {"from", "to"}}` | `{"count", "paths", "truncated"}`: the paths whose content differs, as `git.worktree.read` lists them |
| `{"reachable": {"tips", "tips_refs", "not", "not_remotes", "skip"}}` | `{"commits", "truncated"}`, and `next_skip` with `skip`: the commits `tips` and `tips_refs` reach and `not` does not, newest first, as [paged](#paging-reachable) |
| `{"ref": R}` | The object id the full ref R names, as `show-ref --verify --hash` gives it, whatever the object's type, or `null` when R does not exist |
| `{"common_paths": {"to", "base", "against", "names"}}` | `{"base_count", "count", "names"}`: how many paths `to` changed since `base`, how many of those also differ from `to` in every held revision of `against`, and the first `names` of them |
| `{"count_set": {"tips", "tips_refs", "not", "not_remotes", "ignore_missing", "minus"}}` | How many commits `tips` and `tips_refs` reach that `not` and, with `not_remotes`, the remote-tracking refs do not, less those of `minus`: exact, as a 64-bit count, with no list |
| `{"reached": {"commits", "from", "not"}}` | `{"count", "mask"}`: which of `commits` the repository holds and `from` reaches but `not` does not |

A commit is a full object id. X, Y, `from`, `to`, `tips` and `not` each take a full object id or a full ref, and a ref is resolved one level first: a symbolic one refuses `git.ref_symbolic`. A list names at most 5,000 commits. `holds` and `reachable` skip a missing commit or ref (`--ignore-missing`), and any other query on one fails `git.read_failed`. `reachable` stops at 5,000 commits. Both `changed_paths` and `reachable` lists share the answer's 48 KiB bound in query order, whatever their kind, so a later list never takes an earlier one's share, and each says `truncated` when it stops early. The read takes no lock, writes nothing, and fails `git.read_timeout` at `budget_ms`.

`ref` takes a full ref only, never an object id. A symbolic R fails the whole read with `git.ref_symbolic`, and a missing one answers `null`.

A read that asks `ref`, `common_paths`, `count_set` or `reached` fails `git.repository_missing` only on genuine absence: the repository path is missing, or neither its `HEAD` nor its `.git` entry is. Each is looked up without following a final link, so a `HEAD` that links to an unborn branch is a repository. Any other lookup failure, such as a folder that cannot be read, fails `git.read_failed`. So a caller can read a missing mirror as holding no ref. Every other failure stays `git.read_failed`, and a read without these queries fails as before.

`common_paths` reads Δ(X, `to`), the paths `diff-tree -r --no-renames --name-only -z` names between X and `to`, compared as raw bytes. `base_count` is |Δ(`base`, `to`)|. `count` is |Δ(`base`, `to`) ∩ Δ(a₁, `to`) ∩ …| over the commits aᵢ that the revisions of `against` name, in order, full and never truncated; the read stops diffing once the intersection is empty. A tag in `against`, as a ref or an id, stands for the commit it names (`rev-list --no-walk`).

| Operand | Rule |
| --- | --- |
| `to`, `base` | Revisions. A missing one, or a ref that names nothing, fails `git.read_failed`. |
| `against` | An ordered list of at most 5,000 revisions, or a blob of full object ids. An object id the repository lacks is skipped, and a ref that names nothing fails `git.read_failed`. |
| Object ids | Every id of `to`, `base` and `against` is full in the repository's own format: 40 hex digits in SHA-1, 64 in SHA-256. Any other length fails `git.input_invalid`, so no abbreviation resolves. |
| `names` | 0 to 5: how many paths of the intersection the answer names, as lossy UTF-8 and sorted ascending. |

A blob `against` is `{"blob": {"sha256"}}`, and its content is a JSON list of full object ids. The executor fetches it as it fetches a credential. A blob that is not cached, or whose bytes do not hash to its reference, fails `git.read_failed`. Content that is no such list fails `git.input_invalid`.

Each name is decoded as lossy UTF-8, so a path that is not UTF-8 is counted and shown with U+FFFD, never a failure. The decoded names are sorted ascending, and the answer keeps the first `names`.

The path sets stay in the executor's memory. A `ref` or `common_paths` answer is constant in size apart from its names, so it takes nothing from the lists' 48 KiB share. The whole answer must fit the receipt's own bound (`MAX_OUTPUT_BYTES`), so lists give way only when the names are that long. Names that alone pass it fail `git.read_failed`.

In a read that asks `ref`, `common_paths`, `count_set` or `reached`, `budget_ms` counts from the start of the read: every blob list, every Git call, and the in-memory work after the last one. The subtraction of `minus` and the sets of `reached` check it every 4,096 commits. The intersection, the decoding and the sort check it every 4,096 paths and around the sort.

Whatever such a read answers, an error or a success, once its deadline has passed the answer is `git.read_timeout`. With time left, its own failure stays, such as `git.repository_missing` or the receipt bound's `git.read_failed`. With `names: 0` nothing is decoded or sorted. A read of the older queries alone is bounded as before.

#### Set counts and membership

`count_set` and `reached` read over sets of commits, so the Gateway can count and test what a work tree's branches hold without a list in the answer. They are main's reads of `instance.work_read`: the count of unpublished commits, the count per branch less the inherited ones, and the inherited step against the default copy.

| Operand | Rule |
| --- | --- |
| `tips`, `not`, `from`, the `not` of `reached` | Lists of revisions: full object ids or full refs, each ref resolved one level, so a symbolic one refuses `git.ref_symbolic`. |
| `minus`, `commits` | Lists of full object ids only. |
| Every list | An inline JSON list of strings, or exactly `{"blob": {"sha256": "<64 lowercase hex>"}}` whose blob holds one. At most 5,000 entries; more fail `git.input_invalid`. |
| `tips_refs` | A list of kinds, each the string `heads` (every ref under `refs/heads/`) or `stash` (`refs/stash`). Any other entry, such as `{"heads": null}`, fails `git.input_invalid`. |
| `not`, `minus`, `tips_refs` | May be left out, which means empty. `null` refuses. |
| Object ids | Full in the repository's own format, as for `common_paths`: any other length fails `git.input_invalid`. |
| `not_remotes`, `ignore_missing` | Required booleans. |

The order itself holds 4 KiB, so the Gateway sends a list as a blob when the order would pass it inline. A list's entries take the same rules in either form, so a blob of `tips` may hold refs too.

Any other shape of a list fails `git.input_invalid` as the input is parsed, before any blob is looked up. That covers `[["<digest>"]]`, `[{"sha256": …}]`, `{"blob": ["<digest>"]}`, an extra key, and a digest in capitals. So a cached and an uncached blob answer the same.

The executor checks this before it fetches the order's blobs. A `git.history.read` with a `count_set`, `reached` or `reachable` query that would refuse, a blob inside an invalid inline list included, fetches no blob. The read itself then fails `git.input_invalid`, whatever the cache or the store holds. Every other order, and a read of the older queries alone, fetches its blobs as before.

`count_set` runs `rev-list --count [--ignore-missing] [--branches] [--not --remotes --not] --end-of-options <tips> ^<not>… --`. With `minus` it lists instead and counts the commits that `minus` does not hold. The count is exact and unbounded, as main's `rev-list --ignore-missing <tips> --not --remotes <negatives>` is. `not_remotes: true` adds `--remotes`, so every ref under `refs/remotes/` excludes what it reaches. A symbolic `refs/remotes/origin/HEAD` counts through its target, and no remote ref is listed or named. With `ignore_missing: true`, a missing object id is skipped (`--ignore-missing`) and so is a ref of `tips` or `not` that names nothing. With `false`, either fails `git.read_failed`.

Every revision of `tips` and `not` is resolved before anything is counted, and `rev-list` runs whenever anything is left to pass, so an exclusion is checked even with no tip left. With `ignore_missing: false`, a missing ref or object in `not` then fails `git.read_failed`, as Git fails it. A symbolic ref named in `not` fails `git.ref_symbolic`. Only an empty read, with no revision, no kind and no `not_remotes`, answers 0 without Git.

`tips_refs` names tips by kind and never lists them. `heads` adds `--branches`, which is main's tips of a work read: the object of every ref under `refs/heads/`. A symbolic ref there fails `git.ref_symbolic`, read first by `for-each-ref --format=%(symref) refs/heads/`. Git leaves a dangling symbolic branch out of both that listing and `--branches`, so it adds no tip and no refusal. `stash` adds the object `refs/stash` names, resolved one level. A missing stash adds nothing, whatever `ignore_missing` says. The count is a 64-bit number, on the `--count` path and the `minus` path alike; the older `count` stays 32-bit.

`reached` is main's held step. It keeps the commits of `commits` the repository holds (`rev-list --no-walk=unsorted --ignore-missing`), then drops those `rev-list --ignore-missing <held> ^<from>…` names, which `from` does not reach. With `not`, it then keeps only those that `rev-list --ignore-missing <held> ^<not>…` names, which `not` does not reach. A missing id, and a ref of `from` or `not` that names nothing, is skipped. With no `from` left, nothing is reached.

The answer is `{"count", "mask"}`, bounded by the input and never a list:

- `mask` holds one bit per entry of `commits`, in the given order, a blob's order included.
- A set bit marks a reached entry.
- Bit `i` is hex digit `i / 4`, with value `8 >> (i % 4)`. So the first entry is the most significant bit of the first digit.
- The digits are lowercase. The last digit's unused low bits are zero, so `n` entries make exactly `⌈n / 4⌉` digits.
- No entries make `""`. One reached entry makes `"8"`. 5,000 entries make 1,250 digits.
- A commit given twice has two bits. `count` is the number of set bits.

Both answers are constant in size, a mask of at most 1,250 digits aside. They take nothing from the lists' 48 KiB share, and the whole answer must fit `MAX_OUTPUT_BYTES`, as for `common_paths`. A read without these queries answers byte for byte as before.

#### Paging reachable

`reachable` takes optional, typed inputs, so the Gateway can read main's list of lost commits (`instance/src/work.rs`) a page at a time. Main lists them with `rev-list --ignore-missing <tips> --not --remotes <negatives>`, its tips being every branch's object.

| Input | Rule |
| --- | --- |
| `not_remotes` | A boolean, `false` when left out. `true` excludes what every ref under `refs/remotes/` reaches too, as `count_set`'s does. Feature `git.history.reachable_not_remotes`. |
| `skip` | A whole number from 0 to 2,147,483,647, the most `rev-list --skip` takes. The answer then starts after the first `skip` commits of the list. Feature `git.history.reachable_skip`. |
| `tips_refs` | Kinds of tips, `heads` and `stash`, as `count_set`'s. Left out means none. Feature `git.history.reachable_sets`. |
| `tips`, `not` | An inline list, or a blob list as [the set lists](#set-counts-and-membership) take it. Feature `git.history.reachable_sets` for a blob. |

`heads` adds the object of every ref under `refs/heads/`, and `stash` the object `refs/stash` names; a symbolic branch refuses `git.ref_symbolic`. A blob list takes the set lists' shape rules, blob fetch and errors, and its entries take the inline entries' rules. `tips` and `not` hold at most 5,000 entries together.

`null`, another type, a negative, fractional or larger `skip`, and an unknown key fail `git.input_invalid`. So do empty `tips` without a `tips_refs` kind.

A query with a blob list or a tip kind is in the set form, and takes `count_set`'s rules:

- Every object id of `tips` and `not`, inline or in a blob, is full in the repository's own format.
- So a 40-digit prefix of a SHA-256 id fails `git.input_invalid`, and so does a 64-digit id in SHA-1.
- The legacy inline form keeps main's rule: any 40 or 64 hex digits.
- The budget counts from the start of the read, blob lists and their checks included.
- Once the deadline has passed, the answer is `git.read_timeout`, whatever the read found.
- The legacy form counts from after its checks, as before.

The read checks every `reachable` of the order before any query fetches or reads a blob. These refusals come first: a larger `skip`, an empty inline `tips` with no kind, an inline list over 5,000 entries or with an invalid entry, and two inline lists over 5,000 together. The executor then fetches no blob, so neither the cache nor the order of the queries changes the refusal.

The query runs `rev-list --ignore-missing --max-count=5001 [--skip=<skip>] [--not --remotes --not] --end-of-options <tips> ^<not>… --`. The tips are the listed ones in order, then with `heads` every branch's object once each, sorted by id as main's tips are, then with `stash` the stash's. Main's held step sends `tips_refs: ["heads"]` and its negatives as a blob, so no order passes 4 KiB. Each operand of `tips` and `not` takes the rules above. `--not --remotes --not` is the same code as `count_set`'s. It names no remote ref, and a symbolic `refs/remotes/origin/HEAD` excludes through its target.

The list is main's, in main's order. Every commit a remote-tracking ref reaches stays out of the list, wherever Git reads it, and the tips keep their given order. So `rev-list` orders the commits it lists as main's call does, also when commit times tie.

A page holds at most 5,000 commits, within the 48 KiB bound the lists share, about 1,090 SHA-1 ids. With `skip`, the answer adds `next_skip`: `skip` plus the commits the page holds, so the next page asks from there. `truncated` says that the list goes on past the page. A page past the list's end answers no commits, `truncated: false` and `next_skip` equal to `skip`. A read with no tip left answers the same.

Paging itself is the primitive's whole contract: any `skip` answers the list from there, and the pages read in order are the list.

How many ids to read is the consumer's rule. Main's held step lists every lost commit and runs its reach test only when there are at most 5,000. Above that it runs no test and holds nothing (`work.rs`, `held`), so it never classifies the first 5,000. So the Gateway pages from `skip: 0` with the same inputs until a page is not `truncated`, and stops once it holds more than 5,000 ids. With more than 5,000 it runs no reach test, as main does.

Each page is its own read. A repository that changes between two pages, such as a commit, a fetch or a moved remote-tracking ref, can shift the list under `skip`: a commit can be read twice or not at all. This is the accepted snapshot race of the work read (G9). Main's single call has the same race against the reads after it.

Without `not_remotes`, `skip`, `tips_refs` and blob lists, or with `not_remotes: false`, the query, its Git call and its answer are byte for byte as before, with no `next_skip`. `not_remotes` alone keeps the answer `{"commits", "truncated"}`.

#### Scanning an export

`git.export.scan` reads the objects `start..head` would publish and answers only `verdict` and `count`. `verdict` is `clean` when `count` is 0 and `refused` otherwise. A refused verdict succeeds and carries no value. The receipt, the log and the result hold no source value, no matched line and no file bytes.

The scan opens `root` once and keeps that directory handle. The repository, each source, discovery and the proposed body are read through it. A later rename of an ancestor does not point those reads at another directory. A path outside the directory fails `git.input_invalid`.

`user` is `{uid, gid}`. Git and the proposed body run as that account. A uid or gid of 0 fails `git.input_invalid`. Source files are read by the executor, apart from Git. The signed read's expiry, less half a second for the reply, bounds Git, each source read, discovery, the object walk, each match and the verdict. A scan still reading a source or walking discover after that budget is spent fails `git.read_timeout` and does not answer clean. One Git call keeps at most 64 KiB of standard error, then fails closed.

`objects_sha256` is the SHA-256 of the sorted unique object ids in the range, one id and a newline each. The scan computes that digest from the ids it read and fails `git.export_unavailable` when they differ, before any verdict. A clean result is therefore the range the order named.

`head` and `start` are full object ids. `sources` names up to 64 paths, in order, each `file`, `env` or `wireguard`. A copy source is an absolute path inside `root`. `presence` is `optional` when left out: a missing file and a link are skipped. `required` fails `git.export_unavailable` unless the path is a plain file. A source that cannot be opened or read fails the same way, so a clean scan did not skip a read error.

A `file` contributes its text and each line. An `env` file contributes each `KEY=VALUE`, a commented-out line included, with quotes removed and an inline comment removed together with the whole Unicode white-space run before the `#`. A `wireguard` file contributes each `PrivateKey` and `PresharedKey`. A value under 16 bytes is skipped. The first copy of a byte string wins.

`discover`, when set, is `{path, contains?}`. `path` is an absolute directory inside `root`. A source with `scope` `inner` is a relative path under a child of that directory. The child counts only when that source exists there as a plain file, and its name contains `contains` when that fragment is set. A symlink is not a child. The name filter alone leaves the child uncounted. No counted child fails `git.export_unavailable`. An inner source without `discover` fails `git.input_invalid`.

A walk of `discover`, or of the repository beneath `root`, fails `git.read_failed` on `EACCES`, `EIO`, or a failed open. The scan returns no verdict. A directory that is not there, and a discover list with no counted child, fail `git.export_unavailable`. A missing repository fails `git.repository_missing`.

The scan walks `rev-list --objects <head> --not <start>` and reads each object with `cat-file`, after reading its size, then checks the object's hash without copying the bytes into a second buffer. It keeps a count per value, not a hit list. Each value's match in an object is one count, then each private-key block in a blob or a commit. A private-key block is the fixed `BEGIN`/`END PRIVATE KEY` form with at least two body lines and 100 body bytes once white space is removed. A marker alone is not a key.

More than 100,000 objects, an object over 8 MiB, or a listing over 16 MiB fails `git.export_unavailable` before a verdict.

`body`, a relative path inside the repository, is read through the admitted directory's handle as the order's user, up to 65536 bytes, and its values count the same way. A path that is not there is an absent body: the scan continues with no body bytes. A link, a directory or a failed read fails `git.export_unavailable`. A value that any blob of `start` already holds is then dropped. A private-key hit stays.

A head or start that is not a commit fails `git.export_unavailable` before a verdict. A missing repository fails `git.repository_missing`. A refused repository fails `git.repository_refused`. Every failure detail is one fixed sentence: the log does not include Git's own text or a key the repository set. The commands are fixed in the crate. The order names the paths, the account and the digest, not a script and not an argument list.

#### Push one remote Git branch

`git.ref.push` takes a Node-local `repository`, a plain HTTPS `url`, a branch `ref`, the desired `head`, `expected_remote`, the scan’s `start` and `objects_sha256`, a host-scoped store credential as a `credential` blob, and `budget_ms` (1 to 10000). The executor checks that the desired commit descends from the expected remote commit. It checks the scan covers the range through the expected remote commit and verifies the local object-set digest. It submits a push with an explicit lease on that branch, then reads the ref back independently.

The `git.ref.push_stable_base` feature accepts `stable_base: {ref, commit}`, where the other branch's commit is the scan start. A receipt includes that `base_commit` after the executor independently observes it before pushing. If that commit differs, the executor refuses with `git.push_base_changed`. The branch lease still guards the named update.

With that feature the order can use `credential_file: {path, sha256}` in place of its blob. The file sits beside the scratch repository in a root-owned 0700 directory and must be a single-link root-owned 0600 file of at most 8192 bytes. The executor opens it without following a link and verifies its digest. The Gateway uses sealed file placement and owns removal and token retirement. The action changes only the ordered branch. Its fixed Git calls get the repository, ref, expected head and credential binding from the order.

A read that already observes the desired head succeeds with `submitted: false`. Both outcomes record `ref`, `head`, and `objects_sha256`. A push attempt returns `submitted: true` only after readback matches. An unexpected starting head answers `git.push_lease_changed`; an outcome whose final ref cannot be confirmed answers `git.push_unconfirmed`.

#### Git inside an instance

`at` is `{"instance": {"project", "name"}, "user"}`. Without it, nothing changes. With it, the primitive runs Git inside that Incus instance on this Node, as that user. Driver decision (a), 2026-11-28, holds that this is targeting ("the Node, or one Incus instance on it") and not a generic command: the argument list is fixed and the user is checked.

`project` and `name` must be names Incus admits. A project name follows Incus 7.0.2: at most 64 bytes that start and end with an ASCII letter or digit, with no Unicode white space (so no U+00A0 or U+2003), no `_`, quote or backquote, and none of `$ ? & + * /`. Any other character passes as Incus lets it, `:`, U+0001 and DEL included. NUL is refused too, because no argument list carries it. The name is percent-encoded in the state query. An instance name has 1 to 63 ASCII letters, digits and `-`, neither starts nor ends with `-`, and is not a number.

`user` must match `[a-z_][a-z0-9_-]{0,31}` and is never `root`. Any other value fails `git.input_invalid` before anything runs. `at` may be left out, but an explicit `"at": null` fails `git.input_invalid` and never selects the Node; so does `"budget_ms": null`.

The primitive first reads the instance's state with `incus query`, so it never starts one. An instance that does not run fails `git.instance_unavailable`. A failed query, or an `incus exec`, `runuser` or `env` failure before Git runs, fails `git.instance_unreachable`. Each Git call then keeps its argument list and runs as:

```
incus --project P exec --disable-stdin --cwd <path> <name> -- /usr/sbin/runuser -u <user> -- /usr/bin/env -i <fixed environment> /usr/bin/timeout <bound> /usr/bin/git --no-optional-locks <fixed settings> -c safe.directory=<path> <call's own settings> -C <path> <args>
```

This setting is the one intended difference from the argument list main's reader ran, which forced the same `safe.directory`. Without `at` every call is as before.

The order's user need not own the repository: in a copy, `agent` runs Git on a work tree whose `.git` another account owns. No system or global configuration is read there. So each Git call with `at` trusts the one folder it runs in, the order's own path, with `safe.directory=<path>` on the command line, and never `*`. Without `at` no call sets it. `safe.directory` reads `*` as every repository and a final `/*` as every one below it, so with `at` a path with a `*` component fails `git.input_invalid` before anything runs.

An executor with this behaviour reports the `git.at_safe_directory` feature. An earlier one fails such a repository with the action's own failure code, as Git refuses it for "dubious ownership". So the Gateway sends a git order with `at` only to a Node that reports the feature.

Inside the instance, `/usr/bin/git` is the guest's own binary (driver decision (b)). The fixed `/usr/bin/git` guarantee above covers the Node. The fixed environment and settings are the same as on the Node. A credential never goes into an instance. So with `at`, a URL fetch with a credential fails `git.input_invalid`, and so does `create: true`, even for a repository that exists. This is an accepted limit of the contract (driver decision, 2026-11-28): the row 4 flows use neither. A bundle source's path is read inside the instance and must be a plain file itself, never a link, FIFO or device.

The checks that read the disk run there too, as the same user, through the guest's `/usr/bin/find` with a fixed argument list, from `/`. Like `/usr/bin/git`, it is the guest's own binary, and the driver holds it to be targeting under decision (a). Each runs under the same `timeout` bound as Git. One call answers what a path is, without following a final link, and whether it resolves.

Each `incus exec` costs about 110 to 150 ms on a loaded Node. So an order's setup inside an instance asks as few calls as it can. Its answers and failure codes are those of one call per question; only the failure detail differs.

`git.history.read` reads whether its repository is there with one `find <path> -maxdepth 1 ( -path <path> -o -name HEAD -o -name .git ) -printf '%d %y %f\0'`. That call reads only the folder itself. Its answer stands when `find` read a real folder in full, or found nothing at the path. A link, a file, an unreadable folder or any other answer is asked again path by path, one `find -maxdepth 0` each.

The configuration read still runs first. Then one `rev-parse --is-bare-repository --show-object-format --absolute-git-dir --show-toplevel` checks a `git.history.read` repository's own folder and gives its object format. `--show-toplevel` comes last: in a bare repository only it fails, after the other three printed, and the Git folder is compared. An answer of any other shape is asked again flag by flag.

`git.worktree.read` and `git.checkout` check the work tree with one `rev-parse --show-toplevel --absolute-git-dir`.

Git prints each path on a line of its own, so only an answer of exactly two lines is read, and then each path is complete. A path with a line break, such as a folder reached through a link whose name holds one, is asked again flag by flag, where the complete top folder must equal the order's path, and refuses. `git.worktree.read` takes its Git folder from that call for the `sharedindex.*` check. `git.fetch` and `git.ref.ensure` keep one `rev-parse` per flag.

So a history order inside an instance sets up with 3 `incus exec` calls instead of 7, and a work tree read with 4 instead of 5.

For `git.checkout`, another call lists every entry below the work tree for its collision and nested repository guards; it prunes the work tree's own `.git` (`-path <tree>/.git -prune`), so that folder is never read. Any Git command that reads a split index freshens the shared index, so inside an instance `git.worktree.read` refuses `git.repository_refused` when the Git folder holds any `sharedindex.*` file, which `find` alone finds, before any command reads the index.

The refused configuration keys apply inside an instance exactly as on the Node (driver decision (c), rewritten 2026-11-28 after the executor merge gate). Inside a copy, a repository's own configuration would otherwise be a command channel: `url.*.insteadOf` could rewrite the order's URL to `ext::` and run a helper, and a checkout would run smudge filters, as the order's user. So a guest repository whose configuration sets a refused key answers `git.repository_refused`, before any other Git call.

Every Git call, on the Node and inside an instance, has `protocol.allow=never`. Only a fetch adds the one transport its order names, after `transfer.bundleURI=false` and an empty `fetch.bundleURI`. Git 2.53, tested here, downloads a configured `fetch.bundleURI` before it asks the remote, whatever the protocol settings say, and only the empty value turns that off. The fetch's transport is `https` for a URL source, and `file` for a bundle source, whose path is the order's validated plain file. So no other call reaches any transport, such as a checkout that would fetch a promisor's missing objects from a `file://` path the order never named.

This differs from `instance.work_read`, which honours such configuration. `tasks.sync` and [the composed workspace read](/reference/gateway-engine#the-workspace-read) accept it as a known difference.

`git.worktree.read` and `git.history.read` take `budget_ms`, 1 to 10,000 (optional on `git.worktree.read`). On the Node each call runs under `timeout --signal=KILL` with what is left of the budget, to the millisecond, in a process group of its own. That group is killed at the deadline, as `instance.work_read` does.

Inside an instance each budgeted call, Git and the path probes alike, runs under the guest's `timeout --signal=KILL` with what is left of the budget, as `instance.work_read` does. The Node keeps its own deadline and kills the `incus exec` client's process group there. It answers `git.read_timeout` only once the deadline has passed, measured on the Node. A call killed before then, with 137 for `KILL`, 124, or by any other signal, is no timeout: the read fails `git.read_failed`.

A guest descendant can outlive the deadline: a guest `timeout` such as uutils coreutils kills only its direct child, so a process Git starts may keep running after the answer. This is a known limit, in parity with `instance.work_read`, and a follow-up for both.

A guest path probe reads `find`'s reason alone and never parses the path, which `find` escapes in the C locale (apostrophes, backslashes, non-ASCII bytes). Standard error must be exactly one line that ends with `: <reason>`. Only `No such file or directory` reads as missing, and, for a repository's existence, `Not a directory` and `Too many levels of symbolic links` as not resolving. The reason always follows the path, so no path text stands in its place, and a path holding a newline makes more than one line. Any other message, more than one line, or no message with a failed exit fails the action.

An executor reports the git actions from agent 0.41.0; the Gateway enables the family on app-dev Nodes from agent 0.42.0, the first pinned delivery that carries it (`NodeExecutorInput::FamilySince`).

#### Features of the git family

An executor with the `git` family reports these features (`orbit_executor_git::features`; [Features](#features)). One row per feature, in the report's order: the work tree read's features come before the docker family's, and the history read's and the fetch's after them.

| Feature | Action | Input it admits |
| --- | --- | --- |
| `git.host_account` | `git.fetch`, `git.checkout`, `git.history.read`, `git.worktree.read`, `git.tree.read` | `account: {name, uid, gid, home}` pins the non-root checkout identity against the current host passwd entry. A mismatch fails with `git.account_changed`. |
| `git.checkout.lock_worktree` | `git.checkout` | `lock_worktree: true` holds the host checkout directory's nonblocking flock through checkout. Contention fails with `git.checkout_busy`. |
| `git.checkout.guard_head` | `git.checkout` | `from_checkout: {branch, head}` guards a locked recreation at a full commit. A changed revision or tracked change fails with `git.checkout_changed`. |
| `git.worktree.renames` | `git.worktree.read` | `renames` |
| `git.worktree.counts_only` | `git.worktree.read` | `counts_only` |
| `git.worktree.head_tree` | `git.worktree.read` | `head_tree` with `counts_only` |
| `git.bundle.from_guest` | `git.bundle.ensure` | Bounded `guest` stream with the exact admitted head |
| `git.worktree.lossy_names` | `git.worktree.read` | `lossy_names` |
| `git.worktree.untracked_except` | `git.worktree.read` | `untracked_except` |
| `git.worktree.heads_bound` | `git.worktree.read` | `heads_bound` |
| `git.worktree.stashes_except` | `git.worktree.read` | `stashes_except` |
| `git.history.ref` | `git.history.read` | The `ref` query |
| `git.history.common_paths` | `git.history.read` | The `common_paths` query |
| `git.history.count_set` | `git.history.read` | The `count_set` query |
| `git.history.reached` | `git.history.read` | The `reached` query |
| `git.history.reachable_not_remotes` | `git.history.read` | `not_remotes` in the `reachable` query |
| `git.history.reachable_skip` | `git.history.read` | `skip` in the `reachable` query |
| `git.history.reachable_sets` | `git.history.read` | `tips_refs` and blob lists in the `reachable` query |
| `git.fetch.objects_only` | `git.fetch` | A bundle source without `into` |
| `git.checkout.recreate` | `git.checkout` | `recreate` |
| `git.checkout.clean_excludes` | `git.checkout` | `excludes_file` with `clean` |
| `git.worktree.excludes_file` | `git.worktree.read` | `excludes_file` |
| `git.worktree.tracked` | `git.worktree.read` | `tracked`: whether the index holds each of 1 to 16 named paths |
| `git.checkout.detach` | `git.checkout` | `detach` |
| `git.checkout.worktree` | `git.checkout` | `add` and `remove` |
| `git.fetch.init` | `git.fetch` | `layout` with `create` |
| `git.config.file` | `git.config.ensure` | `scope` `file` |

### The incus family

The `incus` family (`crates/incus`) holds the Incus primitives of the [catalogue](#the-catalogue). App-dev enables it from agent 0.39.0 (`NodeExecutorInput::FamilySince`), because its Incus holds the instances; vpn and the Gateway's Node hold none. No flow sends it yet. Each primitive talks to the Incus REST API over its unix socket, one HTTP/1.0 request per connection, and never runs the `incus` command. It targets the Node, because the instance may not exist yet. Every write's receipt is fenced like the host primitives that change a resource; `incus.acl.read`, `incus.instance.read`, `incus.pool.read`, `incus.profile.read`, `incus.project.read`, `incus.volume.list` and `incus.volume.read` only read.

| Action | Input | What it does |
| --- | --- | --- |
| `incus.instance.ensure` | `project`, `name`, `state` (`running`, `stopped` or `absent`), `timeout_seconds` (1 to 600), and optionally `source` (`project`, `instance`, `snapshot`) with `profiles` or `inherit_snapshot_settings` and optional `config`, `force`, `socket`, `socket_root`, and `unshift` (`project`, `instance`) | Converges one instance to the state, copying it from the snapshot first when it is missing, reads it back, and answers its changes (`applied`). |
| `incus.instance.read` | `project`, `name`, `timeout_seconds` (1 to 600), and optionally `socket`, `socket_root`, `expanded`, `devices` and `ready` | Answers the instance's status, configuration and snapshots, or `absent`, as JSON (`output`); with `expanded` its type, `ephemeral` and disks; with `devices` its expanded configuration and devices; with `ready` it first waits for Incus. Reads only. |

The input refuses an unknown field, so it carries no command and no argument list. Every name is one Incus name with no wildcard or separator: an instance is `[A-Za-z][A-Za-z0-9-]{0,62}`, a project, snapshot or profile `[A-Za-z0-9][A-Za-z0-9_.-]{0,62}`. `source` needs at least one profile and is refused with `absent`. `socket` is an absolute path, and the Incus default `/var/lib/incus/unix.socket` without it. Anything else fails `incus.input_invalid` before any request.

A stop uses at most 30 seconds for graceful shutdown and reserves part of the order budget for a forced stop and final state read. If graceful shutdown fails, the executor reads the instance again and forces it off only if it is still running and non-ephemeral.

##### The socket inside a root

`incus.instance.ensure` and `incus.instance.read` also take `socket_root` (feature `incus.socket_root`): an absolute Node folder, such as another Incus's instance root, under which `socket` is resolved. The Gateway sends the paths of Incus's own layout, `/var/lib/incus/containers/<project>_<name>/rootfs` and `/var/lib/incus/unix.socket`. The Rust code holds no root path; its only fixed path is Incus's own default socket, `/var/lib/incus/unix.socket`, which an order without `socket` takes, inside the root when it names one.

- Only an omitted `socket_root` means a Node socket. A `null` or any other value that is not a string fails `incus.input_invalid` before any connect.
- With `socket_root`, a `null` `socket` fails `incus.input_invalid` too. Without it, a `null` `socket` is the default socket, as before.
- `socket_root` is any absolute spelling of a folder: `/`, a trailing `/`, repeated separators and `.` parts are fine.
- The primitive drops those parts lexically, never by following a link. A `..` part or a NUL byte fails `incus.input_invalid`.
- It opens the folder once, before its first request, as `O_PATH | O_DIRECTORY`. A folder it cannot open, missing or not a folder, fails `incus.api_failed`.

Each connect resolves the socket inside that folder:

- At each connect it resolves `socket` under that folder with `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`, then connects through `/proc/self/fd/<fd>` of what it resolved.
- A link under the root is taken from the root, an absolute one and one with `..` alike.
- So no link reaches a socket outside the root, such as the Node's own Incus.
- A `/proc` magic link fails.
- A socket that does not resolve, or does not answer, fails `incus.api_failed`, as an unreachable socket does; with `ready`, the wait tries again until its deadline.
- `socket` under a root must be a plain absolute path, else `incus.input_invalid` before any request.
- A plain path has no empty, `.` or `..` part, so no trailing `/`, and no NUL byte.

The desired state, the requests and the read-back are the same as through a plain socket. Without `socket_root`, `socket` is a Node path as before, and the primitive is byte-identical to an executor without the feature. An earlier executor refuses the unknown field with `incus.input_invalid`, so the Gateway sends it only to a Node that reports the feature. The feature has no version gate.

It reads `GET /1.0/instances/<name>?project=<project>`; a 404 is a missing instance.

| Found | Ordered | Change |
| --- | --- | --- |
| Missing, with `source` | `running` or `stopped` | Checks the snapshot (`incus.source_missing` when Incus lacks it), then `POST /1.0/instances` with `source.type: copy`, the source instance's type, the order's profiles and `user.source_snapshot: <project>/<instance>/<snapshot>`; then starts it for `running` |
| Missing, without `source` | `running` or `stopped` | Refuses `incus.instance_missing` |
| Present, with `source` | `running` or `stopped` | Refuses `incus.source_conflict` unless `user.source_snapshot` names that same snapshot, so a copy never replaces an instance from another source |
| `Stopped` or `Running` | the other state | `PUT …/state`: `start`; `stop` with the time left as its clean-shutdown timeout, or a forced stop with `force` |
| `Frozen` | `stopped` with `force` | `PUT …/state`: a forced stop, as `incus stop --force` stops a frozen container (feature `incus.instance.stop_frozen`) |
| `Running` and ephemeral, or `Frozen` and ephemeral with `force` | `stopped` | Refuses `incus.instance_ephemeral` before any stop, because the stop would delete it |
| Present, attaching a custom volume | `absent` | Refuses `incus.instance_volumes_attached` before any stop or delete |
| Present, not `Stopped`, such as `Running` or `Frozen` | `absent` | Refuses `incus.instance_running` without `force`; with it, a forced stop, then the delete unless the stop already removed an ephemeral instance |
| `Stopped` | `absent` | `DELETE /1.0/instances/<name>?project=<project>`, exactly that instance with its snapshots; a 404 means it is already gone |
| Missing | `absent` | Nothing: 0 changes |
| Any status but `Running` or `Stopped`, such as `Frozen` | `running`, or `stopped` without `force` | Refuses `incus.instance_state_unsupported` |

A repeat changes nothing and answers 0. `absent` succeeds only when the final read finds no instance. A custom volume is any disk device in the instance's expanded devices with a `pool` and a `source`, `dependent` or not. The root disk and host folders are not custom volumes. The primitive never deletes a separate volume; a flow detaches it first with `incus.device.ensure`.

The order has one absolute deadline, `timeout_seconds` after it starts. The connect, every write, every read and the acceptance of each answer must finish before it, so an answer that arrives in slow fragments still fails at the deadline. Each background operation is awaited with `GET /1.0/operations/<uuid>/wait?timeout=<seconds left>`. An operation still running at the deadline fails `incus.operation_timeout` and is left to Incus. A failed or cancelled operation fails `incus.operation_failed`. An Incus error, an unreachable socket or an answer that is not an Incus envelope fails `incus.api_failed`. A final read that is not the ordered state fails `incus.readback_mismatch`.

It holds the id-map shift of a copy's root behind its own option: see [The id-map shift](#the-id-map-shift). It holds no ZFS dataset repair: see [No ZFS dataset repair](#no-zfs-dataset-repair).

#### Instance configuration

With `inherit_snapshot_settings: true` (feature `incus.instance.inherit_snapshot_settings`), the copy uses the ordered profile list read from the exact source snapshot and keeps its isolated ID map policy when set. It refuses a simultaneous explicit profile list or a snapshot without an admitted profile list.

`incus.instance.ensure` takes `config` with `source` (feature `incus.instance.ensure_config`): a map of instance keys to string values from the Gateway. The keys form a closed list, each with its value grammar:

| Key | Value |
| --- | --- |
| `limits.cpu`, `limits.processes` | A positive whole number of at most nine digits, without a leading zero |
| `limits.memory`, `limits.memory.swap` | Such a number and `KiB`, `MiB`, `GiB` or `TiB`, such as `8GiB` |
| `boot.autostart` | `true` or `false` |
| `environment.NO_PROXY`, `environment.no_proxy` | Names, addresses and CIDRs separated by commas, none empty: letters, digits and `.:/-_*` only |

Every other key fails `incus.input_invalid` before any request. That covers every `security.*` key, among them `security.privileged`, `security.nesting`, `security.syscalls.*` and `security.idmap.*`. It also covers every `raw.*` key, `linux.kernel_modules`, `user.*`, `volatile.*` and any key outside the list. A privilege, an ID map, a raw LXC line such as an `lxc.hook` or a kernel module would reach the host, so no order sets one.

A missing instance gets the keys in the copy's `POST /1.0/instances`, beside `user.source_snapshot`.

An existing copy of that same snapshot is read first. Every refusal of the order comes before any change: another source (`incus.source_conflict`), a stop that would delete an ephemeral instance, a forced stop of a frozen ephemeral one (`incus.instance_ephemeral`), and a state it does not handle (`incus.instance_state_unsupported`). A refused order changes nothing.

Then, when a key differs, one `PATCH /1.0/instances/<name>` with `{"config": <the keys>}` merges them into its own configuration. It carries the `ETag` read and comes before any start or stop. Every other key, device and profile stays as it was. That change counts one. The instance is then read again, and a key that does not read back fails `incus.readback_mismatch`.

The final read-back after a start or stop checks the keys too, so a start that loses one fails `incus.readback_mismatch`. A repeat reads them back equal and answers 0.

Each key must read back exactly. Some inputs fail `incus.input_invalid` before any request:

- `config` without `source`, or `null`;
- a value that is not a string, or that does not match its key's grammar;
- a key outside the list.

`absent` takes no `source`, so it takes no `config` either.

Without `config`, the requests and the answer are byte-identical to an executor without the feature: the create carries only `user.source_snapshot`, and an existing copy is never patched. An earlier executor refuses the unknown field with `incus.input_invalid`, so the Gateway sends it only to a Node that reports the feature. The feature has no version gate.

Two limits stay for the flow that first sends it. An instance that today's `instance.clone` made has no `user.source_snapshot`, so an order with a `source` refuses it with `incus.source_conflict` and changes nothing. Profiles are set only when the instance is copied; an existing instance keeps the profiles it has.

It meets the [five conditions](#what-a-primitive-may-be). It acts on one Incus instance. It holds no Orbit name or path, and its only fixed path is the Incus default socket. The order sends every project, instance, snapshot and profile name. It reads back the desired state and answers 0 changes on a repeat. Its input is typed and carries no command; the Rust code fixes every request.

An executor reports it in its actions from agent 0.39.0, so the Gateway admits a flow that uses it only on Nodes that report it.

An executor whose `incus.instance.ensure` stops a frozen instance reports the feature `incus.instance.stop_frozen`. An earlier one refuses that order with `incus.instance_state_unsupported` and changes nothing. So the Gateway sends a forced stop that may find the instance frozen, such as the stop of a sleeping Instance in `instance.destroy`, only to a Node that reports it. The feature has no version gate.

#### The id-map shift

`incus.instance.ensure` takes `unshift: {project, instance}` (feature `incus.instance.unshift`), only with `running`. It names the source whose recorded id map applies, the instance the copy's snapshot belongs to. The order sends no path.

- With `source`, `unshift` must name the same project and instance.
- `null`, another state, a name Incus would not admit, or an unknown field fails `incus.input_invalid` before any request.
- With `socket`, `null` included, or `socket_root` it fails `incus.idmap_unshift_unsupported` before any request.

On a Node without idmapped mounts, Incus shifts a container's files on disk to its map at its first start and records that map in `volatile.last_state.idmap`. A copy holds those shifted files, but Incus drops the copy's record, so the copy's first start would shift them again from the wrong base. So when the order starts a `Stopped` copy, the primitive first gives the files back their namespace ids. It reads the copy and keeps the read's `ETag`:

1. A copy that records a map already ran: nothing to do.
2. Its `user.source_snapshot`, which the ensure's copy writes, must name the `unshift` project and instance, else `incus.source_conflict`.
3. Its `user.idmap_unshift_started` must not hold its own `volatile.uuid`, else `incus.idmap_unshift_failed`. A copy takes the key over from its source with another uuid, which does not count.

It reads the source, `GET /1.0/instances/<instance>?project=<project>`. A source that records no map, such as one on idmapped mounts, has unshifted files: nothing to do.

It finds the root from Incus's own layout, as `instance.start` does:

- The pool is the one of the copy's single expanded disk mounted at `/`, whatever its name. It reads `GET /1.0/storage-pools/<pool>`.
- Only btrfs keeps the source's files as they are in the copy. Another driver fails `incus.idmap_unshift_unsupported`.
- The root is `<config.source>/containers/<project>_<name>/rootfs`, or `<name>` alone in the `default` project. These are Incus's layout, not Orbit's.
- It opens the root with `openat2` and `RESOLVE_NO_SYMLINKS`, so a link on any part of the path refuses.

A missing copy, source, root disk or pool, a pool without a plain absolute source, a map that does not parse, a root that does not open, or a copy read without an `ETag` fails `incus.idmap_unshift_failed`. A kernel without `openat2` fails `incus.idmap_unshift_unsupported`. Every refusal so far comes before any change and leaves the instance as it is.

Then it claims the copy: it writes `user.idmap_unshift_started: <volatile.uuid>` with a `PATCH` under `If-Match` and the `ETag` of the read that found no marker and no map. When another walk claimed the copy since, Incus answers 412, and the order fails `incus.idmap_unshift_failed` with no change. Of two overlapping orders, exactly one walks. Then it walks the root. An id outside the map's ranges stays. For each inode it shifts back:

- the owner and the group, to their namespace ids, then restores the mode that the `chown` clears;
- the root id of a version 3 file capability;
- the named users and groups of the POSIX ACLs.

The walk opens each entry relative to its folder's descriptor with `openat2`, `O_PATH`, `O_NOFOLLOW` and `RESOLVE_NO_XDEV | RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH`, and changes it through that descriptor. A link is changed itself and never followed, so the walk never leaves the root. An entry that is a mount point, a bind mount of a folder or a single file from the same file system included, fails the walk with `incus.idmap_unshift_failed` before that entry changes; a mount is never skipped. An inode with several links is shifted once.

The walk checks the order's deadline before each entry, also in the middle of a folder, and fails `incus.operation_timeout` at it. Any other walk failure fails `incus.idmap_unshift_failed`. A walk that stopped is never resumed: the marker stays and the copy records no map, so the next order refuses with `incus.idmap_unshift_failed`. The primitive never deletes anything. The flow deletes such a copy with `incus.instance.ensure` `absent` and `force`, and copies again. It maps both codes to `instance.clone_idmap_unshift_failed` and `instance.clone_idmap_unshift_unsupported`, the codes of `instance.start`.

A completed walk is followed by the start, at which Incus records the copy's map, so a repeat changes nothing. The marker and the walk count as one change.

With `config` too, the config converges first, under the `ETag` of the ensure's first read; the unshift then reads the copy again and claims it under that read's `ETag`, and the start comes last.

Its limit: the walk acts in the executor's own mount namespace, on the ids the Node's own Incus sees, so `unshift` always reaches that Incus at its default socket and takes no `socket` or `socket_root`. `instance.start` on main shifts only through the Node's own Incus, so this is its limit too.

A version 3 file capability goes back to the namespace root, which the nested Node reads as a version 2 capability, as the seed's own guest reads it. On 30 November 2026, Incus 7.0.2's first-start shift on a nested Node dropped it (`gst-ptp-helper` in the nested fleet's seed); owners, modes, set-id bits and ACLs came through. `instance.start` on main runs the same per-file rewrite and loses it the same way, so this is a parity limit.

Without `unshift`, every request, body and answer is byte-identical to an executor without the feature. An earlier executor refuses the unknown field with `incus.input_invalid`, so the Gateway sends it only to a Node that reports `incus.instance.unshift`. The feature has no version gate.

#### incus.instance.read

With `ipv4_interface`, the executor also reads the instance's current state and returns `ipv4_addresses` for the one named interface. The list includes only global IPv4 addresses. Each reported address must parse as IPv4. This option requires `incus.instance.read_ipv4`.

With `last_used_at: true`, the instance read includes Incus's recorded start time. This option requires `incus.instance.read_last_used_at`.

`incus.instance.read` takes the same `project`, `name`, `socket` and `timeout_seconds` checks as `incus.instance.ensure`; an unknown field fails `incus.input_invalid` before any request. It never writes. It reads in three steps, none of them recursive:

1. `GET /1.0/instances/<name>?project=<project>` answers the status and the configuration.
2. `GET /1.0/instances/<name>/snapshots?project=<project>` lists the snapshot URLs.
3. `GET /1.0/instances/<name>/snapshots/<snapshot>?project=<project>` answers each snapshot's creation time, one snapshot at a time.

Incus unescapes the snapshot name in that last path twice. So the read percent-encodes the name twice, and the answer must name the same snapshot.

A recursive read would carry every snapshot's configuration in one answer. That answer grows with the snapshot history past the 4 MB the client reads from Incus, while the read keeps only names and times. One snapshot whose own answer passes 4 MB still fails.

A 404 on the first request answers `{"state": "absent"}`. Incus also answers 404 for a project it does not hold, which reads the same. Otherwise it answers `{"state": "present", "status", "config", "snapshots"}`:

- `status` is Incus's status as it answers it, such as `Running`, `Stopped` or `Frozen`.
- `config` is the instance's own configuration as a map of strings. It holds the `user.*` and `volatile.*` keys, such as `volatile.uuid` and `user.source_snapshot`.
- `config` leaves out the keys its profiles add.
- `snapshots` lists each snapshot's `name` and `created_at` in the order Incus lists them. The name is the snapshot's own, without the instance's.
- A snapshot name is any name Incus admits, such as `2026-11-28T13:00:00Z`, `seed%41` or one with a DEL byte.
- Incus lists the name in its URL unescaped. The read takes it exactly as listed, so `seed%41` stays `seed%41`.
- The read refuses only a listed name that cannot be one path part: empty, `.`, `..`, or holding a `/`.
- An instance without snapshots answers `snapshots: []`.

With `"expanded": true` (feature `incus.instance.read_expanded`) the answer adds three fields, all from the first request's answer, so the read makes no further request:

- `type` is Incus's type of the instance, such as `container` or `virtual-machine`.
- `ephemeral` is whether a stop deletes it.
- `disks` lists every `disk` device of the instance's expanded devices, its profiles' included, sorted by key.
- Each disk is `{"key", "pool", "source", "path", "origin"}`.
- `pool`, `source` and `path` are the device's own values, or `null` where it has none. The root disk has no `source`; a host folder has no `pool`.
- `origin` is `instance` for a key in the instance's own devices, also over a profile's device of that key.
- `origin` is `profile` for a key that only a profile holds.

With `"ready": true` (feature `incus.instance.read_ready`) the read first waits, as `incus admin waitready` does:

- It sends `GET /internal/ready`. Ready means HTTP 200.
- It reads the answer to its end but does not parse the body. A 200 without an envelope is ready.
- Any other status, a 202 with a sync envelope included, is not ready. Neither is a missing socket or a refused connect.
- Until then it tries the connect and the request again every 500 ms.
- Once Incus answers, the read runs as without the option, within the same `timeout_seconds`.
- When the deadline ends the wait, it fails `incus.operation_timeout`. Every other failure is the plain read's.

With `"devices": true` (feature `incus.instance.read_devices`) the answer adds two fields, both from the first request's answer, so the read makes no further request:

- `expanded_config` is the configuration as Incus applies it, its profiles' keys under the instance's own, as a map of strings.
- `expanded_devices` maps every key of the expanded devices to that device's string map. Every type comes, such as `disk`, `nic`, `proxy` and `unix-char`.
- A NIC's map holds, for example, its `network`, `name` and `security.acls`. Both maps are sorted by key.
- The read decides nothing about them: the Gateway's flow keeps every rule, such as the network guard or the refusal of a legacy egress ACL.
- An answer without an object `expanded_config` and `expanded_devices`, or with a value in them that is not a string, fails `incus.api_failed`.
- `devices` and `expanded` may come together; each adds its own fields.

With `devices`, the whole read has one deadline: `timeout_seconds`, at most 60 s. The connect, every request and every answer, a snapshot's included, must finish before it, else the read fails `incus.operation_timeout`.

Without `devices`, or with `false`, the answer is byte-identical to that of an executor without the feature. The option takes only a boolean, else `incus.input_invalid` before any request. An earlier executor refuses the unknown field, so the Gateway sends it only to a Node that reports the feature. The feature has no version gate. The answer is bounded like every read of the family, at 60 KiB.

Without `ready`, or with `false`, the read sends no ready request and is byte-identical to that of an executor without the feature. The option takes only a boolean, else `incus.input_invalid` before any request. An earlier executor refuses the unknown field, so the Gateway sends it only to a Node that reports the feature. The feature has no version gate.

Without `expanded`, or with `false`, the answer is byte-identical to that of an executor without the feature. The option takes only a boolean, else `incus.input_invalid` before any request. With `expanded`, an answer without a string `type`, a boolean `ephemeral`, an object `devices` and `expanded_devices`, or with a disk field that is not a string, fails `incus.api_failed`. An earlier executor refuses the unknown field with `incus.input_invalid`, so the Gateway sends it only to a Node that reports the feature. The feature has no version gate.

Every other Incus error fails `incus.api_failed`, a 404 on the list or on a snapshot removed during the read included. An unreachable socket, an answer for another name, or an answer without a status, a configuration of strings or a creation time fails the same way. So does a snapshot URL that is not `/1.0/instances/<name>/snapshots/<snapshot>` followed by exactly `?project=<project>`, or by nothing for `default`, and a snapshot answer for another name. The deadline fails `incus.operation_timeout`, as for `incus.instance.ensure`.

The answer must fit one reply. The executor sends it only when its JSON string encoding, escapes included, is at most 60 KiB (`relay::MAX_OUTPUT_BYTES`: the 64 KiB reply bound of the relay and the observer less 4 KiB for the reply's other fields). A larger answer fails `incus.output_too_large` and sends nothing of it, never a cut answer.

It meets the [five conditions](#what-a-primitive-may-be): one Incus instance, no Orbit name or path, the project and name from the Gateway, read-only, and typed input with no command; the Rust code fixes every request. It replaces the seed choice of `instance.clone` and the machine id read of `instance.prepare` once their rewrite group composes it. An executor reports it in its actions from the first agent release that holds it, so the Gateway admits a flow that reads an instance only on Nodes that report it.

#### Network ACLs, devices and volumes

`incus.acl.ensure`, `incus.device.ensure` and `incus.volume.ensure` join the family from agent 0.40.0; an executor reports them in its actions, so the Gateway admits a flow that uses them only on Nodes that report them. No flow sends them yet: the Instance rewrite moves the rest of `instance.clone`, `instance.copy_volume`, `instance.spare_volume` and their removal in `instance.destroy` onto them ([ADR 0271](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats#actions-that-predate-the-rule)). Each targets the Node.

Each speaks the Incus REST API over its unix socket and runs no command. The socket is `socket` from the input, an absolute path, or the Incus default `/var/lib/incus/unix.socket`. The connect, every write and read, every wait for a background operation and the final read-back share one wall-clock deadline, `timeout_ms` from 1000 to 600000. An answer that arrives in fragments cannot stretch it. They share the family's one transport with `incus.instance.ensure`. It waits on an operation with `GET /1.0/operations/<id>/wait`, so a copy that outlasts the deadline fails `incus.operation_timeout` and Incus finishes it alone.

| Primitive | Input | Work |
| --- | --- | --- |
| `incus.acl.ensure` | `project`, `name`, `state` `present` or `absent`, `timeout_ms`, optional `socket`; `present` also takes `description`, `config`, rules and `etag` | Creates the ACL, or replaces a differing description, configuration or rules with `PUT` under the given `ETag`, else its own read. `absent` deletes an unused ACL, else `incus.acl_in_use`. |
| `incus.device.ensure` | `project`, `instance`, `device` (the device key), `state`, `timeout_ms`, optional `socket`; `present` takes `config`, a string map with a `type` | Reads the instance's own devices and writes them back with `PUT` under the `ETag` it read, with only that key set or removed |
| `incus.volume.ensure` | `project`, `pool`, `name` (a custom volume), `state`, `timeout_ms`, optional `socket`; `present` takes `source` and optional `config` and `take_from`; `absent` takes optional `with_snapshots` | `present` copies the source without its snapshots and sets each given key that differs; `absent` deletes exactly that custom volume when nothing uses it and, without `with_snapshots`, it holds no snapshot or backup |

The `source` of `incus.volume.ensure` names a `pool` and a `volume`, and optionally a `snapshot` and a `project`.

`incus.device.ensure` never touches a profile's devices. Every other device and every other field of the instance stays as it was read. A missing instance answers `incus.instance_missing`. Incus removes a dependent disk's volume with the device, so a change cannot stay within the device key. So a `config` with a true `dependent` refuses `incus.input_invalid`, and an existing dependent disk refuses `incus.device_dependent` and is never changed or removed.

`incus.volume.ensure` copies with `volume_only`. The copy keeps the source's settings apart from its `volatile.` keys and its own `user.source`, and the input's `config` keys override them. A key that differs is set with a `PUT` under the `ETag` read, which carries the description and every other key as read, the destination's own `volatile.` keys such as `volatile.idmap.last` included.

Every request uses the project the order names. The primitive reads that project first, and the source's project when it differs. A project without `features.storage.volumes` keeps its volumes in `default`, so it refuses `incus.project_storage_not_owned` before any write, never acting in `default` instead.

The create sets `user.source.copying`. Only the order that sees the copy's operation succeed removes it, so a marked volume is a copy that no order saw finish, such as one a daemon restart interrupted. Incus names no resource on a copy's operation, so a retry that finds the mark first waits, within its deadline, for every running volume copy in the project; one still running at the deadline refuses `incus.copy_in_progress`.

A volume still marked afterwards is never counted: the primitive deletes it and copies again. A delete or copy that does not finish within the deadline, or a marked volume that is attached or has snapshots or backups, refuses `incus.copy_incomplete`; the mark stays until a copy succeeds. A marked source volume or snapshot refuses `incus.source_incomplete`.

Every `present` reads the source after the destination's content type and provenance and before any write or answer. A source volume that exists must not be ISO (`incus.volume_type_unsupported`), and neither it nor the named snapshot may be marked (`incus.source_incomplete`). A refusal leaves a marked destination undeleted and a complete one unchanged. A source volume or snapshot that is gone refuses `incus.volume_source_missing`, unless the destination is complete with this provenance. That volume is done: it answers 0 and changes nothing, a configuration key that differs from the input included, so a repeat after its seed was deleted succeeds.

An ISO volume, as the destination or the source, refuses `incus.volume_type_unsupported` before anything is created or deleted.

`absent` deletes the volume only when its `used_by` is empty, else it refuses `incus.volume_in_use`. A DELETE also removes the volume's snapshots and backups, so a volume that has any refuses `incus.volume_has_snapshots` or `incus.volume_has_backups`.

With `with_snapshots: true` it reads neither list and sends the one DELETE, which takes them with the volume. That DELETE follows the fresh read of the volume, so a volume in use, attached to an instance or named by a profile, refuses `incus.volume_in_use` first and keeps every snapshot. Incus itself refuses the DELETE of a volume in use before it deletes a snapshot, and that refusal fails `incus.api_failed`. A marked volume while a copy runs refuses `incus.copy_in_progress`. `present` with `with_snapshots` refuses `incus.input_invalid`.

The ACL's `project` comes from the input, and Incus decides where the ACL lives. A project without `features.networks` keeps its ACLs in the `default` project, and Incus refuses `features.networks` without OVN. So on a Node without OVN, every `incus.acl.ensure` reads and writes the `default` project's ACLs whatever `project` names, and an ACL name must be unique across those projects.

A rule takes `action` (`allow`, `allow-stateless`, `drop` or `reject`) and `state` (`enabled`, `disabled` or `logged`), and optionally `description`, `source`, `destination`, `protocol`, `source_port`, `destination_port`, `icmp_type` and `icmp_code`. The ACL compares every rule field by field, an unset field as the empty string that Incus stores, so a repeat answers 0. A value Incus would store in another form refuses `incus.input_invalid` before any request: a padded string, a comma list with spaces or an empty part, and in any primitive an empty configuration value, which Incus reads as unset.

`incus.volume.ensure` records its source in the volume's configuration at creation, as `user.source` = `<project>/<pool>/<volume>[/<snapshot>]`. A volume of that name whose record differs, or that has none, refuses `incus.volume_source_conflict` before any write, also when it is marked. A source that does not exist refuses `incus.volume_source_missing` before the copy. A `config` that sets `user.source`, `user.source.copying` or a `volatile.` key refuses.

`incus.volume.ensure` takes `take_from` on `present` (feature `incus.volume.ensure_take`): the name of another custom volume in the same pool and project, such as a spare the Gateway made earlier.

A missing destination first reads `take_from`:

- That volume qualifies when it records the same `user.source` and nothing uses it.
- An ISO volume never qualifies. Neither does one marked `user.source.copying`.
- A qualifying volume is renamed to the destination with one `POST …/volumes/custom/<take_from>` and `{"name": <name>}`. That counts one, and no copy runs.
- A `take_from` that is missing or fails any of those checks is left untouched.

The read-back after a rename is the same as after a copy. The destination must be there under its name, unmarked, and record this `user.source`, else `incus.not_converged`. Each given `config` key that differs is then set and read back.

An existing complete destination with this provenance never reads `take_from` or the source. Its keys are converged whatever the source's state, so a repeat after a rename that ran without its keys sets them, and a repeat with them answers 0. One from another source still refuses `incus.volume_source_conflict`.

Every run reads the destination's project first and refuses one without its own storage. The source's project is read only when a copy is needed: when nothing was renamed, or the destination is marked. Such a run checks that the source's project exists and owns its storage (`incus.project_missing`, `incus.project_storage_not_owned`), then copies from `source` as without the option, so a marked or ISO source refuses on every run that copies. An eligible spare, a destination awaiting its keys after a rename and a converged repeat need neither the source nor its project.

A rename may fail and still have landed, as when its request is dropped, or Incus may refuse it. Then the state decides:

- A destination that now records this `user.source` is the rename landed. Its keys are then set and read back.
- A destination from another source refuses `incus.volume_source_conflict`.
- A spare that is still there and still qualifies is never copied in its place. The rename is sent again every 500 ms within the deadline.
- When the deadline leaves no time for another rename, the order fails `incus.api_failed`.
- A spare that is gone, or that fails a check above, leaves the copy from `source` to do. Another order may have taken it.

A rename still running at the deadline fails `incus.operation_timeout`.

A `take_from` that is not an [Incus resource name](#incus-resource-names), `null`, the destination itself or the source volume, or that comes with `absent`, fails `incus.input_invalid` before any request.

Without `take_from`, the requests and the answer are byte-identical to an executor without the feature. An earlier executor refuses the unknown field, so the Gateway sends it only to a Node that reports the feature. The feature has no version gate.

Incus itself refuses to delete a volume that an instance uses, so `absent` has no switch to override `incus.volume_in_use`. A flow first removes the disk with `incus.device.ensure` and then the volume.

Their receipts are fenced like `incus.instance.ensure`'s, because they are steps of the receipt-bound removal in [`instance.destroy`](/reference/gateway-engine#instancedestroy). An order that expires before it takes its target lock settles nothing, so a resend of the step acts. A resend after a lost receipt answers the first result. The result goes back only after its `done` record is written. An executor with this reports `incus.acl.ensure_fenced`, `incus.device.ensure_fenced` and `incus.volume.ensure_fenced`, one feature each. An earlier one journals the expiry as the step's result, so the Gateway composes them into a receipt-bound run only on a Node that reports them. The features have no version gate.

Every input is typed. An unknown field, a name that is not one plain path part (`[A-Za-z0-9][A-Za-z0-9_.-]{0,62}`), a socket that is not a plain absolute path, or a `timeout_ms` outside its range refuses `incus.input_invalid` before any request. Each primitive reads the resource back after a change and answers `applied` with its number of changes. When the read-back differs from the input, it fails `incus.not_converged`. A socket it cannot open, an API error or a failed operation answers `incus.api_failed`; its detail goes only to the executor's log.

They meet the [five conditions](#what-a-primitive-may-be). Each acts on one Incus resource, a program on the host with its own interface. Its name and input describe the ACL, device or volume, and the Gateway sends every project, pool, name, device, rule and key; the Rust code holds only the Incus default socket and the `user.source` and `user.source.copying` keys. Each is desired state with a read-back. Each sends only typed JSON that it builds itself, never a command from the order.

#### incus.acl.read

`incus.acl.read` takes `project`, `name`, `timeout_ms` (1000 to 600000) and optionally `socket`, checked as `incus.acl.ensure` checks them. An unknown field fails `incus.input_invalid` before any request. It never writes and runs outside the journal.

It sends one `GET /1.0/network-acls/<name>?project=<project>`. A 404 answers `{"state": "absent"}`. Incus also answers 404 for a project it does not hold, which reads the same. A present ACL answers `{"state": "present", "project", "description", "config", "ingress", "egress", "used_by", "etag"}`.

`project` is the project on the ACL Incus returned. It is a non-empty string and must equal the requested project, the same check as `name`. Incus serves an ACL from `default` when `features.networks` is off. A request for another project then fails `incus.api_failed`. A shared ACL is read by its effective project. `etag` is that answer's `ETag`. A present ACL with none fails `incus.api_failed`.

`config` is the ACL's configuration as a map of strings. `ingress` and `egress` list the rules in Incus's order. Each rule carries every field `incus.acl.ensure` compares (`action`, `state`, `description`, `source`, `destination`, `protocol`, `source_port`, `destination_port`, `icmp_type`, `icmp_code`), and a field Incus left unset reads as `""`. `used_by` lists Incus's URLs of the resources that use the ACL. Incus answers `null` for none, which reads as `[]`.

An answer for another name or project, without a string description, with a configuration or rule field that is not a string, or with a `used_by` that is not a list of strings, fails `incus.api_failed`. Any other Incus error fails the same way. The answer is bounded at 60 KiB like the other reads.

The read is how a flow learns the rules it does not own. `instance.connection_environment` adds connection rules and reconciles the descriptions it owns. `instance.node_service_detach` replaces the rules whose description starts with its own prefix. The bridge writer adds and removes endpoint rules on one ACL. Each of those steps reads one ACL, decides the full desired rules in the Gateway, and writes them with `incus.acl.ensure`.

`incus.acl.ensure` takes optional `etag` (feature `incus.acl.ensure_etag`). `etag` applies to the `PUT` only. The Gateway sends the `ETag` from this read, and that `PUT` uses it as `If-Match`. A live `ETag` that differs fails `incus.acl_changed` and writes nothing, so the caller reads again and plans again. Without `etag`, the `PUT` uses the `ETag` of ensure's own read. A delete is not conditional on this Incus, so `etag` with `absent` fails `incus.input_invalid` before any DELETE. An earlier executor refuses the unknown field. The feature has no version gate.

The bridge writer also keeps host files and reads Docker's DNAT table. Those are not Incus resources, and no primitive holds them. Withdrawal discovery is an open migration step. It still lists every live ACL whose name is `instance-` and a number, including a leftover the Gateway does not know. `incus.acl.read` is not that inventory. Checking only names the Gateway knows can remove a shared bridge rule while another live ACL still admits the endpoint. That live list stays until a replacement is proved.

It meets the [five conditions](#what-a-primitive-may-be): one network ACL, no Orbit name, the project and name from the Gateway, read only, and one fixed request.

#### incus.config.ensure

`incus.config.ensure` sets the given keys and does not clear omitted keys. It takes `project`, `instance`, `config`, `timeout_ms` (1000 to 600000) and optionally `socket`, checked as `incus.device.ensure` checks the project, instance, socket and time limit. `config` is a non-empty map. Each key is one of `limits.cpu`, `limits.processes`, `limits.memory`, `limits.memory.swap`, `boot.autostart`, `environment.NO_PROXY` or `environment.no_proxy`, with the value grammar `incus.instance.ensure` already uses for those keys. An empty map, an empty value, a key outside that list, a padded value, or an unknown field fails `incus.input_invalid` before any request. `security.*`, `raw.*`, `user.*` and `volatile.*` stay refused.

The instance must already exist. This action never creates, starts or stops one, and it takes no source snapshot. A missing instance fails `incus.instance_missing`.

It sends `GET /1.0/instances/<instance>?project=<project>`. An answer for another name fails `incus.api_failed` and writes nothing. When every given key already holds its value, it answers 0 and sends no further request. Otherwise it sends `PATCH` of `{"config": <the given keys>}` under the `ETag` it read, which sets those keys and does not clear omitted keys or any other field, then reads the instance again. A read-back that does not hold every key fails `incus.not_converged`. A repeat that finds the keys right answers 0.

`incus.instance.ensure` still sets configuration only on a copy that records its source. A running instance whose proxy exclusions change, such as the `environment.NO_PROXY` and `environment.no_proxy` keys of `instance.node_service_detach`, uses this action. The Gateway chooses the values.

It meets the [five conditions](#what-a-primitive-may-be): one instance's selected keys, set only, no Orbit name, the project, instance and keys from the Gateway, desired state with a read-back, and two fixed requests.

#### incus.network.ensure

`incus.network.ensure` takes `project`, `name`, `state`, `timeout_ms` (1000 to 600000) and optionally `socket`, checked as `incus.acl.ensure` checks them. Present also takes `type` and `config`. `type` is `bridge`. Any other type, a missing `ipv4.address`, a key outside the closed list, or an unknown field fails `incus.input_invalid` before any request. Absent takes no `type` and no `config`.

`config` may hold `ipv4.address` (an IPv4 CIDR), `ipv4.dhcp.ranges` (a plain string), `ipv4.nat` (`true` or `false`), `ipv6.address` (`none` only), `raw.dnsmasq` (`port=0` only), `security.acls` (one name, or several separated by commas) and `security.acls.default.ingress.action` and `security.acls.default.egress.action` (`allow`, `reject` or `drop`). `ipv4.address` is required. A key the input omits stays as Incus holds it.

It sends `GET /1.0/networks/<name>?project=<project>`. A missing network is created with `POST /1.0/networks?project=<project>` and `{name, type: "bridge", config}`. An existing network whose `type` is not `bridge` fails `incus.network_type`. One whose `managed` is not `true` fails `incus.network_unmanaged`. One whose `ipv4.address` is present and differs fails `incus.network_address`. Each refusal happens before a write. When every given key already holds its value, the action answers 0. Otherwise it sends `PATCH` of the given config keys and the description from that read, under the `ETag`, then reads the network again. A read-back that does not hold the keys fails `incus.not_converged`.

Before that match counts, and before an update or a delete, the `project` on the network Incus returned must be the requested project. Incus sets `project` to the project that holds the network. A restricted project with `features.networks` set to `true` can still be served a named bridge from `default` when `restricted.networks.access` lists it, and the body's `project` is then `default`. A same-name bridge whose `project` is another project fails `incus.api_failed`. It does not answer 0 and it is not patched. The same comparison on the read-back after a write fails `incus.not_converged` when `project` differs.

Incus clears a bridge description a `PATCH` omits. The action sends the description from the read, so the update keeps it.

Incus stores the network in the requested project only when that project's `features.networks` is `true`. Otherwise the effective owner is `default`, so an order that names `default` may write. Before a create in any other project, and before an update or delete of a network whose `project` is the requested project, the action reads `GET /1.0/projects/<project>`. A feature other than `true` fails `incus.network_project` and does not write. A missing project, or an answer that names another project, fails `incus.api_failed` and does not write.

Absent applies the same type and managed checks, then sends `DELETE` only when `used_by` is empty or null. A network something uses fails `incus.network_in_use` and stays. A missing network answers 0.

The container-host bootstrap creates this bridge in the `default` project and then sets the DHCP range, NAT, `ipv6.address`, `raw.dnsmasq` and the ACL keys. The Gateway sends that project and those values. A bridge the bootstrap does not describe, and host files, stay out of this action.

It meets the [five conditions](#what-a-primitive-may-be): one network, no Orbit name, the project, name and keys from the Gateway, desired state with a read-back, and fixed requests.

#### incus.profile.ensure

`incus.profile.ensure` takes `project`, `name`, `state`, `timeout_ms` (1000 to 600000) and optionally `socket`, checked as `incus.acl.ensure` checks them. Present also takes `description`, `config`, `devices` and `host_sources`. Absent takes none of those. An unknown field fails `incus.input_invalid` before any request.

A sent `description` is empty or a plain string. An empty `description` clears the profile's description. An omitted `description` keeps the description from the profile read, and the `PUT` sends that text. `config` keys are a closed list. `environment.PATH` is colon-separated parts, each an absolute path or `$PATH`. `environment.VP_HOME` is an absolute path with no `.` or `..` part. `environment.VP_NO_UPDATE_CHECK` and `environment.NODE_USE_ENV_PROXY` are only `1`. `environment.HTTP_PROXY`, `environment.HTTPS_PROXY`, `environment.http_proxy` and `environment.https_proxy` are `http://host:port`. `environment.NO_PROXY` and `environment.no_proxy` use the exclusion list `incus.instance.ensure` admits. Any other key fails `incus.input_invalid`. A key the input omits stays as Incus holds it.

`devices` names each device. A device name is one plain path part, as `incus.acl.ensure` checks a name. A pool disk has `type` `disk`, `path` `/` or an absolute path, and `pool` as one plain name, and no other key. A folder disk has `type` `disk`, `source` and `path` set to the same absolute path, `readonly` `true`, and `shift` `true` or `false`. `host_sources` lists those absolute paths, and a folder `source` must be one of them. A writable folder disk, a source outside that list, or any other device type fails `incus.input_invalid` before any request.

A NIC has `type` `nic`, `name` equal to the device name, `network` as one plain name, and `security.acls` as one or more plain names separated by commas. It may also set `security.port_isolation` to `true`, and `security.acls.default.egress.action` and `security.acls.default.ingress.action` to `reject`. Any other key fails `incus.input_invalid`.

Present reads `GET /1.0/projects/<project>`, then `GET /1.0/profiles/<name>?project=<project>`. A missing project fails `incus.project_missing`. Incus treats `features.profiles` as on only for `true`, `1`, `yes` or `on`. A project other than `default` whose flag is off fails `incus.project_profiles_not_owned` before it creates, updates or accepts the profile. The `default` project keeps its profiles, which is where that flag sends every other project.

A missing profile is created with `POST /1.0/profiles?project=<project>`. An existing profile is kept when every sent value already matches. Otherwise the action merges those changes into the profile from that GET and sends `PUT` under that GET's `ETag`. An omitted description in that `PUT` is the text from the GET. A profile whose `project` differs from the order fails `incus.api_failed` before the write. The read-back refuses another name or project with `incus.api_failed`, the same check as before the write. A read-back that misses a sent value or the kept description fails `incus.not_converged`. A repeat answers 0.

Absent sends `DELETE` only when `used_by` is empty or null, and only after the same project and owner checks. A profile something uses fails `incus.profile_in_use` and stays. A missing profile answers 0.

The container-host bootstrap edits the `default` profile of the instance project: its environment, its pool disk, its NIC and its read-only folder disks. This action is that profile. The Gateway chooses the project, the name, the admitted values and the host sources. A description, key or device property the order omits stays on the profile.

It meets the [five conditions](#what-a-primitive-may-be): one profile, no Orbit name, the project, name, admitted values and host sources from the Gateway, desired state with a read-back, and fixed requests.

#### incus.profile.read

`incus.profile.read` takes `project`, `name`, `timeout_ms` (1000 to 600000) and optionally `socket`, checked as the ensure checks them. It never writes and runs outside the journal.

It sends one `GET /1.0/profiles/<name>?project=<project>`. A 404 answers `{"state": "absent"}`. A missing project reads the same. When the profile's `name` and `project` are the ones named, it answers `present` with `description`, `config`, `devices` and `used_by`. A profile owned by another project fails `incus.api_failed`. `config` and each device are maps of strings. `used_by` lists Incus's URLs. Incus answers `null` for none, which reads as `[]`. An answer for another name, or a value that is not a string, fails `incus.api_failed`. The answer is bounded at 60 KiB like the other reads.

It meets the [five conditions](#what-a-primitive-may-be): one profile, no Orbit name, the project and name from the Gateway, read only, and one fixed request.

#### incus.project.ensure

`incus.project.ensure` takes `name`, `state`, `timeout_ms` (1000 to 600000) and optionally `socket`. A project is global in Incus, so the name is the project and there is no separate project field. The name, socket and time limit are checked as `incus.acl.ensure` checks them. Present also takes `config` and `unset`. Absent takes neither. An unknown field fails `incus.input_invalid` before any request.

`config` is a map of selected keys. `features.images`, `features.profiles`, `features.networks` and `features.storage.volumes` are `true` or `false`, as is `restricted`. `restricted.networks.access` is one name, or several separated by commas. `limits.virtual-machines` is `0` or a positive count. Any other key fails `incus.input_invalid`.

Each restriction key admits only the values Incus 7.0.2 accepts for it. A value from another key's list fails `incus.input_invalid` before any request.

| Key | Values |
| --- | --- |
| `restricted.containers.interception` | `allow`, `block`, `full` |
| `restricted.containers.lowlevel` | `allow`, `block` |
| `restricted.containers.nesting` | `allow`, `block` |
| `restricted.containers.privilege` | `unprivileged`, `isolated`, `allow` |
| `restricted.devices.disk` | `allow`, `block`, `managed` |
| `restricted.devices.proxy` | `allow`, `block` |
| `restricted.snapshots` | `allow`, `block` |

`unset` lists keys that must be absent. The only admitted key is `restricted.devices.disk.paths`. Naming `restricted` itself, or any other key, fails `incus.input_invalid`. A key cannot be both set and unset.

It sends `GET /1.0/projects/<name>`. A missing project is created with `POST /1.0/projects` and `{name, config}`. The create omits unset keys. An existing project whose given keys differ, or that still holds an unset key, is replaced with `PUT` under the `ETag` of that GET.

The `PUT` carries the description from the GET and the complete configuration that will be stored. That map starts from the GET, writes the order's keys over it, and drops each unset key. Incus 7.0.2 stores that decoded map, so every kept key has to be in the body. A read-back that does not match fails `incus.not_converged`. A repeat answers 0.

Absent sends `DELETE` when `used_by` is empty, null, or lists only this project's default profile. Incus records that profile as `/1.0/profiles/default?project=<name>`. The project `default` records `/1.0/profiles/default`. `features.profiles=true` creates the profile, and deleting the project removes it. Any other entry fails `incus.project_in_use` and the project stays.

The container-host bootstrap creates the instance project with its feature flags, then sets the restrictions, and unsets the disk-path key. This action is that project. The Gateway sends the name and the values.

It meets the [five conditions](#what-a-primitive-may-be): one project, no Orbit name, the name and keys from the Gateway, desired state with a read-back, and fixed requests.

#### incus.project.read

`incus.project.read` takes `name`, `timeout_ms` (1000 to 600000) and optionally `socket`, checked as the ensure checks them. It never writes and runs outside the journal.

It sends one `GET /1.0/projects/<name>`. A 404 answers `{"state": "absent"}`. Otherwise it answers `{"state": "present", "description", "config", "used_by"}`. `config` is a map of strings, including keys this action does not set. `used_by` lists Incus's URLs; Incus answers `null` for none, which reads as `[]`. An answer for another name, or a value that is not a string, fails `incus.api_failed`. The answer is bounded at 60 KiB like the other reads.

It meets the [five conditions](#what-a-primitive-may-be): one project, no Orbit name, the name from the Gateway, read only, and one fixed request.

#### incus.snapshot.ensure

`incus.snapshot.ensure` takes `project`, `instance`, `name`, `state`, `timeout_ms` (1000 to 600000) and optionally `socket`. The project and instance are checked as `incus.device.ensure` checks them. The snapshot `name` is an [Incus resource name](#incus-resource-names), so a timestamp such as `2026-11-28T13:00:00Z` passes. Present also takes `stateful` (`true` or `false`). Absent takes no `stateful`. An unknown field fails `incus.input_invalid` before any request.

With `incus.snapshot.ensure_created_at`, an absent order can include the snapshot's observed `created_at`. The executor reads the snapshot before deletion and refuses a different creation time. A missing snapshot returns zero changes.

It sends `GET /1.0/instances/<instance>/snapshots/<name>?project=<project>`. Incus 7.0.2 unescapes that snapshot segment twice, in the router and again with `QueryUnescape`, so the name is percent-encoded twice. A single encoding does not round-trip a literal percent, such as `release%candidate1`. A missing snapshot is created with `POST /1.0/instances/<instance>/snapshots?project=<project>` and `{name, stateful}`. The body carries the snapshot name, not the encoded path.

An existing snapshot whose `stateful` flag already matches is not converged while a `Snapshotting instance` operation for that snapshot is still running. The action reads `GET /1.0/operations?project=<project>&recursion=1` and waits for each running operation whose `instances_snapshots` resource is this snapshot. It then reads the snapshot again and answers 0 only when that snapshot is still there with the same flag. Incus writes the snapshot record before the storage operation and removes the record if that operation fails, so a failure answers `incus.api_failed` and is not success.

Each `instances_snapshots` URL names one snapshot. That name is the path segment after `/1.0/instances/<instance>/snapshots/`, percent-decoded once, and a literal `+` stays. It is the only name compared with the order. `a%2Bb` is `a+b`. `release%25candidate1` is `release%candidate1`. The segment `release%candidate1` decodes `%ca` into bytes, so it is a different snapshot from the literal name.

A GET `name` is the decoded name Incus already returned, and the action compares that field with the order. A URL for another snapshot is left unsettled. A record whose name is another snapshot fails `incus.api_failed` and is not treated as present. The action waits only for an operation whose URL names this snapshot.

One whose flag differs fails `incus.snapshot_conflict` before a write: the action does not delete it. A read-back whose name or flag differs fails `incus.not_converged`.

Before a create or a delete, the action reads the parent instance and its `expanded_devices`. A missing parent fails `incus.instance_missing` and writes nothing. An expanded disk with a pool, a path other than `/`, and a `dependent` value other than empty, `false`, `0`, `no` or `off` is a dependent custom volume, including one inherited from a profile. Incus 7.0.2 also snapshots or deletes that volume's snapshot. The action refuses `incus.device_dependent` and does not write. A root disk and a disk that is not dependent are left out of that check.

Absent sends `DELETE` for that snapshot only. A missing snapshot answers 0. Another snapshot of the same instance is left as Incus holds it.

`incus.instance.read` already lists snapshot names and creation times. This action creates or deletes one of them. A rename and a restore are not desired state of one snapshot. A retake of the seed for the PHP index stages the new snapshot under `next-` and keeps the old seed until both halves succeed. Deleting the old seed first loses that recovery point if the new snapshot fails. The old seed stays until the new snapshot is whole. Staged promotion remains the caller's step.

It meets the [five conditions](#what-a-primitive-may-be): one instance snapshot, no Orbit name, the project, instance, name and flag from the Gateway, desired state with a read-back, and fixed requests.

#### incus.snapshot.rename

`incus.snapshot.rename` takes `project`, `instance`, distinct snapshot names `from` and `to`, the source snapshot's `created_at` from `incus.instance.read`, `timeout_ms` (1000 to 600000) and optionally `socket`. It checks both names and the source identity before sending an Incus snapshot rename request. An occupied destination, missing source or mismatched creation time fails with `incus.snapshot_conflict`. A parent with an expanded dependent disk fails with `incus.device_dependent` before the rename.

After Incus settles the request, the executor verifies that the source name is absent and the destination has the supplied creation time. A retry that already observes that state returns zero changes. The Gateway orders staged promotion and recovery.

#### incus.volume.snapshot.ensure

`incus.volume.snapshot.ensure` takes `project`, `pool`, `type`, `volume`, `name`, `state`, `timeout_ms` (1000 to 600000) and optionally `socket`. `type` is `custom`. Any other type fails `incus.input_invalid` before any request. The project, pool, volume and snapshot name are [Incus resource names](#incus-resource-names). There is no `stateful` flag: a custom volume snapshot has none.

Before it looks up or changes the snapshot, it reads `GET /1.0/projects/<project>`, the same ownership check as `incus.volume.ensure`. The project name is percent-encoded once, as in the snapshot path. A missing project fails `incus.project_missing`. A project whose `features.storage.volumes` is not `true` fails `incus.project_storage_not_owned` and sends no snapshot request. With that flag off, Incus resolves custom volumes and their snapshots to `default`, so an absent order could otherwise delete another project's snapshot.

It sends `GET /1.0/storage-pools/<pool>/volumes/custom/<volume>/snapshots/<name>?project=<project>`. Each name is percent-encoded once. A missing snapshot is created with `POST` to that snapshot collection and `{name}`. This order waits for the background operation that create starts. A read-back for another name fails `incus.not_converged`. Absent sends `DELETE` for that snapshot only, after the same project check. A missing snapshot answers 0.

A snapshot row that is already there is not converged by that GET. Incus 7.0.2 inserts the row before the storage driver and removes it if that driver fails. A recovered order lists `GET /1.0/operations?project=<project>&recursion=1` and waits for a running `Creating storage volume snapshot` whose resources name this snapshot. The project in that query is percent-encoded once. One that fails answers `incus.api_failed`. One still running at the deadline answers `incus.operation_timeout`. When no such operation is running, the action answers 0. A waited create that succeeds, and whose read-back still names this snapshot, also answers 0.

Deleting a snapshot and creating the same name again stores the volume as it is now and can remove the only recovery point. To preserve the saved bytes under another name, use [snapshot rename](#incusvolumesnapshotrename).

The seed phase stages a new volume snapshot under another name when the seed name is taken, and renames that pair only after both the container snapshot and the volume snapshot exist. `incus.volume.read` already lists snapshot names and creation times. A container volume's snapshot is not this resource.

It meets the [five conditions](#what-a-primitive-may-be): one custom volume snapshot, no Orbit name, the project, pool, volume and name from the Gateway, desired state with a read-back, and fixed requests.

#### incus.volume.snapshot.rename

`incus.volume.snapshot.rename` takes `project`, `pool`, `volume`, distinct snapshot names `from` and `to`, the source snapshot's `created_at` from `incus.volume.read`, `timeout_ms` (1000 to 600000) and optionally `socket`. It checks that the project owns its volumes before reading either name. It returns `incus.snapshot_conflict` if the destination is occupied or the source creation time has changed.

The executor waits for the rename and verifies that the source name is absent and the destination has the supplied creation time. A retry that already observes that state returns zero changes.

#### Incus image launch

`incus.image.read` takes the `project`, local image `alias`, `timeout_ms` and optional Incus `socket`. It returns the alias and full fingerprint after checking the referenced local container image.

`incus.instance.launch` takes the `project`, container `name`, local image `fingerprint`, exact `profiles`, creation `identity`, `timeout_ms` and optional local Incus `socket`. The admitted `root` supplies the disk `device`, `pool` and optional `size`. An optional `nic` supplies a `device`, `network`, IPv4 `address` and an ordered list of `acls`. Its address and MAC filters are enabled, with reject as the ingress and egress defaults. Optional `config` takes the same resource limits, boot flag and proxy keys as `incus.instance.ensure`.

The container is initialized stopped, non-ephemeral and with an isolated ID map. The executor verifies its pinned base image, creation identity and supplied configuration and devices. A repeat answers zero changes when the container still satisfies the order. The Gateway prepares runtime resources before ordering the start.

#### Incus push

`incus.listener.read` takes the expected socket `address`, `timeout_ms` and optional local Incus `socket`. It reads the local daemon and returns the address and public server certificate when the configured listener matches.

`incus.listener.ensure` takes `state: "absent"`, the admitted socket `address`, a plain `trust_name`, `timeout_ms` and optional local Incus `socket`. It unsets `core.https_address` only while it is that address, and deletes only the trust entries with that name, by fingerprint. Another address or entry stays. It answers the number of changes.

`incus.remote.read` takes `remote`, `address`, `certificate`, `client_config` and `project`. It uses the same temporary configuration as a push and performs an authenticated TLS probe. A successful response contains the admitted address and `trusted: true`.

Each push takes a `destination` with `remote`, `address`, `certificate`, `client_config` and `project`, plus `source_project`, `source_name` and `target_name`. The client uses its own temporary remote configuration, with the supplied certificate as its TLS trust root and the existing local client credentials from `client_config`. It verifies the authenticated server identity before it sends a copy. Both actions push and refresh snapshots.

`incus.volume.push` also takes `source_pool` and `target_pool`. The destination project must own its custom volumes. The executor retries only Incus filesystem freeze contention. `incus.instance.push` refuses a running destination. It takes the `nic` and `nic_acl` for the NIC address and ACL override, and an optional `disk` with its `name` and replacement `source`.

#### Caller steps

These are the Incus steps of `instance.connection_environment`, `instance.node_service_detach`, `instance.php_index`, the bridge writer and the container-host bootstrap, against the primitives that hold them. A step this table names is the primitive that holds it. The stock image publisher stays a phase: it creates an instance, publishes an image, moves an alias and deletes the build instance, which is more than one resource. Snapshot rename and restore are not the desired state of one snapshot.

| Step | Primitive |
| --- | --- |
| Read one network ACL | `incus.acl.read` |
| Set selected configuration keys on an existing instance, such as `environment.NO_PROXY` on a running instance | `incus.config.ensure` |
| Create or converge one managed bridge, or remove it when nothing uses it | `incus.network.ensure` |
| Read one profile, including keys the order leaves in place | `incus.profile.read` |
| Merge admitted profile keys and device properties, or remove the profile when unused | `incus.profile.ensure` |
| Read one project before writing it | `incus.project.read` |
| Set selected project keys, unset `restricted.devices.disk.paths`, or remove an unused project | `incus.project.ensure` |
| Write one network ACL, including the bridge writer's rules once the Gateway has chosen them | `incus.acl.ensure` |
| The bridge writer's host files and its read of Docker's DNAT table | Not an Incus resource |
| Read an instance, including its snapshot names and creation times | `incus.instance.read` |
| Create or delete one instance snapshot. A retake is staged under next- until both halves succeed. Rename and restore are not desired state | `incus.snapshot.ensure` |
| Copy, start, stop or remove an instance, and selected config on a copy that records its source | `incus.instance.ensure` |
| One device of one instance. The bridge writer attaches no device | `incus.device.ensure` |
| Read one storage pool | `incus.pool.read` |
| Copy or remove one custom volume | `incus.volume.ensure` |
| List the volumes of one pool | `incus.volume.list` |
| Read one volume, including its snapshot names and creation times | `incus.volume.read` |
| Create or delete one custom volume snapshot. Rename and restore are separate operations | `incus.volume.snapshot.ensure` |
| Publish a stock image from a build instance | Stays a phase: an instance, an image, an alias and the build instance's removal |

#### No ZFS dataset repair

The deleted `instance.destroy` action gave back the missing ZFS datasets of a container or inner volume, empty, after a refused delete, then deletes again. No primitive holds that repair, and `incus.instance.ensure` and `incus.volume.ensure` take no input for it.

Real runs on Incus 7.0.2, the version on the Nodes, decided it. A delete succeeds without a refusal when the container's dataset is outside Incus's view, when one of its snapshot datasets is, or when a custom volume's dataset or snapshot dataset is. A refusal comes only from another cause, such as delete protection or a held snapshot. A repair cannot lift such a cause, and it adds writes to a dataset another holder may own. So a refused delete fails with its own code, `incus.operation_failed` or `incus.api_failed`.

#### incus.volume.list

`incus.volume.list` takes `project`, `pool`, `timeout_ms` (1000 to 600000), and optionally `name_prefix` and `socket`, checked as the other primitives of the family check them. A `name_prefix` is any non-empty text without a `/`, white space or a control character, as Incus admits in a name, so `#`, `%` and `;` are allowed. It never writes and runs outside the journal.

It sends one `GET /1.0/storage-pools/<pool>/volumes?project=<project>`, without recursion, so the answer holds one URL per volume and no configuration. It reads no project first, because it changes nothing. A project without `features.storage.volumes` still lists its own container volumes, and Incus adds the `default` project's custom volumes to that list.

It answers `{"volumes": [{"type", "name"}, …]}` in the order Incus lists them. Each URL must be `/1.0/storage-pools/<pool>/volumes/<type>/<name>` followed by exactly `?project=<project>` or by nothing, as Incus lists an image's volume. Incus percent-encodes the name, so `a#b%c;d` is listed as `a%23b%25c%3Bd`. The list answers the decoded name, and `name_prefix` matches the decoded name.

A URL outside that shape fails `incus.api_failed`. So does a broken escape, a name that is not UTF-8 or that decodes to a `/`, white space, a control character, `.` or `..`. A missing project or pool, and any other Incus error, fail the same way.

The answer is bounded like `incus.instance.read`'s: at most 60 KiB as a JSON string, else `incus.output_too_large`.

It meets the [five conditions](#what-a-primitive-may-be). It reads one Incus pool's volume list in one project and holds no Orbit name or pattern: the Gateway matches the names it owns. The project, pool and prefix come from the Gateway, it only reads, and its one request is fixed.

#### incus.pool.read

`incus.pool.read` takes `pool`, `timeout_ms` (1000 to 600000) and optionally `socket`. The socket and time limit are checked as the other primitives of the family check them; the pool as an [Incus resource name](#incus-resource-names). A pool is global in Incus, so it takes no project. An unknown field fails `incus.input_invalid` before any request. It never writes and runs outside the journal.

It sends one `GET /1.0/storage-pools/<pool>` and answers `{"driver", "config"}`: Incus's driver, such as `zfs`, `btrfs` or `dir`, and the pool's configuration as a map of strings, such as `source` and `zfs.pool_name`. The Gateway decides what a driver means, such as whether a root disk takes a size. A missing pool fails `incus.pool_missing`. An answer for another pool, without a string `driver`, or with a configuration value that is not a string, and any other Incus error, fail `incus.api_failed`. The answer is bounded at 60 KiB like the other reads.

It meets the [five conditions](#what-a-primitive-may-be): one Incus pool, no Orbit name, the pool from the Gateway, read only, and one fixed request.

#### Incus resource names

`incus.pool.read`, `incus.volume.read` and the `take_from` of `incus.volume.ensure` take each pool, project, volume and spare name as Incus admits it for that resource. That is one path part that is not empty, `.` or `..`, without a `/`, white space or a control character, and at most 255 bytes. So a 64-character image fingerprint, a 64-character pool or project name, a `#` and a `:` pass. Any other name fails `incus.input_invalid` before any request.

Incus 7.0.2 admits a narrower custom volume name: at most 64 characters, starting and ending with a letter or a digit, without white space, such as `spare#1:x`. A name the check passes but Incus would not admit for a custom volume names none, so the read answers `absent` and a `take_from` finds no spare. Each name is percent-encoded once in the path or query it goes into, so `pool#1:a` goes as `pool%231%3Aa`. The older inputs of the family keep their own name check.

#### incus.volume.read

`incus.volume.read` takes `project`, `pool`, `type`, `name`, `timeout_ms` (1000 to 600000) and optionally `socket`. `type` is one of Incus's volume types: `custom`, `container`, `virtual-machine` or `image`. The project, pool and name are [Incus resource names](#incus-resource-names). An unknown field fails `incus.input_invalid` before any request. It never writes and runs outside the journal.

It reads in three steps, none of them recursive:

1. `GET /1.0/storage-pools/<pool>/volumes/<type>/<name>?project=<project>` answers the volume.
2. `GET …/snapshots?project=<project>` lists the snapshot URLs.
3. `GET …/snapshots/<snapshot>?project=<project>` answers each snapshot's creation time, one at a time.

Incus unescapes a volume snapshot's name once, so the read percent-encodes it once. The answer must name the same snapshot.

A 404 on the first request answers `{"state": "absent"}`. Otherwise it answers `{"state": "present", "description", "config", "used_by", "snapshots"}`. `config` holds every key as a string, `user.` and `volatile.` keys included, such as a `user.seed_take` the Gateway set or `zfs.delegate`. `used_by` lists Incus's URLs of the instances and profiles that use the volume; Incus answers `null` for none, which reads as `[]`. `snapshots` lists `{"name", "created_at"}` in Incus's order. A snapshot URL is `<volume>/snapshots/<name>`, the pool and volume names as they are or encoded, followed by `?project=<project>` or by nothing.

These fail `incus.api_failed`:

- an answer for another name or type, without a string description, or without `used_by`;
- a configuration value that is not a string, or a `used_by` that is not a list of strings;
- a snapshot URL outside the volume, or a snapshot that is gone during the read;
- a snapshot answer for another name or without `created_at`;
- any other Incus error.

The answer is bounded at 60 KiB like the other reads.

It meets the [five conditions](#what-a-primitive-may-be): one Incus volume, no Orbit name or key, every name from the Gateway, read only, and fixed requests.

#### Features of the incus family

An executor with the `incus` family reports these features (`orbit_executor_incus::features`; [Features](#features)). One row per feature, in the report's order.

| Feature | Action | Input it admits |
| --- | --- | --- |
| `incus.acl.ensure_fenced` | `incus.acl.ensure` | A receipt-fenced write |
| `incus.device.ensure_fenced` | `incus.device.ensure` | A receipt-fenced write |
| `incus.volume.ensure_fenced` | `incus.volume.ensure` | A receipt-fenced write |
| `incus.instance.read_expanded` | `incus.instance.read` | `expanded: true` |
| `incus.instance.stop_frozen` | `incus.instance.ensure` | A forced stop of a `Frozen` instance |
| `incus.volume.absent_snapshots` | `incus.volume.ensure` | `with_snapshots` on `absent` |
| `incus.instance.read_ready` | `incus.instance.read` | `ready: true` |
| `incus.socket_root` | `incus.instance.read` and `incus.instance.ensure` | `socket_root` |
| `incus.instance.unshift` | `incus.instance.ensure` | `unshift` |
| `incus.instance.ensure_config` | `incus.instance.ensure` | `config` with `source` |
| `incus.instance.read_devices` | `incus.instance.read` | `devices: true` |
| `incus.volume.ensure_take` | `incus.volume.ensure` | `take_from` on `present` |
| `incus.acl.ensure_etag` | `incus.acl.ensure` | `etag` on the `PUT` only |

### The docker family

The `docker` family (`crates/docker`) holds the Docker primitives of the [catalogue](#the-catalogue). App-dev enables it from agent 0.42.0 (`NodeExecutorInput::FamilySince`), because its Processes run as host Docker containers. A Process's container start and stop send the parity `docker.container.ensure`, and its restart `docker.container.read` and the parity `docker.container.restart` ([`process.restart`](/reference/gateway-engine#processrestart)). Each primitive talks to the Docker Engine API over its unix socket, one HTTP/1.0 request per connection, and never runs the `docker` command. It targets the Node, because `absent` leaves no container. The receipts of `docker.container.ensure`, `docker.container.restart`, `docker.image.ensure`, `docker.image.pull` and `docker.volume.ensure` are fenced like the host primitives that change a resource; `docker.container.read` only reads.

| Action | Input | What it does |
| --- | --- | --- |
| `docker.container.ensure` | `name`, `state` (`running`, `stopped` or `absent`), `timeout_seconds` (1 to 600), and optionally `stop_seconds`, `force` and `socket`; with `parity` (feature `docker.container.parity`) also optional `image` and `expected_id`; with `create` (feature `docker.container.create`) `image`, `mounts` and `env` | Converges one container to the state, reads it back, and answers its changes (`applied`). Without `create` it does not create a container. See below for `parity` and for `create`. |
| `docker.container.read` | `name`, `timeout_seconds` (1 to 600), and optionally `socket` and `replay: "first"`; with `labels` (feature `docker.container.read_membership`) the label names to return | Answers `{"id", "started_at", "status", "image"}`, and with `labels` also `labels` and `networks`. Reads only, outside the journal unless `replay` asks for it. See below. |
| `docker.container.restart` | `name`, `timeout_seconds` (1 to 600), and optionally `stop_seconds` and `socket`; with `parity` (feature `docker.container.restart_parity`) `expect`, `restart_seconds` and optional `image` instead of `stop_seconds` | Restarts the container at most once per order and answers `{"restarted", "started_at"}` (`output`), under `parity` `{"restarted", "id", "started_at"}`. See below for `parity`. |
| `docker.image.ensure` | `name`, `digest`, `state` (`present` or `absent`), `timeout_seconds` (1 to 600), and optionally `socket` | Converges one image to the digest the order names: `present` pulls only when that digest is not local, and `absent` removes that image. See below. |
| `docker.image.pull` | `image` (`repository[:tag]` or `repository@sha256:<hex>`), `timeout_seconds` (1 to 600), and optionally `socket` | `{"changes", "reference"}`: pulls the image and answers its repository digest. See [Pull by tag](#pull-by-tag). |
| `docker.volume.ensure` | `name`, `labels`, `state` (`present` or `absent`), `timeout_seconds` (1 to 600), and optionally `socket` | Converges one named volume: `present` creates a missing one with the order's labels, and `absent` removes it only when unused and those labels match. See below. |

With `absent`, `unlabelled: true` (feature `docker.volume.ensure_unlabelled`) also removes an unused volume of the exact name that carries none of the order's label keys: Orbit's older volume. A volume that names another value in one of those keys stays (`docker.volume_label_mismatch`). A role's removal with `purge_data` sends it.

The input refuses an unknown field, so it carries no command or argument list. On an order without `create` or `parity`, `image` is an unknown field. A `parity` order's `image` is only compared and is never sent to Docker. A `create` order's `image` is `repository@digest`, the reference sent to Docker, below. `name` is one Docker container name, `[A-Za-z0-9][A-Za-z0-9_.-]{0,127}`, with no wildcard or separator. `stop_seconds` is Docker's clean-stop wait before a kill, 10 without it, and must be under `timeout_seconds`. `socket` is an absolute path, and the Docker default `/var/run/docker.sock` without it. Anything else fails `docker.input_invalid` before any request.

Each read is `GET /containers/<name>/json`; a 404 is a missing container. Docker also resolves an ID prefix, so an answer whose `Name` is not `/<name>` fails `docker.api_failed` before any change. So does an answer without `HostConfig.AutoRemove`. Every change addresses the container by the `Id` that read answered.

Docker deletes a container with `HostConfig.AutoRemove` once it stops, so a start, a stop or a restart of it would be a deletion, and a delete would race Docker's own removal. Before any of them, `absent` included, for every status and with or without `force`, the primitive refuses such a container with `docker.container_auto_remove`. A `parity` order is the exception, below.

| Found | Ordered | Change |
| --- | --- | --- |
| Missing | `running` or `stopped`, without `create` | Refuses `docker.container_missing`. Without `create`, the primitive does not create a container |
| `exited` or `created` | `running` | `POST /containers/<id>/start`; a 304, Docker's answer for a container already running, counts 0 changes |
| `running` | `stopped` | `POST /containers/<id>/stop?t=<stop_seconds>`; a 304 counts 0 changes |
| `running` or `exited` as ordered | the same | Nothing: 0 changes |
| Any other status, such as `paused` or `restarting` | `running` or `stopped` | Refuses `docker.container_state_unsupported` |
| Not `exited` or `created` | `absent` | Refuses `docker.container_running` without `force` |
| Present | `absent` | `DELETE /containers/<id>?v=false&force=<force>`, exactly that container and never a volume: its volumes stay, and a flow removes one with its own primitive. A 404 means it went meanwhile |
| Missing | `absent` | Nothing: 0 changes |

The read-back requires the same `Id` at `running` or `exited` exactly; `absent` succeeds only when the final read finds no container. Otherwise it fails `docker.readback_mismatch`.

`"parity": true` keeps the container rules of `process.ensure_state` for a start or a stop. An executor with the docker family reports the `docker.container.parity` feature; agent `0.43.0` does not, and refuses the field, so a flow that replaces that action sends a parity order only to a Node that reports it.

An order with a `parity` field, whatever its value, is a parity order, and needs `parity: true`. It takes `state` `running` or `stopped`, `timeout_seconds` (1 to 600), and optionally `image`, `expected_id` and `socket`. It has no `stop_seconds` or `force` field: either one present fails `docker.input_invalid`, whatever its value, `false` and `null` included. An explicit `null` for any field fails `docker.input_invalid` too.

`image` is one string without whitespace, at most 512 bytes, and is only compared, never sent to Docker. An order without `parity` keeps the fields and answers above, so its `image`, `null` included, is an unknown field and fails `docker.input_invalid` before any request.

With `docker.container.parity_expected_id`, a parity start or stop takes a full container ID in `expected_id`. The name must resolve to that ID both before the change and at read-back. A replacement at the name fails `docker.container_id_mismatch`.

A parity order reads the container once, changes it only when its status is not exactly `running` or `exited` as ordered, and reads it once more. Each request has its own limit of `timeout_seconds`, as each `docker` command of the old action had `timeout 20`. No deadline spans the order, so the Gateway sends `timeout_seconds: 20` to keep the old limits.

A parity read parses the inspect as it arrives and keeps only the fields below. The 4 MiB limit of a whole answer does not apply to it. A container with large labels or environment is read as `docker container inspect` reads it, up to 256 MiB. Every other request keeps the 4 MiB limit.

| Step | Request | Failure |
| --- | --- | --- |
| First read | `GET /containers/<name>/json`, of which it keeps only `Id`, `Name`, `State.Status` and `Config.Image` | `docker.container_missing` for a 404, a failed request, another `Name`, or an answer without `Id`, `Name` or `State.Status` |
| Change | `POST /containers/<id>/start` or `POST /containers/<id>/stop`, with no `t`, so Docker waits the container's own stop timeout as `docker container stop` does; a 204 or a 304 counts 1 change, as the old action counted every command that exited 0 | `docker.api_failed` for any other answer or a failed request, a timeout included |
| Read-back | the first read's request | `docker.readback_failed` as the first read; then `docker.readback_mismatch` unless `State.Status` is exactly `running` or `exited`, then `docker.image_mismatch` when `image` is named and `Config.Image` is another string |

Any status other than the ordered one runs the change, as before. A `created` container starts; its stop gets a 304 and fails `docker.readback_mismatch`. A `paused` container stops; Docker refuses its start, which fails `docker.api_failed`. A `restarting` container stops; its start gets a 304 and fails `docker.readback_mismatch`. The image is checked only by the read-back, so a container of another image is still started or stopped first. The auto-remove refusal does not apply: a parity stop stops such a container, as the old action did, and its read-back fails when Docker has removed it or reads `removing`.

#### Creating a container

`create: true` (feature `docker.container.create`) lets `docker.container.ensure` create the named container. An executor reports the feature. An order without the field keeps the behaviour above, including `docker.container_missing` when the container is not there, and still refuses `image` as an unknown field. An order with the field needs `create: true`. It takes `name`, `state` (`running` or `stopped`), `image`, `timeout_seconds` (1 to 600), and optionally `mounts`, `env` and `socket`. It has no `absent`, `stop_seconds` or `force`. An unknown field or an explicit `null` fails `docker.input_invalid` before any request.

`image` is one repository and a digest, `name@sha256:` plus 64 lower-case hex digits, with no tag. The create request sends that same reference as `Image`. Docker resolves the repository reference when the manifest digest and the config digest differ. Pulling stays with `docker.image.ensure` and `docker.image.pull`.

### Pull by tag

`docker.image.pull` pulls one image by the tag or digest the order names, as `docker pull` reads the reference: a repository with no tag is `latest`, and a repository name with an upper-case letter is refused. Every order asks the registry (`POST /images/create`), so a moved tag pulls its new image. The primitive then inspects the image under that tag or digest and answers `reference`, the `RepoDigests` entry of the same repository; Docker Hub's `docker.io/` and `library/` prefixes are implied. `changes` is 1 when the local image under that tag changed. A digest order answers only that digest.

The pull uses the credential root's `docker login` stored for the image's registry in `/root/.docker/config.json` (`auths.<registry>.auth` or `identitytoken`), sent as `X-Registry-Auth`, as a root `docker pull` does; with no entry the pull is anonymous. A name on `docker.io`, `index.docker.io` or `registry-1.docker.io`, or with no registry, uses Docker Hub's entry, `https://index.docker.io/v1/`. A registry whose credential a credential helper or store keeps (`credHelpers`, or an `auths` entry without `auth` under `credsStore`) is refused with `docker.registry_auth_unsupported` rather than pulled anonymously, and an unreadable file or credential fails `docker.registry_auth_invalid`. No answer, failure detail or log line carries the credential.

The Gateway feeds `reference` into `docker.container.process.create`'s `image` (`input_from`), so a container is always made from a pinned digest. The plan does not send a finished step again, so one Operation pins one digest even when the tag moves meanwhile. Errors: `docker.input_invalid`, `docker.pull_failed` (the registry refused; the detail omits the registry message), `docker.image_unpinned` (no repository digest of that repository, such as a locally built image), `docker.readback_mismatch`, `docker.api_failed` and `docker.timeout`.

`mounts` is the whole list the container should have. An omitted list means no mounts. Each mount is `type` (`bind` or `volume`), `source`, `target` and optionally `read_only`. A bind `source` is an absolute path that exists. A volume `source` is one volume name. `target` is an absolute path inside the container, not `/`, with no empty, `.` or `..` segment, and no two mounts share a target. A mount that fails these checks fails `docker.mount_invalid` before any request, so a container that is already there is not replaced.

The primitive reads an image's `VOLUME` paths before it changes a container. A path the order does not mount is the anonymous volume Docker adds. That volume is not drift, and a repeat keeps the container and its data. An explicit mount at that path is used instead.

`env` is an absolute path opened once without following a link, and kept only when fstat shows a regular file of mode `0600`. The primitive reads `KEY=VALUE` lines, skips blank lines and lines that start with `#`, and rejects a bad key, a duplicate key or a NUL. The values go only in the create request's `Env`. A failure names `env` and does not copy the file into the receipt, the result or the log. Extra keys already on the container, such as an image `PATH`, are not drift. An omitted `env` is not compared and is not sent.

| Found | Ordered | Change |
| --- | --- | --- |
| Missing | `running` or `stopped` | `POST /containers/create?name=<name>`, then `POST /containers/<id>/start` when `running`. One change |
| Same image, mounts and env, already `running`, or `exited` or `created` when stopped is ordered | the same | Nothing. A repeat creates nothing. The answer is 0 |
| Same image, mounts and env, and a status this order can start or stop | the other of `running` or `stopped` | The start or the stop only, after the auto-remove check. One change |
| Image, mounts or env differ, and the status is `running`, `exited` or `created` | either | Refuses auto-remove, stages the replacement, and keeps the previous container until read-back succeeds. A failed read-back restores it. One change |
| Image, mounts or env differ, and the status is anything else, such as `paused` | either | Refuses `docker.container_state_unsupported` and does not delete |
| Not the ordered image, mounts, env or status after the change | either | `docker.readback_mismatch`. The detail says `image differs`, `mounts differ` or `env differs`, and does not include an env value |

A replacement is created under another name and, when the order wants it running, started there while the current container keeps its name. The current container is then renamed aside and the replacement takes the ordered name. The previous container and its writable layer stay until the replacement reads back as ordered, and only then is the previous container removed. A failed read-back, including when Docker accepted the replacement's start and the process has exited, puts the previous container back on the ordered name, starts it when it was running, and removes the replacement.

A container this order left stopped reads `created` or `exited`. The image matches that reference on `Image` or `Config.Image`. Mounts match as a set, including a `VOLUME` Docker filled in. Every ordered env pair must be present.

It meets the [five conditions](#what-a-primitive-may-be). It acts on one container. The order sends the name, the image reference, the mounts and the env file path. It reads the container, changes only a difference, reads it back, and answers 0 on a repeat. The input is typed. The requests are fixed in Rust.

A restart is bound to its order. Its `open` record is synced to disk before it runs (`Journal::append_synced`). Before it calls Docker, `docker.container.restart` writes a `note` record to the executor's [journal](#journal-and-recovery) and syncs it; when the sync is not confirmed, it fails `docker.record_failed` and sends no restart. The note holds the container's `Id` and `State.StartedAt`, under the order's nonce and its `operation`, `action` and `target`. Each order has its own note, whatever its Operation reference holds. Then it sends `POST /containers/<id>/restart?t=<stop_seconds>`. The journal keeps the note while the order is open, through compaction, and hands it to the order's repeat after a crash. The `done` record ends it.

| On the Node | What it does | `restarted` |
| --- | --- | --- |
| No note, and a fresh order | Records the run, restarts it | `now` |
| No note, and an order the journal handed back for recovery | Refuses `docker.restart_unresolved`: it never restarts again | |
| A note with an `Id` and a `StartedAt` | Never restarts again: it reads for a newer run | `recovered` |
| A note without both, or a `StartedAt` Docker would not write | Refuses `docker.record_invalid`: it neither restarts nor proves a restart | |

Only a missing note of a fresh order allows the restart. When the `done` record of a restart cannot be written, the executor keeps the result in memory: a resend of the same step, with a fresh nonce, gets that result and writes its `done` record, and never runs again.

Either way it reads the container every 250 ms until the same `Id` is `running` with a `StartedAt` later than the recorded one, within the budget. Without one it fails `docker.restart_unverified`, or `docker.restart_unresolved` after an earlier attempt. A crash between the note and the restart leaves the order spent too: its repeat fails `docker.restart_unresolved`, and the Gateway decides. A note that cannot be journaled fails `docker.record_failed` before any restart. A resend whose `done` record exists gets the journal's stored result, as for every fenced action.

The order has one absolute deadline, `timeout_seconds` after it starts. The connect, every write, every read and the acceptance of each answer must finish before it; past it the order fails `docker.timeout`. A Docker error, an unreachable socket or an answer that is not JSON fails `docker.api_failed`.

#### Process container replacement

`analytics.update` replaces the `plausible` Process container with five more docker actions, four of them writes ([gateway-engine](/reference/gateway-engine#analyticsupdate)). Each talks to the Docker Engine API only and refuses an unknown field or an explicit `null` with `docker.input_invalid`. Each reads what is there before it acts, so a repeat of the same order finds its own earlier work and does not act twice. The writes are fenced; `docker.container.owned.read` only reads.

| Action | Input | Answer |
| --- | --- | --- |
| `docker.container.process.create` | `name`, `image` (`repository@sha256:…`), `command`, `restart`, `labels`, `timeout_seconds`; optionally `working_directory`, `ports`, `mounts` and `sealed` | `{"id", "started_at"}` (`output`) |
| `docker.container.oneshot` | `name`, `image`, `command`, `labels`, `timeout_seconds`; optionally `mounts` and `sealed` | `{"exit_code"}` (`output`) |
| `docker.container.rename` | `from`, `to`, `expected_id` (a full ID), `timeout_seconds`; optionally `stop` or `start` | the changes (`applied`) |
| `docker.container.signal` | `name`, `signal` (`HUP`, `USR1` or `USR2`), `timeout_seconds`, optional `socket` | Signals the running container through the Docker Engine API. Answers `{"id", "started_at", "signal"}`. |
| `docker.container.sweep` | `prefix`, `label`, `keep`, `timeout_seconds` | how many it removed (`applied`) |
| `docker.container.owned.read` | `prefix`, `label`, `timeout_seconds` | `{"containers": [{"name", "owner", "status"}]}` (`output`) |

`docker.container.signal` fails `docker.container_not_running` for a stopped container. It fails `docker.signal_replaced_run` when the run after the signal is not the same run: a reload never restarts.

`docker.container.process.create` creates and starts one container at a vacant name.
- `restart` is `no`, `on-failure`, `always` or `unless-stopped`.
- `ports` take `[ip:]host:container[/tcp|udp]`.
- `mounts` take `source`, `target` and `read_only`; an absolute `source` is a bind.
- A container at that name with every ordered label and the ordered image is the order's own earlier work, and is answered again. Any other container there fails `docker.container_exists`.
- A refused start removes the container it made.

`docker.container.oneshot` runs one container to completion, removes it by its ID and answers its exit code, never its output.
- A container at that name with every ordered label is the order's earlier run, and a repeat waits for it.
- At the end of the budget, a run that still goes answers `docker.oneshot_running`.
- That run is left running and is never stopped.

`docker.container.rename` moves the container with `expected_id` from `from` to `to`, stopping it first or starting it after.
- A container with that ID already at `to` is the move done before: only its state is converged (0 changes).
- Another container at `from` fails `docker.container_id_mismatch`, and another at `to` fails `docker.container_exists`.
- Neither name holding it fails `docker.container_missing`.

`docker.container.sweep` removes by ID every stopped container whose name starts with `prefix` and that carries `label` with a value other than `keep`. A running one stays. Docker keeps a stopped container's environment, so `analytics.update` removes the one-shots of earlier Operations.

`docker.container.owned.read` lists the containers whose name starts with `prefix` and that carry `label`; `owner` is the label's value. It reads only, outside the journal.

`sealed` carries the container's environment as a box sealed to the Node's [database recipient key](#the-database-recipient-key), bound to the exact signed order as a database credential is: it opens to `{"binding", "secret": {"environment": {"KEY": "value"}}}`. The executor opens it before the primitive runs; the values reach Docker only as the create request's `Env`, and never a log, an error or the receipt. A box that does not open fails `database.credential_invalid`.

#### docker.container.read

`docker.container.read` reads one container by its exact name and changes nothing. It takes `name`, `timeout_seconds` (1 to 600) and optionally `socket` and `replay: "first"`, with the checks above; an unknown field or an explicit `null` fails `docker.input_invalid` before any request. It sends one `GET /containers/<name>/json` within `timeout_seconds`, parsed as a parity read, so an inspect of any size up to 256 MiB is read.

It answers `{"id", "started_at", "status", "image"}`: the container's `Id`, `State.StartedAt`, `State.Status` and `Config.Image`. Any failure is `docker.container_missing`: a 404, a failed or late request, an answer for another `Name`, or a [run it cannot use](#a-usable-run). That is the container read of `process.read_instance`, which failed `process.container_missing` for any failure of its `docker container inspect`.

##### A usable run

`docker.container.read` and every read of a parity restart read a run as the old action's `docker container inspect --format '{{.Name}} {{.Id}} {{.State.StartedAt}} {{.State.Status}} {{.Config.Image}}'` did, which needed exactly five whitespace-separated fields. A run is unusable without `State` or `Config`, or when `Id`, `State.StartedAt`, `State.Status` or `Config.Image` is missing, `null`, empty or holds whitespace; a field of another type fails the decode, as in the Docker client. `docker.container.ensure` reads no `StartedAt`, whatever its type.

As the Docker client of `docker container inspect`, any 2xx or 3xx answer carries the inspect, a redirect included, since the client uses a GET's last answer. A 204 or a 304 has no body, so it fails; so do a 4xx, a 5xx and a body that is not JSON. The rules were checked against the CLI of Docker 29.1.3 on a fake socket and its client's `CheckRedirect` and `checkResponseErr`. It is a read-only action: no journal record, no target lock, and the signed-read path as well as an Operation step.

With `"replay": "first"` (feature `docker.container.read_replay`) the journal keeps its first answer for every later delivery of its order ([Journaled reads](#journaled-reads)).

With `presence`, `runtime: true` (feature `docker.container.read_runtime`) adds `runtime` `{"running", "pid", "restart_count"}` from the same inspect: `State.Running`, `State.Pid` (0 without a process) and `RestartCount`. A running container without a process fails. The base inventory reads it for each services container.

`labels` (feature `docker.container.read_membership`) is the list of label names to return. An order without it answers only `id`, `started_at`, `status` and `image`. An executor reports the feature. An older executor refuses the field, so a flow sends it only to a Node that reports it.

The list holds 0 to 32 names. Each name is 1 to 256 bytes, with no whitespace or control character, and no name is repeated. Any other shape fails `docker.input_invalid` before any request. An explicit `null` fails the same way. A positional order has no slot for `labels`, and an added element is still refused.

With `labels`, the same inspect also answers `labels` and `networks`. `labels` holds each named label the container has, and no other. A named label that is missing or `null` is left out. `networks` is the network names the container is attached to, sorted by name. No attachment answers `[]`.

Nothing else from the inspect is copied. Environment, other labels, addresses and the remaining fields stay out of the result. They also stay out of a failure's detail, which is the only line the executor logs. A `Labels` value that is not an object, a named label that is not a string, or a `Networks` value that is not an object fails `docker.container_missing`.

With `labels`, the answer must fit one reply. Its JSON string encoding, escapes included, is at most 60 KiB (`relay::MAX_OUTPUT_BYTES`: the relay's 64 KiB reply bound less 4 KiB for the reply's other fields). A larger answer fails `docker.output_too_large` and returns none of the label values or network names.

`replay: "first"` journals that answer, including `labels` and `networks` when the order names `labels`. A later delivery returns the recorded answer and does not inspect again. The two fields may be set together. Without `labels`, a replay still answers the four fields above.

The read still meets the [five conditions](#what-a-primitive-may-be). It reads one container and changes nothing. The order sends the name and the label names. The request stays the one fixed inspect.

#### Fenced container removal

Send `presence: true` to `docker.container.read` for an authoritative presence check. Docker HTTP 404 returns JSON `null`. HTTP 200 must identify the exact name and return its full container ID. The order can include `labels` for ownership checks and `replay: "first"` to keep the first observation across retries.

Send that full ID as `expected_id` on an `absent` order to `docker.container.ensure`. The executor requires the name to resolve to that ID before deletion, deletes by ID, and retains volumes. Success requires Docker HTTP 404 for both the ID and the name. An explicit `expected_id: null` checks name absence without deleting a container. A different container at the name fails with `docker.container_id_mismatch`. A container still present at either selector after the removal check fails with `docker.readback_mismatch`.

With `docker.container.stop_expected`, a `stopped` order also takes a full `expected_id`: the executor stops the container only when the name resolves to that ID, so one order never stops a later run. A missing container fails `docker.container_missing`; another run at the name fails `docker.container_id_mismatch` and is left as it is. `process.create` stops a new stopped container this way, by the ID its create answered.

#### Restart parity

`"parity": true` keeps the container restart of `process.restart`. An executor with the docker family reports the `docker.container.restart_parity` feature; agent `0.46.0` and earlier do not, and refuse the field, so a flow that replaces that action sends a parity order only to a Node that reports it.

An order with a `parity` field, whatever its value, is a parity restart, and needs `parity: true`. It takes `name`, optional `image`, `expect` (`{"id", "started_at"}`, both non-empty without whitespace), `timeout_seconds` and `restart_seconds` (each 1 to 600), and optionally `socket`. It has no `stop_seconds` field: one present fails `docker.input_invalid`, whatever its value. An explicit `null` for any field fails `docker.input_invalid` too. An order without `parity` keeps the fields and answers above, so `image`, `expect` and `restart_seconds` are unknown fields there.

`expect` is the run the order may replace, as `docker.container.read` answered it. A run is `<Id>@<StartedAt>`. `image` is only compared, never sent to Docker. Each read has its own limit of `timeout_seconds` and the restart request its own of `restart_seconds`, as the old action ran each `docker container inspect` under `timeout 20` and `docker container restart` under `timeout 60`. No deadline spans the order. Each read is a parity read and keeps only `Id`, `Name`, `State.Status`, `State.StartedAt` and `Config.Image`.

With `docker.container.restart_by_id`, omit `image` and pass the full container ID in `expect.id`. The executor posts the restart by that ID and verifies it again at read-back. A replacement at the name fails `docker.container_id_mismatch`.

| Step | Request | Failure |
| --- | --- | --- |
| First read | `GET /containers/<name>/json` | `docker.container_missing` for a 404, a failed or late request, another `Name`, or an [unusable run](#a-usable-run), before any note or restart |
| Decide | none: a note (recovered order) answers `recovered`; otherwise a run other than `expect` answers `already` and records and sends nothing | |
| Record | the journal's `note`, synced, with the run's `Id` and `StartedAt` | `docker.record_failed` |
| Restart | `POST /containers/<name>/restart` by name, with no `t`; a 2xx or 3xx answer succeeds, [as for the Docker client](#a-restart-answer) | `docker.api_failed` for any other answer or a failed request, a timeout included |
| Settle | up to 30 reads, 1 s apart | `docker.readback_failed` for any failure of a read, an unusable run included, as the first read's |
| Verify | none | `docker.restart_unverified` when the last read still finds `expect`, `docker.restart_unresolved` for that after a note; then `docker.readback_mismatch` unless `State.Status` is `running`, then `docker.image_mismatch` unless `Config.Image` is `image` |

##### A restart answer

The restart sends no `t`, so Docker waits the container's own stop timeout, as `docker container restart` does. As the Docker client of that command, any 2xx or 3xx answer succeeds, whatever its body: a 200 with text or a 202 goes on to the settle. A 301, 302, 303, 307 or 308 with a `Location` is a redirect the client refuses for a POST, so it fails `docker.api_failed`. The same status without a `Location`, a 300 and a 304 succeed.

The settle reads again while the run is still `expect`, or a new run is `restarting` or `created`, and stops at the first new run that is ready or settled anywhere else. A new run is any other `<Id>@<StartedAt>`, another container of that name included; it is ready `running` with `image`. A new run that settles `exited` fails `docker.readback_mismatch` at once, never at the deadline. `already` settles the same way, so the found run must be ready too, and its answer names that run.

The auto-remove refusal does not apply: a parity restart restarts such a container, as the old action did. A stopped or `created` container starts, as `docker container restart` starts it. The answer is `{"restarted", "id", "started_at"}` of the new run, `restarted` being `now`, `already` or `recovered`.

| On the Node | What it does | `restarted` |
| --- | --- | --- |
| No note, and the run is `expect` | Records the run, restarts it, settles | `now` |
| No note, and another run | Neither records nor restarts; settles | `already` |
| A note | Never restarts again, whatever the run; settles | `recovered`, or `docker.restart_unresolved` |

Unlike a restart without `parity`, an order the journal handed back for recovery without a note restarts: it died before its note, so before any restart, as the old action restarted when it found no attempt file. A resend whose `done` record exists gets the journal's stored result, as for every fenced action.

They meet the [five conditions](#what-a-primitive-may-be). Each acts on one Docker container. They hold no Orbit name or path: the only fixed path is the Docker default socket, and the restart's record is in the executor's journal. The order sends the container name, a parity order the budget of each request, and a parity restart the run it may replace. A caller can supply an image check or fence the change by the full container ID.

`docker.container.ensure` reads back the desired state and answers 0 changes on a repeat; the restart is bound to its order, as the rule allows; the read changes nothing. The input is typed and carries no command; the Rust code fixes every request.

An executor reports `docker.container.ensure` and `docker.container.restart` in its actions from agent 0.42.0, and `docker.container.read` from the next agent release, so the Gateway admits a flow that uses them only on Nodes that report them. It reports `docker.image.ensure` and `docker.volume.ensure` with the other actions of the family.

#### docker.image.ensure

`docker.image.ensure` converges one image to the digest the order names. `present` pulls that digest when it is not already local. `absent` removes that image. `name` is the repository, with an optional registry host and port, and no tag, digest, `..` or `//`. `digest` is `sha256:` and 64 lower-case hex digits. `socket` and `timeout_seconds` follow the checks above. An unknown field fails `docker.input_invalid` before any request.

| Found | Ordered | Change |
| --- | --- | --- |
| The digest is the image id, or a `RepoDigests` entry ending in `@` and that digest | `present` | Nothing. A repeat pulls nothing. The answer is 0 |
| Missing, or another digest | `present` | `POST /images/create?fromImage=<name>&tag=<digest>`. One change |
| The pull answers HTTP other than 200, an empty stream, or a JSON object with `error` | `present` | `docker.pull_failed` with detail `the pull failed`, and the registry text is omitted |
| Missing | `absent` | Nothing. A repeat is 0 |
| The named digest | `absent` | Refuses `docker.image_in_use` when any container's image id matches, stopped ones included, or Docker answers 409. Otherwise deletes that reference |
| An inspect that is not that digest | `absent` | `docker.api_failed`. It does not delete |
| Not the digest after a pull, or still there after a delete | either | `docker.readback_mismatch` |

The pull is one HTTP/1.0 request. Docker's stream of JSON objects is read up to the inspect limit. The primitive does not follow a chunked body. An `error` object fails `docker.pull_failed` with the detail `the pull failed`. The registry text stays out of the log and the receipt.

It meets the [five conditions](#what-a-primitive-may-be). It acts on one image. It holds no Orbit name or path: the only fixed path is the Docker default socket. The order sends the repository and the digest. It reads the image, pulls or removes only a difference, reads it back, and answers 0 on a repeat. The input is typed and carries no command.

#### Configured Docker containers and dedicated volumes

The fenced `docker.volume.dedicated` order takes a `name` and exact ownership `labels`. It verifies that the volume is unused and that Docker reports the default local driver with no driver options. The mountpoint must match the volume's data directory under Docker's reported data root.

The fenced `docker.container.configured.create` order takes the container `name`, digest-pinned `image`, `command`, `working_directory`, dedicated `volume` identity, `volume_target`, TCP `ports`, `labels` and `health_command`. The process starts at a vacant name with private IPv4 bindings and the `unless-stopped` restart policy. The receipt gives the immutable container ID and the exact start timestamp.

For managed Database Servers, `docker.container.configured_database` advertises the volume and run ownership checks, safe retry, and sealed startup environment of `docker.container.configured.create`. The executor starts SQL with the sealed environment only when its volume needs initialization. After a successful `database.admin.login.read`, the same action can replace the exact initialized run with one that has no startup password. The Docker daemon can expose the first container’s environment to privileged inspection until replacement. Passwords stay out of Process records, labels, and receipts.

`valkey.acl_file.ensure` writes the recorded hashed ACL atomically on the owned volume. On an attested running server it uses `ACL LOAD` when the managed file can load live. A configuration that cannot load it live uses a restart of the same attested run. A separate endpoint probe verifies passwordless access and the sealed admin login.

The fenced `docker.container.configured.health` order takes that same `profile` plus `id` and `started_at`. It checks the image, command, working directory, volume, labels, bindings, restart policy and probe before accepting Docker's healthy report for the exact run. The health wait has a 60-second budget.

#### docker.promtool.validate

`docker.promtool.validate` takes the disposable container `name`, a local digest-pinned `image`, the absolute `path` of one regular configuration file, and `timeout_seconds`. It also accepts `socket`. The time budget must exceed five seconds to leave time for cleanup. The executor runs the image's fixed `/bin/promtool check config` command with the configuration mounted read-only and networking disabled.

The `docker.promtool.validate_rules` feature accepts an absolute regular file at `rules_path`. The validator mounts it read-only at `/etc/prometheus/rules.yml` so promtool checks the referenced alert rules.

A nonzero validator exit returns `docker.promtool_invalid_config`. The executor removes the disposable container and its anonymous volumes before returning the result. A repeat can reclaim a container labeled for the same operation reference. A name owned by another operation returns `docker.promtool_name_in_use`.

#### docker.volume.ensure

`docker.volume.ensure` converges one named Docker volume. The order decides retention with `state`: `present` keeps the volume, and `absent` removes it. `name` is one volume name, in the same shape as a container name. `socket` and `timeout_seconds` follow the checks above. An unknown field fails `docker.input_invalid` before any request. The driver is `local`, fixed in Rust. The order sends no driver or command.

`labels` is the ownership map, one to 32 entries. Each key and each value is a non-empty string of at most 256 bytes, with no space or control character. Any other map fails `docker.input_invalid` before a request. Create writes the map onto the new volume. An existing volume matches when every named label is present with the same value. A label the order leaves out stays out of the comparison. A missing or different label refuses `docker.volume_label_mismatch` before any delete, and the volume's files stay.

| Found | Ordered | Change |
| --- | --- | --- |
| Missing | `present` | `POST /volumes/create` with that name, driver `local` and the order's labels, then a read-back. One change |
| The named volume whose labels match | `present` | Nothing. Its files stay. The answer is 0 |
| A volume whose `Name` is not the ordered name | `present` or `absent` | Refuses `docker.volume_unrelated`. It does not create or delete |
| The named volume whose labels differ | `present` or `absent` | Refuses `docker.volume_label_mismatch` before any delete. Its files stay |
| Missing | `absent` | Nothing. A repeat is 0 |
| `UsageData.RefCount` above 0, or any container mounts it, when the labels match | `absent` | Refuses `docker.volume_in_use` and does not delete |
| The named volume, unused, labels matching | `absent` | `DELETE /volumes/<name>`. A 409 is `docker.volume_in_use`. A 404 means it went meanwhile |
| Still present after a delete, or missing or differently labeled after a create | either | `docker.readback_mismatch` |

`RefCount` of -1 or 0 does not by itself mean the volume is free. The label check comes first: a volume whose labels differ is refused and no container list or delete runs. When the labels match, a `GET /containers/json?all=1` filtered to that volume name answers whether a container mounts it, and only then may a delete run. A kept volume is read again and left as it is. A created or deleted volume is read back by the same name, and a created one must show the order's labels.

It meets the [five conditions](#what-a-primitive-may-be). It acts on one Docker volume. It holds no Orbit name or path: the only fixed path is the Docker default socket, and the driver is fixed in Rust. The order sends the volume name, the labels that mark it, and whether it should remain. The label keys and values come from the order. It reads the volume, creates a missing one with those labels or deletes an unused one whose labels match, reads it back, and answers 0 on a repeat. The input is typed and carries no command.

#### docker.volume.read

`docker.volume.read` takes `name`, the expected `labels`, `timeout_seconds` and optional `socket`, with the same input checks as `docker.volume.ensure`. Docker HTTP 404 returns JSON `null`. A successful match returns `{name, labels}` with only the ordered labels. A different name or a label mismatch returns the same error as `docker.volume.ensure`. The action sends only an inspect request.

#### Features of the docker family

An executor with the `docker` family reports these features (`orbit_executor_docker::features`; [Features](#features)). One row per feature, in the report's order.

| Feature | Action | Input it admits |
| --- | --- | --- |
| `docker.container.parity` | `docker.container.ensure` | `parity` and its `image` |
| `docker.container.restart_parity` | `docker.container.restart` | `parity` and its `image`, `expect` and `restart_seconds` |
| `docker.container.read_replay` | `docker.container.read` | `replay: "first"` |
| `docker.container.create` | `docker.container.ensure` | `create`, and with it `image`, `mounts` and `env` |
| `docker.container.expected_id` | `docker.container.ensure` | `expected_id` on an `absent` order |
| `docker.container.stop_expected` | `docker.container.ensure` | `expected_id` on a `stopped` order: stop only that run |
| `docker.container.read_presence` | `docker.container.read` | `presence: true` for an authoritative presence check |
| `docker.container.read_owner_labels` | `docker.container.read` | `owner_labels` requires matching label values and returns the immutable container ID. Docker 404 returns absence. |
| `docker.container.read_membership` | `docker.container.read` | `labels`: the names to return, and with them the container's networks |
| `docker.volume.ensure_unlabelled` | `docker.volume.ensure` | `unlabelled: true` with `absent`: an older Orbit volume of the exact name without the order's labels |
| `docker.container.read_runtime` | `docker.container.read` | `runtime: true` with `presence`: whether the run runs, its main process ID and its restart count |

### The instance family

The `instance` family (enabled on `app-dev`) executes clone lifecycle steps from Gateway-rendered inputs with no delivered scripts:

| Primitive | Work |
| --- | --- |
| `instance.clone` | Creates the network ACL, copies the default seed snapshot, attaches NIC filters and T3 proxy, and adds UFW route rules |
| `instance.fetch_branch` | Fetches the requested branch into `/var/lib/orbit/instance-repositories` using an HTTPS credential blob in a file of its own; with `seed` (feature `instance.fetch_seed`) it makes a missing mirror from the default's |
| `instance.prepare` | Removes inherited seed units on the stopped copy, assigns a fresh machine ID, and writes files (`files_blob`), JSON merges, symlinks and Orbit root CA / NSS trust; see below |
| `instance.start` | Verifies NIC guards, unshifts ID maps, boots the copy, configures hostname and `/etc/hosts`, and runs `/usr/local/libexec/orbit-app-user` |
| `instance.checkout` | Checks out the branch inside the copy, merges `.env` from the seed and Gateway render, and excludes `.env` in `info/exclude` |
| `instance.t3` | Starts T3, waits up to 30 seconds for readiness, registers the project, and returns sessions (plus optional reserved-clone pairing) sealed to `seal_to` |
| `instance.work_read` | Read-only [signed read](#signed-reads) of the copy's workspace Git state beyond its baseline, as `agent`; answers the reader's JSON. Sent only where [the composed read](/reference/gateway-engine#the-workspace-read) is not reported |

`instance.prepare` masks the guest network wait by linking `/etc/systemd/system/systemd-networkd-wait-online.service` to `/dev/null` on a stopped copy. This also covers seed snapshots made before the image mask was added.

`instance.prepare` writes a link only when it is missing or names another file, compared by the resolved target, and a failed inspection fails the order. It takes no agent folder: an order that names one is refused (`instance.prepare_input_invalid`), because a clone inherits the folder from its seed ([Agent instructions](/reference/development-containers#agent-instructions)).

[`tasks.sync`](/reference/gateway-engine#taskssync) composes the git family, `file.ensure` and `account.read` for the import and cleanup that `instance.sync_base` and `instance.clear_base` held; both actions are deleted.

When `instance.t3` receives `pairing` (`{label, scopes}`) on an executor advertising `instance.t3_pairing` in `features`, it requests `POST /api/auth/pairing-token` using the Gateway session and seals T3's reply beside the sessions. A refused or unreachable pairing link never fails the step.

#### Features of the instance family

An executor with the `instance` family reports these features (`orbit_executor_instance::features`; [Features](#features)). One row per feature, in the report's order.

| Feature | Action | Input it admits |
| --- | --- | --- |
| `instance.t3_pairing` | `instance.t3` | The reserved clone's pairing link in the `t3` step ([Conn](/reference/conn)) |
| `instance.fetch_seed` | `instance.fetch_branch` | `seed`: the branch fetch of a copy sync from its seed ([Gateway engine](/reference/gateway-engine)) |

### The process family

The Node-owned Process receipt plan uses one signed ensure order for start or stop. A restart binds the unit invocation or both Docker run fields from its recorded read. The worker reuses the same step identity for a resend. [Gateway engine](/reference/gateway-engine#process-lifecycle-receipt-plans)

The `process` family holds `process.environment.prune`. Its four previous actions, `process.ensure_state`, `process.read_instance`, `process.restart` and `schedule.ensure_timer`, predated the catalogue and are deleted (ADR 0271 row 5). A unit's start and stop and the Node timer of [`schedule.enable`](/reference/gateway-engine#scheduleenable) compose the strict `systemd.unit.ensure`, and a container's start and stop the parity `docker.container.ensure`. A [restart](/reference/gateway-engine#processrestart) composes `systemd.unit.read` and the parity `systemd.unit.restart` for a unit, and `docker.container.read` and the parity `docker.container.restart` for a container. A step an Operation bound to a deleted action fails at `Engine::retire` with a code that action gave, so its public failure reads as before.

App-dev enables the family through `NodeExecutorInput::RoleFamilies`. The prune order targets the Node. Input has a positive integer `process_id` and an optional `keep_digest`, a lowercase 64-digit hexadecimal digest without the `.env` suffix.

The executor opens `/etc/orbit/processes/<id>` without following symlinks. It checks every immediate entry before removing anything. Environment files must be root-owned regular files with mode `0600` and a filename of 64 lowercase hexadecimal digits and `.env`. Orbit accepts both keyed HMAC names and older SHA-256 names by shape. A systemd owner marker, when present, must name this Process. Docker files from the older writer have no marker.

The executor also removes root-owned regular files left by the sealed environment writer with the exact scratch name `.entry.partial-<pid>-<nanos:08x><counter:04x>`. Prune takes the same directory lock as the writer. An unexpected entry fails with `process.env_entry_invalid`. With `keep_digest`, it leaves the named environment file and the directory. With the digest omitted, it removes every matching file and the empty directory. An absent directory is already pruned.

The receipt contains `removed_files` (including scratch files) and `removed_directory`. Filenames and file contents stay on the Node. This action is a named exception to the explicit path rule because the shared order accepts a Process ID for the one fixed environment namespace.

#### Features of the process family

An executor with the `process` family reports no feature ([Features](#features)). A feature it gains is one row of this table.

| Feature | Action | Input it admits |
| --- | --- | --- |

### Signed reads

A read-only action (today `instance.work_read`, `http.probe`, `file.read`, `account.read`, `machine.boot.read`, `cgroup.busy.read`, `tcp.connect.read`, `tcp.listen.read`, `user.tty.read`, `nft.counter.read`, `git.worktree.read`, `git.history.read`, `git.export.scan`, `incus.instance.read`, `incus.volume.list`, `systemd.unit.read` and `docker.container.read`) needs no Operation, stream or receipt.

When the Node enables such an action, the executor also subscribes to `orbit.node.<id>.reads` on core NATS. The Gateway sends one signed order there as a request (`ExecutorOrderSigner::signRead`: `operation` `read:<target>`, expiry the request's remaining budget, at most 4 s) and waits for the reply. The executor checks the order exactly as it checks every order, fetches the content it names, runs it and answers its result line as the reply. It answers no other action there, and no [journaled read](#journaled-reads), so a change always takes the durable order stream.

A copy that does not run is `asleep` or `stopped` by the Node's asleep marker, and is never woken. A read writes no journal record, waits for no target lock and stores no result: a lost reply is read again with a fresh nonce, and the second read is fresh. The nonce map still refuses the same order twice, and an order that expired before it ran answers `executor.order_expired`.

The journal for a signed mutation belongs to the Node that received the order. The Gateway looks up the operation identity, action and target on that Node when recovering a [receipt-bound step](/reference/gateway-engine#receipt-bound-tool-and-router-plans).

The Gateway's whole read ends 4 s after it starts. The capability lookup (at most 1 s), the content publication and each send run on a connection of their own (`DeadlineRequest`). Its connect, the server's greeting, the handshake and the request all end by that deadline, and a reply after it is dropped. A request that never went out whole, that the server refuses (`-ERR`) or that nobody subscribes to is a failure to send. A connection that closes after the order went out, or a missing content acknowledgement, counts as a lost reply.

`instance.work_read` takes `{project, name, default?, budget_ms, state?}`. The name must be the target's own container, and `budget_ms` is the Node's budget (1 ms to 10 s, 2 s from the Gateway). `state` names content `{baseline, published}` by its hash, because a baseline may list 2,000 untracked files. Every Git call is the fixed reader of [workspace work state](/reference/development-containers#workspace-work-state), built in Rust as argv: `incus exec` … `runuser -u agent` … `git -c core.fsmonitor=false -c core.hooksPath=/dev/null --no-optional-locks`.

The calls, their environment and their overrides are exactly the SSH reader's, so both answer alike, submodules and filters included. Like the SSH reader, Git applies the workspace's own configuration and attributes, so configured `clean`, `smudge` and `process` filters run as `agent`, exactly as on the SSH path. Git writes no index, lock or ref. It runs no hook, writes no index and changes no ownership. The Node kills each command, with its whole process group, at the deadline to the millisecond. The read ends by `budget_ms` and by the order's expiry less 0.5 s, and the Node fetches its content within the order's life.

### Journaled reads

`systemd.unit.read` and `docker.container.read` take an optional `"replay": "first"`. Only that string opts in: `null`, `{"first": null}`, a list or any other value fails `host.input_invalid` or `docker.input_invalid` before any call, and `Action::replay` reads the order by the same rule. An executor with the host family reports the `systemd.unit.read_replay` feature, and one with the docker family `docker.container.read_replay`. Agent `0.47.0` refuses the field, so the Gateway sends it only to a Node that reports the feature. The read runs the same calls and answers the same.

With it, the order is journaled as the deleted `process.read_instance` was (`Action::replay` answers `Replay::First`): a `seen` record, an `open` record, and a `done` record that holds the first answer under the order's Operation, action and target, whether that answer is a run or a failure.

The answer goes back only once its `done` record is written and synced to disk, so a power loss never drops an answer that went out. When that record cannot be written, the order is refused `journal_write_failed` and no answer is kept. Only a read that ran is a first answer. An order can expire before it runs, while it waits for the target lock or because a crash left only its `seen` record. That expiry settles nothing, and a fresh order for the step reads.

A later delivery gets the recorded answer in two windows, across executor restarts and reboots.

The first window is the same order while it is valid. A resend with the same nonce before the order's expiry is refused `replayed_nonce`, with the answer as `first`. After the expiry, the order check refuses the resend, as it refuses every expired order.

The second window is a fresh signed order for the same step. It has a new nonce and the same Operation, action and target. It gets the answer with `"repeat": true` for as long as the journal keeps `done` records, 24 hours.

A read that saw run A answers A after B replaced the run, and a failed read never replays as a success. An `open` read without `done` runs once at startup, and that answer becomes the order's first, since none went back before it. A plain read of the same step stays apart: a resend of its own nonce is refused `replayed_nonce` without a `first`, as it was before, even when a journaled read of the step stored an answer.

The record stays small. An answer whose encoded outcome is over 4 KiB (`MAX_FIRST_ANSWER_BYTES`) is journaled and answered as `executor.answer_too_large`; the read of a run is a few short fields, and a failure keeps only its code. The signed-read path refuses a journaled read (`executor.not_a_read`): its `operation` `read:<target>` is the same for every read of the target, so the order takes the durable order stream as an Operation's step. Without `replay`, a read is unchanged: outside the journal and the target lock, and a resend is a fresh read.

The option keeps the reads within the [five conditions](#what-a-primitive-may-be). Each still reads one unit or one container and holds no Orbit name. It takes one more typed value from the order and changes nothing. The answer is kept in the executor's own journal, which every order already uses.

## Router network reads

The router profile of `node.base_inventory` reads three things over netlink, with no program run: the `nf_tables` ruleset, the `orbit` link and the `orbit` WireGuard device. The code sits beside the netlink module of the firewall crate.

`nft.ruleset.read` dumps every table, chain, rule, set, stateful object and flowtable of every family, and the elements of each set. It answers one SHA-256 over a canonical form. The form leaves out what changes while the ruleset stays the same:

- handles, use counts, positions and transaction ids;
- counter and `last` state, and a quota's consumed bytes;
- set element expiry, and the owner's port id;
- the elements of timeout and dynamic sets, which the kernel adds and expires with traffic.

Objects sort by kind, family, table and name. Rules keep their order inside their chain, so a reordered chain gives a new digest.

`network.link.read` answers one link's kind, MTU and administrative state, its addresses, and the routes whose output interface is the link in every routing table. Numbers stay numbers: `table`, `scope`, `protocol` and `kind` are the kernel's values.

`wireguard.device.read` answers the device's public key, listen port and firewall mark, and each peer's allowed IPs, keepalive and endpoint. The kernel sends the device's private key and each peer's preshared key in the same answer. The parser reads each payload in place and never copies either key. Every copy of the dump, the receive buffer and each message's payload, is zeroed when it drops, also when the read fails.

## Remove an authorized key

With `state: "absent"` (feature `ssh.authorized_key.ensure_absent`), `ssh.authorized_key.ensure` removes Orbit's key from the file. It removes every line that holds the key, also a line behind an options prefix such as `from="…",no-pty`. It keeps every other byte, the owner and the mode. It answers how many lines it removed, so a repeat answers 0. A missing file holds no key and answers 0. `node.remove` revokes the Gateway's and the Swamp Node's keys this way.

## Network observation

Build a temporary network path with a namespace pin, a veth pair and a route. Each action verifies its own resource identity.

### Namespace pin

`netns.ensure` takes an absolute pin `path`, a 64-digit lowercase hexadecimal `owner` and `state` (`present` or `absent`). The pin's parent directory must be protected and root-owned. The action returns `state` and, for a present pin, the namespace's `device` and `inode`.

Supply those fields in `from` to require the same namespace on a later order. A foreign owner or a changed pin returns `netns.conflict`. Removal unmounts the pin and removes its private directory. Orders sharing a protected parent run one at a time. An overlapping writer receives `netns.busy`, and the lock is released when the active order returns.

### Veth pair

`veth.pair.ensure` takes `host` and `peer` interface names, `state` and an optional `from` with `host_ifindex` and `peer_ifindex`. The `bridge` has `interface`, IPv4 `address` and `ifindex`. The `namespace` has `path`, `owner`, `device` and `inode`.

The kernel creates both endpoints with owner-derived MAC addresses in one request. A retry verifies those MACs and the reciprocal indexes before finishing the aliases and bridge attachment. A foreign endpoint or a mismatched `from` returns `veth.pair_conflict`.

The action returns `state` and both endpoint indexes when present. Keep the namespace pinned until removal confirms that both endpoints are absent.

### IPv4 route

`ipv4.route.ensure` takes `owner`, `state`, `target` and either `destination` or `gateway`. The target kind is `bridge` or `namespace_veth`. A destination selects a direct /32 route in the main table. A gateway selects an on-link default route and requires a pinned veth.

The response contains `state`, the CIDR `destination` and the route `metric`.

### Local HTTP observation

`http.local_bearer.read` takes a local IPv4 `destination`, an origin-relative `path`, a `credential_path` and `budget_ms` up to 15 seconds. It sends one empty POST from `127.0.0.1` over loopback and returns `{"status"}`.

The token comes from a root-owned mode-0600 file and must be 64 lowercase hexadecimal digits. The action follows no redirects and keeps the token out of orders, command lines and replies.

## The observer pass-through

`ExecutorOrderSigner` signs socket orders with a 5-second expiry (8 seconds for engine orders), and `ExecutorOrderPublisher` publishes them as `executor-order` on `presence-node.{id}` via Reverb.

`orbit-agent` treats `executor-order` as opaque bytes: it enforces the 4 KB size cap and 64 in-flight limit, forwards bytes to `/run/orbit-executor.sock`, reads replies for up to 10 seconds and 64 KB, and emits each line as `client-executor-result` on `presence-node.{id}` over `TCP_NODELAY`.

## Journal and recovery

The executor appends JSON records to `/var/lib/orbit/executor/journal`: `seen` on acceptance, `open` before execution, `note` when an open order's action records what it found before it changes its resource (`docker.container.restart`), and `done` after completion (orders that expire while waiting for a target lock record `executor.order_expired` without acting). A background syncer fsyncs once per second and compacts live records (active nonces, open orders, and 24 hours of done records) every 10 minutes or 10,000 writes.

At startup, the executor creates the `journal.accepts` marker, marks any `seen`-without-`open` order as `executor.order_expired`, and replays any `open`-without-`done` order under its target lock before accepting new work on that target, with the `note` its earlier execution wrote.

An `open`-without-`done` `conn.guest_session.issue`, `conn.session.issue` or `conn.pairing.issue` is never replayed: it may have made its item. Recovery records `conn.issue_outcome_unknown` for it instead ([The Conn Server primitives](#the-conn-server-primitives)).

The fenced actions are every write of [`instance.destroy`](/reference/gateway-engine#instancedestroy)'s removal, `discard`, `instance.fetch_branch`, the fenced steps of `tasks.sync`, and the Route update's steps. For each, an order that expires before taking the target lock never settles the step. Its result goes back only after its `done` record is durable. A terminal receipt is sent only after the executor appends its `done` record. It retains a terminal refusal, such as `incus.volume_in_use`, just like a success. After a lost receipt, a fresh order for the same step returns that stored result without repeating the change, as long as the order expires within the [journal's replay window](/reference/gateway-engine#instancedestroy).

### Repeated receipts of a copy sync

The same holds for the fenced steps of [`tasks.sync`](/reference/gateway-engine#taskssync). Their receipts are journaled. For example, a resend of `move` after a lost receipt repeats the stored ref answer without moving the ref again. Its reads are fresh on every send.

A signed removal failure can include `detail`, a redacted diagnostic of at most 4 KiB. The executor keeps it with the result so a repeat or a restart does not discard the diagnostic. The Gateway redacts it again against the Instance's stored environment values before recording it for operators.

## The listener and the hand-off

The Gateway's [agent view subscriber](/reference/node-agent#gateway-view) receives `client-executor-result` on `presence-node.{id}`:

1. Verifies Reverb stamped `user_id` as `agent.{id}` and validates the payload shape and Operation ownership.
2. Records the first valid action result (and receipt timestamp) on the Operation in SQLite via a conditional `UPDATE`.
3. Logs deterministic refusals and records a failed Activity (`executor.order_check_failed`) for the Problem collector.
4. Pushes the verified wire line to Valkey list `executor:op:<operation>` (60-second TTL) for `ExecutorResultWait`.

`ExecutorResultWait` uses short `BLPOP` calls (requiring Valkey `hz 100` for tight timeout accuracy) and falls back to polling the SQLite receipt within the caller's budget.

## The wake inside the request

When `ORBIT_EXECUTOR_WAKE_ENABLED` or `ORBIT_EXECUTOR_POWER_ENABLED` is enabled (or the Instance was frozen by the executor), a visitor request to a sleeping Instance admits or joins `instance.wake` under the Instance lock and holds the HTTP request within `ORBIT_VISIT_WAKE_WAIT_SECONDS` (default 30 seconds).

- **On success:** The Gateway returns HTTP `307` with `Location` set to the visitor's original path and query (`X-Forwarded-Uri`, sanitized to a local path). The browser retries the exact method and body against the awake app.
- **On failure or timeout:** The Gateway returns a plain-text HTTP `503` naming the error code (or explaining that the Instance is still waking). There is no progress page or polling script.

### Wake handoff recovery

Visitor requests never enqueue follow-up jobs synchronously. Committed signed wakes and notices are picked up every 5 seconds by `ReconcileExecutorWakes` on `operations-prompt` (processing up to 50 completion handoffs and 50 lifecycle hook handoffs per pass, with 60-second retry leases and local kernel locks preventing concurrent hook execution).

### Signed power delivery

The PHP signed wake path sends its order over the Node's WebSocket. If no receipt arrives by the 6-second completion deadline, the Gateway performs a read-only SSH read of `/var/lib/orbit/executor/journal`:

- A `done` record settles the Operation identically to a live receipt.
- No record after order expiry fails the Operation with `executor.publish_failed` or `executor.not_accepted` and frees its lock.
- A `seen` or `open` record schedules follow-up journal reads (1 s, then every 10 s after 30 s).
- An unreachable Node or unprovable journal marks the Operation `interrupted` (`executor.result_unknown`), keeps the lock fenced, and retries every 10 s on the `operations` queue.

Fenced `instance.start`, `instance.deploy`, and Swamp wake recovery runs receive the same journal reads to release their lock once the run is confirmed over while keeping `interrupted` and `finished_at` ([Operations](/reference/operations)).

If a signed wake returns `instance.container_stopped`, the Operation hands off to the Swamp wake workflow to boot the container, using `sudo -n -u orbit-executor-relay /usr/local/libexec/orbit-executor relay` on the Node for local signed orders.

### Switching engines

Every frozen Instance remembers which engine froze it (`signed_power` on the sleep Operation), and wakes always use the engine that froze it. Switching therefore requires no drain:

1. Run `php artisan orbit:executor-parity` with both flags off and wake any `instance.frozen_unrecorded` Instances.
2. Enable `ORBIT_EXECUTOR_WAKE_ENABLED` and `ORBIT_EXECUTOR_POWER_ENABLED`.
3. To roll back the wake flags, turn both off. Instances frozen by the executor still wake through it.

## The proof Operation

`executor.proof` runs a no-op `proof.noop` diagnostic directly from the Gateway without Swamp. Operators with target Node access and Gateway authority can trigger one via `POST /api/v1/nodes/{node}/executor/proof` (empty body and query), which waits up to `ORBIT_EXECUTOR_WAIT_MS` and returns the terminal Operation with HTTP 200.

The Gateway records `executor.proof_not_accepted` when the no-op has a `done` result without an acceptance. The no-op and managed power proof both record `executor.proof_timeout` when the wait reaches its bound.

A leased proof fixture can select the private Rust worker for one no-op or one sleep. The fixture launcher sets `ORBIT_FIXTURE_EXECUTOR_PROOF_OWNER=rust` or `ORBIT_FIXTURE_EXECUTOR_POWER_PROOF_OWNER=rust` for the corresponding helper and supplies `ORBIT_RUST_ENGINE_SOCKET`. Signing, delivery and waiting still use the standard Gateway path.

## Proof key

Nested proof runs (`swamp/proof/node/converge.cases.yaml`) generate a throwaway Ed25519 key pair on the nested Gateway via `tools/swamp-proof-guest/executor-order.php` (`storage/app/private/executor-proof.key`, mode `0600`). The suite tests relay execution, order tampering, replay rejection, round-trip latency, and lost-result recovery.

Its `install` mode plans each proof batch's executor install. For each nested Node it answers what the nested Gateway's converge would install from its delivery (`NodeExecutorInput::intent`). The install pins the Gateway's own keys and the proof key's public half, and joins the machine bus with its guard as the converge does, so an engine order reaches the Node during a proof. The batch setup applies it with the converge's own `swamp/ansible/tasks/node-executor.yml` through `swamp/ansible/proof-executors.yml` ([the agent under test](/reference/verification-cases#the-agent-under-test)).

Its answer also names the bus: `engine` (whether the Gateway holds the engine key) and `url` (the bus URL each Node gets). The `bus` mode returns only that. The batch setup reads it first and fails when the engine runs without a URL, because the executors would then take no engine order.

## Rust sleep and discard

The Gateway signs `sleep` with the guest's Incus `project`, `name` and live `uuid`. The executor checks the identity before touching the guest. With a published Route, it checks that Caddy's loaded rule recognizes the asleep marker. It publishes the marker before freezing and saves every changed `memory.swap.max` limit in the cgroup subtree. Incus state changes use the local Unix socket.

The executor captures readable present and swapped pages, fsyncs the restore plan and reclaims memory. More than 32 MiB of anonymous memory after reclaim triggers a clean stop for an ordinary guest. A nested fleet resumes and reports failure, keeping its running state. The receipt gives the measured `frozen` or `stopped` outcome and reclaim counters.

### Executor journal read

The Gateway asks the owning Node for durable evidence when a published sleep step loses its receipt.

| Action | Target and input | Result |
| --- | --- | --- |
| `executor.journal.read` | The owning Node. Input names `operation`, `action`, `target`, `signed_ms` and `expires_ms` of the recorded order. | `receipt` with its exact result, `open`, `absent` or `unknown`. |

Sleep uses `<operation-id>:sleep` for its power order. Timer quiesce and cleanup use their own step identities. The signed read runs outside the journal and the target lock. The Gateway retries a missing response with a fresh nonce under one deadline.

Absence requires all three facts. The Node clock has passed expiry, the journal has no matching record and records accepts or the active executor started after expiry, and the order is still within the 24-hour retention window. A matching `seen` or `open` record keeps the order pending. On an unknown result the Gateway keeps the Instance hold and reads the journal again.

`discard` removes the saved plan and limits record after a stop or fresh boot. Containers frozen by the kernel while Incus reports them running refuse with `instance.container_frozen_unmanaged`.

### A fenced discard

`discard` refuses `instance.power_discard_failed` unless Incus reports the container stopped or absent. It is fenced, as a receipt-bound removal needs: an order that expires before the Instance's target lock settles nothing, and its answer goes back only after its `done` record. An executor reports `discard.fenced` from the release that fences it.

### The legacy helper's discard

With `"legacy": true` (feature `discard.legacy`), `discard` first runs the fixed call of the legacy Python helper that the deleted `instance.destroy` action ran: `timeout 60 systemd-run --unit=orbit-instance-power-<id> --wait --pipe --collect --quiet /usr/local/libexec/orbit-instance-power discard --instance <id>`. The helper's own unit serializes the call with a helper still at work. While that unit is loaded, the call starts again every 250 ms, 40 starts at most.

The helper must answer `{"outcome": "discarded"}`. Any other answer or failure refuses `instance.power_discard_failed` before this engine's state changes, and the executor logs the redacted error. The id is the order's target, a checked number. The order supplies nothing else, so the call stays inside the power family's [named exception](#primitives-that-span-more-than-one-file-or-call). An order without `legacy`, or with `false`, runs no helper, as before the feature; any other value refuses `instance.power_discard_failed`. `discard` keeps the folder `/var/lib/orbit/executor/power/<id>` itself; a removal flow removes it with `file.ensure`.

## Rust wake

Signed `wake` validates the container state (returning `instance.container_stopped` if stopped) and verifies plan bounds and live process identity via `pidfd_open` and start times. It faults non-resident pages back in parallel through the 32-thread restore pool (`process_madvise(MADV_WILLNEED)` when permitted plus `process_vm_readv`, capped at 2 seconds with a 250 ms grace). Finally, it unfreezes via Incus, restores exact cgroup swap limits, probes web port 8080 until an answer below 500 within `input.web.ready_seconds` (default 30 seconds), and removes the asleep marker.

A Wake admitted to the development Gateway's Rust worker keeps the decimal Operation identity on the signed order and journal entry. The Gateway can recover that receipt after a missed bus delivery and uses the same Operation to boot a guest that the executor found stopped.

| Result | Meaning |
| --- | --- |
| `done` | Container is running and answering, with all planned pages restored |
| `partial` (`instance.restore_deadline`, `instance.restore_stalled`, `instance.restore_read_failed`, `instance.restore_no_plan`, `instance.restore_plan_stale`, `instance.restore_plan_invalid`) | Container is running and answering, though memory pre-faulting was partial or skipped |
| `failed` (`instance.container_stopped`, `instance.container_start_failed`, `instance.container_frozen_unmanaged`, `instance.web_unready`, `instance.restore_readers_busy`) | Wake did not complete; asleep marker stays on `web_unready` |

### Process update

`process.update` uses the Docker Engine API and systemd D-Bus. Host actions operate on paths derived from the Process ID.

| Action | Input | Verification |
| --- | --- | --- |
| `docker.container.process.replace` | `image`, optional `environment_file`, and `definition` content references carrying the container spec, `owner_label` and `running` | Checks the old owner and ID before removal. Verifies image, command, environment, ports and mounts before start. |
| `docker.container.process.remove` | `name`, `owner_label`, `owner_value`, `timeout_seconds` | Removes the same owned ID by name and keeps its volumes. An absent container needs no change. |
| `systemd.unit.file.converge` | `unit`, `owner_line`, `activation_path`, optional `verified_revision` and `installation` containing `running`, `pending` and unit content references | Checks the live owner and revision. With an installation, publishes the unit and converges its boot policy and run. Without an installation, stops and retires it. |
| `file.sealed.digest.ensure` | `path`, `recipient_path`, `sealed` ciphertext content references | Opens the Node's sealed box and verifies a root-only file at the keyed digest name. |
| [`process.environment.prune`](#the-process-family) | `process_id`, optional `keep_digest` | Keeps the active digest and prunes the other environment files after runtime verification. |

The replace receipt includes the container ID and start time.
