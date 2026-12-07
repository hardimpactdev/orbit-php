---
title: "ADR 0259: Deliver a Project's agent instructions from its Documents"
sidebarTitle: "0259 Agent instructions"
description: "In progress. A Project keeps its own agent instructions, an AGENTS.md and skills, in the reserved agent/ folder of its Project Documents. The Project's container default holds them, after the note of the Project's type, in its agent home with the links of Claude Code and Codex, before its seed. A copy inherits them from the seed; a Documents change updates the default and retakes the seed."
---

# ADR 0259: Deliver a Project's agent instructions from its Documents

A Project keeps its own agent instructions in Orbit: an `AGENTS.md` and a `.skills` folder in the reserved `agent/` folder of its [Project Documents](/reference/project-documents#agent-instructions). The Project's container default holds them before its seed, and every clone of it, a task copy among them, inherits them, so the implementer and the reviewer in the copy follow them.

## Status

In progress.

The owner decided on 2026-11-15: each Project has its own instructions, stored in Orbit, and every task copy gets them. A live copy that reads them as `agent` proves the release.

The owner decided on 2026-11-30 that Orbit copies nothing into a new copy: the default is configured completely before its seed, and a copy inherits it unchanged. That replaces the clone-time write of the first version (Folder, Links and Version below).

Principle: [Agents operate, humans steer](/mission#principles) and [One way, one name](/mission#principles).

## Context

A copy's agents read `~/.claude/CLAUDE.md` and `~/.codex/AGENTS.md`. Until now both linked to the note of the Project's type in the Node's agent folder ([Environment notes](/reference/development-containers#environment-notes)). The note states container facts only, and the same note serves every Project of that type.

Every container on a Node mounts the whole agent folder. A Project's text in that folder would be readable by the containers of every other Project on the Node. A copy cannot reach the Gateway, and the agent in a copy knows only its task, the code base and the web through the proxy.

Project Documents are per Project, stored in Orbit, versioned, and edited through the CLI, MCP, SDK and web.

## Decision

- **Store.** The Project's Documents, reserved folder `agent/` at the root: `agent/AGENTS.md`, and `agent/.skills/<skill>/SKILL.md` with the files beside it. An archived entry, or one below an archived folder, is absent. Other files in `agent/` are not instructions. While the `documents` extension is off, no Project has instructions.
- **Limits.** At most 32 files and 32 KiB in all, text in UTF-8 with no control character but a tab or a line end, each name after `.skills` of letters, digits, `.`, `_` and `-`. Instructions that break a limit, `projects.agent_instructions_too_large` or `projects.agent_instructions_invalid`, give the default's seed no folder: the default keeps the folder its last seed placed.
- **Read.** A deployment of the default, and its PHP index run, read the bodies before their admission transaction. A clone's create reads none.
- **Folder.** The default's seed phase makes `/home/agent/.config/orbit/agent` again, owned by root and readable by `agent`, with exactly the Project's files: `AGENTS.md` is the note of the Project's type, then the Project's own text under `# This Project`; the skills follow as they are. The seed's manifest records it.
- **Links.** The same phase links `~/.claude/CLAUDE.md` and `~/.codex/AGENTS.md` to the folder's `AGENTS.md`, and `~/.claude/skills` and `~/.agents/skills` to its `.skills`.
- **Inherit.** A clone copies the seed and writes, rewrites or links no instruction file. Its create carries no folder content and no instruction link.
- **Gate.** A clone is admitted only from a seed whose recorded agent digest, read from that snapshot's own manifest, equals the instructions as they render now; otherwise the create waits with `instance.default_seed_in_flight` and the refresh is queued. A default's first create and first migrate place the folder and links before its first seed. A sleeping default is woken for the refresh, and nested-fleet and proof defaults take it under their seed hold.
- **Cutover.** The Gateway release that carries this decision starts only when no `instance.create` or `tasks.start` create work is in flight: no queued Swamp create and no issued `instance.prepare` order, because such work was packaged with the agent folder and its links.
- **Update.** A Documents change or removal, an extension switch, a default's first seed and a half-hourly sweep queue a refresh of the default. It compares the folder and links that the current Documents render with the digest that the default's current seed snapshot holds, recorded by the run that took it. When they differ it runs the seed refresh: the `instance.php_index` Operation with `seed_refresh`, which places the clone files and retakes the seed at the same commit with the Processes stopped around the snapshot. It runs no fetch, checkout, clean or deploy step, so the default's tree and app stay as they are. The refresh repeats until the seed holds the current render; a busy default, a failed refresh on a running default and a store that does not answer are tried again. When a sleeping default's `agent-instructions` wake ends without succeeding, the job stops waking it until a wake, start, deploy or other lifecycle run succeeds after that wake, or the rendered instructions change. A copy keeps the version of its seed; a Documents change reaches the copies made after the seed holds it.
- **Show.** `project:show` reports `agent_instructions`: `source` (`project` or `type_note`), the current version number of `AGENTS.md`, and the skill names, from the records alone. These are the current Documents, not what the seed holds. It does not check the limits; the seed refresh does, and instructions that break one leave the last good seed.

## Rejected alternatives

- The Node's agent folder. Every container on the Node mounts it, so another Project's container reads the text.
- The Project's repository. The text would change with each branch and need a commit to change, and the owner wants it stored in Orbit.
- A new table or a Project setting. Documents already holds per-Project, versioned text with every client.
- Rewrite the folder at each task turn. The owner decided that a copy keeps the version it started with.
- Write the folder and links at each clone's create (this decision's first version). The owner decided on 2026-11-30 that a copy inherits its configuration from the default and Orbit copies nothing into it.
- The Project's text in place of the type note. The note carries the container facts that change with Orbit releases; a Project's own copy of them would go stale.

## Consequences

- Project Documents enter an agent's context for one reserved folder only.
- A Project's text that changes during a task group reaches the group's next copy, not its running one, once the default's refresh retook the seed.
- An Orbit default skill, such as the reviewer's pull request skill, is not part of this decision. The slice that lets the reviewer write the pull request text adds it.

## Affects

- Components: apps/gateway, apps/cli, packages/php-sdk, apps/docs
- ADRs: [0250](/decisions/0250-run-instances-and-task-groups-in-incus-containers)
- Detail: [Agent instructions](/reference/development-containers#agent-instructions), [Project Documents](/reference/project-documents#agent-instructions)
- Verify: Gateway Pest tests of the seed's folder, the clone intent without it and the default's refresh; the Documents contribution test; the seed files test; the guest test of the agent part; a live copy of a fixture Project that reads both files as `agent`
