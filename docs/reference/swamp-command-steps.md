---
title: "Swamp command steps"
description: "The shared execution-copy and terminal-output contract for native command steps."
covers:
  - apps/gateway/app/Infrastructure/Swamp/{StartSwampRun,SwampCommandStep,SwampVaultExecutionCopy,SwampRunSubscriber,NativeRunResult,NativeStepFailure,SwampConnection,SwampDispatch,SwampTerminalReadUnavailable,SwampTerminalOutputUnavailable}.php
  - apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php
  - apps/gateway/app/Providers/Domains/OperationsServiceProvider.php
  - apps/gateway/app/Domain/Operations/DirectOperationChildProjection.php
---

# Swamp command steps

Use `App\Infrastructure\Swamp\SwampCommandStep` for execution-copy references and terminal projection. Each family opts in with `workflow_inputs => true`; its projector returns the outer `{intent, execution_secrets}` envelope. The shared `DirectOperation::workflowInputs` builder validates names-only descriptors and writes authoritative Operation, kind and Node IDs last. An empty descriptor map serializes as an object. The separate `terminal_result` declaration fixes the result job and step; it does not opt into full inputs. Native `command/shell` owns execution and output capture. The Gateway records the result through the family's existing projector.

A migrated Schedule log read uses `scheduleInspection` to read the fixed `Read Process result` capture from the completed run. Its journal bytes stay in the execution vault; the Gateway checks the capture against the read’s request id. Container Process journal and state reads use the narrow [direct transport exception](/reference/node-agent#commands).

Migrated Schedule log reads use the native vault key: `nckrtl-process-command-assets-<model UUID>-inspection-inspection-inspection-<request UUID>-value`. The three `inspection` segments name the method, the resource spec and the resource instance prefix. The Gateway's grant in `swamp/config/gateway-workflow-grants.json` allows `write` and `read` on this family in `orbit-control-inputs`; both UUIDs have five hexadecimal groups of lengths 8, 4, 4, 4 and 12. The reader accepts only a key for its own request. A normal release renders and reloads the grant through its Swamp-load child; no manual serve restart is needed.

Recorded reads such as [`node:metrics`](/cli/node/metrics) do not use command steps. The Gateway reads its saved observation and agent state without creating an Operation, starting a workflow, or asking Swamp to collect a fresh sample.

Database Server creation uses the [signed executor plan](/reference/gateway-engine#managed-database-server-provisioning). The Gateway refuses pending legacy create starts before submitting a Swamp run.

Reconciliation checks recorded engine ownership before it selects a native result. [Operations that only store an exporter preference](/reference/gateway-engine#preference-only-metrics-exporter-operations-in-the-development-spike) recover a pending engine start without reading workflow history.

## Secret inputs

Call `executionCopy(string $vault, string $key, string $value): array{vault:string,key:string}` when the source value changes. The value is a sensitive parameter. The helper sends one native `vault.put` request over the authenticated TLS WebSocket and retains only a synchronization digest. The value is in `payload.value`, never process arguments. It accepts only a matching vault/key acknowledgement from a `local_encryption` vault before recording synchronization. Pass the returned descriptor in `execution_secrets`; never pass a secret value in workflow inputs.

Serve rate-limits requests and WebSocket handshakes per client and answers `429` with `Retry-After`. Its source admits at most 50 new WebSocket connections from one IP address in a fixed minute, for every token together, and names the rest of that minute as `Retry-After`; no serve setting changes it. Every Gateway process shares that budget.

The execution copies that one transaction admits share a single WebSocket, because serve matches each reply to its request by `id`. After every copy is acknowledged, the Gateway queues the native starts on its `operation-starts` queue and answers admission without waiting for them. Children of a proof are [held until all their copies succeed](/reference/operations#direct-swamp-starts), then queued together.

Each start job opens one connection. Its run-time execution copies and its `workflow.run` share it, and it closes when the start ends: serve streams every event of the run to the socket that started it, and `workflow.run` has no detach. So one start costs one handshake, plus one for each read on the read token that building its inputs makes. A start is a priority caller of the [handshake ledger](#handshake-ledger), so screen reads never take its place in serve's window. A [Conn destroy](/reference/conn#remove-an-instance) also opens a Schedule connection for each trigger, workflow and secret it removes before submitting teardown.

A clone create costs three: its start, the completion's read of the T3 session, and the completion's start. A request that fails closes its connection, and the next request opens a new one.

Serve may drop the shared connection after a copy's reply and before `workflow.run`, for example when it restarts. Then the start cannot prove that serve did not receive its frame, so it stays `swamp.start_uncertain` and is not deferred.

An admission copy that serve refuses with `429` waits out `Retry-After` plus one second once, at most 61 seconds, and is pushed again. This applies only in a console process, such as a queue job or the scheduled `vault.sync`. An admission has no start job that could be queued again, and no frame was sent. A web request never waits: its admission fails with `swamp.vault_sync_unavailable`.

So does a second refusal, a `429` without `Retry-After`, and one whose wait would pass 61 seconds. The wait holds the worker: on the single `operations-prompt` worker, a terminal projection that admits an Operation can delay the projections behind it by up to a minute.

A successful `Swamp direct start` log retains `operation_id`, `outcome` and `duration_ms`, and adds `kind`, `inputs_ms`, `connect_ms`, `send_ms`, `first_event_ms`, `bind_ms`, `broadcast_ms` and `queue_wait_ms`. All measures are non-negative integers. Phase times and the total use a monotonic clock. The six start phases sum to no more than `duration_ms`; the separate `queue_wait_ms` measures Operation creation to start-job handler entry, including admission work before queuing.

`inputs_ms` covers preparation through the built inputs, including the initial state transition and configuration lookup. `first_event_ms` covers send completion to the matching root `started` event. Bind includes its state-change notices; broadcast measures the final native-start notice. Success diagnostic exceptions are swallowed after binding, so a failed log write cannot fail the start. No input, secret, token or payload content is logged. Failure logs keep their existing fields and phase diagnostics.

Every Gateway WebSocket client also tries a refused `429` handshake again after the server's `Retry-After`, or after a doubling backoff from half a second when serve names none. It tries at most four times and only while the caller's connect timeout leaves room, so a copy or start waits up to 15 seconds instead of failing at once.

A wait for the rest of serve's minute is longer, so the Gateway keeps its own connection rate low instead, and a workflow start refused that way is queued again ([Direct Swamp starts](/reference/operations#direct-swamp-starts)). Batches use one connection: an Instance removal deletes all its execution copies (about 50) with `deleteSecrets` over one WebSocket, one `vault.delete` after another.

### Handshake ledger

The Gateway counts its own serve handshakes in one ledger that every PHP process on the Gateway host shares: PHP-FPM, Horizon workers and Artisan. Every Swamp connection goes through `SwampHandshakes::connect()` with the name of its caller (`SwampCaller`). The Gateway cannot see where serve's fixed window starts, so the ledger keeps the time of each handshake and counts the last 61 seconds: serve's 60 plus a margin for clock drift. A client that tries a refused handshake again inside one connect is recorded once.

Only two callers are views: the dependency read behind `project:dependencies:show` and `instance:dependencies:show`, and a task group's Swamp runs (`task:swamp-runs`). Every other caller has priority: starts, execution copies, cancels, schedules, the event observer, the reads that settle a finished run, schedule inspection and release steps. A priority caller always connects and is counted; serve decides.

A view connects only while the last 61 seconds hold fewer than 20 handshakes. Any 60-second window of serve then holds at most 20 views, wherever it starts.

So 30 of serve's 50 stay for priority callers, about ten clone creates with their reads, whatever screens, scripts or loops read. A view that does not connect makes no request. Its route answers HTTP 200 in the shape it has today: `stale` with the last validated data, or `unavailable` without it, and adds a `Retry-After` header with the seconds until a view may read again. A dependency read keeps that hold, so the polls inside the wait answer the same without trying.

When serve refuses any handshake with `429`, the ledger holds views until its `Retry-After`. Priority callers still try.

The ledger is one JSON file, `ORBIT_HOME/cache/swamp-handshakes/ledger.json`, outside every release folder, guarded by `flock`.

The lock covers one read and one write of that small file, never a network call. If the lock is not free within 50 milliseconds, the file cannot be opened or written, or anything else fails, the caller connects as if there were no ledger, and the process logs one warning.

A file that is not valid JSON or is larger than 8 KiB is replaced. Times outside the last window or in the future are dropped, and a hold never reaches past one window from now. During a release, a worker of the old code does not count for a few seconds; a rollback to code without the ledger ignores the file.

The first handshake of a new minute logs `Swamp handshakes per minute` with the counts of the minute before: `run` and `read` by token, `by_caller` as `<token>:<caller>`, and `views_refused`. The log never names a token.

Operation shows use recorded state and make no Swamp request. A task group's Swamp runs are read at most every five seconds, a failed read too, however many screens poll them.

A dependency read uses one connection for its index and its report. When it refreshes a stale index, it also reads, on that same connection, the default-branch index of every other Project whose cached index is older than 60 seconds, at most 200 of them. So a loop or a screen over all Projects costs one handshake a minute. When serve answers that a Project has no index, or an invalid one, that Project waits 30 seconds before its own read tries again, as after a failed read. A Project whose answer does not come in time gets no wait.

Map each named variable with one whole native expression under `task.inputs.env`:

```yaml
inputs:
  run: '/usr/bin/python3 "${{ steps.assets.outputs.probe_script }}"'
  env:
    ORBIT_AGENT_SECRET: '${{ vault.get(inputs.execution_secrets.agent_secret.vault, inputs.execution_secrets.agent_secret.key) }}'
```

Choose the key from the intent, never by testing `execution_secrets`. Swamp refuses as a whole an expression that calls `vault.get` and holds a container comparison anywhere in it (`secret_operation_unsupported`). Any `in` counts, such as `"name" in inputs.execution_secrets` or `"workspace" in inputs.intent`, and so does `==` or `!=` unless one side is a scalar literal, such as `null`, `"x"` or `-1`: `inputs.intent.a == inputs.intent.b` is refused. Test a key with `has()`, which is not a container comparison. Swamp evaluates a skipped step's inputs too, so a reference to an absent key falls back to a key every run has.

The same holds for every expression that reads only the run's inputs. Step inputs, guards, `forEach` and names resolve when the run starts, also for a step that a guard will skip. An absent intent key fails the run before it starts. Serve rejects the start, and the Gateway fails the Operation with `swamp.start_refused` ([Direct Swamp starts](/reference/operations#direct-swamp-starts)); Operation 22250 waited out its confirmation as `swamp.start_uncertain` before the Gateway knew that reply. Guard such a read with `has()`, as `has(inputs.intent.workspace) ? … : …`, or give an intent of another shape its own workflow through `alternate_workflows` ([operations](/reference/operations)).

A guard itself stays raw at run start, but the substitution writes each value it resolved into every place that holds the same `${{ … }}` text, guards included. A guard with the same text as such an input becomes its value, and Swamp refuses the run with `guard: Invalid input: expected string, received boolean` (Operation 200). Give a guard its own text, such as `inputs.intent.candidate.?container.hasValue()` beside inputs that read `has(inputs.intent.candidate.container)`. `swamp/tests/workflow_guard_splice_test.ts` finds every guard that the substitution would overwrite.

`swamp/tests/workflow_start_resolution_test.ts` resolves these expressions against the inputs the Gateway starts each run with, follows each child workflow that a run starts with the inputs its caller builds, and applies the secret rule to every workflow.

Swamp resolves the value. The script uses stdin or a protected config file when handing it to a tool. It must not expand a secret into `run:`, argv or shell tracing. Environment delivery does not isolate the value from the worker user: `/proc` can expose the environment.

Official e459 accepts this server protocol even though its remote CLI refuses stdin. The request is `{type: "vault.put", id, payload: {vaultName, key, value, force: true}}`; no refresh hook is supplied. The primitive still requires approved vault authority; it adds no permission. Official e459 authorizes `write` on `vault:<name>` with the key in request context. That action also admits delete and annotate; a `methods: [put]` restriction does not narrow it because the handler supplies no method name. A put-only request does not authorize a broader write grant.

Upstream fixes go through the orchestrator to Nick. Only official Swamp versions may be pinned or distributed. The GitHub App key and Orbit CA private key stay only in the Gateway.

## Terminal outputs

Native behavior resources expose their attributes directly under `outputs`. The T3 registration resource named `terminal` therefore supplies `outputs.stdout`; its resource name adds no level.

The action that produces public values prints one JSON object on stdout. Native `command/shell` stores it in `jobs[].steps[].outputs.stdout`, alongside `exitCode`, `executedAt`, `command`, `durationMs` and `stderr`. Keep secret values out of every output. On official e459 a step that exits nonzero keeps no outputs. So a playbook phase that must report its failure writes it into its result file, which a later step prints, as the container removal does with the end of its stderr ([Retry and ownership](/reference/instance-removal#retry-and-ownership)).

A container default's create keeps the head of its written detail as well, which names the failed task: 4,096 bytes in all, cut between whole UTF-8 characters ([Create](/reference/development-containers#create)). A refusing action fails with its own exit code; the family projector maps the native failure to its public refusal. Native dependencies skip subsequent actions.

The shared subscriber calls `projectTerminal(Operation $operation, array $terminalRun, array{job:string,step:string} $selector): Operation` with the native event's `run` object and the fixed family declaration. The helper reads that exact root with `workflow.history.get`, authenticated with the existing `swamp.read_token`. It does not require the separate `swamp.run_token` used to start work. It selects the named job and step and decodes stdout. After the history request finishes, it briefly locks and reloads the Operation and checks its run binding. It releases that transaction before calling the family `projection.apply`, so native secret reads and cleanup never inherit a shared write lock.

Beside the decoded result, `apply` receives the native run as `native_run`, so a projection can tell which steps ran when the result step printed nothing; `process.upgrade` uses it to decide whether `Switch current` ran.

The same verified root history supplies missing step progress while the Operation is open. The progress write rechecks the run binding under a row lock and leaves the live event cursor intact.

Each family commits its domain changes and terminal result in its own short transaction; the shared result writer locks and rechecks the original run binding and terminal status. No history request runs under that row lock. It does not repeat host or domain checks, poll status, resume a run or invoke an effect.

The development dependency merge path binds a read-only policy workflow to the admitted Operation. Its terminal selector supplies the qualified pull request and base identity after the read grant is revoked. PHP verifies the run binding before handing the Operation and its existing group lock to the Rust worker. [Dependency merge settings](/reference/gateway-environment#rust-development-sockets)

For a task publish with added docs waiver lines, the read workflow first finishes its checks and cleans up. The projection retains that run ID, sets the same Operation back to queued with its hold intact, and queues the standard publish workflow. Reconciliation queues a missed start while it is still unsubmitted. The standard workflow owns the write grant and the public result.

A `completed` event can carry a failed run status. Native `interrupted` remains `interrupted`; it is a terminal non-success status. Serve never continues it at boot, because every workflow sets `autoContinue: false` ([rule 6 of the Swamp shape guide](https://github.com/hardimpactdev/orbit/blob/main/swamp/docs/swamp-shape.md)). A failed or cancelled run can have no selected output because the step was skipped. A failed or interrupted run with an empty result, or a selected JSON outcome of `succeeded`, projects `{"error_code":"operation.native_failed"}`. A cleanup failure therefore fails the Operation even when the selected action succeeded. Cancellation keeps any selected evidence, or an empty result when none was recorded.

A projection that implements `DirectOperationChildProjection` can also record its declared workflow when it ends inside a parent. A kind whose own projection records only its own runs declares a separate `child_projection` instead.

The same shared reader finds children through recorded ancestry, bounded to 60 runs and four levels, then reads their fixed terminal selectors. It applies children in completion order under a short parent row lock and records their run IDs to suppress duplicates. An ended run of a workflow that nothing declares is recorded too, so the next pass does not read it again. Parent identity and held thread IDs constrain task turn evidence. Cancelled children supply no new transcript. No family adds a history reader.

A running parent can record child evidence before its own terminal result; a timed-out parent can retain that evidence while awaiting native settlement. Timeout settlement releases the hold without projecting new root evidence.

Only a projection that declares `DirectOperationLateResult` receives the root's terminal result, read by the same selector, and the root's verified history, once as that end is recorded. An unreadable result reaches it as empty, the history still showing which steps ran. The Operation keeps its timeout ([native run budgets](/reference/operations#native-run-budgets)). When the lookup for a lost start finds no run, the same projection learns that the Operation never ran, as the lock is released. Native cancellation can skip finalization; a cancelled task turn keeps its previous transcript.

When a capture exceeds inline output limits, the shared reader loads the capture’s declared `artifact` resource by its recorded data ID and version (`result` when omitted). `command/shell` captures, including proof reports and task pull request receipts, select `result`; custom producer captures use their own declared resource name. Task settlement captures name `state`, `verdict` or `fix`, matching the producer. Native WebSocket map selections return their rows in `projected.rows` and leave `results` empty. The artifact lookup must return exactly one row with the declared ID, name and version. Missing or mismatched evidence leaves the child unprojected. The reader never selects the latest version.

A successful run requires its public JSON object; a kind without a result step declares `native` instead (below).

Missing, mismatched or unreadable history leaves the Operation unchanged and raises `swamp.terminal_result_unavailable`; it never triggers resubmission. When Serve cannot be read at all (the connection fails, Serve rate-limits the request, or no reply comes), the queued projection retries with exponential backoff and equal jitter (30–60 seconds initially, capped at 300 seconds) until the kind's run deadline. A missing, mismatched or still-running history is not retried.

Queued projection explicitly fails on permanent or unexpected errors, including a stale binding or missing Operation; unlimited attempts apply only to the delayed transport retry, never automatic exception retries. Direct invocation still raises the error. Terminal reads reuse the admission connection owner's endpoint-and-authority matching within one job. A failed request drops the connection; replies still match the exact request ID.

A result-reporting declaration may name one `fallback` step of the same job. When `step` was skipped, the fallback's status and its stdout are the result. When `step` ran, the fallback is not read. `instance.create` reads `finish`, or `clone-register` when a ready clone skipped `finish`. A native declaration takes no `fallback`.

### Gateway release checks

After a container Gateway handover, `gateway-operation-cleanup` uses the existing release phase on the selected Gateway to capture its workflow declarations. The step also files cleanup Tasks under the release lock. The release tolerates a failed scan or filing; the next verified release's step retries the [version review](/reference/operations#operation-versions-across-a-gateway-release).

### Read Swamp's run data instead of a result step

The binding [result transport contract](https://github.com/hardimpactdev/orbit/blob/main/swamp/docs/swamp-shape.md#result-transport) distinguishes native results from Ansible result-file carriers. A kind using native results declares `terminal_result` with `native => true`; `job` and `step` name its real end check, for example `['job' => 'settings', 'step' => 'Check owner and mode', 'native' => true]`. The same single history read then gives the family projector:

- `steps`: every step by name and status, with `stdout` up to 4 KiB and `exit_code` for the first 256 entries.
- `summary`: the run status, the step counts by status, and `failed_steps`.

Status and summary counts cover the full fan-out. Stderr is excluded. This lets a family record completed effects after a later failure.

When one action runs as one of several guarded steps, such as one per placement, `alternatives` lists the other steps beside `step`. The step that ran is the end check: when the run succeeds, it must have succeeded. Only native declarations take `alternatives`. `database.read` uses it for its SSH read and its read on 209.

The summary holds the facts of Swamp's `@swamp/workflow-summary` report. It comes from the same history, so there is no second read.

A successful run must show the named step succeeded. When it shows the step skipped or failed, the reconciler fails the Operation with `operation.result_unreadable` and frees its target at once ([How an operation runs](/reference/operations#how-an-operation-runs)). An absent or unfinished step reads again in the next pass. A child run, a scheduled read and `instance.migrate` keep treating the state as unavailable. `native` passes each step's outputs, so a projector can record values such as a verifier from the step that produced it.

A projector reads one step's status with `NativeRunResult::stepStatus($result, '<step name>')`, which gives null for an absent step. A failed run projects `error_code` `operation.native_failed` with this result, and the shared failure detail names the failed step. `captures` work with `native` too. A declaration without `native` reads the selected action's public JSON. New ports select the action that produces their values or declare `native` for the end check; neither adds a report step.

An exact typed step error such as `node.architecture_unsupported` survives as `error_code` in the native step entry. Only a complete dotted code, bounded to 128 characters, qualifies. Exception text and command diagnostics are excluded. A family projector can preserve that code without a reporting step or another history read.

The development auto-deploy precheck uses the shared native start transport for its on-demand policy workflow. It submits only the ids of container defaults behind their branch. The registered scheduled-result reader projects that root run's terminal fire receipt, even though Laravel owns its trigger. Quiet development ticks submit nothing and never update the production trigger or pause.

### Scheduled observations

A family can declare `scheduled_result` with a fixed native workflow name and UUID, a fixed `terminal_result` job/step, and a fixed list key in that output. The original admission workflow can end while the Operation remains running. Its original `swamp_run_id` stays unchanged. The family validates its immutable check and candidate identity and decides whether an explicit pending observation remains running or ends the Operation.

The existing shared observer keeps its run-authorized connection for bound-root attachments. Scheduled results are not attached or pushed. A Gateway job runs every minute and asks Swamp which root runs finished, with one `workflow.run.search` over the existing read-only `ORBIT_SWAMP_READ_TOKEN`: the terminal statuses, started within the last hour, in pages of 200.

The hour counts back from the time of the read, never from the last saved read: Swamp cannot give back the result of an older run, and the Gateway forgets after two hours which runs it projected. A Gateway that starts again from an older state, such as a nested fleet that a proof resets, therefore reads only the last hour and does not queue a projection for each run since its saved read.

The existing shared history helper reads exact run metadata for each new run. Official e459 requires `run` for active `run.attach`, so scheduled results never attach and require no added run authority.

> Decided by the orchestrator, for Nick's review: polling replaces the commit feed until a v3 datastore is planned. The feed (`commits.subscribe`) needs a v3 commit log. The Swamp node uses the filesystem datastore, so Swamp refused the feed. A v3 datastore needs a new empty path and does not migrate existing data, so it would also drop the schedule pause state.

A listed run is followed only when its workflow UUID is declared and its name matches the declared name, or when it is a `schedule-<uuid>` root of a Schedule the Gateway holds. Any other run is ignored. Each followed run queues one projection job, keyed by run ID. A run whose projector accepted it is remembered for two hours, and a run already queued is not queued again for 15 minutes. So a repeated read is a no-op. A failed projection is tried once more later, then left alone, because Swamp keeps only the latest versions of a result.

The projector reads the exact history and still refuses a run that is not terminal, so the list is only a hint. A failed read or an unavailable Swamp ends the job without moving the cursor; the next minute reads again.

Swamp inlines a step output in the run history only when it is small. A declaration can name the data behavior of its terminal step (`data`); when the history carries no output for that step, the shared history helper reads its single `output` artifact with `data.get`, at the version the history names. A check result with long output needs this. Swamp keeps only the latest versions of that data, so the read follows the native notice at once. A missing artifact refuses the projection like any unreadable history.

Only verified terminal histories reach the family projector. The workflow UUID/name, selector and public rows must match. Each row carries `operation_id`, `node_id`, `kind`, `root_run_id`, `status` and `result`. Row status is `succeeded` or `failed` for the observation; it does not rewrite the original root. Separate provenance prevents older, duplicate or original-admission replay from replacing newer observations or reopening terminal Operations.

A schedule that belongs to no Operation declares its workflow UUID, name and `terminal_result` in its domain's `scheduled-results.php`, with a `projection` that implements `ScheduledResultProjection`. The projection gets the run and the JSON its result step printed. A failed run passes that JSON too when the step printed one, and an empty result when it did not. `automatic-production-deploy` uses this: its result step prints the fire's events before a failures assert can fail the run, so the Gateway records them anyway.

The shared Gateway cache stores the time of the last successful read, keyed by native address. The next read starts one hour before it, so a run that ends later than it started and a short Gateway outage lose nothing. A new cache starts ten minutes back; older runs are not replayed. The projection of a run is idempotent, so the overlap is safe.

A fire of a Schedule's own workflow is recorded as a task when its run ends, not when it starts. The job also tells each projection about its declared workflow every ten minutes, which the feed did when it connected. There is no timer on history reads of one run and no fallback to a family search.

### Reconciler

A migrate with a verified terminal root but unreadable finish output supplies that history in a typed missing-output receipt. The job keeps a short grace, then records proven rollback or retains the reservation until the deadline. A network failure without verified history proves no rollback. Missing-output settlement keeps the verified root status and known failed-step diagnostics, including a cancelled root. Other diagnostic callers keep their existing root-status policy. See [migrate result recovery](/reference/operations#native-run-budgets).

The reconciler reads late migrate finishes, including an uncertain start with no run binding or target hold. Shows and admissions do not settle them. See the [migrate late-settlement rules](/reference/operations#native-run-budgets).

`ReconcileSwampOperations` is the one place that settles an Operation with its Swamp run. The scheduler runs it every minute, and the event observer asks for a pass when it sees a run end. When a root run ends, the observer also queues the prompt projection of that Operation ([How an operation runs](/reference/operations#how-an-operation-runs)); the pass stays its retry. Polling stays: the datastore is format 2, which has no commit feed. The same pass frees the Nodes of a Route write that ended without a release and starts the Route writes that wait for them ([One Route write per Node](/reference/operations#one-route-write-per-node)).

The pass also binds each handoff check whose child sync another worker ended ([The handoff check merges main first](/reference/tasks#the-handoff-check-merges-main-first)).

A pass also reads the [receipt-only kinds](/reference/operations#swamp-execution) (`conn.environment_renew`), which have no Swamp run. For them it enforces only the engine budget, and it publishes again a start or an order that was lost between the commit and its publish.

Each pass also ends a [task copy's cancel](/reference/tasks#cancel-a-stuck-task) that waits for a copy destroy which has ended, when the worker that recorded that end did not end the cancel, as during a release's worker handover. A succeeded destroy then also cancels the task.

Each pass checks every open Operation of a direct kind, held timeouts, unsettled migrate timeouts and recent unconfirmed timeout cancels.

Operation reads do not request terminal history or expire Operations. The event observer and minute sweep queue the reconciler or the prompt projection, which share one native terminal settlement. A migrate whose hold limit ends without a readable result records its unavailable-result failure and releases the Gateway hold; its runtime reservation stays. Every registered direct kind declares a terminal selector; fleet rollout and CLI converge use native producer captures like other native kinds.

- A bound run gets an exact root history read and any declared child evidence reads. A terminal history is projected through `SwampCommandStep::projectTerminal`.
- A nonterminal parent records completed child evidence and stays open. Serve may announce the root’s end before saving history. An unavailable read waits for the next pass.
- An Operation past its budget is expired. A history that shows the run ended within its budget wins.

An unbound Operation marked `swamp.start_uncertain` looks up its recorded workflow and start key. PHP preserves the owner and broadcaster when it binds the run. After timeout, an Operation with a target hold continues the lookup until PHP binds the run or the hold expires.

- An unsettled migrate gets this lookup even without a target hold. Its first expiry fixes its recovery limit.
- A recorded cancel that Swamp has not confirmed is forwarded for up to an hour. Cancels go after the reads and stop 150 seconds into the pass.
- A cancel waits for the end of the run's database fill step. That end asks for a pass at once, and the pass checks the rule again before it sends ([Cancel an operation](/reference/operations#cancel-an-operation)).
- A timed-out Operation whose run nothing proves ended frees its target after an hour.

A run that succeeded while its end check was skipped or failed fails with `operation.result_unreadable` in the same pass, and the Operation frees its target. A timed-out Operation whose run did so within its budget ends the same way. It is not reopened each pass.

An Operation that a signed-order fence ended `interrupted` with `executor.result_unknown` after its budget expired gets the same reads until its native end is recorded. Only that end is recorded; the fence keeps the lock until a receipt or the executor journal frees it ([Operations](/reference/operations)).

An open Operation whose kind has no registry entry is outside these reads. The same pass settles it.

A recorded cancel request sets it to `cancelled`, and cancel does the same at once. Without a request it fails with `operation.timed_out` at its budget. The budget is 600 seconds for an unbound admission with attempts `0`, and the history budget of the kind otherwise. Either end clears the target hold.

The pass has no retry, backoff or per-Operation job. Only one pass runs at a time.

### Kept read connection

Each PHP process keeps one read connection to serve. Jobs that follow each other share it. Before each queue job, the Gateway closes it when it has been idle for more than 10 seconds: no request was sent and no frame arrived on it in that time. The job then reads on a new connection. Reads within one job always share one connection.

The rule lives in `SwampConnection`; it applies to every queue, including the operations worker that runs starts, reconciliation and scheduled-result projection. `SwampConnection` holds one connection at a time. An execution copy or a start uses the run token, so it closes a kept read connection, and the next read opens a new one.

Serve can close a connection while it sits idle, and PHP cannot see this before the connection is used. A kept connection that sat idle for about a minute is always found closed. The 10-second age drops such a connection before a job uses it, so the job does not wait out the reply deadline first.

Jobs in a burst follow each other within seconds. A burst of jobs that project scheduled results therefore shares one connection and makes about one handshake. Serve admits 50 handshakes per IP per fixed minute. Each release needs 10 idle seconds first, so the age adds at most 6 handshakes per PHP process per minute, and only while that process is mostly idle.

A read that serve answers with an error, such as a run whose result serve does not hold, keeps the connection: the socket still works, and the next job of the burst uses it. Only a read that gets no reply or fails on the socket drops the connection. There is no new throttle.

This rule does not change the 15-second connect budget, 30-second reply budget or retry rule below. Short PHP HTTP requests and one-shot commands release their sockets when they end. The long-running native event observer uses its own connection and keeps receiving events and answering pings.

When a read fails on a kept connection that serve closed within the age, the Gateway drops it and sends the same read once on a new connection. Every read in this file is idempotent. A read that fails on a new connection is final. The error keeps the exception that caused it as its previous exception, so the Gateway log names the cause. A reply that does not match its request is never sent again.

### Step times

Swamp's step events carry no start or end time, so the steps an Operation records while its run goes have none. The terminal history has both for each step. When the Gateway projects the end of a run, for every kind, it reads the history of the root run and of the runs it started, which serve lists with their parent. It then fills the times of the recorded steps.

A step is matched by its job and name, or by its position when a job repeats a name and both lists have the same number. A step that cannot be matched with certainty keeps its empty times. A time the events already carried stays. A failed read leaves the times empty and never fails the projection.

### Event connection

The existing `orbit:agent-view` Gateway observer keeps the shared native run connection. It joins the private `orbit` record channel; a committed native binding publishes an Operation notice there. At startup and after subscription acknowledgement, it reads active bound Operations once to cover missed notices. It multiplexes `run.attach` requests on its run-authorized socket; receiving events never waits for a workflow to finish.

Only kinds with `terminal_result` are followed through bound-root attachments and project their fixed result. The scheduled read runs as its own Gateway job. The reconciler and the scheduled read run on the operations queue.

The native event connection and shared history reader accept messages and frames up to 8 MiB. Full run metadata and intent can exceed the Reverb client's 64 KiB message limit; Reverb keeps its existing limit. A run beyond the native bound cannot be projected through this connection and must not be treated as successful delivery.

Each completed reconciliation pass records its time and duration and logs `Operation reconcile pass ran.` with its duration, open Operation count, and unsettled count. [`gateway:status`](/cli/gateway/status) exposes stored pass facts to peers with Gateway Node access. See [reconciliation health](/reference/operations#recover-a-terminal-native-result) for the facts and issue signals.

A matching terminal frame is reduced to the Operation ID, bound run ID and actual native status. Laravel dispatches `ReconcileSwampOperations` for a pass; the pass reloads each Operation and its declaration and calls the same `SwampCommandStep` helper. There is no native execution command.

A terminal child event requests the same shared reconciliation pass and keeps the parent attached. The reader verifies ancestry and the declared child result before recording evidence.

An explicit attach `not_found`, or a `run.interrupted` reply naming the bound root, requests the same pass for late-result recovery. Official e459 uses `run.interrupted` when the previous owner's heartbeat is stale; that reply alone does not prove persisted terminal history. The shared helper still requires the exact root's terminal history before projecting.

If projection fails, the observer keeps the binding and attachment without closing the native event socket, and the next scheduled pass reads history again. An interrupted reply can arrive before terminal history; the Operation stays active until a pass sees terminal history. Other bound runs continue on the same socket. A process restart recovers durable bindings through the normal startup snapshot.

Authorization failures and `run.elsewhere` do not invent a terminal result. Successful duplicate deliveries are suppressed on the connection; the helper's row lock and terminal guard protect duplicate delivery after a process restart.

Native transport failures reconnect with exponential backoff from 1 to 60 seconds; a connection must remain healthy for 60 seconds before that backoff resets. Reconnection reattaches remembered active bindings without a retained terminal notice. It does not start, resume, cancel or retry a workflow. Families add no subscriber, callback, timer or status poller. Native resume of an already terminal Operation remains a separate lifecycle contract; this observer does not reopen it.

The start connection can receive `started` and a terminal event in the same message batch. After binding the confirmed root run, `StartSwampRun` announces the binding on the existing private record channel. The observer attaches, or uses its existing explicit late-attach recovery if the run has already finished. Admission never waits for a history request and never queues terminal projection to Horizon. An unavailable terminal result leaves the accepted run bound without changing the start outcome or resubmitting it.

Official e459 supports `run.attach` with `{runId, afterSeq}` for an active run. It returns `run.attached` and streams events on that request id. Completed runs leave the active registry, so this is not a durable subscription after completion. The shared event-connection owner must preserve the terminal event; families must not invent a polling fallback.

After an explicit late-attach miss, the shared subscriber can pass only the already-bound run ID to the same `projectTerminal` method. It reads history once and requires an actual terminal status and the original run/workflow/Operation/Node/kind identity. A supplied event status must still match history exactly. An active run, unavailable transport, authorization refusal or missing history causes no projection; no status is fabricated. This is one result-recovery read, not polling or resubmission.

A terminal event contains metadata, not step outputs. `workflow.history.get` responds with the full run under `payload.data` and includes outputs.

The synthetic dev-worker runs `2ebfa2a6-bb7e-4ad2-8a5b-867095984e93` and `2491206d-0531-442a-b5a5-60b988e989f6` proved success and failure through a second authenticated attach connection, then one history request per terminal event on official e459. This is a transport spike, not the live bootstrap canary.

## Kinds on the Gateway engine

Firewall allow, deny and remove require a current executor report listing `ufw.ensure_rule`. Admission binds the engine step regardless of `ORBIT_ENGINE_KINDS`. A missing report or action returns `409 firewall.executor_unavailable` before the Gateway records an Operation or changes a rule.

For opt-in kinds, `StartSwampRun` starts the [Gateway engine](/reference/gateway-engine) when the kind is listed in `ORBIT_ENGINE_KINDS` and every Node it touches supports its primitives.

The reconciler nudges an engine Operation each minute while a start or an order may have been lost. For the Rust zero-step completion retry, the Operation row also recovers a checked outcome awaiting PHP projection. A [signed clone removal](/reference/gateway-engine#instancedestroy), a [task copy's sync](/reference/gateway-engine#taskssync), a [Process start or stop or a Node-timer enable](/reference/gateway-engine#processstart-and-processstop) an engine-run [Route update](/reference/gateway-engine#routeupdate) and an engine-run [Route removal](/reference/gateway-engine#routedestroy) keep nudging past their budget until their Node returns each step's result. `StartSwampRun` takes their target's Operation lock in the transaction that binds their steps.

#### Receipt-bound admission

The development spike's [Process lifecycle](/reference/gateway-engine#process-lifecycle-receipt-plans) and [retained Schedule installation](/reference/gateway-engine#schedule-definition-installation) receipt plans bind their executor steps during admission. The reconciler resumes the bound worker and projects its stored outcome through the Gateway.

That transaction does only cheap checks: the Route update's Caddyfile recheck is its first engine step, outside it.

A retry of an engine-run Route update never starts on Swamp: `StartSwampRun` fails it with `route.update_engine_chain`.

### A host Deploy script

The Rust host `instance.deploy` plan uses `instance-deploy-project-script` for one configured Project step. Its private stdin comes from the existing Operation-scoped vault key. The Gateway claims the script step before submission and binds a distinct Swamp run ID. A lost confirmation can recover only the exact workflow, inputs and runtime tag. The checkout account and flock guard the script, and Rust consumes its bounded exit result before reading the final checkout.

## Node execution through official SSH

Node 209 hosts Serve and all Swamp workers. Converted Node effects use official `@swamp/ssh` from those workers; they install no target worker or Swamp binary and mint no worker token. Retained workers remain until their owning workflow placements migrate.

`SwampSshExecutionInput::identity()` returns the public control Node ID, existing 209 identity-file locator and approved public key. Bootstrap can read this before a target has a pinned identity; its parent owns first contact. `forNode(Node)` adds the public `target` fields (`name`, `host`, `user`, `port`, `host_keys`) from the stored target account, WireGuard address and complete host key. It refuses incomplete targets. The capture reads no private key, makes no connection and changes no account or access edge. Families compose the official native `task.globalArgs.name`, `transport` and `hosts` from this one capture.

The descriptor does not prove that a target currently authorizes the existing key. Lane 21 owns that coverage proof and worker retirement. Do not assume fleet-wide SSH `AcceptEnv` or sudo `env_keep`. Public Process control arguments can use official `exec.argv`; secret values must use a documented official delivery method and stay out of argv.

For [signed power](/reference/executor#signed-power-delivery), the phase of a start, a deploy, or the boot of a stopped container asks the Gateway for a fresh order using the bound run ID and admitted phase. The Gateway checks the Swamp peer and the active Operation before signing the action, Node and target from stored intent. The phase sends the order on stdin to the fixed relay command on the Node. It does not put the order in run inputs, arguments or output. Swamp holds no signing key.

### Native failure observation

Workflows have no Gateway failure-report step. The shared terminal subscriber follows kinds that declare `terminal_result`. The reconciler owns the native failure check; Operation reads return stored state. A failed or interrupted run without selected public output records `operation.native_failed`. A converted family maps the native failure in its Gateway projection; retained result steps may still supply a fixed public error code. Schedule runs (including scheduled Swamp fires projected via `ScheduleFires`) map a failed native command to `schedule.run_failed` while preserving `failed_step` and the redacted failure detail. The Gateway returns `404` for `POST /api/v1/direct-operations/{operation}/failure`.

A family with admission records may implement `DirectOperationStartRefusal`. The shared start owner calls it inside the failure transaction only after a definite refusal with no bound native run. It closes those records without claiming Node effects. An uncertain submission keeps its pending record and awaits native terminal evidence.

The Pi-loop workflows captured an optional fresh claim as `Claim a task place`, whose child `operation-task-provision` copied the base at the published head; no kept Gateway path admits one ([old paths](/reference/old-paths#the-pi-task-loop)). The place release (`operation-task-vm-slot-release`) and its children are deleted too; there is no task park workflow.
