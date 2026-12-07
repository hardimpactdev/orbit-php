---
title: "Instance removal"
description: "How Orbit removes development Instances, what --force changes, how owned Routes, Processes, Schedules, and databases are cleaned up, and how to unregister or restore a host checkout."
covers:
  - apps/gateway/app/Actions/{Instances/{ProjectDirectInstanceDestroyAction,StartInstanceDestroyAction,StartInstanceUnregisterAction},DatabaseConnections/PrepareOwnedDatabaseDestructionAction}.php
  - apps/gateway/app/Domain/Instances/{InstanceRemovalStatus.php,InstanceRemovalStep.php,InstanceCreationRecovery.php,DevelopmentInstanceDestroyProjection.php,InstanceDestroyWorktrees.php,ContainerInstanceDestroy.php,ContainerDestroyExecutionCopies.php,DirectInstanceDestroyIntent.php,InstanceRemovalKind.php,InstanceUnregisterProjection.php,RustInstanceUnregister.php,InstanceUnregisterCleanup.php,Removal/**,InstanceRemovalReaper.php}
  - apps/gateway/app/Console/Commands/ReapFailedInstanceRemovalsCommand.php
  - apps/gateway/app/{Http/Requests/Instances/RemoveInstanceRequest,Models/InstanceRemoval,Models/InstanceRemovalMember}.php
  - apps/gateway/database/migrations/{2026_12_03_000000_allow_cold_recipe_image_rebuilds,2027_03_01_000000_add_kind_to_instance_removals,2027_03_02_000000_allow_ci_only_proof_copy_removals,2027_03_04_000000_add_reaper_retries_to_instance_removals,2027_03_05_000000_add_start_refusal_to_instance_removals,2027_04_08_000000_allow_verified_commitless_instance_unregister}.php
  - apps/gateway-rust/swamp/instance/restore/fixture.php
  - apps/cli/app/Commands/Instances/{DestroyInstanceCommand,UnregisterInstanceCommand}.php
  - swamp/{workflows/workflow-operation-instance-destroy.yaml,ansible/instance-container-destroy.yml}
---

# Instance removal

`instance:destroy` removes a development Instance along with its Route, Processes, Schedules, owned databases, and checkout or container. Production Instances are not removable through `instance:destroy` or `instance:unregister` once managed on `app-prod` (both refuse with `operation.kind_unavailable`, even with `--force`; see [Production containers](/reference/production-containers#prepare-the-appprod-node)).

```bash
orbit instance:destroy <instance> [--yes] [--force] [--idempotency-key=KEY] [--json]
```

The CLI requires confirmation (`--yes` in JSON or noninteractive mode). `--force` allows discarding dirty or unpushed work on host checkouts and is required to destroy a non-default container Instance, but never bypasses worktree-dependent checks, replication-slot checks, or branch-mismatch checks. The API returns HTTP 202 with an Operation; reusing an `Idempotency-Key` recovers the same admission after a lost reply.

A completed removal publishes `instance.deleted` with the removed Instance ID. Applying the same terminal receipt again publishes no additional removal event. [Record events](/reference/events)

## Admission checks

Before stopping Schedules or recording a removal, Orbit runs a dry-run preflight across blockers, owned databases, Routes, and live host worktrees. A refusal leaves the Instance, Schedules, and Route untouched.

While a [Gateway engine run](/reference/gateway-engine#processstart-and-processstop) holds one of the Instance's Processes, the removal refuses `operation.target_busy` before it records anything.

- **Worktree dependents (`instance.worktree_dependents`, 409):** On host checkouts, Orbit checks for live worktrees pointing into the target's Git data (even with `--force`). Unreadable unrelated checkouts emit bounded `instance.checkout_unknown` warnings.
- **Open operations and migrations:** Active `instance:migrate` operations refuse with `instance.lifecycle_busy` (even with `--force`). Destroying a creating clone cancels the create and queues the destroy.
- **Container rules:** Container clones require `--force` (`instance.container_destroy_force_required`, 409). A `default` cannot be destroyed with active clones (`instance.default_has_copies`, 409) or outside the trial list.
- **Other blockers:** Open transfers (`instance.transfer_incomplete`), active clones (`instance.clone_in_progress`), attached Reverb routes (`websocket.route_in_use`), analytics tracking hosts (`analytics.tracking_hosts_exist`), unsafe checkout paths (`instance.checkout_path_unsafe`), unavailable hosts (`instance.host_unavailable`), and policy refusals (`instance.remove_refused`).

## Replication slots

PostgreSQL refuses to drop a database with a replication slot. Before removing an Instance that owns PostgreSQL databases, Orbit checks each Database server (5-second timeout, no retry, never skipped by `--force`):

- Any replication slot on a planned database (including test databases) refuses with HTTP 409 `instance.database_replication_slot` (`details.slots` lists them). Stop the consumer, drop the slot manually, and retry.
- An unreachable server or unreadable check refuses with HTTP 503 `instance.database_slots_unreadable`.

Physical slots do not belong to a database and never block removal. MySQL, Valkey, SQLite, and unowned attached databases skip this check.

## Native order

The [Gateway engine](/reference/gateway-engine#instancedestroy) can remove a forced, non-default development clone with no other teardown in its plan. It first withdraws the clone's private Routes with [route.destroy's engine steps](/reference/gateway-engine#routedestroy), without the DNS grace. Executor 0.56.0 checks the ownership comment when it reads the forwarding rule, then deletes by traffic tuple. Checking the comment again at deletion requires a published executor with that change and an updated Gateway pin. The Instance and its runtime remain recorded while the Node's removal receipt is missing. The same completion and retry rules apply after a receipt arrives.

While a task copy's [sync on the engine](/reference/gateway-engine#taskssync) holds the copy's Instance lock, removal of that copy, including the one `task:cancel` starts, refuses with HTTP 409 `operation.target_busy` until the sync ends.

Removal follows the [`instance:destroy` chart](/cli/instance/destroy):

1. **Schedules and work checks:** The CLI removes Schedule triggers during admission. For non-forced host checkouts, Orbit fetches origin and refuses dirty or unpushed work (ignoring Orbit-rendered `.env` and `.env.testing`). `gh_cli` Projects require `--force` on host checkouts.
2. **Route withdrawal:** Orbit withdraws the Route (including a sole `pending` or `failed` Route) without a DNS grace wait and releases the Route publication hold as soon as withdrawal succeeds (`route_withdrawn_at`).
3. **Processes and teardown:** Stops and removes Instance Processes, then runs Project teardown steps on host checkouts (skipped for containers).
4. **Containers and databases:** Force-stops the container, drops owned databases and Valkey users, deletes SQLite files, and deletes the container and inner volume.
5. **Cleanup and verification:** Removes hibernation, mail, executor, and Conn records, detaches tasks or CI places, verifies deletion, and deletes the Instance rows.

Default removals also delete [spare inner volumes](/reference/development-containers#spare-volumes) and `build-<volume>` builders. An open `instance.fleet` wait never blocks destroy or the reaper and is cancelled on admission.

A database held open by an external client fails with `database.in_use`, `database.server_admin_failed`, or `database.destroy_incomplete` without disconnecting the client.

## Retry and ownership

Run budgets are 60 seconds (host) or 600 seconds (container), plus up to 540 seconds for teardown, 330 seconds per withdrawn Route, and 180 seconds for databases.

When a task copy is destroyed, the Gateway deletes the rendered environment and the read credential for each of its publish operations from the execution vault.

A failed or cancelled removal keeps its intent and `removing` status. Start a fresh `instance:destroy` with a new idempotency key to converge; retries skip an already-completed Route withdrawal and treat already-deleted parts as done. Failed container steps on Swamp record up to 4 KiB of redacted stderr in `error.detail`. On the engine, the container's removal composes catalogue primitives, which keep their detail in the Node's log, so `error.detail` usually holds a fixed sentence ([Gateway engine](/reference/gateway-engine#instancedestroy)).

If Incus refuses to delete a container or inner volume whose underlying ZFS dataset is already missing, Orbit creates an empty placeholder dataset matching the recorded pool and name so Incus can delete the record (never running `zfs destroy`). If another dataset already occupies that name, Orbit refuses with `instance.removal_dataset_taken` for manual inspection.

### The removal reaper

Every 5 minutes, `orbit:instance-removal-reap` automatically retries `failed` `destroy` removals (not `unregister`, `abandoned`, `completed`, open transfers, or locked Instances) with backoff of 5 minutes, 15 minutes, 1 hour, and then every 6 hours. Disable it with `ORBIT_INSTANCE_REMOVAL_REAPER=false` in the Gateway `.env`.

If admission refuses a reaper retry, Orbit records `start_refusal` and reports `instance.removal_retry_refused` in Activity and Doctor (`instance.removal_retry_failed` for other errors). After 3 failed retries (or immediately for `instance.removal_dataset_taken` or missing saved intent `instance.removal_intent_missing`), Doctor reports `instance.removal_stuck` on the Instance. The reaper never retries `instance.removal_dataset_taken` or missing-intent removals.

## Available placements

`instance:destroy` supports development Instances on active `app-dev` Nodes and proof copies on `ci-runner` Nodes (including failed container defaults with no running create Operation). Owned SQLite, managed server databases, and registered external database records are supported.

## Processes and Schedules

The CLI removes native Schedule triggers during admission. A [Conn removal](/reference/conn#remove-an-instance) stops them when the committed Operation starts. The removal run stops and removes all Instance Processes before dropping databases and source. Database rows stay until the run succeeds.

## Keep unfinished transfer history

Removing an Instance clears its foreign key on closed transfer records so history is preserved. Any open transfer must finish or roll back before removal (`instance.transfer_incomplete`).

## Unregister a host checkout

[`instance:unregister`](/cli/instance/unregister) removes an Instance's Orbit records, Route, Processes, Schedules, and hibernation files while leaving the host checkout folder, Git data, `.env`, and SQLite files untouched on disk (`POST /api/v1/instances/{instance}/unregister`, MCP `instance-unregister`):

```bash
orbit instance:unregister [<instance>] [--yes] [--idempotency-key=KEY] [--json]
```

Orbit refuses with HTTP 409 for container Instances (`instance.unregister_container`) and Instances owning a Database server database (`instance.unregister_owned_database`), and with `operation.kind_unavailable` for production Instances. A failed removal locks its kind (`destroy` vs `unregister`); switching kinds returns `instance.removal_conflict`.

PHP reserves the database writer and checks the full removal inventory and every required executor action before recording the removal. Missing support returns HTTP 409 `instance.executor_unavailable`. Foreign runtime artifacts or an unverifiable saved removal return HTTP 409 `instance.removal_conflict`. An active legacy checkout can omit its starting commit when signed reads confirm its canonical directory and Git metadata.

Instance cron Schedules release their trigger, workflow and command reference in admission. The Rust worker withdraws each Node timer on its recorded host, then removes the checkout's owned Processes and hibernation files. Timer units and their legacy script and callback must carry the Schedule UUID. Only the matching boot link and observed files can go. Orbit refuses cleanup when a unit has its own drop-ins. Type-wide defaults such as LXC's `service.d/` are allowed. The worker lets a running timer service finish. Docker removal checks the Process labels and uses the exact observed container ID. See [Schedules](/reference/schedules#remove) and [Executor](/reference/executor).

Process environment files must match the keyed or legacy SHA-256 name for their contents and have root ownership and mode `0600`. For keyed systemd files, the Gateway verifies the contents through guarded sealed reads tied to the observed file revision. Docker files must also match the Process's rendered environment.

The Gateway deletes admitted records after all cleanup is confirmed. The checkout, account, sibling Instances and fire history stay. If a cleanup step fails, the Instance stays `removing`, and the saved removal keeps its original ID and immutable inventory. A separate progress field records completed groups and cron removals. Retry with a new idempotency key. The Gateway reads uncertain artifacts again and skips confirmed cleanup. Reusing an earlier key returns that key's Operation, including after deletion.

### Withdraw Routes

The removal admits exact primary, secondary, pending, failed and replacement Route IDs. It includes the workload, current and transition placements, Routers, Ingress and private DNS Nodes recorded for those Routes. A shared target or open publication refuses before a change.

The signed graph applies and reads back guarded Caddy, DNS and PHP-FPM revisions. It removes only leaf scopes no site uses. Explicit private DNS entries withdraw with their Routes. Names covered by a Node or Cluster TLD keep the inherited answer. Caddy reloads before PHP-FPM releases a departing pool socket. The executor withdraws the Route publisher’s exact UFW rules after the sites go. It keeps shared LAN and Ingress openings while a Route still uses them. A Node that cannot run the required UFW actions refuses before admission.

A new-key retry takes the same publication fences for unconfirmed Nodes. It renders from current records with the admitted Route IDs removed and checks the live before or after state before any write. The guarded write compares the observed digest under the Node lock. Verified Nodes stay complete. A sibling published between attempts remains in the current render.

Drain queued, running and unconfirmed Swamp unregisters before deploying the worker with Rust-only unregister. An already failed legacy removal can resume through Rust when its saved member, exact attached Routes and live revisions still match. The retry keeps the original removal UUID.

## Removal states and retained history

A removal record is `removing`, `failed`, `completed`, or `abandoned`. Completed removals delete their members; abandoned removals (created only by `instance:restore`) stamp `abandoned_at` on retained members and stay immutable.

## Restore a failed removal

[`instance:restore`](/cli/instance/restore) abandons a failed host-checkout `destroy` and brings the Instance and its Route back to `active` when no destructive step (source, container, Processes, teardown, or SQLite deletion) ran. It uses a 900-second run budget and holds the Instance and Route locks. A removal that records `instance.removal_incomplete` retains its progress so restore can tell which destructive steps ran.

Orbit refuses restore before changing anything (`instance.restore_unsupported`, `instance.restore_state_invalid`, `instance.restore_already_removed`, `instance.restore_busy`, `instance.restore_source_changed`) if the removal is still running, timed out unconfirmed, or targets a container or non-PostgreSQL server database. Restore is also refused if the removal had saved Schedules or SQLite files, lacks a single retiring Route, or if the checkout or Route changed.

During restore, Orbit verifies each owned PostgreSQL database exists and accepts connections (`instance.restore_database_closed` if still fenced), republishes the original Route ID and domain, clears matching fence journal rows, and atomically marks the removal `abandoned` and the Instance and Route `active`.
