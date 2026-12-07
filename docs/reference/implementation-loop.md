---
title: "Feature delivery"
description: "How a change reaches main: review evidence, CI, local checks, worktrees, and the merge queue."
covers:
  - apps/docs/app/{Documentation/{AdrLifecycle,DocsImpact}.php,Librarian/**}
  - bin/{review-check,task-check,test,ci-build-plan,ci-units,ci-delivery,ci-queue,ci-tree-receipt,ci-proof-eligibility,ci-proof-run,ci-proof-manual,ci-cache-ref,ci-runner-prerequisites,check-processes,php-build,swamp-shape-gate}
  - "{swamp/bin/{check-grant-patterns,validate-swamp-workflows,check-swamp-base-policy,swamp-shape-python,swamp_shape_host_tools}.py,swamp/bin/{check-swamp-shape,gate-test-support}.ts,swamp/config/swamp-shape-baseline.json,tools/check-processes.php}"
  - "{tools/check_budget.py,tools/pest_runtime.py,bin/pest-plain,swamp/tests/_support/slice.ts}"
  - "{apps/*,packages/php-sdk}/rector.php"
  - tools/{phpstan/**,ci-runners/{setup.sh,javascript.py,user-manager.sh},agent_command.py}
  - .github/{ci/**,workflows/*.yml,actions/{agent-cargo-cache,agent-linux-delivery,nextest,php,rust-gateway-cargo}/action.yml}
  - apps/gateway/{phpunit.xml,database/migrations/2026_12_04_000000_seed_schema_baseline_reference_rows.php,tests/Support/TestDatabaseEnvironment.php,tests/Support/TestDatabaseGuard.php}
---

# Feature delivery

A feature reaches `main` as one complete pull request with code, tests, documentation, and any in-progress ADRs ([Contributor guide](/contributor-guide)). This page documents review evidence, CI jobs, budgets, local gates, and the merge queue ([stage 4](/reference/command-development-pipeline#4-pr-and-ci)).

## Review on Incus

Orbit's independent reviewer checks the complete PR and reproduces fleet behavior in a [task copy's nested fleet](/reference/tasks#build-a-feature-in-one-copy) before merge. The review records enough sanitized evidence for another maintainer to assess the result:

| Evidence | Content |
| --- | --- |
| Revision | Exact PR head and source revision run on the nested fleet |
| Environment | Node roles, OS, configuration, and resource identity |
| Acceptance | Actions, expected vs observed outcomes, exit codes, and state changes |
| CI | Passing `Required checks` for the reviewed head |
| Limitations | Unverified behavior, failed checks, and open findings |
| Verdict | Whether the feature is ready for maintainer approval |

Address every blocking finding and repeat affected checks before merging.

## CI

`.github/workflows/ci.yml` uses `.github/ci/checks.toml` and `bin/ci-build-plan` to select only the jobs whose inputs changed, then aggregates them in `Required checks`.

| Job | What it runs |
| --- | --- |
| `gateway-tests` | Gateway static checks and 5 Pest shards (`vendor/bin/pest --parallel --shard=N/5`, timed by `apps/gateway/tests/.pest/shards.json`) |
| `gateway-real-clients` | Gateway tests requiring real MySQL/PostgreSQL clients (`ORBIT_REAL_DATABASE_CLIENTS=1`) |
| `cli-tests` | CLI static checks and Pest suite |
| `sdk-tests` | PHP SDK static checks and Pest suite |
| `docs` | Generated contracts (`bin/build-api`, web API types), `composer docs-build`, `composer docs-lint`, `bin/docs-impact --gate` and the CLI dev dependencies for the contract replay (PRs and `merge_group`), Docs Pest suite, `bin/check-executor-actions`, and `bin/check-flows` (3 min timeout) |
| `web` | `bun run check`, `bun run test:unit`, `bun run test:browser`, and `bun run build` (PRs and `merge_group`) |
| `agent` | `cargo check --locked --all-targets` and `cargo clippy --locked --workspace --all-targets -- -D warnings` run in parallel with `scripts/check-crates test --locked` for the agent and its composed extensions. Both gate `Required checks`. |
| `agent-release` | The agent selector also starts a 30-minute job that runs `scripts/build-delivery` for `x86_64-unknown-linux-musl`. Both the agent and executor must compile for `Required checks` to pass. |
| `swamp` | Swamp control checks, workflow validation, and Deno operation tests |
| `proof-run` | Selected command proofs when `ORBIT_PROOF_ENABLED=true` |
| `ci-policy` | Runner policy, workflow hygiene, and `checks.toml` checks |

Pull requests and merge queue runs restore caches saved on `main`. The `gateway-test-caches`, `web-test-caches`, `agent-test-caches` and `agent-release-cache` jobs warm those caches on pushes to `main` and gate no checks.

On hosted Ubuntu jobs, `bin/ci-runner-prerequisites` gives each package mirror a shared deadline for the index update and package download. Once the packages are downloaded, apt installs them offline and dpkg can finish within the job's overall timeout.

The `agent` check-and-lint job has four minutes and the test job has eight. The test job installs nftables and wireguard-tools after the crate tests and runs the firewall's kernel tests as root (`crates/firewall/scripts/netns-tests`). Each test gets separate network, mount and PID namespaces and a 30-second limit.

The two Rust agent caches hold the registry, Git dependencies and compiled dependencies in `apps/agent/target`. The musl release build uses a separate key from lint and tests. Both warm jobs use the same pinned compiler as the checks and clear workspace outputs before saving. After a lockfile change, each build can restore its latest dependencies for the same compiler, OS and architecture.

The agent jobs, the agent release builds and the development containers build with one Rust version, the pin of the shared runtime folder, which the cache action and the release workflow read with `bin/rust-pin rust` ([The Rust toolchain](/reference/development-containers#the-rust-toolchain)). The CI policy tests fail when a CI file selects another, and a change of the recipe, `bin/rust-pin` or its reader selects the agent jobs.

Local `bin/ci-units run` timing files (`ci-unit-times.json`) are ignored by Git and rejected by `Required checks` if force-added.

### One PHP build in CI

`.github/actions/php/action.yml` installs PHP 8.5 (`coverage: none`, no TIA) and Composer 2.10.3. Web jobs use Bun 1.4.2 and `.node-version`. Static PHP binary compilation (`bin/php-build`) validates pins on PRs and builds/publishes only on `main`.

The Docs job removes `GITHUB_TOKEN`, `GH_TOKEN` and `COMPOSER_AUTH` before the impact gate and the Pest suite. The suite runs Composer with a fresh configuration directory.

The docs build renders the [Verification cases tables](/reference/verification-cases#steps) from `docs/proof-tables/<family>-<operation>.json`. Strict Docs lint checks that the generated page matches those files. The impact gate counts a change to an operation file as an update to the reference. The docs site workflow publishes the rendered page at the existing reference path.

### Full suites gate merges

On every pull request and merge-group run, CI policy compares registered Deno tests with the case lists in `.github/ci/fixtures/`. This step only collects names. When a list is stale, use `bin/ci-units collect --file <path>` to refresh it.

Pull requests run fast unit/static/control checks and selected proofs. The `merge_group` run adds the selected Swamp fixture shards. Every changed PHP project runs its full Pest suite in CI; Test Impact Analysis (`--tia`, `--locally`, `PEST_TIA`) is disabled.

### Rust Gateway CI

Changes under `apps/gateway-rust`, to its local crates, or to the shared database import script select the Rust Gateway checks. Pull requests and branch pushes run the Linux release rehearsal alongside formatting, Clippy and test compilation. The merge queue runs formatting, Clippy and the tests. Main delivery builds the versioned artifact before the Gateway release commit becomes eligible.

The test job uploads one nextest archive. Each shard installs PHP, the Gateway Composer dependencies and the ACL tools so the archived tests can run the managed launcher and worker. Rust jobs have a 30-minute cap. CI and the task check run `cargo fmt --check` on the whole crate.

### Merge queue

Orbit merges PRs through GitHub's merge queue (`ALLGREEN`, squash merge, one group at a time, 20-minute timeout):

```bash
gh pr merge <number> -R hardimpactdev/orbit --squash --auto --match-head-commit <SHA>
```

### Deliver the queue's commit on main

Pushes to `main` run under a per-commit concurrency group (`ci-${{ github.workflow }}-${{ github.sha }}`). `bin/ci-tree-receipt` and `bin/ci-delivery` verify that the merge queue tested the exact tree, promote the queue's `web-queue-<run>-<attempt>` artifact to `web-dist-<sha>` (without re-running `web`), prepare Gateway release inputs, and dispatch `orbit-cli-release.yml` when CLI or agent sources (`apps/agent/scripts/source-commit`) changed.

### Self-hosted shard runners

Self-hosted runners live in the shared `self-hosted, hardimpact, orbit-shard` pool (`slots = 10`, five Sabre and five Shark runners). `tools/ci-runners/setup.sh` provisions each runner with `ACTIONS_RUNNER_ACTION_ARCHIVE_CACHE`, `job-started-hook.sh`, and pinned Deno/Python/Ansible tools.

### Self-hosted fixture shards

The PR pre-check plans both classes of Swamp fixtures. The merge queue runs both matrices on the shared runner pool, with two workers per shard. Task-handoff pushes can run the ordinary shards. A unit can fill a 150-second lane on its own. Units sharing a lane have 130 seconds of declared time between them (`slowest_runner_factor = 1.15`). The unit ceiling is 180 seconds, the shard deadline is 210 seconds from the job's first step, and the job ceiling is 240 seconds. `bin/ci-units cuts` reports units the runner cut.

Plans normally use up to 29 shards across both classes, with limits of 20 ordinary and 10 tool-dependent shards. Required units can use extra shards in either class, up to 60 shared jobs (`max_runner_shards` in `.github/ci/checks.toml`). Named capacity gaps use space in the normal limits and in shards required by the selection. A file listed in `capacity_gap_first` can use extra shards when all its units fit beside required work within the overall limit. The ten runner slots serve large plans over more waves. Required checks fails if any required unit still exceeds the plan's capacity.

For a hosted fixture with a [known capacity gap](/decisions/0262-prove-changed-operations-on-the-pull-request), a resource rename can select just its `mandatory_cases`. The fixture and its shared inputs must differ only in references to the renamed path. If an independently declared `phase_inputs` path changes at the same time, its `mandatory_cases` also run. A change to test behavior, the registered case list, or any other input keeps the normal selection rule.

CI requires the boundary and repeat checks when the fleet tasks, the list of inputs to converge, or the saved boundary change. If the fixture opts in, changes to YAML comments alone do not select it. The command output audit is required when a file under `swamp/ansible/` or in its case table directory changes.

The fleet fixture plans one case per unit, including each of the three shrink scenarios. Its costs use observed times from merge-group runners. A case that exceeds the planning limit takes a full worker lane. The unit and shard deadlines still apply.

When a task for container hosts changes persistent fixture state, regenerate saved boundaries with `deno run -A swamp/tests/_support/regenerate_host_image_boundaries.ts --write` (`--check` to verify without writing).

### The proof run job

When `ORBIT_PROOF_ENABLED=true`, `proof-eligibility` and `proof-run` (plus `proof-outside.yml` for forks and `ci-proof-manual.yml` for manual runs) execute `bin/ci-proof-run` against the PR head (`timeout-minutes: 275`, `WAIT=270m`). Same-repository PRs pass the merge base of the target and head. The planner checks every path in the local diff against the head’s selection list. An unmapped path fails planning with `proof.path_unmapped`, even if GitHub omits it from the comparison. For paths still changed, the planner and Gateway retain every valid earlier proof under its current command name. At the 300-file limit they select every cases file. See [The proof CI](/reference/feature-flow#the-proof-ci).

Pull requests and merge groups for `feat/gateway-rust-migration` suppress legacy CI proof execution. CI still plans the standalone proof cases for the pre-release sweep.

Merge-group CI on the migration branch selects builds and fixtures from the event's base SHA to the queued tree. The Docs gate reads the queued pull request's current body and checks its own changes. Main's merge queue still uses the latest verified delivery baseline.

A base change does not start CI, and a rerun keeps the old base. So a pull request retargeted from `feat/gateway-rust-migration` to `main` keeps a green `Required checks` without a proof. Before it merges, give it a new CI run on its new base: push a new commit, or close and reopen it.

Merging the phase 1 branch into `main` retargets its open pull requests on its own, because the branch is deleted on merge. Before that merge, close those pull requests, or retarget each one and start a new run, or turn off branch auto-delete for that merge.

### The standalone proof job (shadow)

[ADR 0277](/decisions/0277-run-proofs-as-standalone-jobs-and-retire-the-proof-operations) moves CI proof to the standalone [proof job](/reference/verification-cases#the-proof-job). Its jobs in `ci.yml` run in shadow: they report and never gate `Required checks`.

`standalone-proof-plan` turns the planner's `proof_cases` into a matrix with `tools/ci-proof/ci_proof.py matrix`. The matrix has one entry per command with something to run. An entry runs the whole cases file, or only the selected cases (`runner.py job --case`). The plan runs for every pull request, including those into `feat/gateway-rust-migration`.

The repository variable `ORBIT_CI_PROOF_RUNNER` names the runner as a JSON list of labels. While it is unset, `standalone-proof-inert` prints what was selected and that no case ran. Nothing else starts.

With the variable set, `standalone-proof-binary` builds the head's Rust Gateway. Then `standalone-proof` runs `tools/ci-proof/ci_proof.py run` on that runner once per matrix entry, for same-repository pull requests. That script:

1. waits for a host slot and the memory floor;
2. copies the newest `base-*` snapshot of `ci-proof-base` and its inner volume in the Incus project `orbit-ci-proof`;
3. checks out the head, installs the prebuilt Rust Gateway into the nested Gateway, and retakes the nested `base`;
4. pushes the Swamp Club key from the host's tmpfs cache on standard input;
5. runs the proof job, keeps the verdict and the evidence as artifacts, and destroys the copy on every end.

A cancel or timeout can kill the script before it cleans up, so the job's always-run step `ci_proof.py destroy` removes the copy by its name. Each run also first removes copies older than three hours and inner volumes that no copy uses. `ci_proof.py janitor` does the same on demand. The job checks that the Rust build's `rust-gateway-version.json` names the head commit.

A new push cancels the previous push's proof of the same command. The script exits with the job's own code (0, 1 or 3), or 10 for infrastructure, 11 for no capacity and 12 for a missing Club key.

## Local checks and gates

### The scoped task check

In a task copy, `bin/task-check` runs the fast scoped gate for changed files (`--base`, `--budget` default `420`, `--only`, `--ci-time-limit`, `PIN_TESTS`) and writes `orbit-handoff/delivery.json`. It runs changed, pin, and Tasks-domain-mapped PHP tests before `bin/swamp-shape-gate`, `fixture-population`, and CI policy, alongside Pint, PHPStan, `bin/docs-impact`, flow chart and [executor action](/reference/executor#add-a-primitive) checks (also when only executor Rust changes, for its [Orbit literals](/reference/executor#no-orbit-literal)), and API fixtures.

The fixtures part lists a Deno unit as skipped when Deno exits successfully and its receipt marks every selected case as ignored. This lets a task copy run without the native Swamp proof binary. A failed case, an incomplete receipt, or a mix of passed and ignored cases still fails the unit. CI requires every selected case to pass.

When Gateway Pest workers prepare their in-memory test database, the summary preserves each worker's preparation time on both passing and failing runs. When web or API files change, `web-check` ensures `docs/openapi.json` is fresh, runs `bun run types` and `tsc --noEmit` in `apps/web`, and fails if `bun` or `apps/web/node_modules` is missing. Any core part cut or skipped by the budget fails with exit `1`; only deferred fixture units exit `0`.

### The candidate gate

Root `composer check` runs `bin/review-check`, which verifies formatting, PHPStan, `bin/build-api`, `bin/api-fixtures --check`, docs build/lint, `cargo fmt` when Rust files changed, and web checks when web files changed.

### Web app checks

When `apps/web` or API schemas change, `bin/review-check` runs `bun run check`, `bun run build`, and generated-types verification (`src/api/schema.d.ts`). Run `bun run test` inside `apps/web` for full unit, verification-daemon, and Chromium browser coverage.

### Swamp shape gate

`bin/swamp-shape-gate` checks Swamp control rules, linting, workflow validation, and shape conformance (`--only control|lint|validate|shape`). Without Swamp credentials, `--only validate` exits `78`.

### Formatters run in fix mode

Local `composer check` and `bin/task-check` run Pint and Rector in fix mode so style fixes land automatically; CI runs check-only verification.

### Findings are fixed, not silenced

PHPStan runs at level 9 across all four PHP projects. Fix root causes instead of adding baselines, `@phpstan-ignore`, `assert()`, or inline `@var` casts.

### Parallel processes

`bin/check-processes` (`tools/check-processes.php`) computes safe parallel worker counts from available RAM (640 MiB reserve, 1,664 MiB per worker), overridable via `ORBIT_CHECK_PROCESSES`.

### Gateway test time limits

`apps/gateway/phpunit.xml` enforces a 5-second default per-test limit, with explicit `#[Large]` attributes for slow tests. `apps/docs/phpunit.xml` sets `enforceTimeLimit="false"`.

The limit counts the whole test: its setup, its body and its teardown. A migration inside it costs 1.4 to 3.3 s, so a test copies a migrated database instead of running `migrate` or `migrate:fresh`. `TestCase` migrates the in-memory database once per process, before any test's limit starts. A test that runs the Gateway in another process on a SQLite file of its own copies that database with `Tests\Support\MigratedDatabaseCopy::write($path)`.

A size attribute belongs on a class, which a Pest file cannot give its generated class, and PHPUnit refuses the group names `medium` and `large` on a test. A test whose cost is its subject, such as a 5,001-commit Git fixture, names its budget with `Tests\Support\TimeBudget::seconds(N)` and the measured cost beside it. A budget never stands in for removing a migration or a booted process.

### Gateway tests and privilege

`TestDatabaseGuard` and `TestDatabaseEnvironment` refuse to run tests against non-test databases (`ORBIT_TEST_DATABASE`). Never run `bin/test` or `cargo test` as root; privileged tests are marked `@group` / `--ignored` and run explicitly on disposable Linux hosts.

## Generated artifacts

Derived files stay out of Git and are regenerated by `composer docs-build` and `bin/build-api`: `docs/docs.json`, `docs/flows-data.js`, `docs/generated/context.json`, `docs/openapi.json`, `apps/gateway/resources/mcp/tools.json`, and `apps/web/src/api/schema.d.ts`.

## Caches and checkout seeding

### Main caches come only from clean main

### Only main CI publishes

### CI cache refs

### Seed a checkout

`ci.yml` does not publish `refs/orbit/ci-cache/*` refs or `ci-cache-*` artifacts; `bin/ci-cache-ref` remains in the repository only for legacy consumers. Development checkouts and task copies inherit dependencies and build state from their Project's default container seed (`seed-<commit>`) via `bin/bootstrap` fingerprint caching ([Lifecycle](/reference/development-containers#lifecycle)).
