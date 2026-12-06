---
title: "Feature flow"
description: "Reference for the proof CI job and the case selection list. The stages of a command are in the command development pipeline."
---

# Feature flow

The [command development pipeline](/reference/command-development-pipeline) owns the six stages of a command change. This page covers the proof CI job and `swamp/proof/selection.txt`.

## Terms

These two terms separate Orbit-owned files from user workloads on a Node:

| Term | Meaning |
| --- | --- |
| Orbit footprint | Files and units Orbit owns: the agent, CLI, Gateway code, and rendered Orbit configs. |
| Workload state | User resources on Nodes: Instances, Processes, containers, Caddy sites, firewall rules, `.env` files, and role config. |

## The proof CI

No Gateway Operation runs a proof ([ADR 0277](/decisions/0277-run-proofs-as-standalone-jobs-and-retire-the-proof-operations)): `POST /api/v1/proof/run` answers `410 proof.retired`, and CI moves to the standalone [proof job](/reference/verification-cases#the-proof-job) in its own copy of the base snapshot. Until that move, `proof-run` in `.github/workflows/ci.yml` runs `orbit proof:run` via `bin/ci-proof-run` on a self-hosted runner enrolled in the private network ([The proof run job](/reference/implementation-loop#the-proof-run-job)). When enabled (`ORBIT_PROOF_ENABLED=true`), a selected proof is part of `Required checks` and blocks merge; there is no report-only mode ([ADR 0262](/decisions/0262-prove-changed-operations-on-the-pull-request)). 

### How `proof-run` executes

The job selects and runs cases against the PR head without checking out the PR code onto the runner:

- `bin/ci-build-plan` reads `swamp/proof/selection.txt` and fails planning with `proof.path_unmapped` for any unmatched path in the full local diff.
- `proof-run` runs `orbit proof:run HEAD --base BASE` with a run/attempt idempotency key.
- `BASE` is the merge base of the PR’s base and head, as `bin/ci-build-plan` computes it.
- Orbit applies the head’s selection list to the full diff from that merge base.
- Each earlier non-merge commit can add commands for paths that still differ at head.
- A valid earlier mapping selects its cases file under its head declaration, even after a later `skip`.

An earlier spelling that disagreed with its cases file is ignored only when the head maps the same still-changed path to the command the same file declares at head. Otherwise both CI and the Gateway fail with `proof.selection_invalid`.

The proof run itself:

- The workflow timeout is `275` minutes (`WAIT=270m` in `bin/ci-proof-run`: admission wait plus execution budget). A new push or cancelled job cancels the active proof run.
- The job summary lists cases, uncovered paths, and a private receipt link without command output or hostnames.
- A run with uncovered paths and no cases passes and states that clearly; a capacity failure or any failed/unrun selected case fails the job.
- Proof tests the PR head, not `main` after merge.

### Fork pull requests and guards

Fork PRs never run `proof-run` automatically:

- A maintainer must approve the exact head commit and add the `run-proofs` label, which triggers `proof-outside.yml` and reports the `Orbit outside proof` status.
- Pushing a new commit removes the label, cancels the prior proof, and requires fresh approval and re-labeling.
- `proof-run` only runs for same-repository PRs (`head.repo.full_name == github.repository`) on the Sabre/Shark shard runner pool (`self-hosted, hardimpact, orbit-shard`), pinned by `tools/test_ci_runner_policy.py`.
- The job passes no secrets, proof copies hold no real model keys, and Orbit refuses commits not on a repository branch.

## Choose the cases

### Instance execution coverage

CI checks **Instance execution proof coverage** for files executed by Nodes during `instance:create`, `instance:clone`, `instance:migrate`, and `instance:destroy`. While a command has no real passing Operation case (exit `0`, terminal `succeeded`, not `fails_today`), touching its execution files emits a warning. Once a command has a real case in base or head, failing to select any real case fails build-input selection.

### Selection list (`swamp/proof/selection.txt`)

`swamp/proof/selection.txt` maps changed path globs to commands. Both `bin/ci-build-plan` and Orbit read the list from the tested commit:

```text
# path glob                                           selects
docs/**                                               skip
**/*.md                                               skip
apps/web/**                                           skip
swamp/proof/firewall/remove.cases.yaml                firewall:remove
swamp/proof/firewall/allow.cases.yaml                 firewall:allow
swamp/workflows/workflow-vault-sync.yaml              none: no case yet
```

Each command's own lines live in a file of their own, `swamp/proof/selection.d/<family>-<command>.txt`, so parallel changes never edit the same line. `bin/ci-build-plan` splices those files, in file name order, after the one `# @include selection.d/*.txt` line of `selection.txt`. That line sits just above the documentation globs, so a command's own lines win over every shared line and the documentation globs still win last.

Shared lines, such as a directory that several commands use, stay in `selection.txt`. A glob lives in one place: to change an existing line, edit it where it lives, and a line that comes to name several commands moves to `selection.txt`. Planning fails with `proof.selection_invalid` when a file of `selection.d/` repeats a glob of another file. Orbit's `proof.run` reads only `selection.txt`.

| Value | Meaning |
| --- | --- |
| `skip` | Needs no proof (docs, charts, web app). |
| `<family>:<command>` | Selects listed commands; code changes run the whole file, while cases-only edits run affected entries. |
| `*` | Runs every case (not used in the list). |
| `none: <reason>` | Listed as uncovered without failing the run. |

Each command's cases live at `swamp/proof/<family>/<command>.cases.yaml` (extra colons become `-`, such as `deploy-step-create.cases.yaml`). Missing files report `no cases file for COMMAND`; files with `cases: []` report `none: no case yet`.

Matching rules:

- Last matching line wins; documentation globs (`**/*.md`, `**/*.mdx`, `**/*.mmd`) stay at the bottom.
- Unmapped paths fail with `proof.path_unmapped`; malformed lines fail with `proof.selection_invalid`.
- Renames and deletes match both old and new paths; editing `selection.txt` or a file of `selection.d/` alone selects nothing.
- A final base-to-head comparison with 300 or more changed files, a missing selection list, or `--all` selects every cases file.
- Each file supplies its `command`. An explicit head mapping to a different command fails with `proof.selection_invalid`.
- Two names mapped at head to one cases file must both match it.
- The check also applies to a cases file with no case yet.

### Case-level narrowing

After selecting commands, the runner narrows to affected cases:

1. Expand base and head case definitions (fixtures, vars, variants, fleet settings, batch setup).
2. Publish `proof-selection.json` bound to the exact head and merge base.
3. The Gateway validates the artifact and runs only the selected case IDs in their required batches.

Expired, mismatched, or uncertain results fall back to whole files. Command code changes, tooling/runner changes, or parse errors disable narrowing and run the whole file. Valid selection reasons are `changed`, `added`, `uses changed fixture`, `uses changed var`, `batch setup changed`, `file settings changed`, `command code changed`, `proof tooling changed`, and `selection uncertain`. Comments and formatting select nothing, and a verified zero-case selection succeeds without allocating a copy.

`fails_on_base: true` stays in case files as metadata for merge-base replay ([Opt into merge-base replay](/reference/verification-cases#opt-into-merge-base-replay)), which is currently unexecuted in container copies.
