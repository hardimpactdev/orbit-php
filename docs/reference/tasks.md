---
title: "Tasks"
description: "How the optional Gateway Tasks extension runs planned coding work in container task copies: the model, deliverables, checks, agent turns, handoffs, review, pull requests, insights, and the outer loop."
covers:
  - "{apps/gateway-rust/src/families/conn_tasks/tasks*.rs,apps/gateway/{app/{Data/Tasks/**,Domain/{Tasks,Problems}/**,Infrastructure/Tasks/**,Support/Percentile.php},config/{swamp,task_pull_requests}.php}}"
  - "{apps/gateway/app/Actions/Tasks/**,.claude/skills,.agents/swamp-upstream/**,apps/gateway-rust/swamp/tasks/publish/live/observe.py}"
  - "apps/gateway/app/Http/{Requests/Tasks/**,Controllers/Api/{TasksController,TaskGroupsController,TaskPullRequestController,TaskInsightsController,TaskSwampRunsController,AgentThreadsController,TaskQuestionsController}.php}"
  - "apps/gateway/app/Console/Commands/{TaskPullRequestGateCommand,TaskPullRequestMergeQueuePollCommand,TaskPublishWhenDoneCommand,FileProblemsCommand,TaskInsightsBackfillCommand,TaskInsightsRefreshCommand}.php"
  - "apps/gateway/app/Models/{Task,TaskComment,TaskCheck,TaskQuestion,TaskReviewedCommit,TaskPullRequestMergeQueue,AgentThread,JevDecision,ProblemFingerprint,ProblemCollectorState}.php"
  - "{apps/gateway/resources/tasks/**,swamp/extensions/behaviors/operations/{task-repository/{assets,lifecycle,publication}.ts,tasks/publish.ts,dependency-merge/**},swamp/workflows/{workflow-operation-dependency-merge,workflow-operation-task-publish,workflow-operation-task-pr-ready,workflow-operation-task-pr-merge}.yaml,swamp/extensions/behaviors/_lib/public_output.ts}"
  - apps/docs/app/{Documentation/DocsImpact.php,Console/Commands/DocsImpactCommand.php}
  - "apps/gateway/database/migrations/{2026_12_03_000000_allow_cold_recipe_image_rebuilds,2026_12_31_000000_add_task_vm_publish_error_code,2027_01_04_000000_add_task_insight_fields,2027_01_18_000000_create_task_review_rounds_table,2027_01_20_000000_keep_review_mode_off_subtasks,2027_01_22_000000_run_review_round_as_one_operation,2027_01_31_000000_clear_copied_subtask_token_totals,2027_02_02_000001_add_task_idle_save,2027_02_19_000000_add_task_pr_modes,2027_03_07_000000_convert_legacy_problem_evidence,2027_03_12_000000_create_task_insight_records_and_totals,2027_03_13_000000_repair_watched_pr_state_of_completed_groups,2027_03_15_000000_rerecord_task_insights_with_unknown_tokens,2027_03_18_000000_rerecord_task_insights_with_handoffs,2027_03_20_000000_rerecord_task_insights_with_finding_categories,2027_04_02_000001_create_rust_task_cancel_effects,2027_04_03_000000_add_mode_to_tasks,2027_04_03_000001_add_tasks_max_to_nodes,2027_04_03_000002_create_task_drive_claims_table,2027_04_03_000000_create_task_pull_request_merge_queues_table}.php"
---

# Tasks

Tasks is an optional Gateway extension (`orbit extension:enable tasks`) that runs planned coding work in container [task copies](#task-copy) cloned from a Project's default container Instance. The Gateway stores the board, validates state transitions, and enforces handoff gates. Swamp runs the default workflows. Selected Operations can use the private Rust worker.

Enable or disable the extension with `orbit extension:enable tasks` and `orbit extension:disable tasks` (requires `ai-router` to be set up first). While disabled, every task endpoint except `task:status` (`GET /api/v1/tasks/status`) returns HTTP `409 extension.disabled`. `task:status` returns `enabled`, `assistance`, `last_tick_at`, `merges`, and `releases`.

## Model

A task is a row in `tasks`. Rows with `parent_id = null` are top-level task groups (one feature or fix delivered as one pull request); rows with `parent_id` set are child subtasks.

### Tasks and subtasks

Top-level task groups use `TaskGroupStatus`: `backlog`, `todo`, `reserved`, `running`, `reviewing`, `settling`, `waiting_for_review`, `completed`, `failed`, `cancelled`. Subtasks use `TaskStatus`: `todo`, `reserved`, `running`, `reviewing`, `completed`, `failed`, `cancelled`, and `type` (`implementation`, `final_review`, or `work`). The web board "In progress" lane displays `TaskGroupStatus::active()` (`reserved`, `running`, `reviewing`, `settling`, `waiting_for_review`).

A Project can be deleted only when all of its task groups are `completed` or `cancelled` (`409 project.has_task_groups` otherwise).

### A task with no subtask

A single-step task can omit child subtasks and attach deliverables directly to the parent, which creates an internal `TaskType::Work` row (`422 tasks.one_subtask` refuses creating a group with exactly one explicit subtask). The web page shows its `Work` status and `work_review` (`In review`, `Approved`, `Not approved`) in place of a subtask board.

### Task group modes

All task groups run in `external` orchestration and declare a driving `mode` of `automatic` or `manual` ([ADR 0276](/decisions/0276-drive-every-task-from-todo-to-merged-by-itself)): new tasks default to `automatic`, migrated existing tasks stay `manual`, and `mode` is switchable at any time without locking agent settings. Each Node caps tasks in motion across both modes (`beast: 12`, default `1`) under one admission lock per Node, shared by `POST /api/v1/tasks/drive/claim` (`Idempotency-Key: drive:TASK`), and manual `task:start` (which returns retryable `409 tasks.node_full` when full). When a `todo` task already owns a healthy task copy and a subtask resumes, the parent task promotes to `running` so it stays visible in-progress.

### External orchestration

External orchestrators (such as Swamp workflows or operator ADEs) drive task progression through keyed Gateway Operations; the Gateway never claims groups, starts turns, or appends fixups on a timer, except for [`publish-by-itself`](#publish-by-itself) and [`the-merge-round`](#the-merge-round).

### List tasks

`GET /api/v1/tasks` supports cursor pagination (`limit` `1`–`100`, default `20`), `compact=true` for lightweight board rows, and filtering by status, project, or PR.

### Find the task of a pull request

Filter `GET /api/v1/tasks` with `repository` and `pull_request` to locate the task group associated with a GitHub pull request.

### Deliverables

Each subtask (or single-work task) declares typed deliverables: `file`, `command`, or `review` (with no fixed count cap). Command deliverables may set `fails_on_base: true` with explicit `paths` so the check proves the test fails on the start commit and passes on the candidate.

### Todo brief contract

Creating and updating tasks in `backlog` stays unrestricted so quick captures, problem filing, and cleanup tasks never fail at capture time. Every `backlog` task group response includes an inline `todo_readiness` object (`ready: bool`, `issues: [{code, message}]`, `warnings: [{code, message}]`) computed without extra queries; once the group leaves `backlog`, `todo_readiness` is `null`.

Blocking `issues` govern `ready` and stop `backlog -> todo` when non-empty. Advisory `warnings` (`TaskBriefLinter`) never block `backlog -> todo` and never flip `ready` to `false`. They return `[]` when clean and surface four non-blocking quality hints:

- `brief.jargon_heavy`: heavy code jargon in `Problem` or `Expected outcome` (ignoring `Technical notes` and fenced code blocks).
- `brief.standalone_oversized`: a very long standalone brief or a standalone task mixing unrelated areas.
- `brief.weak_command_deliverable`: a `grep`/`test`-only command without a test runner, or multiple paths passed to `pest --parallel`.
- `brief.vague_outcome`: open-ended hedges or unresolved placeholders in `Expected outcome`.

Leaving `backlog` (creating in `todo`, updating `backlog` to `todo`, or maintenance admission) enforces one canonical contract (`TaskBriefContract`).

#### Shape precedence

Shape rules run first and keep their existing error codes. A standalone task needs non-empty own deliverables (`tasks.no_subtasks` or `tasks.subtask_deliverables_missing`). A multi-subtask task needs at least two subtasks, never one (`tasks.one_subtask`), at least one open subtask (`tasks.no_open_subtasks`), and every open subtask needs non-empty deliverables (`tasks.subtask_deliverables_missing`). Completed and cancelled subtasks still count toward the two-subtask shape check, while brief and deliverable checks run only on open subtasks (`todo`, `reserved`, `running`, `reviewing`, `failed`). Prefer small, complete standalone tasks and pull requests over splitting into subtasks.

#### Group brief structure (`422 tasks.brief_invalid`)

The group brief must include three non-empty sections: `Problem`, `Expected outcome`, and `Guardrails`. Each heading may be bold (`**Problem:**` or `**Problem**:`) or a Markdown ATX heading (`#` through `######`, such as `## Problem`), matched case-insensitively at the start of a line. Each required section must contain at least one bullet (`- ` or `* `) or numbered (`1. `) list item. Unresolved `<Owner:` question markers (case-insensitive) are refused anywhere in the brief.

#### Subtask brief structure (`422 tasks.brief_invalid`)

When a group has two or more subtasks, each subtask brief must include a non-empty `Slice` section (`**Slice:**`, `**Slice**:`, or `## Slice`, case-insensitive, with content on the heading line or following lines) and no unresolved `<Owner:` markers. The same rule runs when adding a subtask or editing the brief of a `todo` subtask on a group already outside `backlog`.

#### Executable verification by default (`422 tasks.command_deliverable_required`)

A standalone task or every subtask must declare at least one `command` deliverable. Adding a subtask or replacing deliverables on a `todo` subtask or standalone work outside `backlog` enforces the same rule. The only exemption is a non-empty `Proof` section (`**Proof:**`, `**Proof**:`, or `## Proof`, case-insensitive) in the group brief containing at least one bullet or numbered list item explaining how manual verification proves the work.

Every `422 tasks.brief_invalid` and `422 tasks.command_deliverable_required` refusal returns actionable `details` listing each failing item (`issues`) and a concise `required_template`. Tasks that already left `backlog` before this contract keep running, reviewing, and completing without interruption.

### Correct the deliverables of a started subtask

An operator or orchestrator can update deliverables on an active subtask via `task:update` when the original check specification needs correction, preserving audit history.

### Reopen the last subtask

To run another implementer pass on a completed subtask before publication, reopen it via `task:update`; the Gateway enforces valid status transitions (`tasks.status_move_refused`).

## Task runtime

### Task copy

`task:start` (`tasks.provision`) creates a container Instance clone (`task-{id}`) from the Project's default container Instance, mounting `/srv/workspace`. Projects without a container default refuse with `422 tasks.vm_runtime_removed`.

Every Project's task copy publishes its reviewed work through the Gateway, behind the guards of [`task:publish`](/cli/task/publish). A publish refusal that an older Gateway stored with the code `tasks.copy_publish_held` counts as no refusal: the `task:pr-when-done` tick publishes that done check, and its publication shows no refusal.

#### The .env content check

A copy's publish refuses with `tasks.publish_secret_content` when the copy's `.env` leaves it under another name. The check reads two references. One is the copy's `.env`, which the agent can change. The other is the render of the Instance's stored values.

The check reads every place the publish sends:

- the contents of every object new in the range from the copy's start to the candidate
- file and folder names
- commit messages and author fields
- the pull request title and body, waiver lines included

A file new in the range that matches either nonempty reference whole refuses; an empty reference does not match an empty blob. Each reference is also read line by line to extract values. A `KEY=VALUE` line gives its value, also in a comment line, with quotes and an inline comment removed. Any other line counts whole, so a continuation line of a multiline value (such as `fixture-second` in `NOTE="fixture-first\nfixture-second"`) is extracted as its own value and matched if it is 8 bytes or more.

#### The checked values

- **The 8-byte floor.** A value shorter than 8 bytes is never checked.
- **The start-tree rule.** A value that a file of the copy's start tree already holds is public and not checked.
- **The public mode keys.** A word from a public mode key's own vocabulary is exempt under the rules below. The list is kept in `workflow-operation-task-publish.yaml` ("Check the .env content").
- **The Club key.** The Club key of a nested-fleet copy is always checked. The start tree does not exempt it.

| Key | Words | Why it is public |
| --- | --- | --- |
| `APP_ENV` | `local`, `development`, `testing`, `staging`, `production` | The environment mode: Orbit's Instance render writes `development`, Laravel uses the others. |
| `NODE_ENV` | `development`, `production`, `test` | Node's mode switch. |
| `LOG_LEVEL` | `debug`, `info`, `notice`, `warning`, `error`, `critical`, `alert`, `emergency` | The PSR-3 log levels. |
| `LOG_CHANNEL` | `stack`, `single`, `daily`, `slack`, `syslog`, `errorlog`, `stderr`, `papertrail`, `null`, `emergency` | Laravel's logging channels. |

The list excludes keys intended for URLs, hosts, names, paths, tokens, keys, passwords, DSNs, IDs, or e-mails. A listed key can still hold any value, and any value outside that key's own vocabulary stays checked. `APP_DEBUG` is not listed, because its words `true` and `false` are under the 8-byte floor. Any other key's value is checked, whatever its word.

A listed word is exempt only when every line of both references that contains it is an exempting line for that word. An exempting line is checked after outer spaces, tabs and one trailing CR are removed. It is exactly an optional `#`, an optional `export`, a listed key, `=`, and one of that key's words, bare or in one pair of matching quotes.

So `APP_ENV=development` in the `.env` lets a document say "development". The word stays checked, and the publish refuses as before, when it also stands in `DB_PASSWORD=development`, in `LOG_LEVEL=development`, in `APP_ENV=development-2`, or on a line of its own. A reference with a NUL byte exempts nothing. An error in this pass keeps every value checked.

Any other error in the check refuses with `tasks.publish_secret_unchecked`. A refusal for a commit hit names the commit and the object. A refusal for the pull request text names only the title or body, with no commit or object. No refusal prints the value, and nothing is pushed.

#### A refusal for a word that is not a secret

Find the line that makes the word checked. Read the named object or pull request text, the copy's `.env`, and the Instance's stored values. Do not copy the value into a task, a note or the pull request text.

1. If the word belongs to a listed key but another line also holds it, change that line in the copy's `.env` and in the Instance's stored values.
2. Otherwise, reword the pull request text or rewrite the copy's commits, until no place the refusal names holds the word.
3. Publish again.

A later commit that removes the word does not help: the check reads every commit of the range. If you rewrite commits, run a new eligible check for the rewritten candidate and obtain any required approval before publishing. Retrying the old check still selects its original SHA.

A key that belongs on the list is added in the workflow step and this table, in one reviewed change. The check has no override for one publish.

### Workspace ownership

The task group owns its container Instance until `task:complete` or `task:cancel` destroys it.

### Two groups on one Node

Two task copies on the same `app-dev` Node run concurrently without blocking one another because each group gets its own Swamp behavior names.

### Behavior names

Swamp names workspace behaviors per Node and group (`task-workspace-<node>-<group>`) so locks stay isolated per group. A check runs on the Node's executor and holds no Swamp lock.

### A failed create

If `instance.create` fails for a task copy, the task group transitions to `failed` and queues cleanup of any partial container.

### A failed completion

If `instance.complete` fails after clone creation, the copy stays retained and the task group stays `reserved` with an assistance request so you can inspect or retry `orbit instance:complete <id>`.

### Build a feature in one copy

For interactive development on a Project with a nested fleet, create a development clone or task copy to test Gateway, agent, and web changes against an isolated inner fleet.

### Every task group runs on its own task VM

Task VMs have been removed; every task group now runs in its own container [task copy](#task-copy).

### A task VM workspace

Container task copies store their checkout at `/srv/workspace` inside the container; no task VM workspace is created.

### Release an idle task VM

Task VM idle release is removed; container task copies use container [sleep and wake](/reference/development-containers#sleep-and-wake).

### Credentials in task VMs

Task copies never receive GitHub tokens or CLIProxyAPI real keys. Model calls go through the [container model forwarder](/reference/ai-router#container-model-forwarder) and Git syncs/pushes run from the host mirror or Swamp worker with short-lived tokens.

## Execution ownership

Swamp workflows own turn execution, retries, and publication. The Node's executor runs checks as Rust receipt plans. The Gateway validates admission, records receipts, and projects terminal results.

### Copy turn agents

Turn agent selection resolves `task` -> `project` -> `gateway` settings (`ORBIT_TASKS_COPY_*`, defaulting to `claude` and `claude-opus-5-5`). Supported providers and efforts are:

| Provider | Models | Efforts |
| --- | --- | --- |
| `claude` | T3 catalog models (such as `claude-opus-5-5`) | `low`, `medium`, `high`, `xhigh`, `max` |
| `codex` | T3 catalog or probed Codex models (such as `gpt-6.1-sol`) | `low`, `medium`, `high`, `xhigh`, `max`, `ultra` |
| `antigravity` | `gemini-4-neon`, `gemini-4-hydrogen` (`low`–`xhigh`); `gemini-4-carbon`, `gemini-4-argon`, `gemini-3.8-flash`, `gemini-3.7-flash`, `gemini-3.6-flash` (`low`–`high`); `gemini-3.1-pro` (`low`, `high`) | Per model (Conn Server copies only) |

A new Antigravity thread uses its catalog model and passes its effort as the Conn option `thought_level`. For example, selecting `gemini-4-neon` at `high` starts the thread with `model: "gemini-4-neon"` and `options: {"thought_level": "high"}`.

Agent settings never lock while a task group is open. `task:update` accepts provider, model, and effort changes (or clears them back to Project/Gateway defaults) for either role at any time before the group ends (`409 tasks.group_closed` once ended), after any number of turns, after a failed launch, or while a turn is running. A running turn keeps the settings it started with, and the switch applies from the role's next turn. Every actual switch is recorded in task activity (`agent settings switched`) with who made the change, `from`, `to`, and `when`, and `resolved_agents` and the web task detail panel show the new settings immediately.

When the role's resolved provider or model differs from its current role thread's settings, the next turn automatically starts a new role thread and leaves the old thread in the agent list as history. When only effort changes on the same provider and base model, the next turn continues the existing role thread at the new effort by reconfiguring its `modelSelection` (`thread.model-selection.set`) before sending the turn. Inherited switches from Project or Gateway default changes are also recorded in task activity when the next turn applies them.

Both `task:update` and turn admission validate that the provider honours the resolved model and effort (`422 validation.failed` at update, `422 tasks.agent_unsupported` at admission). Once the group owns a task copy, they also check that the copy offers the provider instance (`422 tasks.copy_turn_unoffered`), and when the AI router has an authoritative snapshot, that the router offers the provider and model (`422 tasks.copy_turn_model_unoffered`). Turn start verifies the provider instance's driver in `settings.json` and checks the model against T3's `model-manifest.json` (Claude/Codex), the Codex probe, or Orbit's admitted Antigravity model map (`tasks.copy_turn_model_unoffered`, `tasks.copy_turn_model_unverified`).

### Drivers

Container task copies are driven either interactively via Conn or autonomously via Swamp turns (`tasks.copy_turn`, 3,600-second turn bound, 100,000-character prompt cap).

The optional Rust worker handles an idle implementer continuation at the admitted settings for an ungated group. Swamp handles turns that use handoff gates. A turn that reaches its wait bound can leave its provider run active for the next turn to settle.

### Run an external turn

`POST /api/v1/tasks/{task}/turn` (`tasks.copy_turn`) runs an implementer or reviewer turn inside the task copy via T3, returning the turn receipt, thread state, workspace evidence, and token metrics.

A turn that ends unsettled, for example by a cancel, a failure or a timeout, can leave its run open in the copy until the next turn's settle stops it. Once its Swamp run has a recorded end, no Orbit turn owns that run. The Node converge then ignores exactly the run the turn recorded, by its thread and run ID, when it restarts the copy's T3 ([Idle task copies](/reference/development-containers#idle-task-copies)).

### Fetch before a turn

Before starting a turn, bring the default branch into the copy with `task:sync` (`tasks.sync`); no separate VM fetch step exists.

### Turn receipt

Each completed turn records a `TurnReceipt` comment and updates thread token metrics on the subtask.

### Read a thread

`GET /api/v1/tasks/{task}/agents/{session}` (`task-agent-show`) and `GET /api/v1/tasks/{task}/agents/{session}/stream` serve recorded Gateway snapshots (`kind: "snapshot"`, `cursor: null`, accepting `after_sequence`). Reads never contact the task copy, so transcripts stay readable when the copy is asleep or destroyed.

Task-copy threads (`driver: "t3"`, `runtime_key: "instance:*"`) archive their redacted transcript when a turn finishes. Before the first transcript is archived, reads return `200` with `archived: false`, `entries: []`, and the thread's current `state` and `error` (`working` while an open operation holds the thread). A host `t3` thread whose `runtime_key` is not `instance:*` and that has no archived transcript fails with `409 tasks.agent_transcript_unavailable`.

### Swamp run output

`GET /api/v1/tasks/{task}/swamp-runs` (`task-swamp-runs`) returns the latest five Swamp runs for a task group, with step states, bounded output, and availability metadata.

### Subtask status in a task copy

Subtasks move through `todo` -> `running` -> `reviewing` -> `completed` (or `failed`/`cancelled`) as implementer turns, checks, and reviewer turns succeed.

### Bring main into a copy

`POST /api/v1/tasks/{task}/sync` (`tasks.sync`) runs `operation-task-sync-copy` to fetch the default branch into the Node mirror and import objects into `refs/remotes/origin/<default>` without touching working files. When the copy's Node reports the sync primitives, the same steps run on the [Gateway engine](/reference/gateway-engine#taskssync).

In a development Gateway, an eligible sync can use the Rust engine worker with the same copy fence and terminal projection. [Gateway settings](/reference/gateway-environment#rust-development-sockets)

## Checks and deliverables

### Start commit

`task:start` records the copy's `starting_commit` so diffs, commit counts, and `fails_on_base` deliverable runs compare against a fixed baseline.

### Baseline check

A baseline check (`phase: baseline`) verifies the clean starting commit passes the Project check before implementation begins.

A baseline check of a task copy runs on the Node's executor, with the [task check actions](/reference/executor#task-check-reads). Its engine owner is `rust`.

- The Project check command runs as the copy's `agent` in its own transient unit (`tc-p-<token>`).
- The unit runs for at most 3,600 s, with exactly the check environment and `/bin/bash -lc`.
- Its output and errors go to one file, and its stdin is empty.
- The agent's own shell writes that file into the check's private scratch (`/tmp/orbit-task-check-<token>`, 0700).

Only the redacted tail reaches the Gateway, and the scratch is cleared after the read. Around the command:

- The delivery receipt is cleared before and after the command. Only its validated part table is kept.
- The work tree is read through a private index before and after the command. The repository's own index never changes.
- A command that ends without an exit code fails with `tasks.workspace_phase_failed`. A timeout, a signal and an out-of-memory kill end that way. The part table so far is kept.
- A cancel stops the unit.

A command over 1,024 bytes or with a line break runs from a script file the account writes in the scratch (`<unit>.sh`), with `/bin/bash -l`. Setup steps never reach a copy's check: the copy's seed ran them.

### Check an external group

`POST /api/v1/tasks/{task}/check` (`tasks.check`) runs the check on the Node's executor, as one Rust receipt plan, and returns `{ outcome, deliverables, check_id, commit, head, tree, output }`. A Node that cannot run the plan answers 409 `tasks.executor_unavailable`, and nothing is recorded. That covers a Node without the actions and a command over 32 KiB or with a NUL byte. Swamp runs no check.

### Project check

Each Project defines its own verification command (`project_check`), executed inside `/srv/workspace` as `agent` with no credentials.

### Scoped task check

Subtasks can scope checks to their declared command deliverables alongside the Project check.

### A Pest command gets CI's time limit

Pest commands executed inside a task check inherit CI's bounded execution timeout so hung tests fail cleanly.

### The handoff check merges main first

A handoff check (`phase: handoff`) brings in the current default head and merges it if clean; a merge conflict fails the check with the conflicting paths. It runs on the executor with the [handoff check actions](/reference/executor#handoff-check-writes), with engine owner `rust`.

The check first admits a child `tasks.sync` of the copy and waits for it without the copy's lock. Its result names that sync as `base_operation_id`. The sync's end sets the base:

- A succeeded sync gives `base: merged`. Then `git.merge` merges the default head if Git merges it cleanly.
- A conflict ends the check with `tasks.check_conflict` before any command, and changes nothing. The result names `conflicting_paths`, at most 100 paths in 3,000 bytes, and `conflicting_more`.
- A failed sync gives `base: unavailable` and `base_reason`, the sync's error code. Then the check runs on the tree as it is.

The Project command and each command deliverable run in their own units, as in the [baseline check](#baseline-check). Then the planner decides the check:

- The tree must not move, and the Project command and every command deliverable must pass.
- Every file deliverable's glob must match a change in the diff from the start.
- The decision and its reasons are the run's result. The Gateway projects it and never decides again.

Only a passed check is committed (`git.commit`) and pinned at `refs/orbit/check-operations/<operation>`. A failed check makes no commit. A cancel of a waiting check cancels its sync. A cancel or failure during a command stops its unit, and then the scratch is cleared.

A command deliverable with `fails_on_base` runs on the start tree first, then on the head:

1. The start tree is exported once into the scratch. After a merge, the start tree is the start with the default head merged in.
2. A folder for the deliverable is staged from it, with the copy's installed dependencies and the deliverable's `paths`.
3. The command runs there in its own unit (`tc-b<i>`) for at most 600 s. Then the folder goes, and the head run follows.

The deliverable passes only when the start run ended with an exit code other than 0, 126 or 127, as in Swamp. A start run killed by a signal has no exit code, so it ends the check with `tasks.workspace_phase_failed`; Swamp counted it as a reproduced failure. A missing start commit, an overlay that fails or a missing folder ends the check with `tasks.deliverable_invalid`. A start run without an exit code, or a dependency outside the copy, ends it with `tasks.workspace_phase_failed`. `git archive` leaves out paths that `export-ignore` names.

A hosted CI check of a copy is refused before any row, as before. A handoff without a base, because the Project has no GitHub repository or no valid default branch, binds at admission and checks the tree as it is (`base: none`).

The check's `git.commit` records the merge facts of the commit it wraps in the check's `merge_facts`. They are:

- its parents, and which of them the merged default head holds;
- whether its tree is Git's own clean merge of its two parents (`git merge-tree --write-tree`);
- whether Orbit's commit changes that tree;
- the `git patch-id --stable` of the task diff `merge-base(<default head>, <commit>)..<commit>`.

Every read uses `git --no-replace-objects`, as the publication scanner does, so the facts describe the objects that publish pushes. A check with no default head records none. So does a repository with grafts or a shallow history, and a candidate that wraps another commit. [A carried approval](#a-carried-approval) reads the facts.

### Handoff CI

A handoff check never waits for hosted CI. A container handoff that requires hosted CI refuses with `tasks.instance_hosted_check_unavailable` before any row. Older check rows keep the CI evidence they stored in `result.ci`.

### Gate check

Gate checks verify that a subtask has a passing check on the exact candidate `HEAD` before review or publication.

### Stored result

Each `TaskCheck` stores its `outcome` (`passed`/`failed`), candidate `commit`, `head`, `tree`, deliverable verdicts, and bounded redacted output.

### The copy check

During publication, `task_copy_scan.py` reads the copy's other secrets in the container: the Club key, WireGuard keys, and in a nested-fleet copy the inner machines' Gateway `.env`, Swamp and Orbit tokens. It searches the range and the proposed pull request body for each collected value of 16 bytes or more that the start tree does not hold.

It also searches blobs and commits in the range, not the proposed pull request body, for private key blocks (`tasks.publish_secret_value` on a hit, `tasks.publish_secret_unchecked` on scan error). It does not read the copy's `.env` and has no public mode keys; the [`.env` content check](#task-copy) alone applies them. Its object digest must equal the one the `.env` content check reads.

### Docs-impact waivers in a copy

Publication reads `.git/orbit/proposed-pr-bodies/task-<id>.md` (up to 64 KiB) to verify any `docs-impact` waiver lines against `orbit:docs-impact`.

The gate counts changes under `docs/proof-tables/` as updates to [Verification cases](/reference/verification-cases#steps).

## Handoffs and review

### Handoffs

`task_handoffs` stores structured receipts exchanged between implementers, reviewers, and operators. Missing required handoffs refuse progression with `409 tasks.handoff_required`.

### The delivery receipt

Implementers submit a delivery receipt summarizing changes, check evidence, and candidate commit before review begins.

### The delivery gate

The delivery gate verifies a passing check on the delivered candidate commit before admitting a reviewer turn.

### The review receipt

Reviewers submit a structured review receipt (`approved` or `changes_requested`) bound to the reviewed commit, recording blocking findings by category (`regression`, `destructive`, `failure_state`, `race`, `contract`, `validation`, `outcome_missing`, `docs`, `other`).

### The review gate

The review gate verifies an approved review receipt on the current candidate commit before publication.

### The reviewer rule

This is the single rule for what a reviewer judges and what blocks a merge. Every task-copy reviewer turn receives it in `<review_rules>` in a thread separate from the implementer. Review rounds count per subtask, while the reviewer thread belongs to the group. A fresh reviewer thread starts when the group has none in the copy, the reviewer's resolved agent settings changed, or the caller passes `--thread=new`. Otherwise, a turn continues the group's reviewer thread across re-reviews and subsequent subtasks. Independent reviewers outside task copies apply the same rule, which wins over the implementer quality bar in `AGENTS.md`.

Scope covers only the briefs, deliverables, the diff of the checked commit against the base, and what that diff directly affects. Reviewers report no out-of-scope ideas, refactors, or redesigns, and ask for changes outside the touched files only when a blocking finding forces it (naming that finding).

A finding blocks only if one of these holds:

- A normal run or a likely failure (a crash, reboot, or network loss at one step) would cause real harm.
- A deliverable is missed or not proven, or a test requested by the briefs is missing or broken.

Real harm means one of these outcomes:

- It stops or deletes something live.
- It breaks live requests or user-visible behavior.
- It loses or corrupts data.
- It produces a wrong result requested by the briefs.
- It adds a security hole.

These do not block and belong in short follow-ups for the pull request body:

- Limits accepted by the briefs.
- Rare interleavings, multi-fault races, hardening, and defense in depth.
- Findings behind a flag that is off by default, affecting behavior only with the flag on (put on a "before the flag goes on" list).

Reviewers ask for no new recovery state, marker, or retry path for rare races; removing a state beats hardening it.

The first review is the one full review. It covers every owned outcome, brief requirement, deliverable, and direct effect of the diff, tests at least one way the result could be wrong while checks pass, and checks sibling cases of any blocker before reporting.

A re-review checks only three things:

- Earlier blocking findings (closed or still open, and why).
- Changes since the last reviewed commit and their direct effects, excluding base merges.
- New evidence or owner decisions in the turn.

Re-reviews do not re-audit unchanged code, except to report real harm of the first kind spotted in unchanged code (marked "missed in the first review").

Each blocking finding gives its [category](#the-review-receipt), file and line, failing case and consequence, the rule a fix must satisfy, and every case found. The report ends with one exact line: `VERDICT: APPROVE` or `VERDICT: CHANGES`. With no blocking finding, the reviewer approves.

### The reviewer's pull request text

The reviewer's approved summary populates the pull request body when Orbit publishes the task branch.

### A carried approval

An approved check C0 may merge main. Its new passed handoff check C1 of the same subtask then takes C0's approval without a reviewer turn only when both conditions hold. `TaskApprovalCarry` is the one rule. Completion, publish, the merge round, the merge evidence and the work's review all read its one chain.

The first condition is a clean merge. C1's commit wraps a merge with no tree change of its own. The merge's two parents are exactly C0's commit and a commit that the merged default head holds. Its tree is the tree Git's merge of the two makes on its own. A resolved conflict, an extra commit, or a merge of anything else fails it.

The second condition is the same diff. C1's task diff has the patch-id of C0's. A change of main that touches the task's lines changes it, with or without a conflict.

The approval is one reviewer turn that ended done with an accepted `approve` review receipt. C0 is the check that turn reviewed, its `check` input. C0 itself must hold the merge facts, and its own patch-id is the one C1 is compared with.

A repeat check of C0's commit never supplies facts or a patch-id that C0 lacks, and never hides the approval, which is found by its turn. Pull request text alone is no approval, and a review row rejected as `no_receipt` never carries.

A merge commit with no approval takes the carry of its own check's clean merge, so chains such as C0, C1, C2 carry; a guard stops only a cycle.

Only the subtask's newest reviewer turn can approve. The approval carries only when its turn is the subtask's most recent `tasks.copy_turn` with role reviewer, of any status or end, by Operation id. Any newer reviewer turn disqualifies it, whatever its receipt, an overwrite of a receipt, or its end. No overwritable receipt decides whether a rejection happened. The newer turn's own approval may then carry, through its own reviewed check only. Nothing carries in these cases:

- a newer reviewer turn, as above;
- a check that did not pass;
- a check that recorded no merge facts;
- a group with a final review subtask: a carried approval is no final review, and it writes no reviewed commit (ADR 0203).

The first read that finds the carry records it on C1. `approval_carried_from_check_id` names C0. Unless a reviewer sent its own text, C1 takes the text that the approving turn sent. Publication still needs that text. An `approval carried` Activity entry on the group names both checks and both commits. It also names the approving turn, the merge, its parents, the default head and both patch-ids. Any other C1 needs a reviewer turn, as before.

In a gated group, the completion of the subtask and the publish of C1 accept the carry in place of an approving review row. The subtask's latest delivery row must still be accepted for C1's commit. A task with no subtask reads `work_review: approved` while a carry recorded on its newest check still holds.

## Publication, PRs, and merge

### Publish an external group

`POST /api/v1/tasks/{task}/publish` (`tasks.publish`) exports the verified candidate bundle from the task copy, scans for secrets, pushes `task-{id}` to GitHub via a short-lived App token, and opens or updates the pull request.

The worker fetches the recorded start and every prerequisite named in the bundle from the Project repository. For an empty range, it uses the start as the candidate and still checks the admitted tree, the environment and the pull request text. A prerequisite fetch failure returns `tasks.publish_prerequisite_missing` with Git's diagnostic. An unreadable or corrupt bundle returns `tasks.publish_bundle_invalid`. Both failures stop the publish before the push.

The done check is the newest handoff check of the last completed subtask. The reviewer approved it, or [a carried approval](#a-carried-approval) reached it. Publish takes either as approved, with the check's pull request text.

### Publication state

Top-level tasks track `pr_url`, `pr_number`, `published_commit`, and `published_at` alongside `watched_pr_url`, `watched_pr_number`, and `watched_pr_state`.

### The base of a copy publish

Publication targets the Project's default branch and verifies the candidate descends from the synced base.

The optional [signed publication path](/reference/gateway-engine#task-publication-receipt-plan) takes a running copy with a passed check, a stable default head and an existing open draft whose title and normalized body already match. When the checked copy adds docs waiver lines, the same Operation continues through the standard publish workflow before issuing any write grant. Orbit refuses changes under `.github/workflows/` with `tasks.publish_workflow_change` and the changed paths. The push checks the admitted default head. Settlement checks the same draft and its pushed head.

The signed path seals its push grant to the copy Node's recorded [database recipient key](/reference/executor#the-database-recipient-key). A Node without one keeps the standard publish.

### Published work of a copy

`task-copy-base` reports whether the copy's commits are already included in the updated default branch.

### Publish by itself

The `task:pr-when-done` scheduler command automatically publishes completed task groups for Projects configured with `pr_when_done` mode (default mode is `review_before_pr`).

### Watch the branch while subtasks are open

Orbit watches for an existing pull request on `task-{id}` while subtasks are open (`watched_pr_*`) and stops starting new subtasks if that PR merges or closes.

### A copy group settles on merge

`task:copy-settle` watches open task copy PRs and transitions the group to `settling` / `completed` once the PR merges.

### Closes the issue

When a task is linked to a GitHub issue, the generated pull request body includes `Closes #<number>` so merging closes the issue.

### Review and merge

Projects that opt into automated review and merge allow Orbit to review incoming pull requests from configured authors (`ORBIT_TASKS_PULL_REQUEST_AUTHORS`) and merge approved heads once CI passes (`task:pr-gate`).

### Ready and merge a task pull request

`POST /api/v1/tasks/{task}/pr-ready` (`tasks.pr_ready`), `POST /api/v1/tasks/{task}/pr-merge` (`tasks.pr_merge`), and `POST /api/v1/projects/{project}/pr-merge` (`project.pr_merge`) mark PRs ready and execute App-authenticated merges.

`tasks.pr_merge` needs the reviewer's GitHub approval of the exact head. The approval of any commit of the head check's validated chain also counts ([A carried approval](#a-carried-approval)). Otherwise it refuses `tasks_pr.approval_missing`.

The development worker checks the admitted head before acting and records `tasks_pr.head_moved` if it changed. See [Task pull request plans](/reference/gateway-engine#task-pull-request-plans) for opt-in scope and reconciliation.

Before dispatching a task merge, the Gateway reads every page of the effective GitHub rulesets for the pull request's actual base branch. When a `SQUASH` merge queue is required, Orbit adopts an existing queue entry on the admitted head or enqueues it via GraphQL `enqueuePullRequest` with `expectedHeadOid`. The Gateway then reconciles the durable pending record via `task:pr-merge-queue-poll`, same-key HTTP replay, and subsequent merge requests on the group until GitHub confirms the merge. Unreadable rulesets or queue queries fail closed (`tasks_pr.github_unreadable`) and never default to direct squash. See [`task:pr-merge`](/cli/task/pr-merge) and [`project:pr-merge`](/cli/project/pr-merge).

### No merge

Task copy pull requests do not auto-merge through the legacy merge endpoint (`409 tasks.copy_pr_no_merge`); merge through GitHub or the configured review-and-merge workflow.

### The merge round

`task:merge-round` resolves rebase/merge conflicts when a copy publish conflicts with a newer default branch.

Each tick runs the next step after the conflicted publish: sync, implementer turn, handoff check C1, reviewer turn, publish. C0's approval may carry to C1 ([A carried approval](#a-carried-approval)). Then the round skips the reviewer turn and publishes C1 with C0's pull request text. Otherwise the reviewer reviews the merge.

### Trusted GitHub feedback

`task:pr-gate` reads GitHub reviews and comments from allowlisted reviewers and records fixup subtasks (`fixup_problem`) without granting merge authority to untrusted comments.

## Assistance, questions, and cleanup

### Direction requests

Tasks can request operator input via `assistance_kind` (`direction` for design choices, or failure attention), surfaced in `task:status` and on the web board.

### Assistance and resolution

Record subtask or group assistance and resolution comments via `POST /api/v1/tasks/{task}/comments` (`type: assistance_requested` or `resolution`).

### Group assistance after all children end

Assistance comments at the parent group level stay on the task group independently of child subtask comment streams.

### Questions

`GET /api/v1/task-questions` lists open direction questions; `POST /api/v1/task-questions/{question}/close` closes a stale question as `answered` or `superseded`.

### Complete and cleanup

`POST /api/v1/tasks/{task}/complete` (`task:complete`) completes a `settling` group (or a group whose watched PR merged/closed), interrupts open subtasks, and destroys the task copy workspace.

A group parked in `backlog` can complete by ID once every child has ended and the group still owns its task copy. An open Operation on the group or copy, or an Operation that still holds either target lock after a timeout, blocks completion with HTTP 409 `operation.target_busy`. The group stays in `backlog`, and Orbit leaves the named Operation alone.

Once both targets are free, Orbit checks that the watched PR is the group's current published PR and confirms on GitHub that it merged into the Project's default branch with the latest published commit in its head's history. Each eligible attempt verifies the approved work and reads the copy for unpublished work before recording the merge. The copy stays attached until its destroy succeeds.

### Cancel a stuck task

`POST /api/v1/tasks/{task}/cancel` (`task:cancel`) stops running Operations, cancels open subtasks, and destroys the task copy (removing pending/failed exclusive Routes on `source_resolved` workspaces while refusing active shared Routes).

The cancel of a task that owns a copy stays `running` until the copy's `instance.destroy` ends, and takes its outcome. It succeeds once the copy is gone. The task is then `cancelled`, a `failed` task included; a task that a completion completed meanwhile stays `completed`. It fails with the destroy's error code when the destroy fails or its budget expires, and the task keeps the copy and runs on. A later receipt that corrects the destroy's end corrects the cancel too.

The cancel holds no lock and blocks no other admission of the task while it waits. It has no budget of its own; the destroy's budget bounds it. A [signed clone removal](/reference/gateway-engine#instancedestroy) on the Gateway engine stays fenced past its budget until its Node returns the result, and the cancel waits with it. The reconciler ends a waiting cancel whose destroy ended without it.

Its result names the destroy as `destroy_operation_id`. A stop request on the waiting cancel fails with HTTP 409 `tasks.cancel_waits_for_destroy` and names the destroy. See [`task:cancel`](/cli/task/cancel).

The Gateway sends the cancel of a group whose cancel only ends records to the private Rust Task cancel writer in the engine worker. Such a group is top-level and still open, and holds no task copy. It has no open or held Operation, no reviewed or approved work, no open question or assistance request, no PR and no maintenance. The writer cancels the group and its open subtasks, and records the cancel Operation with engine owner `rust`.

Every other group, and every cancel while no writer accepts the socket, takes the PHP path. The cancel names the serving Gateway Node, or else the single active gateway-role Node. With neither, it refuses with HTTP 409 `tasks.gateway_node_missing`. The Gateway still admits the request and a retry with the same `Idempotency-Key` can recover its committed result.

The group update goes out first. A group that ends while its copy's destroy settles also sends `task_group.updated`. The cancel Operation's own events follow through the durable notice relay on the engine's next tick, which retries a failed broadcast. [Gateway settings](/reference/gateway-environment#task-cancel-writer)

## Metrics and insights

### Task insights

`GET /api/v1/task-insights` and Prometheus scrape `GET /api/v1/metrics/task-insights` (refreshed by `task:insights-refresh`) report throughput, cycle times, handoff counts, `findings_per_first_review`, `findings_by_category`, `unresolved_tasks`, and token usage.

### Lifecycle times

Tasks record `created_at`, `started_at`, `finished_at`, and phase durations for cycle-time reporting.

### Last activity

`last_activity_at` tracks the most recent turn, check, comment, or state transition on a group.

### Settle metrics

Settled groups store final commit counts, review rounds, and merge latency.

### Deploy times

Verified Gateway releases stamp `deployed_at` on merged tasks carried by that release commit.

### Thread token metrics

Each `AgentThread` records input, output, cache read/write tokens, and cost per turn. A thread with a usage snapshot also records reasoning tokens, tool uses, duration, its usage revision, and a split by model ([Thread usage](/reference/conn#thread-usage)). Its `input_tokens` excludes the cache. When a snapshot omits `cost_usd`, `TaskTurnProjection` estimates an API-equivalent USD cost through `ModelCostEstimator` ([Model prices](/reference/conn#model-prices)); equal-revision copy turns never reprice.

A Conn root thread's total includes its child threads. A group's insights skip a child thread's tokens when its root is in the same group, so each token counts once.

### Tokens and line diff

Task groups aggregate total token counts and `lines_added` / `lines_deleted` from workspace diffs.

## Outer loop

The outer loop turns recurring fleet, Doctor, log, Activity, and release failures into backlog Tasks in the `orbit` Project.

### Fingerprints

Each problem source produces a deterministic fingerprint (`source|key...`, such as `release|{kind}|{resource}|{attempt}|{fault}`).

### When a fingerprint is ready

Release alerts are ready on first occurrence; recurring operational signals require repeated observations within their window before `problems:file` (hourly) files a backlog Task, subject to daily caps.

### Suppression

Operators can mute or suppress noisy fingerprints so `problems:file` skips them until unmuted.

## Configuration

Configure Tasks in the Gateway environment (`config/orbit.php` `tasks.*`):

| Variable | Default | Purpose |
| --- | --- | --- |
| `ORBIT_TASKS_COPIES_MAX` | `1` | Maximum concurrent container task copies |
| `ORBIT_TASKS_REVIEW_REQUEST_LOGINS` | empty | GitHub logins requested as PR reviewers |
| `ORBIT_TASKS_PULL_REQUEST_AUTHORS` | empty | Allowlisted GitHub authors for incoming PR review |
| `ORBIT_TASKS_RESERVED_TIMEOUT_SECONDS` | `3600` | Timeout for a reserved group before recovery |

## API routes

Key routes under `/api/v1` (all require `tasks` enabled except `GET /tasks/status`):

| Route | Purpose |
| --- | --- |
| `GET /tasks/status` | Extension status, assistance list, merges, and releases |
| `GET/POST /tasks`, `GET/PATCH/DELETE /tasks/{task}` | Task group and subtask CRUD |
| `POST /tasks/{task}/{start,sync,check,turn,publish,complete,cancel}` | Task lifecycle Operations |
| `POST /tasks/{task}/{pr-ready,pr-merge,dependency-merge}`, `POST /projects/{project}/pr-merge` | PR ready and merge Operations |
| `GET/POST /tasks/{task}/comments`, `GET /task-questions`, `POST /task-questions/{question}/close` | Comments and direction questions |
| `GET /tasks/{task}/agents`, `GET /tasks/{task}/agents/{session}`, `GET /tasks/{task}/agents/{session}/stream`, `GET /tasks/{task}/swamp-runs` | Agent threads (including `is_task_copy`), thread transcripts, and Swamp run snapshots |
| `GET /task-insights`, `GET /metrics/task-insights` | Task insights API and Prometheus scrape |
