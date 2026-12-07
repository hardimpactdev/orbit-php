---
title: "Gateway engine"
description: "How the Gateway runs an Operation kind as an event-driven state machine over NATS JetStream, including routing, steps, deadlines, and authentication."
covers:
  - apps/gateway/app/{Domain/Engine/**,Infrastructure/Engine/**,Domain/Firewall/FirewallEngineFlow.php,Domain/Routes/RouteEngineFlow.php,Domain/Processes/ProcessControlEngineFlow.php,Domain/Schedules/ScheduleEnableEngineFlow.php,Domain/Instances/{InstanceCreateEngineFlow,InstanceDestroyEngineFlow,InstanceFleetEngineFlow,InstanceFleetOperation,RustDevelopmentInstanceCreate,RustInstanceAdmission,RustInstanceSettlement,RustInstanceUnregister,InstanceUnregisterCleanup}.php,Domain/Tasks/TaskSyncEngineFlow.php}
  - apps/gateway/app/{Console/Commands/{EngineConsumeCommand.php,EngineSetupCommand.php,EngineKeysCommand.php},Http/Middleware/RouteRustFamily.php}
  - apps/gateway/database/migrations/{{2027_03_10_000000_create_operation_engine_steps_table,2027_03_21_000000_add_fleet_readiness_to_instance_runtimes,2027_04_03_000003_create_fleet_publication_leases}.php,{2027_04_02_00000{0_create_rust_firewall_notices,1_create_rust_firewall_starts},2027_04_03_000100_create_rust_cluster_router_unset_notices}.php}
  - apps/gateway-rust/{Cargo.toml,Cargo.lock,src/**/*.rs,src/*.rs}
  - apps/gateway-rust/swamp/{instance/{run_steps/fixture.php,complete/default-fixture.php},database/destroy/{fixture.py,evidence/signed-managed-pair.json},database/import/evidence/signed-managed-pair.json}
  - apps/agent/contract/fixtures/ufw-ensure-rule-input.json
  - swamp/ansible/tasks/gateway-nats.yml
---

# Gateway engine

The Gateway engine runs an Operation as a state machine inside the Gateway. Each step is a typed primitive that the [executor](/reference/executor) runs on its target Node, with NATS JetStream carrying orders, receipts, and engine events ([ADR 0271](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats)).

Operation kinds move off Swamp one at a time. The owner recorded on the Operation controls its transitions. A signed Wake that needs to boot the guest keeps the same Operation through the native boot.

The managed public Rust listener delegates signed executor traffic and PHP providers to the private `engine:worker` Unix socket. The worker holds the executor signing key and NATS credentials. The listener accepts HTTP requests from the FrankenPHP account and uses its own system account to access the mounted SQLite store and worker RPC socket. [Service accounts and sockets](/reference/gateway-recovery#start-the-rust-gateway)

## Credential admission deadline

The private worker has eight seconds for most credential admissions. Analytics disable has 12 seconds and scheduled Vault sync has 10 seconds. Conn requests carry their own cutoff. For a relayed request, the worker also honors any earlier cutoff from the PHP relay.

The worker checks the deadline while it holds SQLite's writer lock, before it starts the commit. If the deadline expires first, the worker rolls back staged rows and the route returns its unavailable response. A retry can use the same idempotency key. Once the worker starts the commit, callers wait for its result for up to 30 seconds beyond their admission budget, then return their usual unavailable response if the connection still stalls. A same-key retry of an admitted Operation returns the recorded Operation.

## Metrics exporter Operations

An exporter change with a Metrics Node uses a Rust receipt plan across the member and scraper. Disable holds the Metrics fence and any affected Caddy publication Node. PHP binds the plan before commit after signed live reads, and Rust sends the ordered executor steps over NATS. An executor that cannot take the plan gives `metrics.executor_unavailable` (409) before admission. [Exporter ownership and retries](/reference/metrics#exporter-selection)

A root exporter request with no Metrics assignment or unfinished role transition uses the preference-only plan. The PHP Gateway and Rust worker share the SQLite database and `ORBIT_RUST_ENGINE_SOCKET`. The worker confirms its plan support and the database file before PHP takes the SQLite writer. PHP rechecks eligibility under that writer.

PHP writes and reads back the preference and admits a queued Operation in one transaction. It freezes the pre-start deadline, binds the Rust owner and returns the queued 202 snapshot. The binding has zero engine steps. PHP publishes the start after commit and reconciles a lost start with the same JetStream message ID. Cancellation and expiry wake the worker through a separate deadline event.

The worker settles the stored readback. A cancel recorded before the deadline wins. At or after the deadline, an unsettled start times out. An early deadline wake leaves the start pending. Rust records the terminal state, next sequence and both private-channel notices in one transaction. The PHP subscriber acknowledges the delivery after the worker confirms it.


## The Schedule cron's inputs

PHP's `orbit:engine-consume` runs the native Schedule cron dispatcher whenever the Rust engine socket is set. At start it makes the [Schedule material key](/reference/gateway-recovery#the-schedule-material-key) in `ORBIT_HOME` if the Gateway never sealed a command, and logs a missing or refused key. A Node takes Schedule Runs only after its converge has enrolled its [transient recipient](/reference/executor#the-transient-recipient-key).

## Proving a started service stays up

Plans prove that a started or restarted service keeps running with a pair of `systemd.unit.read` steps with `stability: true` (`UnitStability`): the first captures `n_restarts`, the second waits 10 s (`delay_after`, `delay_ms`) and must read `active` with the same count (`expect_from`). For example, a service that exits at once while `Restart=` is set reads `active` right after its start. Node agent rekey, Transfer, Migrate and Fleet Rollout use the pair. Complete's own engine gives `check-unit-stable` a `stable_after` read with the same rule.

The dynamic Instance start and retained rollback planners use the same rule without engine fields: `instance/stability.rs` returns the next read (`not_before_ms` 10 s after its first read) or the result. Start pairs every unit it booted or restarted and the fleet tunnel; rollback pairs the retained web and running workers before the switch, and the restored live web and workers after a restore. A restored unit that restarts fails the rollback with `deployment.restore_unstable` and `restored: false`. Each admission writes a `stability` marker, so Operations admitted before the pair keep their single reads.

## Read-only macOS enrollment candidate

PHP validates and admits the ordinary queued `node.add` request, binding the worker owner and Node hold before start. The worker scans the bootstrap host key, checks the approved pin, then reads the platform, managed login and tunnel over pinned SSH. These reads use the Swamp identity and send zero executor orders.

The worker records the observation and terminal decision against the Operation. PHP projects that decision through the stock enrollment projection and releases the hold. A cancellation stops pending or in-flight reads. Expiry returns `operation.timed_out`. A first pin can admit a separate known-hosts publication. [Gateway settings](/reference/gateway-environment#rust-development-sockets)

## Receipt-bound Tool and Router plans

`ORBIT_RUST_RECEIPT_PLANS` selects individual Operation kinds for the private Rust worker. Public routes still authorize and admit requests in PHP. Selection requires the worker to share the Gateway SQLite store and the Node to advertise every required action and feature. The Operation retains its recorded worker owner and lock through cancellation, expiry and receipt reconciliation.

When a receipt plan uses multiple Nodes, PHP checks the capabilities of each step's Node and freezes the participating Nodes, step targets and order at admission. Rust sends each step to its recorded Node and checks that Node on the receipt. An expired signed order is recovered from the journal of the Node that received it, using the same operation, step, action and target. The Operation keeps its fence while the outcome is unknown.

The opt-in kinds cover first publication and unused removal of an APT repository, a first install of a bounded pinned release archive, and first-Router preparation for an empty Cluster. APT key retrieval requires an approved HTTPS host in `ORBIT_RUST_TOOL_KEY_HOSTS`.

First-Router preparation selects `cluster.router_set.r2` for the first Router of a no-TLD, Route-free Cluster without an eligible LAN rule. It requires preinstalled Caddy and OpenSSL and a Caddy coordinate already at the required floor. The Node refreshes all configured APT sources and installs the current candidates in one transaction. A successful read-back confirms both packages are installed and Caddy still meets the floor before the Router can be selected. Requests that need the pinned Caddy DEB installed use the stock workflow.

The release plan holds the Node’s release lock until any published write settles. After an interrupted first install, a signed read must confirm the activation link is absent before the worker removes the prepared version folder. A live link keeps its target. The worker retires the staged archive by digest, then the Gateway projects the failed install for a later converge.

The APT Tool plans cover first install at an explicit coordinate, update to an explicit higher coordinate, physical removal of an owned package, and convergence of explicitly selected, owned Tools at exact pins. These plans require an active APT manager and default sources. Convergence qualifies a regular `/etc/apt/sources.list`, an absent source-parts directory and an absent Linux Homebrew prefix. It refreshes the source for each member that needs repair.

Before selecting the Rust owner for an APT mutation, the Gateway requires a signed resolver plan for the requested package alone. An oversized reply (`apt.plan_too_large`) leaves the request with the stock workflow, which applies its usual candidate and removal policy. The signed mutation rechecks the admitted coordinate, hold and resolver scope under the APT frontend lock. The Gateway projects the package state from a separate signed read after the mutation.

The `conn.environment_renew` plan binds the Instance's recorded server program, guest account and environment ID to one signed session issue. It is the renewal's only path: it needs no `ORBIT_RUST_RECEIPT_PLANS` entry, and a Node or worker that cannot run it refuses with `conn.executor_unavailable` (409) before anything is recorded. Rust admission places the server program from the current recipe's agent folder itself, without starting PHP. The worker recovers a lost reply using the same step identity and executor journal. The Gateway verifies the sealed credential against the admitted server, replaces the stored session for the admitted revision, and then admits cleanup of the older Gateway sessions.

`conn.gateway_sessions_revoke` uses one worker admission for registration, Instance callbacks, the renewal sweep and owed work. The worker checks the Gateway Node’s `conn.access.revoke` capability, recipient key and live NATS consumer before recording an Operation. It signs one receipt-plan step under the environment fence. The step checks the current revision before publication and seals the admin credential to the executor. The receipt carries only the environment, revision and revoke count. A lost provider reply leaves the revision owed and a new Operation reads live state.

Set `ORBIT_RUST_RECEIPT_PLANS=fleet.peer_dns` to opt in to signed peer DNS reconciliation. PHP admits the same public request, checks the live key, configuration digest, and public resolution, and binds the plan under the peer fence. A per-peer process lock covers remote qualification and synchronous repair. The database records ownership through terminal settlement for admitted Operations. Rust applies the hook, marker, and live policy in order, then checks uncached private and public resolution. PHP projects the same server and domains as stock.

Set `ORBIT_RUST_RECEIPT_PLANS=fleet.cli_converge` and list the qualified Linux CI Node IDs in `ORBIT_RUST_FLEET_CLI_NODES` to opt in to manual Fleet CLI convergence. PHP selects the worker for the whole admitted fleet plan. Every installing Node must advertise executable inspection, guarded link publication, and pinned file download. The worker takes the same per-Node publication lease as Fleet Rollout and Node converge. It verifies the active CLI and the root profile before committing each Node result and releasing its lease. PHP projects the ordered rows from the bound worker.

The scoped Node plans bind the `node:<id>` lock during PHP admission. Rekey sends the private file write and agent restart, then checks the agent and credential independently. Converge binds five reads after every saved mutation-phase digest matches. Both use the stock terminal projection. [Node agent and Converge](/reference/node-agent#agent-secret)

The private worker advertises Metrics role receipt plans as `metrics.enable.r1` and `metrics.disable.r1`. Enable requires a pinned Prometheus image and an enrolled recipient for protected Grafana file delivery. Retain-data removal checks the admitted container identities and observes the retained volumes after removal. The publication hold stays with the Operation through terminal projection. [Docker executor actions](/reference/executor#the-docker-family)

The `analytics.enable.r1` plan covers one private tracking host on a stable Router with an existing Plausible site. The worker verifies the site and Stats access, signs the admitted certificate request, and applies the Route publication before checking private TLS. PHP projects the published tracking host while the Operation still owns the Route publication hold.

The opt-in `ai_router.task_guard.r1` plan takes the existing Router fence for a first guard install or a removal without forwarders. It requires the managed WireGuard trust baseline, a distinct enrolled Swamp witness, and the Router Node's recorded [database recipient key](/reference/executor#the-database-recipient-key) for install. A Node without that key keeps the stock admission. It binds the witness Node to the TCP observations and the Router to the protected credential, service and firewall steps. The worker checks the local refusal with the task credential and checks the outside source from the admitted witness, without placing the credential in public Operation input or observations.

The opt-in `ai_router.model_forwarder.r1` plan uses the same Router fence. First install requires an applied guard generation, an eligible forwarder Node and a distinct outside witness. The worker checks the guard credential slots by digest and installs the forwarder's firewall protections before admitting its source at the guard.

A temporary namespace attached to the admitted bridge observes the relayed HTTP response and the direct connection refusal. The worker checks increases in the exact firewall counters and removes the probe resources before settling. The withdrawal plan applies with the guard off and retains the shared fence until the forwarder resources are absent. [Network observation](/reference/executor#network-observation)

With the `metrics` family selected, `metrics.credentials_reset` holds the Metrics role fence and runs one step, `rotate`, on the Metrics Node's executor (`grafana.admin_password.rotate`). The worker seals the active and the pending password to the Node's recorded recipient key at each send and promotes the pending generation only when the receipt answers `{"verified": true}`. Cancellation and the deadline end the Operation and keep the pending generation for the next reset ([Metrics credentials](/reference/metrics#authorization-and-credentials)).

With the `metrics` family selected and a Metrics Node, `metrics.exporter_enable` binds one receipt plan (`metrics.exporter_enable.r1`) across two Nodes under the Metrics role fence. Before it records anything, the Gateway reads both Nodes through their executors: the member's package, managed files, PHP pools and Caddyfile, and the Metrics Node's `prometheus.yml`. A Node whose executor does not report the plan's actions gets `metrics.executor_unavailable` (409) with `details.converge`.

The member's steps install the exporter package when it is missing, write the files and units, and apply the PHP pools and the Caddyfile with `config.apply`. They also set the firewall rules. The Metrics Node checks each endpoint with `http.probe`, checks the staged configuration with `docker.promtool.validate`, and rewrites `prometheus.yml` in place (`file.overwrite_in_place`). It then reloads Prometheus with `docker.container.signal` and waits for the target. PHP settles the receipt outcome through `MetricsExporterOperationProjection`. Without a Metrics Node, the kind runs the preference-only local plan, and Swamp never runs it ([Exporter selection](/reference/metrics#exporter-selection)).

The `vault.setup.r1`, `vault.sync.r1` and `vault.teardown.r1` plans require a configured `ORBIT_RUST_VAULT_CLI` and keep the admitted credentials in an encrypted Gateway snapshot. The Vault worker records effect claims before remote writes and settles them. It writes the terminal and its projection itself, and deletes the snapshot. For `vault.setup` that is the encrypted configuration, and the cleared verification time or the last error. For `vault.sync` it is the ledger with every confirmed write, the sync and verification times, and the last error or the skipped sources.

With `vault` enabled in `ORBIT_RUST_FAMILIES`, the public Vault routes admit setup, sync and teardown through the private worker. Setup is Rust-owned (`vault.setup.r1`): the worker refuses it with `vault.worker_unavailable` (409, `details.reason` `plan_unavailable` or `cli_unavailable`) before recording anything, and otherwise records the Operation with its sealed snapshot and publishes its start, with no Swamp run ([How setup keeps the secrets](/reference/vaultwarden#how-setup-keeps-the-secrets)). Sync is Rust-owned the same way (`vault.sync.r1`), and the scheduler admits its sync through the worker's admission socket.

A deleting teardown is Rust-owned the same way (`vault.teardown.r1`): the worker permanently deletes the published items and clears the setup. Keep-items teardown clears the local Vault configuration and ledger in one transaction, without contacting Vaultwarden.


| Step code | Meaning |
| --- | --- |
| `engine.evidence_mismatch` | A signed read returned state that differed from the admitted expectation. |
| `engine.prerequisite_failed` | The Tool step was skipped after an earlier step for the same package failed. |
| `engine.order_not_run` | The executor journal proved the published order expired without running. |
| `engine.evidence_missing` | A step's `input_from` or `expect_from` names an earlier step that finished with no output, failed or was skipped. |
| `engine.evidence_invalid` | A step's `input_from` or `expect_from` names an earlier step whose output lacks the referenced field. |
| `engine.order_unpublished` | A cleanup or recovery step's order was never published within the step's budget. |

A step that takes its input or expectation from an earlier step (`input_from`, `expect_from`) waits while that step is pending or sent. Once the earlier step has finished without the value, the dependent step fails with one of the two codes above. The run then stops through its normal failure and cleanup path, and the Operation fails.

A cleanup step, and a recovery step that a planner appends while a run stops, may run after a failure, a cancel or the Operation deadline. Its order is published as any other. Only its own budget bounds it: past that budget it fails with `engine.order_unpublished` if its order never left, or `engine.step_budget_exceeded` if no receipt came. Then the run ends, and the Operation fails with a typed code.

### Instance sleep

PHP admits `instance.sleep` under the Instance hold for HTTP, MCP, idle sweep and Conn. It checks the owning executor and reads the live Incus project, name and UUID before recording. An unavailable executor returns `409 instance.executor_unavailable`. Rust quiesces container Schedule timers when present and publishes one signed sleep step. The worker correlates the authenticated Node and receipt nonce, and sleep projects the confirmed runtime state from the result. A dropped receipt is recovered through [executor journal read](/reference/executor#executor-journal-read) with the hold still in place.

## analytics.disable

The public Rust listener checks access to the Instance's owning Node and forwards the request to the private worker. The worker rechecks access and returns any authorized keyed replay before planning a new withdrawal. It snapshots tracking Route identities and placements, checks live executor capabilities and takes the Instance analytics fence plus the publication holds in one transaction. With an empty inventory it detaches the binding in the same transaction.

For a withdrawal, the engine uses signed reads to guard whole private DNS and Caddy files. A live file must match the rendered preimage, the desired digest, or trusted evidence for that Node and artifact. Earlier failed Analytics Operations supply evidence only when all their admitted tracking Routes are among this withdrawal's Routes. The engine saves each confirmed write digest in Operation state. A missing receipt leaves the step and publication holds open for recovery.

DNS withdrawal runs before Caddy. After verifying the written DNS files, the Gateway queries each affected VPN resolver for the removed explicit records outside private suffixes and for the expected address of a retained private name. A forwarded refusal with zero answers counts as absence only if that resolver passes the retained-name check.

Each Caddy write waits for its reload and checks the live configuration before the Node can retire a leaf scope. The final transaction rechecks placement and deletes only the admitted tracking Routes and binding. A failed operation retains the records and confirmed artifacts for a later request. Drain running Swamp disable Operations before installing the cutover.

## analytics.update

`analytics.update` runs on the executor with no Swamp path. Rust admission takes the `process:<id>` fence. It refuses with `409 analytics.executor_unavailable`, before anything is recorded, when the analytics Node has no enrolled database recipient or does not report the docker actions it needs.

Outside any transaction and before the writer lock, admission pins the version's index digest from the registry. Only a missing manifest is `422 analytics.version_unknown`. A connection, TLS or CA failure, a rate limit or an error is `503 analytics.registry_unavailable`. The Node only ever pulls that pinned digest. A `docker.container.owned.read` of the Node's one-shot containers refuses with `409 analytics.migration_running` while a `createdb` or `migrate` of another Operation still runs there.

The worker plans one step at a time. It first reads the `plausible` container and its `-previous` name and settles what an earlier run left:
- A parked `-previous` alone is renamed back and started.
- With both present, a healthy main stays and the other is removed by its ID. Otherwise the main is removed by its ID and the previous one restored.
- A container already on the new spec only gets its health checked.

Otherwise the update runs in this order:
1. Read the one-shots again. A run of another Operation that still runs fails the update with `analytics.migration_running` before `createdb`.
2. Remove the stopped one-shots of earlier Operations, and pull the digest.
3. Run `createdb` and `migrate` as one-shots. A migrate that outlives its budget is left running and fails the run before anything moves.
4. Move the running container aside, create the new one and check its health.
5. Remove the previous container.

The rollback steps are engine cleanup steps staged before the move: remove the created container by the ID its create answered, rename the previous one back, and probe it. A failure, a timeout or a cancellation runs them alike, and each checks what it finds before it acts. The environment travels only in each order's sealed box, read from the Process when the order is signed.

The worker projects the terminal result: on success the Process's runtime configuration with the pinned `repository@digest` image, whose spec is the new container's label, and the Analytics version setting; on failure `rolled_back` and, after a move, `restored_healthy`. A failure whose restore did not leave a healthy previous container marks the Process failed.

## Record-only Router removal

Set `ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET` on the Gateway and the `orbit-node-tool-writer` process. Both use the same canonical SQLite file in WAL mode and the same `ORBIT_HOME` lock directory. Start the writer under the Gateway account after database migration. Selection covers keyed requests for an inactive, Route-free Cluster with a null TLD and one stable Router whose removal requires no Node work.

PHP authenticates the request and hands a duplicate of the held Cluster lock to the writer. Rust reserves the SQLite writer before PHP captures and validates the input. Rust records the terminal Operation, assignment deletion and notice snapshots together. The Gateway's existing subscriber releases a committed notice pair to the durable notice relay on its idle tick, including after the writer stops or the setting is removed. The relay deletes each notice only after the serving Reverb took it.

## Node role removal

The worker advertises `node.role_remove.r1`, and `node:role:remove` always runs on it ([remove a role](/reference/node-provisioning#remove-a-role)). PHP admission reads the Nodes the removal names with signed executor reads. It then records the ordered steps, and the generic receipt plan sends them one at a time.

The order is:

1. Keep public SSH, when the last role leaves.
2. Publish the Caddyfile, PHP pools and DNS records without the role on each publishing Node.
3. Retire a CI runner's seed listener.
4. Stop and remove the role's units, containers, files and folders.
5. Reload systemd, then withdraw the role's firewall rules.
6. Purge data with `--purge-data`, and revert a Gateway Node's DNS link.

A publication step is planned unless the live file's SHA-256 already equals the bytes the step would write. Admission compares with the Node, not with the recorded prior publication. After a failed removal, the record already leaves the role out while the Node may still serve it, so a retry still withdraws the site. Each write carries the live digest as its `from_sha256` guard.

A step whose target is already gone is left out. A presence read such as `docker.container.read` with `presence` answers JSON `null` for a missing target, and `RustReceiptPlan::read` counts that as absent only for the request keys named in `absent`. A failed step leaves the finished steps in place, with no rollback, and the role `failed`. The next run plans only what is left.

Admission refuses before anything is recorded:

| Code | When |
|---|---|
| `node.executor_unavailable` | A Node can't answer a read, or its executor lacks an action or feature of its steps. |
| `route.publication_held` | A Route write holds a publishing Node. |
| `node_role.ci_busy` | An instance still runs in the CI runner's `orbit-ci` project. |

## Node removal

`node:remove` always runs on the worker's `node.remove.r1` plan ([remove a Node](/reference/node-provisioning#remove-a-node)). PHP admission reads every Node the removal touches and binds one ordered plan:

1. the Metrics membership and each role's removal plan;
2. the departing Node's own steps, the management keys last;
3. the Hub cut;
4. other-Node work: Router rules, peer DNS and the private DNS records.

The Hub cut is the point of no return: the worker reaches the departing executor over the bus through the Hub. The Hub steps are planned from a live read. The worker builds the guarded Hub writes from the reads it recorded before them (`node_tool/remove.rs`). The departing name is queried before the cut only while the Hub serves it at admission. A name the Hub does not serve, as on a retry after the DNS publication, is never queried. The records and catalog digests prove its withdrawal.

While the removal runs or after it failed, the bus admits the departing executor on its own subjects until the record is deleted. A peer whose executor cannot refresh its peer DNS is listed in the result's `peer_dns_pending`, not refused.

## Receipt-bound Instance plans in the development spike

Create and Migrate place the network wait mask through a guest link order while the guest is stopped. The start order follows that preparation. [Instance guest networking](/reference/development-containers#network)

Set `ORBIT_RUST_RECEIPT_PLANS` to select `instance.seed_copy`, `instance.restore` or `instance.clone` on the private worker. PHP records the admitted Instance, Nodes, Operation version and locks. Seed copy binds the destination listener's certificate and WireGuard address before any copy. Each target gets its own result, and the worker retains the seed hold until outstanding signed mutation receipts settle.

PHP hands each engine event and receipt to the private worker and waits up to 25 s for its answer (105 to 125 s for the SSH plans, 55 s for role relocation). The worker runs the transition inside that request, Gateway-local steps included, so the limit outlasts the slowest local step (a preview probe fails after three 5 s attempts) and stays below the 30 s ack wait of the `gateway-engine` consumer. A request PHP stops waiting for is dropped mid-run, and its step would be sent again without a result.

A qualified Clone reads its host candidate, fetches as the production account and checks the application environment before publishing its pending preview. It qualifies from a development or production host checkout, on the candidate's branch or another one, with or without a preview Route, and with a Composer profile. Systemd Process and Node-timer Schedule members join the Rust graph. A container candidate, a SQLite snapshot, a Docker Process member, or a checkout with Node.js or Vite+ manifests still runs on Swamp.

Before anything is written, the run reads the production account and this target's root-owned release-layout marker. An absent account gets the marker, then is created. A present account is adopted only with this target's marker; otherwise the run fails with `instance.clone_account_conflict`.

On another branch than the candidate's, the clone is pinned to the commit its fetch found, and its result names no `candidate_commit`. After the checkout, the run reads the target's `composer.json` (in 32 KiB ranges, up to 1 MiB) and framework entry point. The Gateway classifies them with the Composer rules of every other source, so `php_version` and `laravel` come from the cloned commit.

After checking the clone environment, the worker reads all member units and Process env directories. It refuses foreign, active or enabled units and unsafe env paths with `instance.clone_member_conflict` before writing any member. It installs the member files, reloads systemd once, and verifies the units are loaded and inactive with no boot enablement before it publishes the preview. The [clone reference](/reference/instance-cloning#processes-and-schedules) describes the retry and ownership rules.

A preview site written before a failure stays recorded as published on the pending Route, so destroying that Route withdraws the site; a production Instance itself is not removable. A retry clears that record at admission so that it publishes and probes the site again, and a retry that ends without success, or is cancelled before its run, records it again.

A Node that lacks an action or input of the plan, or a candidate that does not answer the profile read, refuses the clone with `409 instance.executor_unavailable`, and admission records nothing. The Gateway delivers the Git credential and environment bytes through the destination Node’s content key. Only the digest enters the signed order, and the Node handles each private payload in memory for that order.

Restore selects the private Route plan with one serving Node and a TLS probe. The worker seals the admin credential to each signed PostgreSQL order for the admitted Docker run. It reads database availability before Route publication, validates the staged Caddyfile as the serving account, and publishes the inode it validated. After the HTTPS probe passes, it clears only the admitted live database names whose OIDs match their journal rows. The worker seals to the Node's [database recipient key](/reference/executor#the-database-recipient-key), which its converge enrolls. [PostgreSQL credential enrollment](/reference/gateway-engine#managed-postgresql-removal-in-the-development-spike)

| Step code | Meaning |
| --- | --- |
| `engine.receipt_invalid` | A receipt has no result matching its admitted step. |
| `engine.step_budget_exceeded` | The step ended without a matched receipt within its budget. |
| `instance.migrate_checkout_binding_invalid` | A checkout migration cannot bind the observed image fingerprint, host inode or archive digest to its next step. |
| `instance.migrate_guest_boot_timeout` | The guest did not reach systemd readiness before the bootstrap budget expired. |
| `instance.migrate_restoration_unverified` | The worker could not verify the Route, host Process, or guest cleanup on rollback. |
| `instance.transfer_workload_preparation_failed` | A Transfer workload preparation step could not establish its admitted account, trust or access evidence. |
| `instance.seed_evidence_mismatch` | The copy's observed snapshot or device evidence differed from the admitted seed and holder. |
| `instance.create_evidence_mismatch` | The development copy's observed seed, devices, workspace or live Conn sessions differed from the admitted create. |

The `instance.create` receipt plan covers a new non-web, same-Node development copy from a prepared non-nested default. It checks the copied seed before converging guest files and devices, then starts the verified copy. The worker verifies its branch and commit, merges the private environment and authenticates two independently issued Conn sessions. The stock projection records the workspace baseline and admits the completion Operation.

## Receipt-bound database operations in the development spike

Include `database` in `ORBIT_RUST_FAMILIES` to route managed Valkey index updates and guarded PostgreSQL connection removal to Rust. Table inspection uses PHP. The private Rust listener and worker share the Gateway SQLite store. Each admitted Operation records its Rust owner, its resource fence and its ordered steps before the Gateway publishes the start to NATS.

Add `database_server` to route `database:server:update` and `database:server:destroy` through the public Rust listener. To close a server, the worker validates the server and checks its executor contract before writing the Operation. It binds the close to the owned Docker run, seals the existing admin password to the Node and sends the orders through NATS. The ACL receipt and a fresh `NOAUTH` probe let the worker project `default_open=false`. [Database server closure](/reference/database-servers#close-an-adopted-server)

To remove a server, the worker checks the server and Process, then attests the container's ownership labels and full ID with a signed Docker read over NATS. It rechecks admission and takes the server fence before publishing the engine start. The engine removes only the attested ID and confirms absence through the executor. A server with no Process settles in the admission transaction with zero executor steps. The Node retains the data volume. [Database server removal](/reference/database-servers#remove-a-server)

The Rust worker projects the result of a successful executor receipt at the end of the run. On a projection error, it rolls back the projection's writes and fails the step and Operation with `engine.projection_failed`. The worker clears the resend deadline and logs one error with the Operation ID, step name and sanitized cause.

## Managed Database Server provisioning

The `database_server` entry in `ORBIT_RUST_FAMILIES` serves MySQL, PostgreSQL and Valkey creation through Rust. The worker qualifies the live executor and database recipient before it records the Server, Process, Operation and Activity. The Operation holds the shared server fence and prevents competing Process changes while signed NATS receipts settle.

The worker records the pulled image digest before provisioning the configured container. SQL initialization uses a sealed environment. The executor probes the admin login, recreates the exact attested run on the same volume without the startup password, and verifies the replacement. Valkey provisioning reconciles the recorded ACL through the native Valkey client and verifies the exact run's public behavior. The Gateway marks both records active only after those checks. [Configured Docker containers and dedicated volumes](/reference/executor#configured-docker-containers-and-dedicated-volumes)

## Managed database creation

The `database` entry in `ORBIT_RUST_FAMILIES` routes `POST /api/v1/database-connections` to the Rust handler. A managed create on a MySQL or PostgreSQL server runs on the engine with no Swamp path. Admission requires the server's running Docker Process, the Node's recorded [database recipient key](/reference/executor#the-database-recipient-key) and a current executor report of the create actions and their attempt features. Otherwise it answers `409 database.executor_unavailable` before it records anything. A Valkey create gets the same refusal until Valkey has a create action.

The worker holds the server fence and inspects the exact Docker run. It then runs `database.owner.read`, `database.owner.create`, `database.schema.create` and `database.login.read`, sealing each credential to the Node. The connection becomes active, and an Instance create is attached under `DB`, only after the owner's password login passes. [Managed database creation](/reference/executor#managed-database-creation)

A definitive failure releases the server fence. An uncertain write keeps the fence and resumes under the same Operation with the admitted attempt, which tags the owner the executor made. A rerun of a failed create within 24 hours reuses that attempt.

## Managed database import

The `database_import` entry in `ORBIT_RUST_FAMILIES` routes `POST /api/v1/database-connections/{slug}/import` to Rust, where it runs on the engine with no Swamp path, for MySQL and PostgreSQL. Admission requires the server's running Docker Process, the Node's recorded database recipient key and a current executor report of `docker.container.read`, `database.dump.load.start` and `database.dump.load.read`. Otherwise it answers `409 database.executor_unavailable` before it records anything.

The worker holds the server fence. It inspects the exact Docker run, then sends `database.dump.load.start` with the owner's password sealed to the Node. The start opens the dump, logs in and checks the database, and answers at once. The load runs on its own, so a long load never holds the executor's target lock.

The worker then polls `database.dump.load.read`, a read outside the journal, every 2 seconds until it answers a final state. That poll is the only engine step whose budget ends the run after it was sent. Every failure, an interrupted start or a lost load included, ends the run with `database_state` in its result and releases the fence. [Managed database import](/reference/executor#managed-database-import)

## Instance environment import

`POST /api/v1/instances/{instance}/environment/import` (`env:import`) runs on the engine as plan `instance.env_import.host`, with no Swamp path. PHP admission records the plan and binds the Gateway's seal recipient. A Node whose executor does not report the reads answers `409 env.executor_unavailable` before it records anything. A development container Instance answers `503 operation.kind_unavailable`.

The engine reads one of three placements:

- a host checkout on app-dev, as the Node user;
- a production home on app-prod with no serving release, as the production account;
- the serving release container, in `/srv/workspace/current` as `orbit`.

**Sealed range reads.** `account.read` gives the owner's uid. `file.read` then reads the `.env` in 32 KiB ranges, each sealed to the Gateway. On the Node, a `guard` requires a plain file of that uid of at most 1 MiB. Inside the container, the first range's answer must show the same. A wrong owner, a link, a folder or a larger file fails `env.import_source_missing`. Every range must name the first range's size and SHA-256, or the import fails `env.import_unconfirmed`. The PHP projection opens the ranges, parses and stores the values.

**The serving release.** The engine reads the release selection before and after the `.env` read. That selection is the `live` link's target digest, plus the whole `inventory.json` and operation record. The release must be served both times: `live` names its container, `inventory.live` is its commit, and the operation record is settled. It must also be unchanged. `incus.instance.read` checks that the container is present and running and carries the release's target and commit. Each folder down to the application must be a real folder. Any mismatch fails `env.import_unconfirmed`. [Read inside an instance](/reference/executor#inside-an-instance)

## Instance environment sync

`POST /api/v1/instances/{instance}/environment/sync` (`env:sync`) for a host checkout or a production home runs on the engine as plan `instance.sync_environment.r1`, with no Swamp path. The serving release container runs the engine's planner instead, described below. The kind has no Swamp workflow. PHP admission renders the files, reads the account, the `orbit-env` group and each target file, and binds the steps. A Node whose executor lacks an action answers `409 env.executor_unavailable`. An unreadable account, or a target that is neither absent, a link nor a plain file of the account, answers `409 env.file_unsafe`. Both refusals record nothing.

The steps ensure the group, write `.env` and a planned `.env.testing` from the Node's content store as the account, set group and mode 0640, and read each file back against its SHA-256. A root account writes as root. A production home then refreshes its runtime in order: `laravel.config.cache` on the Node, `systemd.unit.signal` `SIGUSR2` to PHP-FPM, and a restart of each running Process. A failed refresh step fails `env.runtime_refresh_failed`.

**The serving release.** PHP admission binds a dynamic plan with what the planner needs and no value: the Process units that restart on deploy, the keys Orbit may replace, and the SQL proxy devices the release must hold. The planner reads the release selection and the container's identity and devices, then the release record for its application folders. Before the first write it checks every folder, each `.env`'s key names (`file.read` `dotenv_keys`) and, for a planned `.env.testing`, whether Git tracks it.

The planner then writes each file as `orbit` through the guarded stage-then-rename path, requiring the file it checked (`from_revision`) or none (`expect_absent`), re-caches config, restarts the web unit and each running Process unit, and reads the selection again. Nothing is rolled back: a failed run's result names the files written and not.

## Managed database removal

The `database` entry in `ORBIT_RUST_FAMILIES` routes `DELETE /api/v1/database-connections/{database_connection}` to the Rust handler. Removing a connection without a server deletes the record at once. A managed removal on a MySQL or PostgreSQL server runs on the engine with no Swamp path. Admission requires the server's running Docker Process, an enrolled recipient and a current executor report of `database.removal.read` and `database.removal.drop`. Otherwise it answers `409 database.executor_unavailable` before it records anything. A Valkey removal gets the same refusal until Valkey has a removal action.

Admission records the connection's owner, its extra users and the users to drop: those that no other connection on the server records. It records how to prove the owner. That is the create attempts of this connection, or adoption for an Instance's shared owner, a repaired connection or one the Swamp path made. It also records whether the connection was ever created.

The worker holds the server fence and inspects the exact Docker run. `database.removal.read` classifies every name. A created connection with a foreign name fails with `database.ownership_unproven` before any drop, and the Operation result lists the names. `database.removal.drop` drops only what the read found Orbit's, bound to the same identities. An unknown drop outcome resumes as `resume-drop` and keeps the fence. The Gateway deletes the connection and its users, and broadcasts `database.deleted`, only while the record is the one it admitted and no Instance attaches it. [Managed database removal](/reference/executor#managed-database-removal)

## SQL query and database import

The `database` family routes the full SQL query endpoint and the catalog reads (`tables`, `schema` and `describe`) through Rust. The `database_import` family routes the import endpoint, which runs on the engine ([Managed database import](#managed-database-import)). The Rust listener checks access, validates the request and owns idempotent admission. The private Rust worker reads the credentials and commits the protected intent and the Operation.

A read (`database.read`) runs on the engine. On a managed PostgreSQL or MySQL server it is an exact-run container read, then `database.sql.read` on the server Node's executor. A registered external database's read is one `database.sql.read` step on the Gateway Node's executor, and a SQLite file's read one step on the file's Node ([Database reads](/reference/executor#database-reads)). A query's SQL waits encrypted in the execution intent and reaches only the order's sealed secret. A read has no Swamp workflow: without the `database` family, PHP refuses it with `database.executor_unavailable` (409).

### SQL writes and imports

A write (`database.write`) runs through NATS and the journaled `database.sql.write` action. It uses the same three placements as a read and keeps the SQL and login in an encrypted intent until settlement. The Gateway refuses an unavailable executor before admission. A write that may have been sent holds its fence while the executor can still act. Recovery uses the same Operation, step and target identity. The durable receipt returns the count, or the Operation reports `database.write_outcome_unknown` after the recovery window.

Imports run in the executor on the Database server's Node, which streams the plain or gzip dump into the database over the server's published port ([Managed database import](#managed-database-import)). Operation progress and Activity use the same public channels and payloads throughout settlement.

The private Rust worker can stage execution copies in Swamp over the authenticated vault transport. It reads the current run credential from the Gateway environment file for each copy, so credential renewal takes effect without a restart. The worker reads the [forge and registry origins](/reference/gateway-environment#forge-and-registry-origins) from the same file at each use. The public Rust listener does not receive the credential or the environment file path.

## Project maintenance admission

Add `project` to `ORBIT_RUST_FAMILIES` to send Project maintenance inspect and routine through the Rust Gateway. HTTP and MCP use the same Project binding, Gateway access check, and idempotency key. A retry across either runtime returns the original Operation.

For a routine, Rust records the Operation and native workflow start together, and the native workflow still owns execution. The responder records command Activity and publishes the committed Activity and Operation events.

### project.detect

An inspection runs in the Gateway's own Rust plan, with no Swamp run and no executor order. Rust admission records it on the Gateway Node with a 900-second budget and publishes its start. PHP admits the hourly Schedule's inspections the same way, with `open`.

- **No worker refused:** an engine worker that cannot run `project.detect` gives `project.executor_unavailable`. Invalid [forge origins](/reference/gateway-environment#forge-and-registry-origins) give the same code. Nothing is recorded.

The run reads and settles like this:

- **Reads:** the worker mints a repository-scoped `contents: read` token. It reads the commit, its tree, the changed blobs and the registry facts.
- **No lock while reading:** it holds neither `engine::WRITER` nor a database transaction during those reads.
- **Off the bus delivery:** the run goes on in the worker, once per Operation. The start event's delivery answers at once.
- **Redelivery:** a redelivered start event finds the run going and changes nothing.
- **One short transaction:** settlement checks that the Operation still runs and is not cancelled. It writes `project_inspections` and the facts it fetched, then settles.
- **Kept parts:** a part whose step did not run keeps its stored value.
- **Run failures:** `project.maintenance_not_configured`, `operation.github_token_unavailable` and `project.scan_failed`. A run past its budget fails with `operation.timed_out`.

With `open`, settlement also admits the batch's maintenance group. It plans the admission before the write, inside the same `engine::WRITER` transaction:

- **Request:** the run's targets build one package `create_group` request. Its key, brief, deliverables and `maintenance` equal the ones the TypeScript library builds.
- **Reads:** the plan reads the Project row, its top-level groups and their tasks. It makes no forge or registry read under the lock.
- **Ambiguous:** more than one group of the batch fails the Operation with `project.maintenance_ambiguous`. Nothing is written.
- **Blocked:** changed Project settings or another unfinished group give `admission_blocked`. The inspection is written, and the Operation succeeds.
- **Cannot create:** a new group needs the tasks extension and GitHub App access. Without them, `admission_blocked` is `tasks_extension_disabled` or `github_app_required`, and the Operation succeeds.
- **Create:** with no match, it inserts the group and its work row with every model default set. It records `task_group.created`.
- **Reuse:** a backlog group of the batch in Orbit's exact shape is admitted. Any other shape asks for assistance with `project.maintenance_shape_changed`.
- **Pending provision:** an admitted group gets `admission_pending: true`. Rust starts no provision. The PHP [admit-pending sweep](/reference/projects#maintenance) starts it within about 1 minute.

A run that a worker loses still ends:

- **Worker restart:** the engine's recovery sweep publishes the start of an open inspection again every 5 seconds. A restarted worker then runs the inspection again.
- **Run still going:** the worker ignores the repeated start.
- **Deadline:** admission schedules a deadline event one second after the budget ends. That event, or any later start, settles the inspection as `operation.timed_out`.
- **Panic:** a run that panics fails the inspection with `project.scan_failed`, and the worker can run it again.

### project.observe

The hourly tick admits Observe on the active Gateway Node and publishes its start over NATS. The worker has 900 seconds to run. The tick logs a refusal of `project.executor_unavailable` (409) and continues with the other Projects. An ineligible worker or invalid forge origins cause this refusal before an Operation is created.

The Gateway worker keeps one GitHub App token in memory and scopes it to the admitted repository. It requests `contents: read` and adds `pull_requests: read` for a watch list. It reads the PRs and prepares findings and registry facts before taking the database writer. The worker may resume an interrupted start within its budget.

Settlement rechecks the Project and its live task groups. It records the eligible PR updates, a maintenance finish when due, and one-shot resume requests for the [minute sweep](/reference/projects#admitted-maintenance-groups). It publishes changed findings only if the inspection revision it read is still current. The worker records the result and emits the Operation update in the same transaction. A forge or App read failure leaves the group and findings rows untouched.

## Task checks

PHP admits `tasks.check` and binds a receipt plan (`tasks.check.r1`) for a baseline check of a task copy. The Node needs the [task check actions](/reference/executor#task-check-reads). A check that neither this plan nor the handoff plan can run answers 409 `tasks.executor_unavailable`; no check runs through Swamp. [Baseline check](/reference/tasks#baseline-check)

The worker runs the steps in order:

1. It clears the scratch and snapshots the handed-off tree.
2. It clears the receipt, starts the Project command, observes it and stops it.
3. It reads the receipt and snapshots the tree twice.
4. It reads the output tail and clears the scratch.

The observe step carries `poll_while`. While its answer still matches, the worker reads it again every 3 s, one guest call each time. The step's own budget is 3,720 s; past it the step fails with `engine.poll_timed_out`. A cancel or failure after the start runs the stop and recovery steps. PHP projects the outcome from the step answers.

A handoff check is a dynamic plan (`tasks.check.r2`). PHP binds it once the check's child `tasks.sync` has ended, with the planner's input in the Operation's `plan`. The worker's planner appends one step at a time from the answers so far:

1. It merges the default head, or snapshots the tree when the base is unavailable.
2. It runs the Project command, reads the receipt, and runs each command deliverable.
3. It snapshots the tree, and decides.
4. Only on a pass, it commits and pins the candidate. Then it clears the scratch.

A `fails_on_base` deliverable first runs on the exported start tree, in a staged folder. A long command first gets its script file.

The planner owns the pass decision and records it, with its reasons, as `engine.receipt_result`. PHP projects that decision and never decides pass again. An appended step keeps its own `budget_ms`. When the run stops, the planner is asked again and only stops a unit that may still run and clears the scratch.

## Task pull request plans

PHP authorizes Task pull requests that target the same repository and binds the Rust worker to the Operation and its group lock. Ready marks an eligible automatic draft ready after reading the admitted head. Merge sends a squash request with the exact admitted head. The worker claims the mutation once, checks the resulting pull request state, and revokes its scoped repository grant before terminal settlement.

An invalid GitHub origin in the env file fails the step with `tasks_pr.forge_unavailable`. A changed head can produce `tasks_pr.head_moved`. A deadline before the mutation claim produces `operation.timed_out`. An accepted mutation that lacks a definitive response still needs authoritative readback.

Dependency merges run the existing dependency policy through a read-only provider. Its scoped read grant is revoked before the worker gets a write grant.

The worker checks the exact base commit again before asking GitHub to squash the admitted head. GitHub enforces the head SHA on the merge request. The worker verifies the result and revokes the write grant before settlement. If GitHub already merged the pull request, the worker settles from its verified receipt without a write grant.

## Task cancel writer

The `engine:worker` also serves the private Task cancel writer on `task-cancel.sock` in its runtime directory. PHP admits `task:cancel` and sends only a group whose cancel ends records ([Cancel a stuck task](/reference/tasks#cancel-a-stuck-task)). The writer checks the SQLite pin, the Project and the gateway-role Node, then commits the cancel with engine owner `rust`. When nothing accepts the socket, PHP records the cancel itself. A writer whose write failed opens a new database connection for the next request. [Gateway settings](/reference/gateway-environment#task-cancel-writer)

## Conn held-session admission

The `conn` family switch sends held-session requests to Rust. The private credential worker opens a usable session for its caller. The Gateway returns its bearer credential with `Cache-Control: no-store`. If a session is pending, the Gateway returns that Operation. Otherwise Rust records one hold and queues its native start. [Held sessions](/reference/conn#held-sessions)

Rust admits holds on registered host servers while their Gateway admin session is active. Holds on container servers also check the Instance's lifecycle and power state. Rust sends `orbitHeld: true` when issuing the pairing link for a hold or renewal. It recognizes the resulting `orbit-held-session` subject when revoking a previous hold.

## Conn Instance aliases and environment renewal

Enabling the `conn` family sends `conn:instance:create`, `conn:instance:destroy` and `conn:environment:renew` to Rust through the ordinary Gateway and MCP routes. Send the clone name and branch or the destroy consent in the JSON body. Multipart requests are refused. The public listener records Activity and passes the Gateway's remaining admission time to the private worker, which checks the cutoff before committing. A keyed retry keeps its Operation identity when the route switches between PHP and Rust.

Branch lookup uses the Project’s repository read access. A branch conflict includes the holder’s ID and name when the caller can access its Node. All three routes check a stored idempotency key before validating request fields.

Conn destroy commits its removal and queues the Operation before the start worker stops native Schedules. Deploy the matching PHP start worker before enabling the family switch. A Schedule cleanup failure is recorded on the Operation before teardown starts. A predecessor whose Swamp start is in flight keeps its lock until settlement. After the Instance row is deleted, the destroy receipt identifies the serving Node for access checks and keyed replay. Renewal rejects malformed JSON before it admits an Operation.

## Conn environment restart

Read completed `conn.environment_restart` records through the generic Operation API. [T3 machine-name restarts](/reference/old-paths#t3-machine-name-restarts)

## Managed database user creation

The `database_user` family admits MySQL and PostgreSQL readers and writers, PostgreSQL logical replication users, and credential and grant rotation. It reads the live role on the executor before admission. A foreign role answers 409 `database.name_conflict`. A missing route, running Docker Process, recipient or action answers 409 `database.executor_unavailable` before recording work.

The worker holds `database_user:<server id>`, inspects the exact Docker run, checks the role and WAL again with `database.role.read`, then sends `database.role.ensure` over NATS. The executor writes the role only after the same ownership and WAL checks. It swaps or installs the credential and verifies a fresh login and grants within one action. It keeps a rotation’s previous verifier in memory and restores it on a failed check. The Gateway projects the user and broadcasts settlement only after the signed result. [Managed database users](/reference/executor#managed-database-users)

## Where a Rust kind is declared

Each Rust operation declares itself in its own module, so parallel changes never edit one shared list:

- `crate::families::engine_handler!(HANDLER)` registers its engine handler. The `instance`, `instance_fleet`, `node_tool` and `conn_tasks` families declare their handlers this way.
- `crate::families::local_plan!(PLAN)` adds a plan to the engine worker's `/engine/local-plans`.
- `crate::firewall_notices::activity_command!("family:verb")` makes Rust stage the command's Activity notices (see [Rust development worker](#rust-development-worker)).

The engine looks a kind up across the families in `FAMILY_ORDER` (`apps/gateway-rust/src/families/mod.rs`). Within a family, its fixed `ENGINE_HANDLERS` come first, then the handlers its modules declared, in module path order. The first handler whose `supports` accepts the kind runs it. A kind that no handler accepts answers `503 engine.kind_unregistered`.

## Which kinds run on the engine

Firewall writes require a current report listing `ufw.ensure_rule` on their target Node, regardless of `ORBIT_ENGINE_KINDS`. Admission refuses an unavailable executor before saving intent. See [firewall errors](/cli/firewall#error-codes).

For Operations started through `StartSwampRun`, `EngineKinds::routes()` chooses the engine when all of these hold:

- The engine defines a flow for the kind (`EngineKinds`).
- The kind appears in `ORBIT_ENGINE_KINDS` (or `instance.create` appears there for its child kinds `instance.fleet`, `instance.complete`, and `instance.finalize`). Listing a child kind alone does not enable it.
- Every Node targeted by its steps has reported the required primitive, and each optional input the step needs in its `features`.
- The flow accepts the Operation's intent without throwing `EngineUnsupported`.

When any condition fails, the entire Operation runs on its Swamp workflow. `instance.fleet` and `instance.finalize` are engine-only flows with no Swamp workflow fallback.

For `instance.fleet`, the parent `instance.create` checks `EngineKinds::routes()` on a draft before admitting the wait. A failed check creates no fleet Operation; a passing check admits it and calls `Engine::start()` directly.

An admitted `instance.finalize` bypasses `EngineKinds::routes()` and calls `Engine::start()` directly. `Engine::start()` commits step rows (finalize always records `names`) before publishing the start event, so `engine.start_failed` applies only when no steps were recorded. On a NATS publish outage, the finalize sweep keeps nudging until recovery or `operation.timed_out`. The table below lists all kinds with engine definitions:

| Kind | Steps | Primitives |
| --- | --- | --- |
| `firewall.allow`, `firewall.deny`, `firewall.remove` | `ensure-0` on the rule's Node | `ufw.ensure_rule`; on an `nft` Node `firewall.policy.apply` ([the policy](/reference/firewall-nftables#the-policy)) |
| `firewall.migrate` | `docker-forward`, `boot-unit`, `boot-enable`, `shadow`, `soak`, `enforce`, `confirm`, `ufw-off`, `flag` on the Node ([migration](/reference/firewall-nftables#migration)) | `json.ensure`, `file.ensure`, `systemd.unit.ensure`, `firewall.policy.apply`, `firewall.policy.read`, `firewall.policy.confirm` |
| `route.create` | `csr-<i>`, `sign-<i>`, `site-<node>-<part>`, `dns-<i>-read-<file>`, `dns-<i>`, `probe-<i>` | `tls.ensure_csr` (with `tls.csr_input`), `file.read`, `dotenv.ensure`, `file.ensure`, `config.apply`, `systemd.unit.ensure`, `ca.trust.ensure` |
| `route.destroy` | `dnsread-<i>-<file>`, `dnsunlink-<i>-<file>`, `dns-<i>`, `grace`, `caddyread-<node>`, `account-<node>`, `poolread-<node>-<k>`, `guard-<node>`, `caddyunlink-<node>`, `withdraw-<node>`, `poll-<node>`, `pools-<node>`, `leaf-<node>-<k>`, `leafhome-<node>-<k>`, `sibling-<node>` | `file.read`, `account.read`, `file.ensure`, `config.apply`, `http.probe` |
| `route.update` | `current`, `site-<node>-<check>`, `lasting-<node>-<check>`, `csr-<i>`, `sign-<i>`, `site-<node>-<part>`, `probe-<i>`, `dnsread-<i>-<file>`, `dnsguard-<i>`, `dnsunlink-<i>-<file>`, `dns-<i>`, `cutover`, `grace`, `final-<node>-<part>`, `withdraw-<node>-<part>`, `sibling-<node>` | `tls.ensure_csr` (with `tls.csr_input`), `account.read`, `file.read`, `file.ensure`, `ca.trust.ensure`, `config.apply`, `systemd.unit.ensure`, `http.probe` |
| `instance.create` | `clone`, `fetch`, `copy_volume`, `prepare`, `start`, `club_key`, `checkout`, `spare`, `t3`, `stop` | `instance.clone`, `instance.fetch_branch`, `instance.copy_volume`, `instance.prepare`, `instance.start`, `instance.club_key`, `instance.checkout`, `instance.spare_volume`, `instance.t3`, `instance.stop` |
| `instance.destroy` | route.destroy's Route steps without `grace` (a clone with Routes), `release`, `remove` | `file.read`, `file.ensure`, `config.apply`, `http.probe`, `account.read`, `instance.destroy` |
| `process.start`, `process.stop` | `converge` on the Process's Node, preceded by `read` for a Node Docker Process | `systemd.unit.ensure` (strict, with `systemd.unit.strict` and `systemd.unit.strict_parity`) for a unit; `docker.container.ensure` (parity, with `docker.container.parity`) for a container |
| `process.restart` | `read`, then `restart`, on the Process's Node | `systemd.unit.read` (`replay: first`, with `systemd.unit.read_replay`), then `systemd.unit.restart` (parity, with `systemd.unit.restart_parity`) for a unit; `docker.container.read` (`replay: first`, with `docker.container.read_replay`), then `docker.container.restart` (parity, with `docker.container.restart_parity`) for a container |
| `schedule.enable` | `timer` on the Schedule's Node | `systemd.unit.ensure` (strict, `report`, with `systemd.unit.strict` and `systemd.unit.strict_parity`) |
| `instance.fleet` (engine-only; follows `instance.create`) | `ready-<guest>`, `start-<guest>`, `link`, `unit`, `tunnel`, `restart`, `doctor`, `nodes`, `fleet` | `incus.instance.read`, `incus.instance.ensure`, `file.read`, `systemd.unit.read`, `systemd.unit.restart`, `http.probe` |
| `instance.complete` (follows `instance.create`) | zero steps (when nothing remains on the Node) | none |
| `instance.finalize` (engine-only; follows `instance.create`) | `fetch` (on branch switch), `names` | `instance.fetch_branch`, `instance.names` |
| `tasks.sync` (task copies) | `fetch`, the import and work reads, `move`, `clear-*`, `clear_after_failure-*` | `instance.fetch_branch`, `git.history.read`, `git.worktree.read`, `git.ref.ensure`, `git.bundle.ensure`, `git.fetch`, `file.ensure`, `account.read` |


### A plan inside a kind, chosen per Project

`instance.create`, `instance.complete` and `instance.finalize` each move to composed catalogue primitives (ADR 0271 row 2) through two plans: `composed`, and `predating`, which is main's steps unchanged. A Project chooses the plan per kind with its `engine_composed` list ([Projects](/reference/projects#fields); `orbit project:update <project> --engine-composed <kind,...>`). The list is empty by default, so every Project starts dark. The allowed kinds are `EngineKinds::Composable`, which gathers each flow's `Composable` constant, as `Binding` and `Follows` are gathered.

One rule, `EngineKinds::composes()`, says whether an Operation's own kind is in its target Instance's Project list. A kind that follows another counts by its own name, not by the kind it follows. A flow's `plan()` (`EnginePlans`) answers `composed` only when all of these hold:

- `composes()` holds for the Operation.
- The Node reports every action and feature of the composed steps.
- For `instance.create`: the default's `seed_composable` is true.
- For `instance.complete`: the completion has no `database`, `server_database` or `server_valkey`, and its create recorded `services: seed`.

Otherwise the plan is `predating`. A Project, Node report or seed it cannot read also gives `predating`.

A seed take records `seed_composable` on the default's runtime, beside `seed_commit` and `seed_taken_at`. It is true when the seed writer reports that the seed holds `/etc/orbit/seed-manifest.json` (`seed_manifest`) and a converted app account (`app_account_converted`). A take that reports neither leaves it null, and a default with no fact is not composable.

Admission stores the plan in the Operation's input before `Engine::start()`. For `instance.create` and `instance.complete`, `StartSwampRun` stores it after `EngineKinds::routes()`, which checks the steps of the plan it binds. For `instance.finalize`, the finalize admission stores it. The steps read only the stored plan (`EngineKinds::planOf`), so a Project toggle, a Node report or a seed change after admission never switches a running Operation.

For `instance.create` and `instance.complete`, the gates apply in this order:

1. With no `instance.create` in `ORBIT_ENGINE_KINDS`, the Operation runs on Swamp, whatever the Project says.
2. With the kind on and the Project dark, it runs the predating plan.
3. With the kind on, the Project enabled and every condition true, it runs the composed plan.

A completion with work runs on Swamp under either plan, because its steps throw `EngineUnsupported`.

`instance.finalize` has no Swamp workflow and no Swamp fallback. Its admission (`InstanceFinalize`, from a [reserved clone](/reference/conn#reserve-a-clone)'s finalize) reads neither `ORBIT_ENGINE_KINDS` nor `EngineKinds::routes()`. It chooses the plan from the Project and the Node, stores it with the Operation, and calls `Engine::start()`. A dark Project, or a Node without the composed steps' primitives, gets the predating plan, main's `fetch` and `names`.

No composition has landed yet, so each kind's composed plan still holds main's steps. Each composition replaces them in its own pull request. The predating plans, `engine_composed`, `Composable` and `seed_composable`'s role in admission are a rollout record. They are deleted in the pull request that moves the last Project.

`instance.fleet` keeps its admission by capability and takes no Project switch. Its composed steps are live, and a Node without their primitives already runs its predating plan ([instance.fleet](#instancefleet)). A Project switch would turn every Project's live fleet wait back to the predating plan by default.

Each flow declares what the engine needs of its kind beside its steps (`EngineDefinition`): whether it is `ReceiptBound`, its `RetiredActions`, and the `FencedSuccess` status of each fenced action it sends. The engine gathers them through `EngineKinds::Definitions`, so a new flow or action edits its own flow and no list in `Engine.php`.

Keyed Route create, update, destroy and target-set requests replay through the PHP Gateway before Rust admission captures a fresh plan. Both open and terminal Operations replay as HTTP 202.

Rust admission can use `route_publication::certificates` and `route_publication::caddy` to capture a Node's current and prospective publication in its writer transaction. The stored Route catalog projects development container sites from the serving bridge address and uses a separate PHP-FPM socket for each secondary production application directory. It carries a Route’s Reverb binding onto its workload, Router and Ingress sites. The renderer checks the Node's publication holds, applies planned role leaf additions and withdrawals to the stored certificate markers in memory, and produces the whole Caddyfile with its version and listener addresses.

Certificate capture reads and hashes the public Orbit root and records the admitted leaf domain, version, and placement. The Gateway signer retains custody of the CA key. The PHP parity fixtures cover role publication, a Cluster Router transition, and a reserved registration Route.

### route.create

The engine runs the admitted `route_create` plan as host catalogue primitives that the Gateway composes ([route create](/cli/route/create#proposed-executor-path)). The steps keep the Route holds and the waiting-create Caddyfile refresh. They run in this order:

1. `csr-<i>`: The leaf Node creates its private key once and returns a certificate signing request. The key never leaves the Node.
2. `sign-<i>`: The Gateway signs the request using `operation:direct:certificate-sign`. It refuses any pending cancellation.
3. `site-<node>-<part>`: Each Node's part, one step after the other, in the order `route.publish_site` used. The table below lists the parts.
4. `dns-<i>`: Two `file.read` steps (`dns-<i>-read-records`, `dns-<i>-read-catalog`), then `config.apply` writes the records and the catalog on each VPN Node under its DNS lock, beside the sites.
5. `probe-<i>`: The Gateway completes a TLS handshake with each serving Node over its WireGuard address, trusting only the Orbit root.

| Part | Primitive | What it does |
| --- | --- | --- |
| `url-<k>` | `dotenv.ensure` | Sets `APP_URL` in the account's `.env` |
| `link-<k>` | `file.ensure` | Places a release link |
| `account-<k>`, `accounts` | `account.read`, Gateway check | Reads each account the Node's steps write for, first, then checks every answer |
| `read-pool-<k>`, `read-caddy` | `file.read` | Reads the digest of a file a write replaces |
| `pools` | `config.apply` | Writes and tests the PHP-FPM pools |
| `unit-<k>` | `systemd.unit.ensure` | Enables and starts a pool unit |
| `reload` | `config.apply` | Reloads the pools |
| `cert-<i>`, `current-<i>` | `file.ensure` | Places the signed leaf and its version link |
| `orbitdir-<i>`, `certdir-<i>`, `scopedir-<i>`, `versions-<i>`, `folder-<i>` | `file.ensure` | Ensures the managed certificate directories in parent-first order and repairs legacy root ownership |
| `key-<i>`, `copy-<i>`, `copylink-<i>` | `file.ensure` | Places the account's copy of key and leaf |
| `trust` | `ca.trust.ensure` | Trusts the Orbit root |
| `caddy` | `config.apply` | Applies the Caddyfile and reloads Caddy |

The Gateway renders every file whole and sends each Caddyfile and pool with the digest a `file.read` step recorded just before its write. The records and the catalog take the digest of the files as the sites rendered them at admission, as `route.update` and `route.destroy` guard theirs: a payload that went stale while the create waited for its hold refuses without writing.

The write replaces what the Node held at the read, as `route.publish_site` did. Its guard refuses only when the file changed between the read and the write. A read that finds a link in the file's place runs that file's unlink step, `file.ensure` absent, which never follows the link; the write then sends no guard. For any other read, the engine marks the unlink step done without an order.

The pool reload rewrites nothing: each file's guard is the digest of the bytes the install left. The Caddyfile and the pools use `/etc/caddy/.orbit-publish.lock`, and the records and the catalog `/run/lock/orbit-dnsmasq.lock`. Each `config.apply` step has its own `recovery_dir` under `/var/lib/orbit/executor/config-recovery`: `pool-install`, `pool-reload`, `caddy` and `dns`. Each input comes from the plan and the recorded reads, so a resend carries the same bytes.

The engine installs the Orbit root only under the one trust anchor `orbit-managed-root-ca.crt`, the file main and Swamp place, so either publisher replaces it. Before any request, `site-<node>-read-trust` reads the anchor and the Gateway step `site-<node>-trustcheck` checks it. An anchor that holds another root refuses there with `route.publish_failed`, because a same-name rotation leaves the new root without the subject-hash link `ca.trust.ensure` requires.

After an Orbit root CA rotation, route.create stays off in `ORBIT_ENGINE_KINDS` until the `ca.trust.ensure` rotation fix, which drops a replaced source's old `.pem` link before the update, is released and pinned and has repaired the subject-hash link on every development Node. Swamp rotating the file alone is not enough. Unrelated roots are never named.

Caddy's access is each site Node's first step after the signatures: one `posix.acl.ensure` order per access row and path, in the order of `RouteWebRootCommands::access`, for the user `caddy`. The deny over each checkout is a default entry `---` and an access entry `---`, each with `scope: tree`. Passage through each folder above the served roots is an access entry `--x` on that folder alone. The grant over each served root is a default entry `r-x` and an access entry `r-X`, each with `scope: tree`. A path that main skips when missing, such as Laravel's public storage, is `optional`.

Each order matches main's command for its row. A default order is `find -type d -exec setfacl -m d:…`, so it sets `mask: recalculate`. A tree access order is `setfacl -P -R -n -m`, so it sets `mask: keep` and `walk.special_files`. Both run as the checkout account under `runuser`, so they name it as `owner`. `setfacl -R -P` and `find -P` change a file with more than one name, so every tree order sets `hard_links: change`. The passage is root's `setfacl -m`, so it sets `mask: recalculate` and no owner. The executor runs no `setfacl`; it opens each path through its parent's descriptor and never follows a link ([`posix.acl.ensure`](/reference/executor#the-host-family)).

Main runs each access kind as one command over all its paths and stops after the first command that fails. The Gateway checks each tree order's answer so that a refusal leaves the access main leaves for the same Route. Both checks refuse with `route.publish_failed`, main's code for a failed access command.

`site-<node>-aclcheck-<k>` runs after the last order of tree order `k`'s kind, before the next kind. It refuses on `foreign_owner`, `inaccessible` and `unreachable`. `setfacl` or `find` run as the account fails on such a path, so main stops after that command. Every earlier command has run there, and no later one.

`site-<node>-aclcheck-all` runs after every access order, before the Node's next step. It refuses on `mount` and `hard_link` in any tree order, and main runs every later command. `setfacl -R -P` crosses into another mount. It also changes a FIFO, socket or device node with more than one name, which `hard_links: change` still leaves. A plain file with more than one name is changed, so it is no skip.

A check decides from its orders' recorded answers alone. A worker lost after it marked a check sent runs it again once its resend time has passed, so the decision after a restart is the same. A check waits on no Node, so no budget expires it however long the outage; its orders keep their own.

A failed order puts back each path it changed, and nothing after it runs; a cancel stops between two orders. Either way the access left is within main's for a command that failed at the same kind. A crash between two orders resumes the run at the next unsent order.

Between the checkout's deny and the grant of a served root, a live sibling Route on the same checkout answers 403, as on main, whose `setfacl` commands run in the same order. The proof measured about one second on each path. Closing that window is a follow-up.

It accepts `link`, which neither command follows or changes, and `special_file` on a default order, which `find -type d` never reaches. A missing optional root answers no change. An answer without a change count refuses too.

Each account the Node's steps write for is read first, before any request, with `account.read`: the Node's account for the leaf copies and the pools, and each other link owner. Its recorded answer gives the home, the primary group and the canonical name that owns the files, so a retry sends the same bytes. The Gateway step `site-<node>-accounts` then checks the answers. An account NSS does not resolve now refuses there, before anything changed, and the Route records `route.publish_failed`, as `route.publish_site` did.

The publication hold covers every Node of the plan: site and leaf Nodes, and each VPN Node with DNS work. A failed step records main's code for its chart step: `route.publish_failed` for `Install cert, publish site-<node>` and `private_dns.publication_failed` for `Publish private DNS-<i>`. A guard refusal records its chart step's code too, as main maps it.

Admission runs `route.create` on the engine only when all of these hold:

- Every Node with Caddy access rows reports `posix.acl.ensure` with the `posix.acl.tree`, `posix.acl.tree_options` and `posix.acl.tree_hard_links` features.
- Each site or leaf Node is an app-dev Node, and each Node with DNS work alone has the vpn role.
- No target Instance lies outside development, and the intent has no production placement and no `production_control`.
- Every Node with work reports the `host` family with `account.read` (agent 0.37.0), which also brings `file.read` and the `source_path` input of `file.ensure`.
- Every leaf Node reports `tls.csr_input`.
- Every owner name the Gateway records fits the owner pattern of the host primitives, `^[a-z_][a-z0-9_-]{0,31}$`.
- Each order fits the signer's limit with real 64-hex guards.

The owner names the Gateway records are the Route's account and each other link owner, so a name such as `Orbit` or `Dev.Team` keeps the Route on Swamp. A name NSS answers outside the pattern refuses at `site-<node>-accounts`, before any request.

An executor that reports the tree scope alone refuses `mask`, `owner` and `walk`. Agent 0.43.0 and later report `posix.acl.tree_options`. An executor without `posix.acl.tree_hard_links` refuses `hard_links`.

Any other `route.create` runs on Swamp as a whole. Routes that need an Ingress edge, Cluster Router LAN rules, a production `.env` or awake markers stay on Swamp in any case, as do Routes with other PHP-FPM pools.

### route.destroy

The engine runs the admitted withdrawal plan (`route_lifecycle.plan`, the plan of `operation-route-removal`) from host primitives that the Gateway composes. Every path, lock, owner, validator and unit arrives in the order. Its steps run in this order:

1. `account-<node>`, `identity-<node>`: `account.read` reads the account on each Route Node with a leaf or a pool to change. An absent account refuses before any step changes a file.
2. `dnsread-<i>-<file>`, `dnsunlink-<i>-<file>`: `file.read` reads the dnsmasq records and the private DNS catalog on each VPN Node. `file.ensure` removes a link that a read found in a file's place.
   `dns-<i>`: `config.apply` writes both files under the DNS lock `/run/lock/orbit-dnsmasq.lock`. dnsmasq tests the files. Then `dnsmasq` and `orbit-private-dns` restart.
3. `grace`: The Gateway waits until 31 seconds (TTL 30 s + 1 s) after the last DNS receipt, as Swamp's `route-dns-grace` does. It is a [timed Gateway step](#waits).
4. The reads and the guard: `caddyread-<node>` and `poolread-<node>-<k>` read the Caddyfile and each PHP-FPM pool with `file.read`. The Gateway's `guard-<node>` checks them. `caddyunlink-<node>` removes a link in the Caddyfile's place.
5. `withdraw-<node>`: `config.apply` writes the Caddyfile without the Route under the publication lock `/etc/caddy/.orbit-publish.lock`. Caddy validates it and reloads on every run.
6. `poll-<node>`: `http.probe` reads Caddy's admin API for up to 5 seconds. It succeeds once the API names none of the Route's domains.
7. `pools-<node>`, `leaf-<node>-<k>`, `leafhome-<node>-<k>`: `config.apply` converges each pool under the same lock. Then `file.ensure` removes each leaf folder and its copy in the account's home.
8. `sibling-<node>`: The Gateway completes a TLS handshake with another private Route on that Node, as `route.create`'s probe does. A Node that serves no other Route needs no probe.

Each read is its step's output, so a retry sends the same guard. A DNS file must still hold the bytes the Gateway rendered from at admission, unless its read already found the desired bytes. A file that another publisher changed after admission refuses with `owned_revision_conflict`, as on main.

The guard reads the Node's executor report on a connection of its own, never the engine's shared one. While no report answers, it asks again for up to 8 seconds: a lost reply or a missing report says nothing about the feature. Still unanswered then, the guard fails with `route.withdraw_failed`, never `owned_revision_conflict`. Both this wait and the content read end by the guard's 30-second budget, counted from its first send, so a run of the guard again after a lost worker has only what is left.

On a Node that reports `file.read_content`, the guard reads the Caddyfile's bytes with signed `file.read` orders in 32 KiB ranges (`CaddyfileContentRead`). Every range must report the same digest, and the joined bytes must hold it; a range of another file reads the file again from its start, within 20 seconds. Each range's order lives as long as its own request, at most 4 seconds. A range the executor fails, such as `file.read_failed` for a link or folder in the file's place, fails the guard with `route.withdraw_failed`, the code of main's failed site read; a missing file refuses `owned_revision_conflict`.

The withdrawal then removes only the Route's own site blocks (`CaddyfileGroups`): each block the admission render holds and the desired render lacks, such as the block of a clone's web-root Route, which shares one `# orbit:` marker with the clone's main Route. Each is cut out of the live bytes with the separator before it, so every other byte keeps its place: another Route's blocks that Swamp's merge mode published, their order, blank lines and the global options.

When the Node holds an own block in none of its rendered forms, the block counts as withdrawn only if no block left serves its names. An own block edited outside the Route, or kept under a renamed or removed marker, still serves them, and the guard refuses `owned_revision_conflict` before any write.

The guard reads hosts as Caddy reads site addresses: at any indentation outside a block, without scheme, path or port, anywhere in the remaining file, the text before the first marker included. Like Caddy's lexer, it drops each `#` comment that starts a token outside quotes. `withdraw-<node>` writes that result guarded by the digest of the bytes read, so a write since then refuses and is never overwritten.

On any other Node the Caddyfile guard accepts the render captured at admission and the desired render. Any other digest, a missing Caddyfile or another kind refuses the same way.

The Gateway renders each pool whole, with the gid and home that `account.read` answered, in place of withdraw.rs `merge_pool`. A shared pool must still hold its render at admission or the desired one, in a form a pool writer produces. Each scope's group may be the gid or the group's name, and a merge may leave a blank line after the last scope. The engine renders these forms for at most 8 scopes, and a pool with more runs on Swamp.

Any other content, such as a scope that another writer added, refuses with `owned_revision_conflict`. A shared pool that is absent stays absent. When a pool fails its write, test or reload, `config.apply` puts the pools back. The failure step `caddyback-<node>` then puts back the Caddyfile the guard read, or the one captured at admission on a Node without `file.read_content`. Its guard is the withdrawal just written. The Route keeps serving, and the Operation fails at `Converge PHP-FPM pools` with main's code.

A link in a file's place is removed without following it, and the file is then written without a guard. When the read found no link, the removal step is done without an order. Any other kind of file refuses.

Each `config.apply` keeps its recovery record in its own folder, `/var/lib/orbit/executor/recovery/operation-<id>/<step>`. The start refuses with `route.publication_held` while another open Route write writes or holds one of its Nodes, the VPN Nodes included (`RouteWriteNodes`).

The grace survives a restart of the consumer, the Gateway or Horizon: the run waits only what is left, never from zero and never less. A redelivered DNS receipt does not move that time. A cancel during the grace ends the Operation `cancelled` without withdrawing. The DNS answers stay withdrawn and the Route is kept, so the same command removes it.

A failed step records the Swamp chart's step name that it is part of. A read, guard, write or poll of Node 3's Caddyfile records `Withdraw site, remove cert-3`. The Route keeps the same `failed_step` and that step's error code. A guard conflict persists `route.withdraw_failed` or `private_dns.publication_failed`, as on main. The existing removal projection deletes the Route only after every step succeeds. It first moves the Route to `retiring`, as the Swamp `DestroyRouteAction` does, so a secondary web-root Route of an active Instance leaves its target while the Instance keeps its one authoritative Route.

Before `route.destroy` goes into `ORBIT_ENGINE_KINDS`, the operator checks the private DNS catalog on each development VPN Node. A catalog in a legacy key order, such as one that an older Swamp withdrawal merged, refuses at `Remove private DNS` on the engine. A Gateway-rendered DNS publish, such as `route.create`'s `dns.publish_records`, normalizes it first. Once a catalog is in the Gateway's form, Swamp's later withdrawals keep a form the guard accepts.

These removals stay on Swamp: `--offline`, a replacement Route, a public Route, a Process proxy, LAN rules, the Ingress edge, Caddy access, link or `APP_URL` writes, and a PHP version whose last pool leaves. A Route Node with a leaf or a pool to change must report `account.read` (agent 0.37.0). A production removal stays on Swamp too: a serving Node without the `app-dev` role, a DNS Node without the `vpn` role, `production_control`, or a production Instance on a serving Node.


### route.update

`RouteUpdateEngineFlow` runs a `--domain` change of a private Route from the admitted `route_update` plan (docs/cli/route/engine/update.mmd). It composes host catalogue primitives and reuses `route.create`'s checks, site parts and file rules ([route.create](#routecreate)). Its steps run in this order:

| Step | Work |
| --- | --- |
| `current` | Under the Node hold, before any other step: the stored Caddyfiles still equal what the catalog renders now |
| `site-<node>-<check>`, `lasting-<node>-<check>` | `route.create`'s account and trust checks for each phase, before the first request; a root rotation refuses `route.trust_rotation` |
| `csr-<i>`, `sign-<i>` | The leaves, as for `route.create` |
| `site-<node>-<part>` | `route.create`'s site parts with the early leaves, and a Caddyfile that serves the old and the new name side by side |
| `probe-<i>` | The TLS handshake with each serving Node under the new name |
| `dnsread-<i>-<file>`, `dnsguard-<i>`, `dnsunlink-<i>-<file>`, `dns-<i>` | `route.destroy`'s composition on each VPN Node: both files read, both guarded by the Gateway before either changes, a link removed, one `config.apply` |
| `cutover` | A Gateway transaction that marks the replacement `active` and the old Route `retiring`; its `done` row is the acknowledgement |
| `grace` | A [wait](#waits) that ends 31 s after the latest stored DNS receipt; a resend or retry never shortens it |
| `final-<node>-<part>` | The same site parts with the lasting Caddyfile and the late leaves |
| `withdraw-<node>-<part>` | The lasting Caddyfile through `config.apply` under its own digest, each old leaf's folders removed with `file.ensure`, and `http.probe` on Caddy's admin API until the old name is gone |
| `sibling-<node>` | Another site the Node serves, of any Route kind, still answers over TLS; a Node that serves none passes, one without an address fails |

The lasting Caddyfile is both the rendered-from and the desired file of `withdraw-<node>-caddy`, so a sibling change since then refuses `owned_revision_conflict`; otherwise it writes nothing and reloads Caddy. The leaf folders go after that reload, in the home the `lasting` account check read, and `withdraw-<node>-check` reads the admin API for 5 s at most.

The DNS steps come from the withdrawal composition route.destroy and instance.destroy share (`RouteWithdrawalSteps`, over a DNS-only `RouteWithdrawal`), with route.update's guard of both files before either changes (`RouteWithdrawalSteps::dnsGuard`). Each file's guard is what admission captured (`route_update.dns_guards`, RouteFileGuards): the records' bytes, and the catalog as rendered, in the canonical serialization, or as Swamp's withdrawal writes the render (`{}` for an empty map). A file that already holds the desired bytes passes too, and a catalog in the desired state's canonical bytes, which Swamp's catalog writers now produce, is kept as it is.

The `dnsguard-<i>` step checks both reads before either file changes: a changed answer, or anything but a plain file or a link at either path, refuses `owned_revision_conflict` and leaves both files as they were. A link is removed without following it, and its file is written without a guard. Every failure records main's code for its chart step (`NativeRouteUpdateProjection`), a guard refusal included.

A failure after the committed cutover is labelled `Withdraw the old site` or `Wait the DNS grace`, so `NativeRouteUpdateProjection` keeps the replacement authoritative and the old Route `retiring`; it never demotes it. A retry of the same Route and replacement is forward only: when the chain's earlier engine Operation committed the cutover, the retry runs only `current`, the `lasting` checks, `grace`, `final-<node>-<part>`, `withdraw-<node>-<part>` and `sibling-<node>`, from that Operation's stored plan, signed leaves and DNS receipt times.

One chain never mixes engines: a retry of an update that was bound to Swamp, or whose Swamp start was uncertain or timed out unbound, stays on Swamp, and `StartSwampRun` refuses a Swamp start of an engine-started chain with `route.update_engine_chain`. A retry resumes from the attempt that committed the cutover, past any later attempt. Under the Node hold, it refuses with `route.publication_stale` when the Caddyfile the catalog renders for that Node differs from the stored lasting one, because a sibling Route changed there.

A first attempt captures its plan again under the Node hold, before any step is sent, and refuses the same way when its side-by-side or lasting Caddyfile differs from the stored one.

Both checks are the `current` step, which every other step waits for. It renders whole Caddyfiles, so it runs as a Gateway step outside any transaction, not in the bind's write transaction: on a Node with a large Caddyfile that would hold SQLite's write lock for seconds. The bind takes the Node hold, and from its commit every other Route write on those Nodes is refused, so the step sees what the bind saw. A refusal fails the step with `route.publication_stale` before any order is sent.

The Operation then fails with that code and frees its lock and Nodes, on a first attempt and on a retry after the cutover alike. No Route projection runs, so neither Route changes.

An update bound before route.update composed host primitives may still hold `site-<node>`, `dns-<i>`, `final-<node>` or `withdraw-<node>` steps on `route.publish_site`, `dns.publish_records` or `route.withdraw_site`, actions this release deletes from the executor. While such a step is pending or sent, the engine fails it with its chart step's code (`route.publish_failed`, `private_dns.publication_failed`, `route.withdraw_failed`) before it is signed or sent, as instance.destroy fails its old-shape steps (`Engine::retire`); a step that already ended keeps its outcome.

The update is receipt-bound, as `instance.destroy` is. In one transaction the Gateway binds the steps and takes the Route's Operation lock. Neither a failure nor a cancel ends the run while an order it may have published has no terminal receipt; it sends no new order meanwhile. A Gateway step whose worker was lost after it was marked sent runs again at its next deadline or nudge.

An engine-run `route.update` and any other Route write never queue behind each other: whichever is second is refused with `route.publication_held` when both write one Node (a serving or edge Node, a Node the old site leaves, or a VPN Node; `RouteWriteNodes`). The engine start checks in its bind transaction; any other Route write checks right after its record exists, before it holds or dispatches. Swamp writes among themselves keep their publication holds and queue as before.

The bind reads each write's Nodes from its `write_nodes` column, which every save fills from the input, and filters kind and state in SQL, so it reads no Operation input while it holds the write lock. An update that resumes a committed cutover writes, fences and holds the cutover owner's Nodes alone (`write_nodes` and `RoutePublicationHolds`), so a Node only on its own plan blocks no other write.

A timed-out write whose run is not proven stopped counts as writing until it settles. The Route writers whose Nodes are known only at their step (`node.role_relocate`, `instance.register`, `cluster.router_set`, `cluster.router_unset`) and an engine-run update refuse each other fleet-wide.

The Operation lock names the old Route, so `route:destroy` of the replacement refuses with `operation.target_busy` while the update is open.

A public Route, a publication or web root change, the Ingress edge, a LAN rule and every URL write (`APP_URL` lines and whole `.env` files) stay on Swamp. An update that moves private DNS records the VPN Node's records and catalog digests at admission; a VPN Node without them keeps the whole update on Swamp.

The engine admits an update only through `route.create`'s gate (`RouteEngineFlow::admitNodes`), over every Node it reads or writes; those Nodes also need `http.probe`. Caddy access rows, a Node that is not an app-dev Node, a DNS Node without the vpn role, a target outside development, a production placement or `production_control` keep it on Swamp. The publication hold covers the same Nodes.

### instance.create

The engine runs container clone creation (including task copies, Conn clones, Processes, and nested-fleet clones) from its admitted `direct_provisioning.container` intent using the executor's [instance family](/reference/executor#the-instance-family). Rust admission uses the same `is_fleet_node` helper as firewall planning to set `security.shifted=false` for Btrfs inner volumes on nested App Dev. The helper requires the Gateway's fleet marker and the Node's public SSH address `10.232.2.12`. The start guard compares the copied volume's configuration with that intent.

Its steps run in this order:

| Step | After | What it does |
| --- | --- | --- |
| `clone` | | Copies the default's seed snapshot with its ACL, NIC, T3 proxy, and route rules. |
| `fetch` | | Fetches the branch into the Node's mirror using a short-lived read credential blob. |
| `copy_volume` | | Creates the inner volume for a nested-fleet copy, taking a [spare volume](/reference/development-containers#spare-volumes) when available. |
| `prepare` | `clone` | Writes only the files that differ from the [seed manifest](/reference/development-containers#the-seed-manifest), delivered as one blob. |
| `start` | `prepare`, `copy_volume` | Verifies both copies match the seed, attaches the volume, checks the network guard, starts the copy, and sets hostnames. |
| `club_key` | `start` | Writes the Club key for a nested-fleet copy into `/run`. |
| `checkout` | `start`, `fetch` | Checks out the branch, cleans a task copy when needed, and merges `.env`. |
| `spare` | `start` | Prepares the default's next spare inner volume in parallel. |
| `t3` | `checkout` | Starts T3 or the Conn Server and returns two sessions (plus an optional reserved-clone pairing link when `instance.t3_pairing` is in `features`) sealed to the Gateway's key. |
| `stop` | `clone` | Failure step that runs only when an earlier step fails. |

The Gateway unseals the sessions without using a vault and records `route_publication: deferred` (`engine_completion`), leaving Route publication to `instance.complete` on Swamp.

It has two plans ([A plan inside a kind](#a-plan-inside-a-kind-chosen-per-project)). `predating` runs the steps above. `composed` runs for a Project with `instance.create` in `engine_composed` whose default's seed is composable. Until its composition lands, `composed` holds the same steps.

### instance.destroy

The engine accepts `--force` for one container clone in development. The clone cannot be the default and must have a saved Incus identity. The plan cannot require database or Valkey cleanup, Process or Schedule teardown, custom teardown, a CI hold release, or waiting for a create or completion. The Node must report every catalogue primitive the removal composes, and each feature it needs of them (below), independently of `instance.create`. Other removals keep their full Swamp workflow.

A clone that owns private Routes withdraws them before its container changes, when the admission rendered each Node's whole state without them (`route_engine`) and captured the files it replaces (`route_guards`, as `route.destroy`'s admission does). LAN rules, the Ingress edge, and a PHP version whose shared pool empties stay on Swamp, as does a Node that lacks one of the host primitives. The withdrawal runs [route.destroy](#routedestroy)'s steps and guards, composed by the same `RouteWithdrawalSteps`, without the DNS grace (a destroyed name has no new target):

1. `account-<node>`, `identity-<node>`: the account is read for a pool or a leaf to change on the clone's Node.
2. `dnsread-<i>-<file>`, `dnsunlink-<i>-<file>`, `dns-<i>`: `config.apply` writes each VPN Node's DNS files without the Routes' answers.
   Its guard is `route.destroy`'s. The read digest passes only as the admitted catalog in the Gateway's, main's Swamp or the canonical bytes, or as the desired one. Swamp's writers write the canonical bytes, and a file already in the desired state is written unchanged.
3. `caddyread-<node>`, `poolread-<node>-<k>`, `guard-<node>`, `caddyunlink-<node>`, `withdraw-<node>`, `poll-<node>`, `pools-<node>`, `leaf-<node>-<k>`, `leafhome-<node>-<k>`, `sibling-<node>`: the sites, pools and leaves leave the clone's Node, then another Route on the Node must still answer.
4. `release`: The Gateway records `route_withdrawn_at` on the removal and frees the Route Nodes, as the Swamp run's release step does.

Every Route must be served by the clone's own Node. The removal holds every Node whose files it replaces alone, DNS Nodes included, until `release` frees them. A removal promoted after waiting runs on Swamp. Only a serving Node with an active `app-dev` role and DNS Nodes with an active `vpn` role run here. A retry of a removal that already withdrew its Routes runs the container's removal alone.

The withdrawal starts only after the container's `read`, `check` and list checks below pass, so a refused list sends no write and the Route stays published. The container's `stop` waits for `release`.

A failed withdrawal step, any of the steps above but `release`, fails as `route.withdrawal_failed` at `Withdraw the Route` before the container changes. Its `withdrawal_error_code` is main's code for the same work (`RouteWithdrawalSteps::mainCode`): `dns.check_failed`, `dns.restart_failed` or `dns.write_failed` for the DNS files, `route.pool_failed` for the pools, `route.withdraw_unverified` for the Caddy read-back, `caddy.publish_busy`, `route.publish_lock_invalid` or `route.publish_lock_failed` for the publication lock, and `route.withdraw_failed` for the other site steps. The journal keeps the primitive's code, and a guard conflict stays `owned_revision_conflict`. Any failed `pools-<node>` runs `caddyback`, which restores the Caddyfile captured at admission, as on main.

An Operation bound before this release never sends its `dns-<node>` or `withdraw-<node>` step again. While such a step was never published, the engine fails it first, before a deadline or retry can send it. It ends `route.withdrawal_failed`, and the Route stays, so the destroy runs again on the composed steps. A published one keeps its fence until its own receipt. A step that already ended keeps its outcome.

The container's removal composes catalogue primitives on the clone's Node. Its changes run in main's order. Each step waits for the one before it, so a failure leaves in place what main's left at the same failure. The lists that the spare and rule deletions read, and their checks, run first. They come before `stop` and before a Route withdrawal. A refusal that a list makes sends no write, and the Instance stays as it was:

| Steps | Primitive | Work |
| --- | --- | --- |
| `read` | `incus.instance.read` with `expanded` | The container's status, configuration, type, `ephemeral` and expanded disks; a fresh read, no journal |
| `check` | Gateway | Refuses an instance that is not a container on the admitted pool, a custom volume that a profile attaches, or an answer that is not the typed read |
| `volumes`, `plan` | `incus.volume.list`, Gateway | With an inner volume: its spares, listed by the prefix `spare-inner-<id>-` alone; refuses more than 4 |
| `rules`, `ruleplan` | `ufw.rule.list`, Gateway | The rules under `orbit:instance-<id>-`; refuses an `unaddressable` one or more than 16 |
| `stop` | `incus.instance.ensure` `stopped` with `force` | Only when the container is there and not `Stopped`, a `Frozen` one included; an ephemeral one goes with the delete |
| `guard` | Gateway | Refuses a container whose own configuration sets `security.protection.delete` (`true`, `1`, `yes` or `on`, in any case, as Incus reads a boolean), after its stop and before any detach, as main's delete refused it |
| `detach-0`…`detach-3` | `incus.device.ensure` absent | Each of the container's own custom-volume disks, such as `inner-pool` |
| `delete` | `incus.instance.ensure` absent with `force` | The container with its snapshots, forced as main's `incus delete --force` |
| `inner`, `build`, `spare-0`…`spare-3` | `incus.volume.ensure` absent `with_snapshots` | The inner volume, its builder and each spare `volumes` listed |
| `acl` | `incus.acl.ensure` absent | The ACL in `default` |
| `relist`, `verify` | `incus.volume.list`, Gateway | Refuses the container's volume still listed, listed by the container's name alone |
| `rule-0`…`rule-15` | `ufw.ensure_rule` | Each rule `rules` listed, sent back with `ensure: absent` |
| `discard` | `discard` with `legacy` | Both engines' freeze state, under the Instance's own target lock |
| `file-*` | `file.ensure` absent, `recursive` | The mail folder, the mirror and its seed staging, the task base scratch, the hibernation files, then the executor's emptied freeze-state folder |

Every list and read must be the typed answer: a missing or mistyped inventory refuses `instance.removal_incomplete` where it is read, and never counts as empty. The lists are known only at run time, so their deletions are bound slots that `needed` skips.

The deletions read the lists taken before `stop`. Nothing in between adds or changes an owned rule or spare. The Gateway writes the `orbit:instance-<id>-` rules only in an Operation on the Instance, and the removal fences the Instance from its admission to its end. A `spare-inner-<id>-` volume is made only for a copy seeded from this Instance's inner volume, and a clone never seeds a copy.

Admission requires `incus.instance.read_expanded`, `incus.instance.stop_frozen`, `incus.device.ensure_fenced`, `incus.acl.ensure_fenced`, `ufw.ensure_rule_tuple`, `ufw.ensure_rule_fenced`, `discard.fenced` and `discard.legacy`, and for an inner volume also `incus.volume.ensure_fenced` and `incus.volume.absent_snapshots`. The public step follows the operation that failed: a failed `stop`, or the forced `delete` of a running ephemeral container that `stop` left to it, answers `Stop the container`; any other failed step answers `Delete the container`. Both answer `instance.removal_incomplete`, as main's codes did.

Known differences from main, in what the removal answers:

- The removal never answers `instance.removal_dataset_taken`. Incus 7.0.2 deletes an instance or a volume whose dataset is missing, so the removal holds no dataset repair. A refused delete answers `instance.removal_incomplete`.
- `error.detail` is diagnostic text. The primitives log their detail on the Node. A failed step usually answers the fixed sentence with `stderr_recorded: false`, and the code and the failed step are main's.
- In legacy mode, `discard` can store `instance.restore_readers_busy` after the helper already discarded its state. That step fails. A retry discards again, because both discards are repeatable.
- A cancel stops the removal at the next step boundary, after each published order's receipt.

Known differences in what the removal refuses or leaves. Each refuses `instance.removal_incomplete` at the step named:

- An owned rule that `ufw.ensure_rule` cannot address refuses at `ruleplan`, before `stop`. Main deleted such a rule by its text. The container stays as it was.
- The custom-volume disks are detached before the delete. A delete that Incus refuses for a cause other than protection leaves them detached, where main's left them attached.
- A delete protection set only through a profile refuses at `delete`, after the detach. The volume stays.
- A dependent disk that the Instance owns refuses at its `detach` (`incus.device_dependent`), and the container stays. Main's forced delete took the dependent volume with the container. Beast held none on 2026-11-29.
- A `read` answer larger than the 60 KiB reply bound refuses at `read` (`incus.output_too_large`) and changes nothing. Main read the instance without that bound. Beast's largest read was about 16 KB on 2026-11-29.
- The deletions run in slots. A list longer than its slots refuses before `stop`: more than 4 own disks at `check`, 4 spares at `plan` or 16 rules at `ruleplan`.
- A custom volume that a profile attaches refuses at `check`, before any change.

`guard` reads only the container's own configuration, as Incus reads a boolean. The expanded read answers no profile configuration. Orbit never writes the key to a profile, and on 2026-11-29 no profile in any of beast's 10 projects set it.

An Operation bound before the lists moved keeps the steps it bound, in their old order (the engine reads each step's `after` from its row). The steps are named as before, and each deletion reads the `rules` or `volumes` answer by name, so such a run ends as it would have.

An Operation bound before this release still has main's one `remove` step on the deleted `instance.destroy` action. A `remove` that was never published fails as `instance.removal_incomplete` at `Delete the container` before any deadline or retry sends it (`Engine::retire`), and the retry runs the composed steps. A published `remove` may still be deleting on its Node, so it keeps the Instance's fence and is never resent. Its own terminal receipt decides the Operation, as on main.

An order the old release claimed but never delivered, or that expired undelivered, sends no receipt. The step waits until its first order's expiry plus its budget. Then it fails with `instance.removal_incomplete`, and the Instance stays removing. A retry or the reaper runs the composed steps. The same holds for the removal's published `dns-<node>` and `withdraw-<node>` steps, which then fail `route.withdrawal_failed`.

The Gateway binds the steps and takes the Instance's Operation lock in the same transaction, before publishing the start. The existing removal projection deletes the records only after every step succeeds.

The removal can still be cancelled during order preparation, deadline scheduling, and setup of the Node's order consumer. After setup and just before publishing, the Gateway checks cancellation and records the first order's signed expiry under the same Operation lock. From then on, a lost order acknowledgement, cancellation, expiry, or order refusal cannot release the Instance lock: none proves that the Node did not act.

The Gateway resends the same step with a fresh nonce only within the Node journal's guaranteed replay window. A repeat must expire by the first order's expiry minus the Node's 10-second acceptance window plus 24 hours of journal retention. After that, the Operation stops issuing orders and stays fenced pending a matching terminal receipt or authoritative recovery. An absent record after compaction does not settle the removal.

A Gateway step that refuses (`EngineStepRefusal`) records its code and its detail as the step's `error_detail` and the Operation's `error.detail`. The detail is a fixed sentence with only numeric IDs, step names and fixed codes. A string read from a file, a Node's reply, an exception or user input stays in the exception's message, which nothing records.

A terminal receipt, including the original result in a nonce replay, must match the Node, Operation step ID, action and target. A terminal failure keeps the removal intent for the existing retry rules and exposes a bounded, redacted diagnostic in `error.detail` when the receipt carries one. If no complete line fits in the tail, the error records that the diagnostic was omitted rather than exposing part of a line.

### process.start and process.stop

PHP binds a Rust receipt plan for a plain Node-owned unit or Docker container on a development Node with the `app-dev` role. The start or stop sends `converge`. Docker also reads the existing container and binds its ID before the change. A running systemd unit is enabled at boot. A stopped one is disabled and receives the final stop.

A plain Node Process without the required executor plan, action or feature returns `409 process.executor_unavailable` before recording an Operation. The PHP engine still handles supported app-dev Instance Processes.

For a Node Docker Process, the signed read verifies the Process ownership label and journals the first container ID. Start and stop send that full ID as `expected_id`. Restart uses that ID and the observed start time. The executor refuses a replacement at the name.

A unit's step composes the catalogue primitive `systemd.unit.ensure` in its strict form: the Gateway sends the unit name, `enabled`, the state, a 20 s `budget_ms`, which parity strict mode applies to each `systemctl` call as the base's `timeout 20` did, and `strict: true`, and a stop also `final_stop: true`, Swamp's plain `Stop the unit`. Strict keeps the process family's unit rules: a loaded unit, exact states and a code per phase. The Node must report the action and every feature in `ProcessControlEngineFlow::UnitFeatures` (`systemd.unit.strict` and `systemd.unit.strict_parity`; an executor with strict mode alone, such as agent 0.42.0, takes the Swamp branch).

For an Instance container, the PHP engine composes `docker.container.ensure` in its [parity form](/reference/executor#the-docker-family): the Gateway sends `parity: true`, the container name, the state, the image from the Process record and `timeout_seconds: 20`, the limit of each Docker request as the base's `timeout 20` on each `docker` command. Parity keeps the process family's container rules: one read, the change only when the status differs, and a read-back of the status and the image, with a code per phase. The Node must report the action and every feature in `ProcessControlEngineFlow::ContainerFeatures` (`docker.container.parity`; an executor with the docker family alone, such as agent 0.43.0, takes the Swamp branch).

The primitive's code stays on the engine step. The public failure reads as a base run's: its detail names `process.ensure_state` and the process family's code for the phase, such as `process.ensure_state process.apply_failed` for `unit.apply_failed` or `docker.api_failed`. `ProcessControlEngineFlow::BaseCodes` holds the map:

| Primitive code | Public code |
| --- | --- |
| `host.input_invalid`, `docker.input_invalid` | `process.input_invalid` |
| `unit.missing` | `process.unit_missing` |
| `docker.container_missing` | `process.container_missing` |
| `unit.apply_failed`, `docker.api_failed` | `process.apply_failed` |
| `unit.stop_failed` | `process.unit_stop_failed` |
| `unit.read_failed`, `docker.readback_failed` | `process.read_failed` |
| `unit.state_mismatch`, `docker.readback_mismatch`, `docker.image_mismatch` | `process.state_mismatch` |

The cutover follows `Engine::retire` (`ProcessControlEngineFlow::RetiredActions`). A step bound to the deleted `process.ensure_state` before the release fails as `process.apply_failed` while it is pending or sent, before any order is signed, and a late receipt settles nothing. The Operation then records `operation.native_failed` with the step's change (`Start the Process`, `Stop the container`) and the detail `process.ensure_state process.apply_failed`, as a base run's failed change did. A new admission binds only `systemd.unit.ensure` or `docker.container.ensure`.

Eligibility comes from the Process and its placement, for both verbs, so one Process never splits its lifecycle across engines. These throw `EngineUnsupported` and run their whole Swamp workflow:

- a dev-server Process (`vp-dev`, `vite`), whose start publishes a dev route, checks its listener and marks it awake;
- a Process of an Instance not placed on app-dev, such as a production release layout;
- any intent with a `container`: a unit in an Instance container, whose app-account move is a script, and a Gateway release container;
- a Node's host systemd unit that runs Horizon, whose unit carries the renderer's long-drain stop directives, so its stop waits for its drain;
- a Node Process whose intent names another Node;
- any intent with `production_control`, a production release.

The production limit uses the Gateway’s recorded placement independently of the executor’s report. The PHP engine continues to require development placement for its Instance controls.

PHP admits a plain Node Process when its Linux Node is active, has the `app-dev` role and is placed in development. The executor must report the required capabilities.

[`process.restart`](#processrestart) takes the same admission. All three kinds are receipt-bound, as `instance.destroy` and `tasks.sync` are (`EngineDefinition::ReceiptBound`, which each receipt-bound flow sets). The run, its steps and its lock (`process:<id>`, `Engine::fenceKey`) commit in one transaction before the start event. Binding also refuses `operation.target_busy` while another open Operation, on either engine, acts on the Process (`EngineTargetFence`). While the lock is held, Process admission refuses `operation.target_busy`, and so does every synchronous Process writer under the runtime lease (a direct start or restart, a bootstrap or reconverge, a direct removal), before it changes the row or the runtime.

A collector of the AI router checks the lock before it writes or calls its Node again. A removal that would delete a fenced Process (an Instance, a Node, the analytics role, a database server) is refused `operation.target_busy` at admission, and a Process start or stop does not bind while such a removal is open. If a row is gone when the receipt arrives, the run still ends and frees its lock.

No budget fails a sent step and no expiry ends the Operation. A lost receipt is resent under the same step ID with a fresh nonce, and the Node's journal answers the stored result. The Process stays fenced until a terminal receipt. The step settles only on an `applied` receipt from its own Node, action and target.

The end goes through `ProcessControlProjection`, so the success rows and result (`ready`, `state`) are the ones a Swamp run records. A failure records `operation.native_failed` with the Swamp step its phase stands for. That is the change (`unit.missing`, `unit.apply_failed`, `docker.container_missing`, `docker.api_failed` …: `Start the Process`, `Stop the container` …), `Stop the unit` (`unit.stop_failed`), the check (`Check the unit`, `Check the container`) or the assert (`Verify the state`). A cancel waits for a published order's receipt, then records no error code, as a cancelled Swamp run does.

### process.restart

Restart takes the same admission and Process lock as start and stop. A plain Node systemd or Docker Process uses the Rust receipt plan. The read and restart steps below run on the Process’s own Node.

A unit needs `systemd.unit.read`, `systemd.unit.restart`, `systemd.unit.read_replay` and `systemd.unit.restart_parity`. A container needs `docker.container.read`, `docker.container.restart`, `docker.container.read_replay` and `docker.container.restart_parity`. A Node container also needs `docker.container.read_membership` and `docker.container.restart_by_id`.

A Node Service attachment or custom proxy keeps serving through its existing endpoint after the restart. The plain Process plan writes no route files and takes only the Process lock.

| Step | Unit | Container |
| --- | --- | --- |
| `read` | `systemd.unit.read` with the unit, `budget_ms` 20000 (the base's `timeout 20` per call) and `replay: first` | `docker.container.read` with the container name, `timeout_seconds` 20 and `replay: first`. Node controls also check the Process label. |
| `restart` | `systemd.unit.restart` with `parity`, the boot policy as `enabled` (as for a start, disabled on demand), `expect_invocation` the read's `invocation_id`, `budget_ms` 20000, `call_ms` 60000, `polls` 30 and `poll_ms` 1000 | `docker.container.restart` with `parity`, `expect` the read's `id` and `started_at`, `timeout_seconds` 20 and `restart_seconds` 60. The PHP engine also sends `image`. |

Every send of `restart` rebuilds the same input from the recorded `read` output, so a resend pins the same run. With `replay: first` the executor journals a read's first answer, success or failure, and answers it to every send of the same step. So a lost read receipt never pins a run that started after the first read: the restart then finds another run and answers `already`, as the journaled `process.read_instance` did.

The Rust plan sends the journaled read through the signed orders subject and saves its receipt output. A unit restart uses the recorded `invocation_id`. Docker binds `id` and `started_at` from the same output through two `input_from` references. A pending source waits. A completed source with missing or invalid evidence fails the dependent step.

The PHP engine uses `ProcessControlEngineFlow::evidence` to validate the output from its Instance controls. Both paths resend with the same step identity. The executor journal and the restart note keep each Operation to one restart.

The end records through `ProcessControlProjection`, as a Swamp restart's does: `ready` and `state` `active` or `running`, and the desired state `running`.

A failure records `operation.native_failed` and the detail the process family's run recorded: `process.read_instance <code>` for the read and `process.restart <code>` for the restart, with the family's code for the primitive's (`unit.read_failed` is `process.read_failed`, `unit.boot_failed` `process.boot_failed`, `docker.api_failed` and `docker.record_failed` `process.apply_failed`, `docker.image_mismatch` `process.state_mismatch` …). The primitive's own code stays on the engine step.

A failed `read` records the first Swamp step on the Process (`Set boot policy` for a unit, `Restart the container`). A restart's boot policy also records `Set boot policy`. A failed `restart` otherwise records the change (`Restart the Process`, `Restart the container`), including its read before the restart, its note and an attempt never resolved, the check (`Check the unit`, `Check the container`) for a read after it, or `Verify the state` for a new run in another state or no new run.

A restart step bound to the deleted `process.read_instance` or `process.restart` before the release fails at `Engine::retire` while it is pending or sent. A read fails as its runtime's read did on main: `process.read_failed` for a unit's `systemctl show`, `process.container_missing` for a container's inspect (`ProcessControlEngineFlow::RetiredActions`, by the intent's `runtime`). A restart fails as `process.apply_failed`. The failure reads as a base run's for that phase, such as `process.read_instance process.read_failed` at `Set boot policy` for a unit, or `process.read_instance process.container_missing` at `Restart the container` for a container.

### schedule.enable

The engine enables a retained host Node timer (`trigger: node`). One step, `timer`, sends `systemd.unit.ensure` with `strict` and `report` for the Schedule's own `orbit-schedule-<uuid>.timer`, which the Gateway names, and settles only on its reported read-back (`StepSpec::success` `output`). A failed `unit.read_failed` records `check_timer`, `unit.state_mismatch` `Check the timer`, and any other code `timer`; the public detail names `schedule.ensure_timer` and the process family's code, such as `schedule.ensure_timer schedule.timer_missing` for `unit.missing`.

A step bound to the deleted `schedule.ensure_timer` before the release fails at `Engine::retire` as `schedule.apply_failed` while it is pending or sent, and the Operation records `operation.native_failed` at `timer` with the detail `schedule.ensure_timer schedule.apply_failed`. The Node must report the action and every feature in `ScheduleEnableEngineFlow::Features` (`systemd.unit.strict` and `systemd.unit.strict_parity`; an executor with strict mode alone takes the whole Swamp path). Production stays on Swamp by placement: the Schedule's Node must be an app-dev Node placed in development, and an Instance's timer needs an Instance placed on app-dev, whatever the intent carries; the end goes through `ScheduleControlProjection` (`ready: true`).

The kind is receipt-bound like a Process start. The run holds the Schedule's own lock (`schedule:<uuid>`), so the owner's other Schedules stay free. Its step settles only on an `output` receipt whose read-back shows the timer enabled and active with an answered next elapse (`EngineEvidence`); other output fails it as `engine.receipt_invalid`.

While the run holds its lock, any admission for that Schedule, a create's reservation included, refuses `operation.target_busy` before changing the row. A failure records `operation.native_failed` with failed step `timer`, `check_timer` or `Check the timer`, by the phase that failed. A native cron Schedule keeps its synchronous Swamp trigger and never reaches the engine. A timer in a production release (`production_control`) or one that requests runs inside an Instance container (`container`) throws `EngineUnsupported` and runs `operation-schedule-control` or `production-schedule-control`.

### tasks.sync

The engine runs `task:sync` of a [task copy](/reference/tasks#bring-main-into-a-copy) (an intent with `copy`) as the chart `docs/cli/task/engine/sync.mmd` draws it. After `instance.fetch_branch` it composes [catalogue primitives](/reference/executor#primitives) alone, on the Node or in the copy (`at`, user `agent`).

The copy's Node must report these actions: `instance.fetch_branch`, `git.history.read`, `git.worktree.read`, `git.ref.ensure`, `git.bundle.ensure`, `git.fetch`, `file.ensure` and `account.read`. It must also report the features `instance.fetch_seed`, `git.history.ref`, `git.history.common_paths`, `git.fetch.objects_only`, `git.worktree.renames`, `git.worktree.counts_only`, `git.at_safe_directory` and `git.at_overridden_keys`. Every git step with `at` needs the last two to read the copy's work tree as `agent`, also when its configuration sets `core.hooksPath`, as Vite+'s hooks do.

An executor without one of the git features, such as the 0.44.0 pin, runs the whole sync on Swamp. The intent must name the group's own running copy on that Node, with its runtime, branch, mirrors and published commits in the flow's shape. Any other intent, a Project that reads with the Gateway's GitHub CLI login, or a Node without one of them runs the whole `operation-task-sync-copy` workflow.

For development with the Rust worker enabled for sync, PHP stages the admitted credential under the target Node's content key. It commits the owner, plan, run ID, receipt-bound steps and Instance fence together before publishing the start event. The Rust worker keeps the fence through the last signed receipt. PHP projects the committed finish and retires the credential. Disabling the setting affects new admissions, so keep the worker available until its open syncs drain. [Gateway settings](/reference/gateway-environment#rust-development-sockets)

| Step | After | What it does |
| --- | --- | --- |
| `fetch` | | `instance.fetch_branch` with the default branch into the copy's mirror, with the read token minted at routing. |
| `head` | `fetch` | Gateway: the head the fetch receipt returned, or `tasks.default_branch_missing`. |
| `read-ref`, `kept` | `head` | `git.history.read` of `refs/remotes/origin/<default>` and whether the copy holds the head. The counted `git.worktree.read` of the copy (below). |
| `plan` | both | Gateway: the copy's top folder, branch and commit as main checked them (below), the origin value, `bundled` and `changed`. |
| `scratch-absent`, `scratch`, `pin-read`, `pin`, `bundle` | `plan` | On the Node, only when `bundled`: a fresh 0700 scratch folder, the pin `refs/orbit/task-base-<instance>` set from its read value, and the bundle of the pin without the copy's origin and branch commits. |
| `gid`, `guest-absent`, `guest`, `push`, `import` | `plan`, `bundle` | In the copy, only when `bundled`: the agent gid, a fresh `0:0 0755` bundle folder, the bundle pushed as `0:<gid> 0640`, and its objects fetched as `agent` without a ref. |
| `imported` | `import` | Gateway: the bundle brought the head. |
| `drop-*` | `imported` | Only when `bundled`: the Node scratch, the pin (read first), `<mirror>.seeding` and the copy's bundle folder removed before the ref moves, as main cleared them right after the bundle. A failure names `Bring in the base`. |
| `move` | `drop-guest` | `git.ref.ensure` of the remote ref to the head from the value read, only when `changed`. |
| `moved` | `move` | Gateway: the move's own receipt settles another writer (below). |
| `facts`, `kept-after` | `moved` | The ref, the start, `behind_by`, the merge base and the approved commit held. HEAD's branch, its commit and the branch's existence again. |
| `base` | `facts` | Gateway: the ref holds the head; a ref that names nothing fails the import, as main's `rev-parse --verify` did. |
| `approved`, `paths` | `base` | `is_ancestor` of the approved commit, only when held, as an optional read: its failure answers `approved_held: false` and keeps every other fact. `common_paths` against the head and the published commits. |
| `sync` | `paths`, `kept-after`, `approved` | Gateway: the base evidence, exactly as `instance.sync_base` answered it. |
| `clear-*` | `sync` | The same four as `drop-*`, again, after the sync. |
| `clear_after_failure-*` | | The same four as failure steps, in the same order, after a failed or cancelled step, as the Swamp cleanup job runs. The pin is always read before an unpin. |

The same errors keep main's codes:

- `git.ref_conflict` on `move` fails as `tasks.base_ref_mismatch`.
- A `move` whose first send answers 0 changes fails the same way. The ref held another value at the read, so another writer put the head there.
- A resend of `move` that finds the ref at the head succeeds. It found this move's own write, whose `done` was lost.
- A first receipt delayed past a resend is read the same way, an accepted limit of a rare interleaving. The ref still holds the head the sync wanted.
- A ref that does not hold the head after the move fails as `tasks.base_ref_mismatch` too.
- Every other failure, a primitive's code or a Gateway check (`instance.sync_base_failed`), projects as `tasks.sync_failed`. The failed step is `Bring in the base`, or `Discard the base scratch` for a `clear*` step.

`kept` and `kept-after` send `renames` and `counts_only`. The answer holds HEAD's commit, its short branch name, whether that branch exists, the top folder and the counts. It lists no path or other branch, so no name main took refuses it.

`plan` trims the top folder and the branch of Unicode white space, as main's `str::trim` did. They must be `/srv/workspace` and the task branch. A tag of the branch's name makes Git answer `heads/<branch>`, which fails as on main. HEAD must name a commit.

Main also compared every local branch before and after the import, only for its failure `HEAD or a local branch moved during the import`. The counted read lists no `refs/heads/`, and the full read refuses names main took. So the sync compares HEAD, its branch, the branch's existence and the head commit before and after, and no other branch. This is an accepted limit: a concurrent writer that moves another local branch during the sync is not detected, and no sync output depends on another branch.

A Gateway check that refuses records main's public detail and `stderr_recorded`, such as `the origin has no default branch`. A Git, file or account primitive's failure carries its code and no diagnostic, so its detail is the generic sentence. The code and the failed step match main's.

Every cleanup chain reads `<mirror>/HEAD` with `file.read` first, as main's `present(<mirror>/HEAD)` did. A mirror without `HEAD`, as a failed fetch can leave, holds no pin: the pin is not read, and the seed's staging and the copy's folder still go. A pin read that fails while the mirror is there stops the chain, as main's read failure did.

The counted read refuses some copies that main read: an active split index or a stale `sharedindex.*` file, `HEAD` on a chain of symbolic refs, and a symbolic `refs/stash`. Copies never enable a split index, and the other states are rare. Such a sync fails as `tasks.sync_failed` at main's step. This is an accepted limit, of the same class as the counted read's refusal of a symbolic `HEAD` branch.

A work-tree-only rename or copy (`git add -N`) counts as the full read counts it, so `uncommitted` can differ from main's by one: 1 against 2, or 2 against 3. Neither turns a zero count into a nonzero one or back, so `work.state` and `empty` are unchanged. This is the accepted difference of `renames` (#4312).

On the base-ref mismatch the two paths differ by design: the engine's compare-and-swap refuses as `tasks.base_ref_mismatch` and keeps the other writer's ref, as `instance.sync_base` did, while Swamp's phase force-fetches the ref and overwrites it (`docs/cli/task/sync.mdx`). The sync proof runs both on the same restored copy.

Admission sends a sync to Swamp whole when the intent holds what the primitives cannot carry: `remotes/origin/<default>` longer than the git family's 255-byte ref, or more than 4,999 published commits beside the head for `common_paths`. A task copy's workspace is the full clone at `/srv/workspace`, never a linked work tree, so the git family's own-folder check fits it.

A copy whose repository configuration sets a key that the git family refuses now fails with `git.repository_refused`, which projects as `tasks.sync_failed`. `instance.sync_base` honoured such a key. This is a known behaviour difference. Today's live copies set only `core.*`, `receive.denynonfastforwards` and `extensions.worktreeconfig`, so it affects none of them.

The cutover follows `Engine::retire` (`TaskSyncEngineFlow::RetiredActions`). A step bound to `instance.sync_base` or `instance.clear_base` before the release fails as `instance.sync_base_failed` while it is pending or sent. The sync then ends as `tasks.sync_failed`, and the operator syncs again.

Routing decides admission once: the Node's features, the copy's saved runtime, the repository, the default's mirror and the credential mode. Then it mints the token and keeps it encrypted in the Gateway cache for the journal's replay window or until the Operation ends. The bound steps and every order, resend and cleanup come from the pinned intent alone, so a resend sends the same blob to the copy's Node only; no copy step names it.

A missing copy mirror is made from the default's mirror, and refused without one, as on Swamp.

The seed checks the default's mirror before it changes anything, replaces only an empty folder in the mirror's place, and leaves a folder that holds anything else untouched.

If the Gateway cache loses the credential before the first `fetch` order is published, the run mints it again with the admitted access mode and uploads it with that order; after publication, a resend names the kept digest. The publish history reaches `paths` as a blob. Because the head is pinned, a resend imports the same commit even when origin moved. A null head fails as `tasks.default_branch_missing`. When the remote ref moved since its read, the sync fails as `tasks.base_ref_mismatch` and leaves the ref as it is.

Like `instance.destroy`, the kind is receipt-bound. The sync takes the copy's Instance lock when it binds its steps, so no removal of the copy is admitted beside it; the running Operation fences the group. A sync on Swamp takes no Instance lock, as before.

While the kind is enabled, a sync whose copy's removal was admitted first is refused with `operation.target_busy` before routing, so neither the engine nor the Swamp fallback starts it, so one copy never has two writers. No budget fails a sent step, and no expiry ends the Operation. A lost receipt is resent under the same step ID within the journal's replay window, so the group stays fenced until each step's terminal receipt.

Each step settles only by its own evidence, the shape its primitive answers; other output fails it as `engine.receipt_invalid`. An order the signer refuses fails its step as `engine.order_invalid` instead of waiting.

A cancel sends no new step. It waits for each published order's receipt, then runs `clear_after_failure-*` and ends cancelled with no field and no error, as a cancelled Swamp run does. `TaskSyncProjection` records the `sync` step's evidence as the same result a Swamp run records; a failed step names `Bring in the base` or `Discard the base scratch` with `tasks.sync_failed`, or the import's own refusal code.

### instance.fleet

`instance.fleet` waits for the inner fleet of a nested-fleet clone in the background alongside `instance.complete`, updating `fleet_ready_at`, `fleet_failed_at`, and `fleet_error_code` on the Instance without holding an Operation lock ([A clone starts its fleet](/reference/development-containers#a-clone-starts-its-fleet)). `InstanceFleetEngineFlow` composes it from catalogue primitives on the Node's part for the copy (`<node>:fleet-<id>`), and each guest's read and start on its own part (`<node>:fleet-<id>-<guest>`). It keeps the checks of `instance.fleet_ready`, the action it replaces, one for one:

| Step | Primitive and input | Polls |
| --- | --- | --- |
| `ready-<guest>`, one per nested guest | `incus.instance.read` of the guest in project `default`, through the copy's inner Incus: `socket` `/var/lib/incus/unix.socket` under `socket_root` `/var/lib/incus/containers/<project>_<name>/rootfs`, with `ready`, which waits as `incus admin waitready` does; 90 s | |
| `start-<guest>` | After every guest was read: `incus.instance.ensure` `running` through the same socket, 120 s, side by side; only for a guest that does not run (`EngineSkip`) | |
| `link`, `unit` | `file.read` with `at`: the unit's wants link, and the unit with `content`, range by range up to its size, for Orbit's marker | Every 1 s for up to 30 s, until the link is a link and the unit holds the marker |
| `tunnel` | `systemd.unit.read` of `orbit-inner-fleet-tunnel.service` with `at`, 15 s | Every 250 ms until `active` or `failed` |
| `restart` | `systemd.unit.restart` with `at` and `reset_failed`, only for a unit that read `failed`, once; it waits for the new run | |
| `retunnel` | `systemd.unit.read` again, only after a restart that answered a `unit.*` error | As `tunnel` |
| `doctor` | `http.probe` with `at`: `POST` `{}` to `https://<hub>/api/v1/doctor` with `Host: gateway.orbit`, `insecure` and `prefix` `{"data":{"healthy":true`, up to 10 s | Every 250 ms after each miss (`http.probe_unmet`) |
| `nodes` | `http.probe` with `at`: `GET` `https://<hub>/api/v1/nodes` with `answer: "body"`, up to 10 s, once | |
| `fleet` | Gateway step: the verdict `{"fleet": "ready"\|"seed_without_tunnel", "started": [...]}` from the recorded receipts | |

One deadline, 300 s from the run's start, holds before every send, a resend and a poll included: each order gets only the time left, and a step that would be sent past it fails as `instance.container_fleet_resume_failed`. A Nodes answer that came after it never makes the fleet ready. The unit-file window ends at the deadline at the latest. A file read has no budget of its own, so its step's engine budget, 55 s from its first send, bounds it.

A missing link or marker answers `seed_without_tunnel`, and so does a unit whose state reads `failed` again after its one restart. Either fails the wait with `instance.fleet_tunnel_failed`. The verdict checks that the Nodes answer's `data` is a list, that every nested Node's agent is online, and that the nested Gateway knows the operator's key. Any other failure is `instance.container_fleet_resume_failed` with the failed step `fleet`, as on main.

A refusal of the engine or the executor, such as `action_not_enabled`, `journal_write_failed` or an `executor.*` code, keeps its own code on any step, with the failed step `fleet`, and is never polled again. A verdict step that a lost worker left sent runs again from the recorded receipts.

The composed steps run on a Node whose executor reports every action and every feature they use: `incus.instance.read_ready`, `incus.socket_root`, `file.read_at`, `file.read_content`, `systemd.unit.read_at`, `systemd.unit.restart_at`, `systemd.unit.restart_reset_failed`, `http.probe.at`, `http.probe.request`, `http.probe.prefix` and `http.probe.body`.

A Node that lacks any one of them runs main's one step, `fleet` on `instance.fleet_ready`, with main's input, budget and answer, until the agent that holds the primitives reaches it. Admission then checks that action as before. A Node with neither admits no wait, and the completion runs `clone-fleet`. Admission stores its plan, `composed` or `predating`, in the wait's input and checks it once more. The start binds that plan, so a Node report that changes or cannot be read later never switches it.

#### Named differences from instance.fleet_ready

- A guest that is `Frozen` inside the copy fails the wait: `incus.instance.ensure` refuses it, where main's `incus start` unfreezes it. Only a hand freezes an inner guest.
- An Incus configuration over the receipt limit fails the read, where main listed the guests.
- A unit file over 1 MiB fails its read, where main's `grep` read it.
- A Doctor or Nodes body over 61,440 encoded bytes fails the probe.
- A unit path that is a link at the read answers `symlink`, so it holds no marker.
- Doctor and the Nodes read retry within their order's budget. Main tried the Nodes once.
- Doctor needs a 2xx status with the prefix. Main took any status with the prefix.
- The engine's bus schedules a poll at 1 s granularity, so a poll of 250 ms runs about once a second.

#### Accepted limits

These limits were accepted in review (check 4107) and are left for a follow-up:

- A final observation can land within about 1 s of the 300 s deadline.
- The 30 s unit-file window holds to within one poll interval.
- A verdict step is recovered only within its own budget, 420 s.
- A wait queued before this release has no stored `plan`. It binds its plan at its start.
- A `reset-failed` that stalls for the whole restart budget fails the restart.
- The readiness, discovery and start bounds hold to within one poll interval of main's. A start resent after a lost receipt can pass main's 120 s batch bound.
- A unit file whose marker lies beyond what its read's budget can reach has no marker. Real unit files are about 1 KiB.

#### Orders

A ready fleet takes 8 orders in 5 rounds: the three reads together, the two file reads together, then the unit, Doctor and the Nodes. A stopped guest adds one start, and a failed unit one restart, with one more read after a restart error. Each poll is one more order.

A seed without the unit takes up to about 30 file reads of each file in its 30 s. The worst case, a unit or Doctor that never answers, polls about once a second until the deadline: up to about 300 orders.

### instance.complete

When `instance.create` recorded `services: seed` and no database, Valkey ACL user, deferred Route, custom Process, or nested fleet start remains on the Node, `instance.complete` settles immediately on the engine with zero steps ([A completion with nothing left](/reference/development-containers#a-completion-with-nothing-left)).

It has two plans ([A plan inside a kind](#a-plan-inside-a-kind-chosen-per-project)). `predating` is this zero-step completion, and any other completion runs on Swamp. `composed` runs for a Project with `instance.complete` in `engine_composed`, for a completion with no database or Valkey whose create recorded `services: seed`. Until its composition lands, `composed` holds the same steps.

### instance.finalize

For a [reserved clone](/reference/conn#reserve-a-clone), `instance.finalize` runs `fetch` (`instance.fetch_branch`) when switching branches, then `names` (`instance.names`) to update the copy's branch and machine names. `names` sends `SIGHUP` first to live-reload Conn Server and preserve active connections, restarting T3 once only if reload fails, then polls until the new label appears.

It has two plans ([A plan inside a kind](#a-plan-inside-a-kind-chosen-per-project)). `predating` runs `fetch` and `names` on the instance actions above. `composed` runs for a Project with `instance.finalize` in `engine_composed`. Until its composition lands, `composed` holds the same steps.

### The workspace read

The workspace unsaved-work read (`ContainerWorkspaceRead`) is no kind. Conn's Remove, the unacknowledged destroy and the task start, work and end call it. It is a synchronous chain of [signed reads](/reference/executor#signed-reads) inside one 4 s request (`instance/container/work-read-engine.mmd`). The Node's report decides its path on each read. It has no step, so a cutover has no bound step to retire: the next read takes the path the Node reports.

| The Node reports | The read |
| --- | --- |
| `incus.instance.read`, `file.read`, `git.worktree.read` and `git.history.read`, with every feature below | Composed in Gateway PHP from those catalogue reads |
| `instance.work_read` without all of the above | The predating signed read |
| Neither, or a Gateway without a bus | The SSH reader, exactly as before |

Two features let the read reach a copy's work tree. With `git.at_overridden_keys` the git family reads a work tree whose configuration sets `core.hooksPath`, as Vite+'s hooks do, instead of refusing it. With `git.at_safe_directory` guest Git reads a `.git` that `agent` does not own, as in ordinary copies, only with `safe.directory` for the order's path. The other features are `git.worktree.lossy_names`, `git.worktree.untracked_except`, `git.worktree.counts_only`, `git.worktree.heads_bound`, `git.history.count_set`, `git.history.reached`, `git.history.reachable_not_remotes`, `git.history.reachable_sets` and `git.history.reachable_skip`. The composed read keeps main's answer, field for field, and its reasons:

| Step | Read | Failure |
| --- | --- | --- |
| The work tree | `git.worktree.read` of `/srv/workspace` as `agent`, with `lossy_names` and `untracked_except`; never `renames`. It reads the instance's state first and never starts it | Absent or failed is `not_a_repository` |
| The copy does not run | `git.instance_unavailable`, then `file.read` of its asleep marker: present is `asleep`, else `stopped` | Failed is `stopped` |
| The state cannot be read | `git.instance_unreachable`, then `incus.instance.read`: a running copy is `not_a_repository` | Absent or failed is `unreachable` |
| `HEAD`'s short name | The full read's branch; `counts_only`, main's `symbolic-ref --short`, only when `refs/stash`, a Git folder name or `heads/` could share it | A name that is not UTF-8 keeps the decoded name |
| Names the bound cut | The work tree again with `heads_bound` `first: 0`, when a class holds fewer than its first five names | As the work tree |
| No recorded baseline | The default's work tree, sent together with the copy's on one connection so the Node reads both at once, as main's `default_now` | A default that does not run or cannot be read leaves `baseline: none` |
| The commit counts | `git.history.read` `count_set`: `tips: []`, `tips_refs` `heads`, `not_remotes`, `ignore_missing` | Failed is `not_a_repository` |
| The held step | In the default, beside the copy's first order: `reachable` of its heads past those that are also the copy's branch commits. Then one copy order subtracts those commits (`minus`) | A default that cannot answer inherits nothing |

`untracked_except` carries the baseline's untracked set and the root `.env` and `.env.testing`. The baseline's stashes are left out in PHP, as main compares them. `count_set`'s `not` holds the baseline heads and the published commits of the repository's own object format, as main's `--ignore-missing` skips the others. Above 5,000 of them, only those the copy holds stay, by `reached` of the list from itself. While they still pass 5,000, those another of them reaches are dropped, since main's `--not` excludes them anyway: `reached` checks each part of 5,000 against every other, in up to three partitions.

The first history order asks everything that needs no earlier answer. That is the count, whether the copy holds every head of the default (`reached` of them from themselves), and each branch's membership and own count when they fit the same order.

A lost commit the default reaches from a head that is also one of the copy's branch commits is reached in the copy too, from an exclusion, so it is not lost. The inherited commits are therefore the lost ones among the default's commits past the copy's branches, which the default lists in one page. When that list passes a page, the copy's lost commits are paged instead, as before.

A copy that holds every head of the default inherits nothing, and the held step needs no list. The 5,000-lost shape with no baseline takes two round trips: the two work trees together, then that order.

With no lost commit, nothing more is read. Up to 5,000, `reachable` lists main's set page by page, so a branch counts exactly when the set holds its commit. For `default_now`, `reached` on the default then answers main's held step, and `count_set` subtracts it (`minus`). Above 5,000, main inherits nothing and lists nothing: each branch's membership is one commit less with its commit as `minus`. Own counts are read only for the five branches the answer names and the checked-out one, in main's byte order of names.

A failure of the read's own family (`git.*`, `incus.*`, `file.*`) means the executor read and found the resource unreadable. Any other failure, such as a blob it could not fetch, is `unreachable`, as on main's signed read. The default and held steps fall back only on the first kind.

A clean copy takes one read: when every branch's commit is itself a recorded head or a published commit, nothing is lost, exactly, and no history is read. Every page and query batch is its own signed read, and each takes what is left of the request's 4 s, not a fixed slice. A list too long for the 4 KiB order goes as content named by its hash. `git.read_timeout`, `incus.operation_timeout`, an expired order or a missing reply is `timeout`.

The git family's rules give accepted differences from `instance.work_read`, named in the change's gap map:

- G5: a refused configuration key, a global ignore or attributes file, `safe.directory` and a split index.
- G7: a symbolic ref under `refs/heads/` or at `refs/stash`.
- G9: an `incus.instance.read` that fails on a snapshot read.
- The default's index: main reads the default's refs and stash log without `git status`, and the composition reads its work tree. A default whose index Git cannot read leaves `baseline: none`.
- Independent exclusions: more than 5,000 held exclusions that none of the others reaches read `not_a_repository`, where main reads the work.
- Such a copy cannot be cancelled without discard. Exclusions on one line, as publishes leave them, reduce to fewer and read as main.

Two known limits stay. `head` can differ for a branch name that is not UTF-8, or that a tag or a remote-tracking ref shares, which the full read does not list. A shown name is cut at 200 characters. A copy whose branches and stash labels pass the full read's 48 KiB bound reads `not_a_repository`.

### Capability reporting

An executor reports `{actions, node_targets, features, version, clock_synchronized}` to key `n<node>` in the `NODES` bucket when it connects and every minute after (`node_targets` lets actions like `instance.club_key` run beside `checkout` and `t3` under `<node>:<part>` targets, and `features` advertises optional action inputs such as `instance.t3_pairing`). Entries expire after five minutes, so a stopped executor stops receiving engine Operations. `EngineBus::client()` opens publish connections with `reconnect: false`, pings connections idle for 10 seconds, and replaces failed sockets immediately.

A failed read of a report on that connection answers no report, as an absent one does. A Gateway step that branches on a feature therefore reads the report with `NodeReadBus::features`. It reads on a connection of its own by a deadline, and tells an unanswered or missing report (null) from one without the feature.

If the Gateway cannot read the bucket (for example during a `nats-server` restart), Operations with Node steps routed through `StartSwampRun` fall back to Swamp and `instance.fleet` checks admit no wait. A zero-step `instance.complete` never reads `KV_NODES`, so with `instance.create` in `ORBIT_ENGINE_KINDS` it still selects the engine. A failed start publish on the PHP path fails through `StartSwampRun`. The bound Rust path recovers publication from the pending Operation row. An already-admitted `instance.finalize` also bypasses the bucket read and keeps nudging through its sweep until the bus recovers or `operation.timed_out`.

`clock_synchronized` comes from `adjtimex`. Doctor warns `node.clock_unsynchronized` when it is false because clock drift causes the executor to reject signed orders.

## Steps and transitions

`Engine::start` inserts one row per step in `operation_engine_steps`, sets `state.swamp_run_id` to `engine-<id>`, and publishes a start event. Every state transition runs inside `advance` under a single database transaction locking the Operation and its steps:

- A pending step whose dependencies are done is dispatched.
- A sent step past its resend deadline is dispatched again with a fresh order.
- A waiting Gateway step whose time has come runs again.
- A sent step past its budget fails with `engine.step_budget_exceeded`.
- The Operation fails as soon as any step fails, and succeeds once all steps finish.
- A cancel request ends the Operation at the next transition, except after all steps finish.

A dependency on an optional step is met once that step ends, done or failed. A failure step waits while a failure step it names still runs, and is skipped once any step it names cannot be done.

Orders publish after the transaction commits. For each dispatched step, the engine schedules its deadline first and then publishes the order. An unbuildable order or one exceeding 4 KB fails with `engine.order_invalid`. A publish error resets the step to pending and negatively acknowledges the event for retry after one second.

The engine mirrors step state into `state.native_progress` so `operation:show` matches Swamp output. At completion, it calls the kind's domain projection.

A projection that throws is acknowledged, not redelivered: the engine records `state.engine.finish_attempts`, and a deadline retries it after 2 s, then 4 s. After the third failure the Operation ends `failed` with `engine.projection_failed` and the step `projection`, and its lock is released. When that terminal write fails too, because a lifecycle hook it runs (such as a linked task's update) is what keeps throwing, the engine writes the end without the hooks.

A projection does its network work outside the database writer: a Node read, a bus lookup or a vault call. It then commits its terminal result in one transaction with the database writes that depend on it, such as a create's runtime power state. When one of those writes fails, the transaction rolls back and the end stays retryable. Cache and vault cleanup is not rolled back: a failed fetch's read credential is removed before the transaction, it stays removed, and the retry records the rest. A later message for an ended Operation does nothing.

### Orders and receipts

Each step is one signed order with `operation` set to `<id>:<step>` and `target` set to the resource being mutated. For `ufw.ensure_rule`, the target is the Node, serializing firewall writes per Node.

A firewall removal stores a boolean `retain` for both the executor order and the Swamp workflow. For an `any` rule with exactly one protocol still needed by Orbit, the saved removal targets the other protocol with `retain: false`. The Operation keeps the original rule ID so completion deletes the operator record.

Engine orders expire 8 seconds after signing, and the executor refuses expiries more than 10 seconds ahead. A `refused` receipt with `expired` or a `failed` receipt with `executor.order_expired` resets the step to pending for resend. Signed removal instead keeps its publication fence and the scheduled retry. A `replayed_nonce` receipt applies the original result when present.

The engine reads the Node ID from the receipt subject (`orbit.receipts.<node>`), never from the payload, and terminates unreadable receipts. A receipt's `output` field carries public text needed by later steps, such as a CSR. A fenced `posix.acl.ensure` step settles only on `output`: its changes and the paths its tree walk skipped, as JSON. A read step settles only on `output` too: `file.read`, `account.read`, `incus.instance.read` and `incus.volume.list` answer what they read as JSON.

Each fenced action has one success status (`Engine::FencedSuccess`). A step may name another (`StepSpec::success`): a strict `systemd.unit.ensure` with `report` settles only on `output`, while one without it settles only on `applied`. Its `applied` count reports changes made: for firewall kinds, zero changes records a skip with `firewall.rule_absent` for `firewall.remove` and `firewall.rule_exists` for allow or deny.

### Content

Orders are capped at 4 KB. Larger or sensitive payloads, such as Caddyfiles, certificates, or credentials, travel as blobs: `EngineContent` writes the bytes to `$KV.CONTENT.n<node>.<sha256>` before signing, and the order references only `{"blob": {"sha256": "..."}}`. The executor fetches each blob into a root-only cache and verifies its hash before running the primitive.

### Deadlines

Deadlines use NATS message schedules rather than polling. After sending a step, the engine publishes to `orbit.engine.schedule.<id>.<step>.<sends>` with `Nats-Schedule: @at <time>` and `Nats-Schedule-Target: orbit.engine.deadline`. Stale deadlines for steps that already moved on are ignored.

Each flow sets its own resend interval and step budget:

| Flow | Resend interval | Step budget |
| --- | --- | --- |
| Firewall (`ufw.ensure_rule`) | 10 seconds | 120 seconds |
| Route (`csr`, `site`, `dns`) | 15–30 seconds | 60–180 seconds |
| Instance create (`clone`, `fetch`, `prepare`, `start`, `checkout`, `t3`) | 30–120 seconds | 120–600 seconds |

Every minute, the reconciler sends an immediate deadline nudge to any unfinished engine Operation with a pending step, or a sent or waiting step more than 30 seconds past its resend time. This recovers starts or orders lost if the Gateway stopped between commit and publish. The reconciler also ends engine Operations whose overall budget expires.

### Waits

A kind that implements `EngineWait` names the time before which a Gateway step must not run, from the steps as recorded. When such a step is ready before that time, the engine marks it sent, keeps the time as its `resend_at_ms`, and schedules its deadline for it. No process sleeps through the wait. The deadline, or the reconciler's nudge if the deadline was lost, runs the step once the time has passed; an earlier event runs nothing. A cancel during the wait sends nothing more, because the step published no order.

`route.destroy` and `route.update` wait their DNS grace this way. A forward retry of `route.update` times it from the receipts of the attempt that committed the cutover.

### Repeated steps

A kind that implements `EngineRepeat` polls a Node read. After each receipt that settles the step, the flow names the time at which the step is sent again, or none. With a time, the engine puts the step back to sent, keeps the time as its `resend_at_ms` and schedules its deadline. The deadline, or the reconciler's nudge, sends the next order. No process waits between two polls, and each poll is one order. Without a time, the receipt settles the step as recorded.

The step's own budget runs from its first send, so it bounds every repeat, and the flow owns any shorter deadline. Polling stops on cancellation. `instance.fleet` polls its unit files, the tunnel unit and Doctor this way.

In a Rust receipt plan, a missing reply from an action the executor catalogue runs outside the journal triggers a fresh signed read at the receipt deadline. Each attempt keeps the step identity and gets a new nonce. The first send starts the step budget. The earlier of the step and Operation deadlines ends retrying with `engine.step_budget_exceeded`, or the flow's own typed timeout. A cleanup read can use its own step budget after the Operation deadline. Published writes and reads that journal their first answer use the plan's existing journal recovery rules.

### Unneeded steps

A kind that implements `EngineSkip` decides, from the results of the steps a Node step waits for, whether that step must run. When the step is ready and not needed, the engine records it done with the output `not needed` and sends no order, so the steps after it go on. `route.destroy` removes a link in a file's place this way only when its read found one.

### Cancel

`operation:cancel` sets `cancel_requested_at` and sends a nudge. The next transition ends the Operation as `cancelled` (`operation.cancelled`) and dispatches no further steps. Orders already on a Node still finish, and if every step has already ended, their real result wins over the cancel.

## The machine bus

`nats-server` runs on the Gateway and listens only on the Gateway's WireGuard address on `ORBIT_NATS_PORT` (default `4222`). Both `orbit:engine-setup` and the consumer create these JetStream streams idempotently:

| Stream | Subjects | Retention | Consumers |
| --- | --- | --- | --- |
| `ORDERS` | `orbit.node.<node>.orders` | Work queue, 1 h | `node-<node>`, pulled by that Node's executor |
| `RECEIPTS` | `orbit.receipts.<node>` | Work queue, 1 h | `gateway-receipts`, pushed to the engine |
| `ENGINE` | `orbit.engine.>` | Limits, 24 h, message schedules | `gateway-engine` for start and deadline events |
| `EVENTS` | `orbit.events.>` | Limits, 1 h | One pull consumer per Conn client connection |
| `TARGET_NOTICES` | `orbit.conn.target.>` | Limits, 10 min | One filtered pull consumer per managed target connection |
| `PROFILE_NOTICES` | `orbit.conn.profile.>` | Limits, 15 min | One filtered pull consumer (`conn-p-*`) per Conn profile client authenticated as `conn-profile:<key>` |
| `KV_CONTENT` | `$KV.CONTENT.n<node>.<sha256>` | One per key, 1 h | Direct get by the Node |
| `KV_NODES` | `$KV.NODES.n<node>` | One per key, 5 min, no rollup | Direct get by the Gateway |

Setup creates the five ORBIT streams first. If the RELAY account is unavailable during a rolling deployment, the Gateway logs a warning and continues serving executors. Run `orbit:engine-setup` after the broker configuration converges to provision the replay streams.

The Gateway creates a Node's `node-<node>` consumer before publishing its first order. Publishes wait for JetStream acknowledgement, and orders use their nonce as `Nats-Msg-Id` so retries land once.

### The consumer process

`orbit-gateway-engine.service` runs `php artisan orbit:engine-consume` to process receipts, engine events, and auth callout requests. Each message handler returns one verdict: acknowledge on completion, negatively acknowledge with a 1-second delay on exception, or terminate an unreadable message.

Once its durable consumers exist and its subscriptions were sent, the command sends systemd a ready notice when systemd asked for one. The release container's notify unit uses it, so a start succeeds only once the consumer consumes ([handover](/reference/gateway-recovery#handover-retire-and-preparation)).

Because the PHP client only answers server pings while reading, `EngineBus::client()` pings any connection idle for 10 seconds and replaces it if the ping fails.

### Rust development worker

The shared PHP and Rust deployment keeps the PHP subscription on both machine durables. The standalone Rust consumer uses the same durable names and delivery subjects on its isolated broker.

The private Rust worker recovers stalled Rust-owned firewall and Route engine graphs and host-control plans. It publishes wakeups to the same engine stream after scanning the shared store. PHP continues to enforce Gateway budgets and to recover its engine and native Swamp runs. Changing the enabled families leaves each pending run with its recorded owner.

Add a family to `ORBIT_RUST_FAMILIES` to select the Rust HTTP listener for supported routes. An empty list serves every family in PHP. The PHP database user route returns `database.executor_unavailable` when the family is absent.

For `firewall`, only the public allow, deny and remove POST routes pass through the Unix socket. PHP forwards the request with the original caller's WireGuard address in `X-Orbit-Ingress-Peer`, replacing any client copy. Rust uses the header only on the private listener and performs peer and directed Node access checks, validation, keyed replay and Activity recording.

With direct broadcasting off, PHP’s engine subscriber relays the committed `activity.created` and `activity.updated` notices on `private-orbit`. Rust stages those notices for the firewall writes, `database:create`, `database:destroy`, `database:import`, `database:server:create`, `database:server:update`, `database:server:destroy`, `database:user:create`, the three WebSocket app writes, `websocket:sync`, `vault:setup`, `analytics:update`, `instance:analytics:disable`, `metrics:credentials:reset` and `conn:environment:renew`. Each command's module declares it with `activity_command!` (`activity_hooks` in `firewall_notices.rs`). PHP serves firewall lists and public Operation reads. PHP also adds `X-Orbit-Cli-Version` to eligible firewall write responses using its cached desired fleet state. A capability lookup that times out or disconnects selects the same Swamp plan as a missing capability report.

The subscriber publishes each notice's `orbit` event to the machine bus (NATS `EVENTS`) once, in id order, whatever Reverb does. It deletes a notice only after the serving Reverb also took it. A refused broadcast stays and is sent again, after the notices before it, so an Operation's events keep their order on Reverb. After a refusal only Reverb rests, for 10 seconds; the bus keeps receiving later notices.

A notice that cannot be read is logged and dropped. A notice that cannot be built, because its record lookup or snapshot fails, is reported and kept, and only its own record's later notices wait behind it. After 10 minutes it is logged and dropped.

The Rust firewall, database query and database import handlers save a running Activity when they receive the request headers, before reading the body or admitting an Operation. They finish that row with the sanitized input and request outcome. Database query Activities always store an empty input list to keep SQL out of the audit. The Gateway sweeps running rows after the same age limit it uses for PHP requests and marks them `failed` with `activity.interrupted`.

For a 5xx from those Rust handlers, the `orbit-gateway-rust` service journal records one error with the request ID, route, runtime and status. The record uses typed exception causes and excludes raw messages, SQL and request data.

A failed socket connect returns HTTP 503 `firewall.gateway_unavailable` and records one failed PHP Activity. An ambiguous socket failure returns 503 and leaves Activity ownership with Rust. A connection whose request never reaches the Rust handler may have no Activity. An Operation may already exist if Rust admitted the write before the reply was lost. A client can retry with the same idempotency key and request body across a switchback. Keep the engine worker available until its admitted work settles.

The `route` entry in `ORBIT_RUST_FAMILIES` selects Rust admission and execution for private Route mutations and manual Caddy publication. The handler accepts creation of a new root Route, an in-TLD hostname change of a published root Route, withdrawal of a published secondary Route, and retargeting a published web-root Route between checkouts on the same development Node. For a manual build or a target change, the Node executor must support publishing Caddy from a staged file. Requests outside the selected mutation's scope return HTTP 422. Route reads and target clearing use PHP.

For creates and hostname changes, the Rust plan ensures each directory of the managed account’s certificate copy before it writes the leaf. The same directory steps repair root ownership left by older publication.

Tool and Cluster writes enter the PHP controllers, which validate the request and admit Operations under the applicable Tool or Cluster hold.

To record changes to the agent role in Rust, include `node_roles` in `ORBIT_RUST_FAMILIES`. PHP checks the directed Node grant, validates the request and resolves keyed replays. The candidate shares the Gateway SQLite writer and the `node:<id>` hold. It records the terminal receipt and snapshots the notices in the transaction that changes the role. Run `orbit:engine-consume` with the Node roles family enabled so the Gateway publishes committed notices through its normal broadcaster.

Set `ORBIT_RUST_ENGINE_SOCKET` to the worker's socket for Operations admitted with `state.engine.owner = rust`. The PHP consumer forwards their events and receipts to that worker and acknowledges each delivery after the worker confirms its transition. The stored owner continues to govern in-flight work after the public family switch changes. The Rust worker reads the Operation kind from its stored row and dispatches to the family’s registered handler. An unregistered Rust-owned kind returns an error so JetStream can retry the delivery. The development worker opens the existing Gateway database and connects to `SPIKE_NATS_URL` using `SPIKE_NATS_SEED_FILE` before binding its socket.

With the `websocket` family enabled, PHP relays app creation, rotation, destruction, and registry sync to the public Rust handlers. Rust verifies the peer and directed Gateway access, and records the request's Activity. For app creation and rotation, the keyless listener sends the validated app name, caller identity, and replay identity to the private worker socket. The worker seals the new credential with Laravel-compatible encryption and commits the app change, registry revision, and Operation in one transaction. PHP's runtime registry snapshot reads the stored credential for Reverb.

An authorized keyed create or rotate retry returns HTTP 202 with the original Operation when the caller, target, and input match, even if the private worker is unavailable. A fresh create or rotate returns HTTP 503 `websocket.gateway_unavailable` if the worker cannot answer.

Before a fresh create reaches the worker, Rust checks that a Reverb process serves the registry: the `websocket` role exists and a required runtime reported in the last 15 seconds. Otherwise it returns HTTP 409 `websocket.runtime_unavailable` with `error.details.reason` `no_runtime` and stores nothing. A create's Operation starts with `state.engine.owner = rust`; no engine loop claims it, and the Reverb reports close it as before. With the family off, PHP's own `WebSocketAppsController::store` serves the create; it has no Swamp path.

A destroy, a rotation or a sync runs the same check inside its writer transaction, after the replay and its guards (404, `websocket.app_reserved`, `websocket.app_in_use`, and for a rotation each attached Instance's environment owner). A refusal rolls the transaction back, a rotation's Instance environment writes included. All of them start their Operations with `state.engine.owner = rust` too.

The Rust private DNS renderer reads Node, role and Route facts through the publication transaction and accepts the current or prospective fleet sites from admission. It renders the dnsmasq records and requester catalog together. The private worker supplies extension hostnames from the Gateway registry before admission opens its writer transaction.

With direct Rust broadcasting enabled, Rust stages `route.created` on Route reservation and `route.updated` on target-set admission. The withdrawal worker snapshots `route.deleted` before deleting the row. The shared outbox publishes these snapshots after the transaction commits.

With `ORBIT_RUST_HOST_CONTROL=true`, PHP can bind the Rust worker for signed start, stop and restart of ordinary Node-owned app-dev systemd Processes, and for the first enable of an active, disabled app-dev host timer with a future one-shot UTC calendar. PHP checks the worker's supported plan and SQLite identity. Admission commits the owner, steps and resource lock together before publishing the start.

Rust dispatches signed steps and records matched receipts. PHP applies the existing completion projection after Rust commits the finish. After the step budget, a deadline can recover a matching terminal executor journal record through the same receipt handler.

With `ORBIT_RUST_DIRECT_BROADCAST=true`, PHP stages Instance records when it settles work owned by Rust. Registration and restore stage `instance.updated`, and removal stages `instance.deleted`. The Instance record and the terminal Operation notices commit with the change in projection order. The Rust worker publishes the committed snapshots on their Reverb channels. Applying the same terminal result again creates no second snapshot.

In the disposable first-pin fixture, PHP admits `node.worker_known_hosts` with a Rust owner, a frozen public pin snapshot and a worker-file hold. The Rust worker stages the bytes and sends a signed file write followed by a signed metadata read. PHP projects readiness after the worker records both receipts and verifies the digest, account IDs and mode. Cancellation or timeout stops new steps. A step that may already have reached the executor keeps the hold until it settles. [Fixture settings](/reference/gateway-environment#node-worker-first-pin-fixture)

### Dedicated Ingress relocation

With `node.role_relocate` in `ORBIT_RUST_RECEIPT_PLANS`, the Gateway can bind the Rust worker for a dedicated Ingress moving between managed Linux Nodes in one Cluster. PHP takes the Cluster and private DNS publication holds before moving the assignment and capturing intent. The worker describes the graph from that capture. PHP checks each serving Node's reported actions and features before storing the worker owner and graph.

The worker probes the captured backends, prepares the target and checks its Router hops and public TLS before publishing private DNS. On the target, the worker waits for the Caddy start job to finish, then checks that the unit is enabled and active.

The worker checks both published files and the DNS socket on each publisher. The 31-second grace starts at the last publisher's verification. Source Caddy withdrawal and firewall cleanup run after that deadline. The Gateway keeps the publication holds through cancellation or timeout until every possible published order has settled. The journal check uses the Node that owned that order. PHP applies the stock terminal projection after the worker saves its outcome.

| Code | Meaning |
| --- | --- |
| `engine.receipt_invalid` | A step's reply does not carry the required outcome. |
| `node.relocation_verification_failed` | The bound relocation manifest or a read-back could not be verified. |


With `node.update` in `ORBIT_RUST_RECEIPT_PLANS`, PHP can bind the Rust worker for a standalone explicit apps-root patch on an active managed Linux app-dev Node. PHP qualifies the executor, account and root-owned parent directories. The worker rechecks that evidence, sends a signed directory write and checks the final UID, GID and mode. PHP applies the settings patch and releases the Node hold after settlement.

A Rust receipt plan can choose later steps from the results of earlier ones. PHP binds the worker and resource lock at admission. Rust records each selected step before sending it, and uses the same step identity for any resend. Cancellation or timeout stops new orders while the worker settles any order it may have published. PHP applies the existing result projection before acknowledging the delivery.

The manual development host checkout deploy plan can bind a Rust owner with no database target lock. The Node's worktree flock governs each mutation. The Gateway still records the bound plan and waits for each published order to settle.

#### Task publication receipt plan

The optional task copy publication uses the native read provider for the stock copy and dotenv checks. The provider reports the exact start, head, tree and checked object-set digest after scratch cleanup. The Gateway keeps the task-group fence and provider deadline when binding the signed plan. The Node stages a bundle in private scratch and imports the verified candidate. The worker verifies the scope through the branch lease and base observation, then removes the scratch. The Gateway re-reads the open draft and retires the scoped push grant before terminal settlement.

The plan seals the push grant to the Node's recorded [database recipient key](/reference/executor#the-database-recipient-key). A Node without one keeps the stock publish.

#### Process lifecycle receipt plans

`process.start`, `process.stop`, and `process.restart` use the Rust receipt plan for a Node’s own plain unit or container. The executor runs the signed systemd or Docker orders. PHP projects the existing Operation result and Process events.

`process.create` of a plain Node-owned systemd or Docker Process always runs its plan on any active Linux Node, with no flag. A plain Process has no container placement, Vite plan, preset, Project definition, on-demand start or earlier runtime. A Database Server's container is made by `database.server_create`, never here. A Node whose executor cannot run it refuses with `process.executor_unavailable` (409), and nothing is recorded ([process:create](/cli/process/create)).

`process.destroy` uses Rust for a Node's own systemd or Docker Process on an active Linux `app-dev` Node in development placement. The Gateway checks the executor actions, features and live response before admission. Missing capability returns HTTP 409 `process.executor_unavailable` without an Operation. Instance, guest, Vite, serving Gateway release and host Horizon removals still use their existing paths.

The Process fence covers the current runtime and any previous runtime that a switch left behind. The Rust worker persists the ownership read before a mutation. It stops the marker-checked systemd unit, unlinks its pinned boot link and fragment, reloads the manager, and verifies that the unit, jobs, PIDs, cgroup and failed state are gone. Docker removal checks the Process label, uses the pinned container ID and verifies absence by ID and by name. The worker calls `process.environment.prune` after the runtime checks.

Verified success removes the Process record and emits `process.deleted`. A failure or cancellation keeps the row in Removing for a fresh keyed retry. The fence remains while a sent effect is unresolved.

Create publishes the unit when its path is vacant or holds this Process's own `X-Orbit-Process-ID` marker; any other file there fails `process.unit_foreign` and is left untouched. A managed environment file is written before the unit with `file.sealed.ensure`, sealed in PHP to the Node's recipient key, into `/etc/orbit/processes/<id>`; on failure that folder is removed only when the read before the create found it absent.

A Docker create runs `docker.image.pull`, then `docker.container.process.create` with the pulled `repository@sha256:` reference (`input_from`) and the labels `orbit.managed`, `orbit.container.kind`, `orbit.process.id` and `orbit.process.spec`. The environment is sealed at signing, as for `analytics.update`, and never stored in the Operation. A started container is read twice 10 seconds apart and must keep the same `started_at`. A stopped one is stopped by its run's ID (`docker.container.stop_expected`) and must read `exited`. The pull sends root's stored registry credential, as a root `docker pull` does. `docker.container_exists` settles as `process.container_foreign`.

Plain systemd and Docker updates on app-dev use `process.update.r1` with no opt-in. The Gateway validates the sparse patch, reserves the Process fence, and binds the plan in the same transaction as the desired specification. Missing executor capabilities refuse the request before admission. The signed plan owns settlement until the receipt is known, including cancellation and expiry. PHP applies the shared Process completion and status projection.

The systemd update checks the account and required mounts before activation. It verifies the unit file's Process marker or a known durable render revision, checks the loaded fragment and invocation, and guards publication and restart. A runtime switch keeps the previous runtime in its recovery state until the new one verifies. Docker replaces by owner and full container ID using the pinned pull result and then verifies the container's spec, mounts, ports and run. The same converged spec preserves its live runtime. Plans read live state on a new attempt.

Managed environment files use the Node's sealed recipient and the keyed digest path. The worker prunes old digest files after runtime verification. An unrecognized file or link ends cleanup with a named failure, leaving a later update able to retry. [Executor contracts](/reference/executor#process-update)

The development fixture also supports `process.install_instance_definitions` in `ORBIT_RUST_RECEIPT_PLANS` with the `operation-instance-register-rust-member` workflow available in its Swamp repository. PHP selects it for a retained host checkout with one new running systemd definition and no other work. The native run requests the captured member by its run and Process IDs. Signed reads verify the Node account and root path, then the worker installs the unit and checks that it is active and disabled. PHP retains the registration run ID and uses the indexed native result to settle the member and Instance.

With `process.upgrade` selected, eligible Node-owned development systemd Processes use signed steps for a checked release upgrade. PHP resolves the GitHub asset and qualifies the release store and its non-root owner before binding the plan. Rust checks the admitted store again, downloads and verifies the archive on the Node, and publishes the checked release to a vacant name.

The worker verifies the current link and reads the service twice at least ten seconds apart after restart. A failed activation triggers the same checks after restoration. Pruning requires another complete store read and a canonical current target. PHP records the installed version only after verified activation.

#### Development container Schedules

With `schedule.container` in `ORBIT_RUST_RECEIPT_PLANS`, the worker accepts development container Schedule plans on a Node with the required Incus and host actions. The Gateway fences the Schedule UUID and binds the written unit paths to its recorded Incus project and instance. The worker first reads the guest's power state and then applies file or timer changes. Manual Run settles once the local one-shot timer is armed. The worker dispatches each bound container Schedule plan through the receipt graph using its stored kind, Schedule fence, and container admission marker.

Managed sleep and wake use the Instance fence for a single receipt graph. Sleep quiesces the local timers before the signed power order. If sleep fails after quiescing a timer, the worker verifies the guest is running before restoring its enabled timer. Wake re-arms only enabled recurring timers after the matching power receipt. When a cold boot, development deploy that starts the guest, or deferred server switch takes the native lifecycle path, its verified result continues under the same Instance fence. The receipt plan checks that the guest is running and re-arms the enabled timers before settling the Operation.

#### Schedule definition installation

With `schedule.install_instance_definitions` in `ORBIT_RUST_RECEIPT_PLANS`, the internal Schedule installation wrapper can bind the Rust worker for a retained AppProd checkout. PHP captures disabled timer members in UUID order and qualifies the worker and executor. The parent holds the Instance and its captured Schedule UUIDs. The worker installs the public unit files, checks manager reload and stopped timer receipts, and verifies the unit digests, ownership, modes and timer state. PHP then settles the parent and projects the same result to its members. The Gateway refuses admission if a unit file or obsolete path holds an unowned revision.

#### Instance admission

With the Instance Rust socket configured, host registration can bind a Rust worker for a request that only needs to protect a shared `.env`. The Node must advertise metadata-only `file.ensure`. The PHP consumer projects the checked result before acknowledging the delivery.

With `instance` enabled, the public Instance routes keep their normal admission checks. Eligible requests bind the Rust worker in the same commit as the Operation. Routed signed Sleep and Wake also check the executor's advertised power action. Empty Project setup runs locally on the worker.

Unregister requires the worker's `instance.unregister.r1` plan for a bare checkout and `instance.unregister.r2` for a checkout with Routes. PHP binds the exact removal inventory, publication Nodes and guarded revisions to the removal UUID. The Rust worker runs the signed receipt graph over NATS. It verifies Route withdrawal before Node timers, Processes and hibernation cleanup. A failed operation retains its completed Node and runtime groups in the removal record. When the caller retries with a new key, the Gateway renders each unconfirmed Node from current records under the same publication fence. PHP applies the terminal receipt and removes the admitted records in one transaction.

The Finalize candidate uses the private receipt worker for a default branch rename of a Conn reservation. The worker checks the result of the guarded rename before changing guest names. It probes for the new label after SIGHUP and can restart the service when the reload does not produce it. PHP applies the existing reservation settlement and completion handover.

With `instance.php_index` selected in `ORBIT_RUST_RECEIPT_PLANS`, the worker checks the retained seed before the Gateway binds the refresh. It records progress through the fingerprint reads, signed build and snapshot steps. PHP applies the seed result through the existing index refresh settlement.

To retry completion for a prepared clone without a Route, the worker must advertise the R5 plan and open the Gateway's SQLite file. PHP commits the pending start and Instance lock together. Rust commits the checked zero-step outcome, then PHP projects it under the Operation lock and acknowledges delivery after settlement or a scheduled projection retry.

With `instance.complete` in `ORBIT_RUST_RECEIPT_PLANS`, the worker can take an eligible Create handover with one captured Process, a prepared private runtime store and the current guest account. PHP qualifies the checkout and store before binding the signed steps. The worker applies guarded workspace metadata, publishes the unit and reloads the guest manager. PHP settles the verified unit result under the Instance hold.

The `instance` entry in `ORBIT_RUST_FAMILIES` allows plan selection for container Destroy. The background Fleet child of a clone also requires `instance.fleet` in `ORBIT_RUST_RECEIPT_PLANS` and removed from `ORBIT_RUST_EXCLUDED_OPERATIONS`. Destroy covers the admitted container removal graph without an inner volume, protected CI placement, or PHP-FPM pool changes. PHP retains the existing Route withdrawal and removal projections. Fleet matches each polling receipt to the nonce of the reserved attempt using `Nats-Msg-Id`, so a receipt from an earlier poll cannot settle a later poll.

With `instance.sync_environment` in `ORBIT_RUST_RECEIPT_PLANS`, PHP can bind the Rust worker for a development host checkout with a pre-existing environment group and a single `.env` write. The operation must have no testing database or runtime refresh work. The executor fetches the admitted content in memory for the account-scoped write. PHP projects the checked write receipt using the existing environment result contract.

The subscriber forwards the delivering Node, the receipt line and the JetStream message ID separately. For signed power, the worker verifies that the message ID matches the issued attempt. The subscriber projects committed Instance results before acknowledging the delivery. If a signed Wake finds the container stopped, the original Operation keeps its hold and continues on its native boot workflow.

Project admission checks the worker's plan list and the device and inode of its SQLite store before selecting Rust. Detect, Observe and PR merge persist terminal provider evidence before publishing an engine start. A fulfilled Routine can bind to the worker at admission. Removing `project` from `ORBIT_RUST_FAMILIES` restores PHP admission. Keep the engine socket and Rust worker available until the recorded Rust owners settle. [Project worker settings](/reference/gateway-environment#rust-development-sockets)

For Project PR merges, PHP forwards the admission deadline on the private socket. Rust stops waiting for GitHub evidence at that deadline and checks it again before committing the Operation and native start.

The Project Detect and Routine settlement handlers record `operation.timed_out` and release the Operation lock when the bound attempt reaches its deadline. A cancellation recorded before the deadline takes precedence.

When Rust removes a Database Server, it keeps the resource fence until the Rust worker settles it, including after a deadline if the Docker order may already have reached the executor.

With `database` enabled, deleting a registered database connection without a Database Server still uses PHP. PHP checks the removal guards, deletes the connection record and returns it with HTTP 200.

The consumer also relays notices for the private Task cancel writer. It takes the group's execution lock before claiming the committed batch. Each batch holds the creation and completion snapshots and schedules one Task board update. The claim runs the Task effects once and releases the two snapshots to the durable notice relay, which deletes each one only after the serving Reverb took it. [Gateway settings](/reference/gateway-environment#task-cancel-writer)

The `instance.deploy` receipt plan covers the manual, unpinned host fast-forward with one required non-Vite Project step. Admission writes the Rust owner with no database target hold. The Node takes the checkout flock independently for each guarded cleanup mutation and checkout. Rust verifies the checkout again after the [private script step](/reference/swamp-command-steps#kinds-on-the-gateway-engine) before the Gateway projects seed and history. Stage `instance-deploy-project-script` in the Swamp repository before enabling this receipt plan.

The `instance.rollback` receipt plan selects a retained AppProd guest on an already converted Node. PHP binds the Instance hold, running deployment history and Node-scoped material. Rust owns candidate verification, guarded Caddy and selector publication, worker handover, reversal before verification, and the final independently observed selection. Enable it only on a Node that advertises every required primitive. Supported requests omit database listeners, a separate testing environment and scheduled timers.

#### Node base inventory

The services capture runs in the Rust engine without SSH. It sends typed point reads to the Node's executor, builds the stock receipt and validates it before the finish. It drops the encrypted verifiers when the capture ends. PHP adds Doctor evidence from independently ingested facts. [Rollout base inventory](/reference/rollout-base-inventory)

The router profile runs the same way on a Router Node. It reads the Router's nftables ruleset digest, its links and its WireGuard device over netlink, and never a private key. PHP admits it only when the Node's executor reports every router read and feature. [Router network reads](/reference/executor#router-network-reads)

#### Node operations using the Swamp SSH identity

PHP binds the target, host pin, deadline and Rust owner before publishing an engine start. The worker runs on the Swamp identity holder and opens a fresh pinned SSH session for each admitted read. PHP projects the committed finish and can recover a finish while the worker is offline. [Gateway settings](/reference/gateway-environment#rust-development-sockets)

SSH access convergence holds the managed account's key file across PHP and Rust writers. The Rust worker sends one signed append and checks the resulting access in a separate login. The Gateway records readiness and updates the footprint only after that login succeeds. A cancelled or expired operation with an outstanding append keeps its hold until the executor settles the append.

| Code | Meaning |
| --- | --- |
| `node.ssh_access_write_failed` | The key append failed or the executor result did not confirm it. |
| `node.ssh_access_login_failed` | The fresh pinned login with the Swamp identity failed. |
| `operation.cancelled` | The operator cancelled the operation before it could project a result. |

### Where the consumer runs

With the machine bus configured, exactly one consumer runs per Gateway: two releases must never apply the same events. Without the bus, no release starts one.

On a Gateway that has not moved to [release containers](/reference/gateway-recovery#move-the-gateway-to-release-containers), the consumer runs on the host. The `gateway` role renders `orbit-gateway-engine.service` there (`GatewayRuntimeFiles`), ordered after `nats-server.service`, and the host release switch restarts it with every unit whose working directory is in the checkout.

On a container Gateway, the consumer runs in the live release container, like the scheduler and the agent view. The release carries its own unit, `swamp/ansible/files/gateway-web/orbit-gateway-engine.service`, which the preparation phase installs disabled. It has no `After=nats-server.service`: `nats-server` stays on the host, and the container reaches it over the bridge. The inventory's `engine: "container"` records that a handover moved the consumer into live; only a completed handover writes it, and every later inventory keeps it. Until then, the host owns the consumer.

A release with the bus configured hands the consumer over at its switch:

1. Before traffic moves, the switch refuses a candidate without an engine unit. The serving release keeps its consumer. A rollback to a release from before the move is refused too.
2. Retire stops the consumer in its previous place: the former live, or the host until the inventory records `engine: "container"`. The stop is confirmed: the unit must read inactive and not enabled.
3. Retire then starts the unit in the new live. Its `Type=notify` start succeeds only after the consumer's ready notice.
4. Retire checks that the consumer runs in live, unrestarted, from a checkout whose `REVISION` is the released commit.

Every path that marks a release verified (the public check, `--recover` and settle) runs the check of step 4. A Gateway whose consumer runs another commit, or runs on the host, stays unverified.

Between steps 2 and 3, no consumer runs. Events wait in JetStream, and executors retry their receipts.

When step 3 or 4 fails, retire stops the candidate's consumer and starts the previous owner's again, then fails the release with its handover open. The open handover refuses builds and rollbacks until `--recover` completes it. A previous owner that cannot start leaves no consumer, and the failure says so ([handover](/reference/gateway-recovery#handover-retire-and-preparation)).

A Gateway can serve from containers while its inventory lacks `engine: "container"`. Its next release stops the host consumer and disables it. A later `gateway` role converge then removes the host unit ([install](#install)). A Node reboot starts the consumer only in live, because only live has `boot.autostart`. The reboot check (`FleetReboot::gatewayUnits`) expects it in live only when both hold: the bus is configured and the inventory records `engine: "container"`.

### Development mail update

`instance.mail_update` reads live Incus identity and executor capability before taking the database writer. It rechecks the recorded runtime and takes the Instance hold when it records the Operation. Its signed orders over NATS check the guest and the Docker publication, then converge the bridge ACL, guest ACL and systemd socket pairs before the dotenv edit. A missing executor returns `instance.executor_unavailable` without creating an Operation.

The worker records the dotenv pre- and post-edit revisions in a root-owned refresh obligation. A retry rereads the file and uses the committed revision to resume account verification, cache clearing and fenced PHP restarts. Terminal results contain mail status, ports and line numbers. [Mail update](/cli/instance/mail-update)


## Authentication

Nodes hold no NATS credentials. The bus admits each Node by its WireGuard address, matching the Gateway API trust boundary.

The Gateway environment stores one nkey account seed in `ORBIT_NATS_SEED`, generated with `php artisan orbit:engine-keys`. Without `ORBIT_NATS_SEED`, the Gateway runs no `nats-server` and exposes no bus address. `nats.conf` contains only public keys: the auth callout issuer and separate Gateway users for the ORBIT and RELAY accounts. Both users require raw TCP. The RELAY and RELAY_CLIENTS account names and the RELAY user's key predate `orbit-nats` and stay unchanged. JetStream stores streams per account, so the retained replay streams survive an upgrade or a rollback of the Gateway and `nats-server` in either order.

When any other client connects, `nats-server` sends an authorization request to `$SYS.REQ.USER.AUTH` and the consumer process answers it:

1. Read the client's IP address from the request.
2. Look up the active Node with that WireGuard address; refuse unknown or inactive addresses with `peer.identity_unknown`.
3. On raw TCP, require an empty set of credentials and issue the Node's executor permissions.

TLS WebSocket connections receive [replay permissions](/reference/events#jetstream-replay). WebSocket peers join RELAY_CLIENTS, which has JetStream disabled. RELAY owns the two replay streams and exports scoped services for opening, inspecting and pulling consumers.

RELAY_CLIENTS imports them as `nats.open`, `nats.INFO` and `nats.MSG.NEXT`, and again under the `relay.` prefix that `conn-server 0.6.6` uses. The Gateway drops that prefix once no Node runs `conn-server 0.6.6`. A connection may publish only its own consumer's subjects under each prefix. The open service sets the filter and pull mode from the authorized subject. A separate worker under the engine service, `orbit:engine-consume --nats-clients`, handles provisioning. The auth callout only signs or refuses the connection. Service imports keep replies in the client account. ORBIT exports no services to WebSocket clients.

The engine service and its provisioning worker stay up when `nats-server` restarts. Their subscriptions reconnect and subscribe again. An open whose cached request connection the restart closed is retried once on a new connection, because creating the same consumer twice is harmless. A failure on a new connection answers `{}`.

When the JWT expires, the server disconnects the client and it re-authenticates, so a removed Node loses bus access within an hour. Rotating `ORBIT_NATS_SEED` requires no changes on Nodes.

Because all processes on a Node share its WireGuard address, each Node also loads an nftables table (`orbit_bus_guard`) that rejects connections to the Gateway's NATS port from any user except `root` (plus the Gateway runtime user on the Gateway Node). A Node's user JWT allows only:

- Reading, pulling, and acknowledging its own `node-<id>` consumer.
- Publishing receipts to `orbit.receipts.<id>`.
- Direct gets of its own content keys `n<id>.*`.
- Writing its own capability key `$KV.NODES.n<id>`.
- Subscribing to its own inbox prefix `_INBOX.node-<id>.>`.
- Subscribing to its own [signed reads](/reference/executor#signed-reads) on `orbit.node.<id>.reads`, which only the Gateway publishes, and one reply to each request within five seconds (`resp`).

Order signatures remain the execution boundary: neither the bus nor another Node can forge an order.

### Delivery to a Node

Node convergence writes `/etc/orbit/executor/nats.json` (containing only the bus URL) and `/etc/orbit/executor/bus-guard.nft` (loaded by `orbit-executor.service` before start). Without `ORBIT_NATS_SEED`, convergence removes both files and drops the nftables table so the executor serves only its local socket.

## Install

Converging the `gateway` role installs the bus whenever `ORBIT_NATS_SEED` is set: `gateway-nats.yml` installs the SHA-256 pinned `nats-server` binary under the `nats` user, `GatewayRuntimeFiles` renders `/etc/nats/nats.conf` and `nats-server.service` on the host, and `NodeFirewallRuleCatalog` opens `orbit:gateway-nats` on the `orbit` WireGuard interface. The role renders `orbit-gateway-engine.service` only on a Gateway with no container inventory. On a Gateway with one, two inventory flags decide what the next converge removes from the host, whether or not an `old` release exists:

When the inventory reads `host_retired: true`, the role stops, disables and removes the host's `orbit-fleet-converge.service` and `orbit-fleet-converge.timer` (`GatewayRuntimeFiles::RetiredHostUnits`). It also removes the host's PHP-FPM pool and its agent view, scheduler, Horizon and hibernator units. The first handover into a container already writes this flag.

When the inventory also reads `engine: "container"`, the role also stops, disables and removes the host's `orbit-gateway-engine.service` ([where the consumer runs](#where-the-consumer-runs)).

Without `host_retired: true`, the converge removes none of these units.

To enable the engine on a fleet:

1. Generate `ORBIT_NATS_SEED` with `php artisan orbit:engine-keys` and add it to the Gateway environment.
2. Converge the `gateway` role, then converge the target Nodes.
3. Add the desired kinds to `ORBIT_ENGINE_KINDS`.
4. Reload the Gateway configuration and services (`gateway:release:configure`, web workers, `orbit-gateway-engine.service`, and Horizon).

Running workers keep the `ORBIT_ENGINE_KINDS` list read at startup, so skipping step 4 leaves them routing to Swamp. To disable the engine, clear `ORBIT_ENGINE_KINDS` and repeat step 4. Removing `ORBIT_NATS_SEED` stops rendering bus files, but you must stop and disable `nats-server.service` by hand. You must also stop and disable the host's `orbit-gateway-engine.service` by hand while the host owns the consumer: on a host Gateway, and on a container Gateway whose inventory lacks `engine: "container"`. There a release without the bus leaves the host unit active and enabled and still verifies. Once the inventory records `engine: "container"`, the next release stops the consumer in live and starts none.
