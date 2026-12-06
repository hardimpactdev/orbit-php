---
title: "Conn layer"
description: "How the Gateway authenticates Conn devices as Nodes, shares settings through profiles, manages T3 server admin sessions and pairings, creates clones, and tracks durable launches."
covers:
  - '{apps/gateway/extensions/conn/**,apps/gateway-rust/swamp/conn/gateway-parity/evidence/*.json}'
  - swamp/extensions/behaviors/operations/conn-*/**
  - swamp/workflows/workflow-operation-conn-*.yaml
  - swamp/ansible/conn-*.yml
  - swamp/{ansible/t3_copy_rpc.mjs,tests/t3_copy_rpc_test.ts}
  - apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php
  - apps/gateway/database/migrations/{2027_03_22_000001_let_a_reserved_clone_take_its_name,2027_03_23_000000_add_primary_agent_to_nodes_table}.php
  - apps/gateway/database/migrations/*_conn_*.php
---

# Conn layer

Conn is Orbit's fork of T3 Code. The optional `conn` [extension](/reference/extensions) (`apps/gateway/extensions/conn`) provides one central control plane on the Gateway so devices sign in by WireGuard IP, discover registered T3 servers, share profile settings, pair with servers, and create or launch container clones. T3 traffic flows directly between devices and T3 servers over WireGuard, never through the Gateway.

While `conn` is disabled, every Conn endpoint returns HTTP `409 extension.disabled` and MCP hides Conn tools. Stored profiles, servers, and pairings remain intact, and `ActivityInputRedaction` keeps admin sessions and settings documents out of Activity logs even while the switch is off.

Host Conn Server release membership is separate from Conn profiles and pairing. Use the [protected rollout](/reference/development-containers#conn-server-rollout) to apply a host release or retire a withdrawn Linux service. Neither action changes the Conn Server in a task copy's shared agent folder.

## Access

Every caller is authenticated by its active WireGuard Node IP (`403 peer.identity_unknown` for unknown peers). Conn reuses standard [node access](/cli/node/access-add) edges (`403 node_access.required` when missing):

| Endpoints | Required access |
| --- | --- |
| Server list, pairing endpoints, held session, thread record (`POST /environments/{id}/threads`), attention (`POST /environments/{id}/attention`) | The Node that registered the server, or node access to it |
| `GET /me`, `PUT /me/profile`, `PUT/GET/DELETE /me/push-device`, profiles/settings, Conn Operations, `GET /projects`, `GET /threads` | Node access to at least one Node (results filter to accessible Nodes) |
| `POST /projects/{id}/instances`, `GET /projects/{id}/branches`, `GET /projects/{id}/instances/check` | Node access to the Node hosting the Project's default Instance |
| `POST /launches` | Active peer; `expected_node_id`, `expected_profile_id`, and target Node access enforced inside the admission transaction (`withoutMiddleware(RequireNodeAccess::class)`) |
| `GET /launches`, `GET /launches/{id}`, cancel, retry | Active peer bound to the recorded profile with access to the target Node |
| `POST /environments` (registration) | Active WireGuard peer (no node access edge required) |

A Node reaches the servers it registered and the server of each Instance it hosts, with no access edge to itself, while it has node access to at least one Node. When it loses its last access edge, it loses its own servers too, and its [held sessions](#held-sessions) on them are withdrawn and revoked like any other. Gateway Nodes and peers with Gateway access reach every server.

## Profiles

Devices bind to a shared profile (`GET /me`, `PUT /me/profile`) storing settings JSON up to 4 MB across top-level sections (`workspaces`, `appearance`, `devices.<type>`, `attachedThreads`, `sidebarHiddenThreads`, `panels`) at `GET/PUT/PATCH /api/v1/conn/profiles/{profile}/settings`. `PATCH` updates individual sections with per-section optimistic versioning (`409 conn.settings_version_conflict` on stale versions). `PUT` checks the profile `version` and replaces only the included `workspaces`, `appearance`, and `devices` sections while preserving omitted sections; sending `attachedThreads`, `sidebarHiddenThreads`, or `panels` to `PUT` returns HTTP `422` (`validation.failed`). Profiles have no `DELETE` endpoint.

Every profile URL accepts the profile name or numeric ID in `{profile}`. An existing numeric ID takes precedence over a name with the same digits.

### Attached threads

`attachedThreads` tracks threads pinned to the user's profile across devices so switching devices preserves open thread tabs.

### Sidebar hidden threads

`sidebarHiddenThreads` stores thread IDs hidden from the Conn sidebar across devices in the same profile.

### Panels

The `panels` section holds the profile's ordered panel list. It accepts up to 64 items and 128 KB. Each item has a unique `id` of 1 to 64 lowercase letters, digits or hyphens and a `driver` of `builtin` or `orbit`. Stored descriptors without a driver read as `orbit` in schema 2.

```json
{
  "schema": 2,
  "items": [{
    "id": "radar",
    "driver": "orbit",
    "name": "Radar",
    "orbitProject": "conn-radar",
    "url": "https://radar.conn-radar.test",
    "previewUrl": "http://localhost:5173/preview",
    "dev": {
      "node": "macbook",
      "path": "/Users/dev/Projects/conn-radar",
      "url": "http://localhost:5173"
    }
  }]
}
```

| Driver | Fields |
| --- | --- |
| `builtin` | Optional strings `name` and `icon`, booleans `enabled` and `needsProject`, integer `order`, and JSON object `settings`. Orbit refuses `url`, `previewUrl`, `orbitProject`, `tools`, and `dev`, even when empty. |
| `orbit` | Requires `name`, an existing Project slug in `orbitProject`, and at least one of `url`, `previewUrl`, or `dev.url`. Accepts `tools` and the display and settings fields of `builtin`. |

Both drivers preserve unknown item fields, including empty strings, objects, and lists. A panel upsert or settings patch with an unsupported driver returns `validation.failed` (422).

Use any absolute HTTP or HTTPS URL without credentials for `url` and `previewUrl`, including loopback addresses such as `http://127.0.0.1:5201`. You can add the panel before its Project has an Instance.

To record where you develop the panel, set all three fields in `dev`. Use an existing Node name in `node` and an absolute path on that Node in `path`. Set `dev.url` to an HTTP URL on `127.0.0.1`, `localhost`, or `[::1]`, with an explicit port from 1 to 65535 and no credentials.

An Orbit panel can declare up to 32 tools. Each tool needs a unique `name` of 1 to 100 characters starting with a letter or digit and containing only letters, digits, underscores, dots, or hyphens. Optional `description` is a string up to 500 characters. Optional `inputSchema` is a JSON object, array, or null.

| MCP tool | HTTP operation under `/api/v1/conn/profiles/{profile}` | Result |
| --- | --- | --- |
| `conn-profile-panel-list` | `GET /panels` | Returns `items` in stored order and their section `version`. Before the first write, an absent section returns `[]` and `null`. |
| `conn-profile-panel-upsert` | `PUT /panels` with `{"item": {...}}` | Replaces the item with that ID in place or appends a new item. Returns the updated settings document. |
| `conn-profile-panel-delete` | `DELETE /panels/{panel_id}` | Removes the item and returns the updated settings document. An unknown ID returns `404 conn.panel_not_found`. |

To replace the whole list, patch `sections.panels` with its last-read version and the schema 2 value. Send version 0 for an unwritten section. A stale version returns `409 conn.settings_version_conflict`. Every successful write publishes the usual [profile event](#profile-events). For shell usage, see [Conn commands](/cli/conn).

### Profile events

When a profile write commits, the Gateway publishes `conn.profile.updated` (`{ profile_id, version }`, without the standard Realtime envelope) to the NATS JetStream `PROFILE_NOTICES` stream (`orbit.conn.profile.{key}.updated`). Keys live for 15 minutes and renew every 5 minutes on `GET /me` (`profile_channel`: `private-conn-profile.{key}`). Clients discover the NATS WebSocket endpoint via `GET /api/v1/conn/realtime` (`nats_url`), and connect as `conn-profile:{key}` with a user JWT capped to the key's remaining lifetime.

## Registration

A T3 server calls `POST /api/v1/conn/environments` with its environment ID and admin session. The calling Node owns that registration; another Node attempting to claim the same environment ID receives HTTP `409 conn.environment_owned`. If the owning Node is removed, only a peer with Gateway access can re-register the environment.

After the registration commits, the Gateway admits [cleanup of earlier admin sessions](#session-cleanup). Registration returns HTTP 200 after storing the new session. Cleanup admission can defer while the executor is unavailable or a pairing is open. The new revision stays owed.

Every entry in `GET /api/v1/conn/environments` also carries two additive fields from its registering Node: `roles` (the registering Node's active role names in canonical order, or `[]` when the Node was removed) and `is_primary_agent` (boolean). At most one active `agent`-role Node is the fleet's primary agent: the Node explicitly designated with `primary_agent: true` (`PATCH /api/v1/nodes/{node}` / `orbit node:update --primary-agent=true`, which takes Gateway access), or, when none is explicitly designated, the sole active `agent`-role Node. With zero or multiple undesignated `agent`-role Nodes, none is primary. `is_primary_agent` is `true` only on a host (non-Instance) server registered by that primary agent Node; Instance servers always return `is_primary_agent: false`.

On a Linux agent Node, the [routed client converge](/reference/ai-router#routed-agent-clients) writes the Orbit-owned provider instances through the newest host registration, with its admin session, when all of the Node's host registrations name one address.

### Unregister a host server

Remove a stale host T3 server entry from the Gateway registry with `DELETE /api/v1/conn/environments/{environment_id}` ([`orbit conn:environment:unregister`](/cli/conn/environment-unregister), destructive MCP tool `conn-environment-unregister`) so it stops appearing in `conn:environment:list`.

Access is owner-scoped and requires Conn enabled plus node access to the registering Node (or Gateway access after Node removal), returning `node_access.required` (403) otherwise. Servers bound to a container Instance (`instance_id` set) refuse with `conn.environment_is_instance` (409); destroy the Instance instead. A running `conn.*` Operation on the server refuses with `operation.target_busy` (409).

Removal is synchronous, local, and idempotent without contacting the T3 server. In one transaction, the Gateway deletes the environment row (`admin_session`), pairings, held sessions, cached threads, and managed target records. After commit, it drops attached thread references from profiles and deletes execution secret vault copies. Device pairings go without a revoke on the server. It returns HTTP `200` with `{"environment_id": "...", "removed": true|false}`, and a still-running host T3 server that registers again reappears.

T3 and the Conn Server refuse a session that revokes itself, so the Gateway's admin session stays valid on the server after the row goes. Unregister keeps it in a hidden `conn_owed_gateway_revokes` row that no server list reads. The same row keeps the client label of each [held session](#held-sessions) that still owes a revoke and is not past its recorded end. That is an active or withdrawn session no revoke settled, and a withdrawn one whose earlier revoke set `revoked_at` before its hold ended. On a Conn Server from 0.5.0 such a session lasts about 10 years, so the Gateway must still revoke it.

A second unregister of the same server with the same bearer adds its labels to the earlier row while that row's logout has not started, so one row owes each bearer.

The reconcile revokes what the row owes only on a server whose `GET /health` names `conn-server` 0.5.0 or later. It lists the server's sessions with `GET /api/auth/clients`. A session matches when its subject is `one-time-token` or `orbit-held-session`, it is not the caller's own, and its label is in the row. The reconcile revokes each match with `POST /api/auth/clients/revoke`, then drops the labels it covered. Then it calls `POST /api/auth/logout` with the kept admin session's own bearer and no body, and deletes the row.

The held revokes use the kept admin session. When the server is registered again under the same environment ID, they use that registration's current admin session and URL instead. A registration with a replacement session starts a cleanup that revokes the kept one, so the held sessions are still revoked after that cleanup. When the kept session answers 401 and a registration of the server has appeared since the reconcile began, the labels stay owed for the next run, which uses that registration.

The client list must be a JSON array of objects, as a Conn Server from 0.5.0 answers it. Each object has a non-empty string `sessionId`, a string `subject`, a boolean `current`, and a `client` object whose `label`, when present, is a string or null. Any other reply, such as `{}` or one row that omits a field, fails the list. A failed list or revoke keeps the labels and the logout owed, and the next run lists the server again.

A 401 on the kept session means the server has dropped it, so the reconcile can revoke nothing more and the row goes. Against an older server the row stays owed. A row whose admin session has ended and whose server has no live registration goes. Both log a `conn.held_owed_revoke_lapsed` warning when the row still names held sessions.

A host server that registers again with the same bearer uses that session again, so the Gateway owes it no logout. The registration deletes the owed row for its environment or URL, unless the row still names held sessions. The reconcile then revokes those first and drops the row without logout.

The reconcile holds no transaction or lock across a network call. After the `/health` gate, it reads the owed row again and stops if a registration deleted it. It decides the logout in one transaction.

If an unregister added labels, the row stays owed for the next run. If a registered server or another owed row uses the bearer, the row goes without logout; the other row logs the bearer out after its own held revokes. Otherwise the transaction records `logout_started_at`, and the reconcile then logs out and deletes the row. From then on a registration with that bearer is refused with `conn.session_revoking` (409), also while a failed logout is retried.

A registration notes the owed rows of its bearer before it validates the bearer. It is refused at once when one of them has its logout claimed. It is refused the same way when one of them is gone by its write, or when the server rejects the bearer and one of them is gone or claimed: that logout may have finished during the validation.

### Session lifetimes

Orbit asks for sessions that last until revoked. The Conn Server stores `until-revoked` as its about 10-year cap and still answers a date, which the Gateway stores.

The Gateway session of an Instance's Conn Server is issued with `--ttl 3650d`. Every Conn Server from 0.2.0 on takes it. The TypeScript T3 server keeps its 30-day session.

Each pairing-token request sends `sessionTtl: "until-revoked"`. That covers held sessions and the pairing links that devices and peer links spend. The code itself still lasts 5 minutes. A server older than 0.5.0 ignores the field and grants 30 days.

A held session's pairing-token request also sends `orbitHeld: true`. A Conn Server from 0.7.1 records the session it issues as Orbit-held, with the subject `orbit-held-session`. Its opt-out from linked environments and its sender attribution trust only that recorded mark. An older server ignores the field.

A session held before the server took the field keeps the subject `one-time-token`. On a Conn Server from 0.7.1, `migrate` reads the client list: it marks a held session listed as `orbit-held-session` with `orbit_held`, and admits a renewal for one listed as `one-time-token`, however far its end. That renewal withdraws and revokes the old session.

Registration, a wake, and the hourly sweep run it while a served held session lacks the mark. The sweep orders these renewals across servers, putting a session whose last provenance renewal failed after the others, within its renewals per tick. A session that such a renewal made is never renewed for provenance again, and an older server is left alone. Versions compare by SemVer: a prerelease such as `0.7.1-rc.1` comes before `0.7.1`, and build metadata such as `+sha.5` is ignored.

At a host server's registration and at an Instance's wake, the Gateway reads `GET /health`. On a `conn-server` of 0.5.0 or later, it calls `POST /api/auth/clients/extend` for the Gateway session and each held session that ends within a year, each with its own bearer.

Only `GET /health` tells an old server, which gets no `extend`. A 409 `operation_forbidden` keeps a T3-carried session dated and renewed. A 404 means the session is gone. A gone held session is settled, and the Node's next read holds a new one. A gone Gateway session is recorded as ended, so the renewal issues a new one. A 400 `invalid_session_ttl` is logged as an error and keeps the session dated.

Before it extends a held session, the Gateway marks the pairing with `extending_at`. While the mark is set, the session's end is unknown, so a withdrawn session is never settled at its earlier end. Each attempt takes the claim in `extend_claim` and sets the mark in one locked write, and only the attempt that holds the claim may clear the mark. A grant removal can withdraw the session during the call. A confirmed new end is then still recorded on the withdrawn session, and its revoke stays owed until that end. A confirmed end never replaces a later one.

If the call times out, fails with a 5xx, or answers unreadably, the server may have moved the end. A withdrawn session then gets no recorded end and owes its revoke until a revoke by its pairing id covers it. A served session keeps its mark and its date. A confirmed end clears the mark. An answer below 500, such as a 429, clears it only when this attempt set it: an earlier attempt whose answer was lost may have moved the end.

Orbit does nothing for peer links: Conn owns them. The Gateway never extends a peer-link session, because the holder keeps the end it stored when it linked. A new link made with an until-revoked code lasts about 10 years on both sides. From Conn 0.5.1, the holder extends an existing dated link itself, with its own MCP bearer through `POST /api/auth/clients/extend`.

The hourly renewal still runs. It renews only sessions within 7 days of their end, so it never renews a long-lived one. Revocation is unchanged: a revoke by session id ends a long-lived session at once.

### Instance servers

Container Instances automatically register their T3 server under their host `app-dev` Node during clone creation (`clone-register`), exposing the container's T3 port over the host's WireGuard address. On Instance destroy, terminal projection removes the environment and pairings before core deletes the Instance, scanning only Conn Operation kinds to keep the write lock short. After commit, Orbit deletes vault execution copies (logging `conn.destroy_secret_delete_failed` without failing destroy) and drops attached thread references.

### Renewal

The Gateway stores each server's encrypted admin session to mint and revoke pairings without operator intervention.

### Renewal of an Instance server

The hourly `conn:environments:renew` command renews expiring admin sessions on container Instance T3 servers within a 7-day margin (up to 5 renewals per tick, at most 1 per Node) using `conn/environment-renew.mmd`.

A manual `POST /api/v1/conn/environments/{environment}/renew` accepts an empty body. Malformed JSON returns HTTP 422 with `validation.failed` before an Operation is created.

A renewal runs only on the executor of the Node that runs the Instance, as one [signed session issue](/reference/gateway-engine#receipt-bound-tool-and-router-plans) (`conn.guest_session.issue`). It has no Swamp path. When that Node's executor does not report the action, or the Gateway's private worker cannot serve the plan, the route, the hourly command and a wake refuse with `conn.executor_unavailable` (409) and record nothing. A container whose recorded agent folder is not in the current machine recipe returns `conn.renewal_unavailable` (503).

The executor issues the session in the container and seals it to the Gateway. The Gateway verifies the replacement session against the registered environment with one authenticated read before storing it. A failed or cancelled renewal keeps the previous credential. A successful renewal records a new cleanup revision, then admits the earlier-session cleanup on the Gateway Node. If cleanup defers, renewal still succeeds and its revision stays owed.

The server can report that it already issued a session for this revision (`conn.session_issued`). The Gateway keeps the previous credential while it lacks a verified replacement.

Requests to the former T3 machine-name restart routes return HTTP 404. [Completed restart Operations](/reference/old-paths#t3-machine-name-restarts) remain readable.

## Pairing and revocation

Devices pair with non-container T3 servers by requesting a pairing link through `POST /api/v1/conn/environments/{environment}/pairings` (minted via the server's stored admin session) and revoke pairings via `POST /api/v1/conn/environments/{environment}/pairings/revoke` (passing `pairing_id` in the body for one pairing, and optional `node_id` to target another Node instead of the caller).

### Provider failures

Read the terminal Operation for the outcome of an issued pairing, held session, or revocation.

| Operation error | Effect |
| --- | --- |
| `conn.session_rejected` | The provider rejected the Gateway's admin session. The Operation stores no new credential. |
| `conn.pairing_outcome_unknown` | Conn may have issued a link. The Gateway received no verified receipt and stores no credential for that attempt. |
| `conn.session_outcome_unknown` | Conn may have issued or redeemed a link. The Gateway withdraws the hold and queues its revocation. |
| `conn.revocation_unmatched` | The Operation could confirm no matching session revoked. It preserves the pairing. |
| `conn.revocation_failed` | The Operation could not confirm all required revocations. A failed Gateway session cleanup leaves its revision outstanding. |

### Held sessions

A held session lets a Node reach a T3 server without pairing with it as a device. It works on a registered host server and on a container Instance's server, so a Node on one machine reaches a Conn Server on another through Orbit, with no peer link. On container servers, devices never pair directly. On first `GET /api/v1/conn/environments/{environment}/session`, the Gateway admits `conn.session_hold` (deduplicating concurrent reads without `Idempotency-Key`), pairs itself for that Node, and stores and returns the held session. Set `ORBIT_CONN_HELD_SESSION_PREMINT=true` (default `false`) to pre-mint held sessions on new clones.

Any server refuses a new hold with `conn.session_expired` (409) once the Gateway admin session has ended. A container's server also refuses one while its Instance sleeps (`conn.environment_asleep`) or is being removed (`instance.removal_conflict`). A session the Node already holds still answers while the Instance sleeps. The hourly sweep renews each held session within seven days of its end, on host and container servers alike, and a container's wake renews its own. A withdrawn session owes its revoke as [owed work](#owed-work).

A renewal locks the server, then reads and locks the session again. It renews nothing when the session was withdrawn, settled, or removed with an unregistered server since the caller read it, when the session ends outside the margin, or when the Node lost its access. The sweep reads Nodes and servers apart from the sessions and skips a session whose server an unregister removed meanwhile, then goes on with the next.

A hold records the server's URL at admission and reads the admin session when its run starts. A registration that moves a host server to another URL is refused with `operation.target_busy` (409) while a `conn.*` Operation on the server is open. The start also checks that the server's URL is still the admitted one, and refuses with `conn.environment_changed` (409) before it copies the admin session. A start the Gateway refused reached no server, so the hold's pairing is settled. After the commit the Gateway deletes the admin session's vault copy, which a start refused later may already have made.

### Session cleanup

Registration, Instance renewal and lifecycle, and owed work admit `conn.gateway_sessions_revoke`. Rust sends a signed `conn.access.revoke` order to the Gateway Node over NATS. It revokes only sessions labelled exactly `Orbit Gateway`, excluding the authenticating admin session, and leaves all pairing links in place. The receipt can complete only the revision it names.

A Gateway Node whose executor cannot run cleanup refuses admission with `409 conn.executor_unavailable` before recording a cleanup Operation. After-commit callers keep the new session and leave its revision owed. Removing a Node or its access grant still rotates profile event keys and cleans up held sessions.

### Owed work

Registered host servers and container servers both carry owed work. A server's owed work lives in its rows, so it survives a Gateway restart: each withdrawn held session owes a revoke by its pairing id, and a `cleanup_version` above `cleanup_completed_version` owes the cleanup of earlier Gateway sessions.

The end of a Conn Operation that holds the server (a hold, a revoke, a cleanup) and a container Instance's wake admit the next owed revoke, then the cleanup, without the hourly tick. An interrupted revoke or cleanup is admitted again at once. A container whose Instance sleeps or is being removed starts nothing until its wake; a host server has no such pause. The Gateway stops serving a withdrawn session at once.

The `conn:owed-work:advance` command runs every five minutes while Conn is on. It admits what no such event will. A revoke or cleanup that failed, as an unreachable host leaves it, is admitted again once 15 minutes have passed. A host server whose registering Node was removed is cleaned up for the active Gateway Node. A cleanup retry reads the provider again using the registration that is current. A session already absent needs no second revoke.

A revoke that waited while the Gateway admin session had ended starts once a session is recorded. Work whose after-commit admission a crash lost starts at the next run. A withdrawn session past its recorded end owes nothing, because T3 refuses it already. One whose end is unknown owes its revoke until a revoke by its pairing id covers it, however old.

A revoke can match the session and still fail: its request times out, is refused, or leaves an unreadable reply. Such a revoke fails as `conn.revocation_failed`, and the pairing stays withdrawn and owed. A revoke ends as `conn.revocation_unmatched` only when every revoke request answered, or when its inventory lookup found nothing to revoke. That code settles a held pairing that the revoke named alone.

### Managed grant revocation

When `ORBIT_CONN_MANAGED_TARGETS=true` (default `false`; returns `404 conn.managed_disabled` while off), Conn enforces revision-fenced revocation of target grants using `conn_svc_` and `conn_mt_` credentials enrolled via `php artisan conn:managed-target:enrol`. Targets poll or receive grant revisions, acknowledge revocation leases, and reject stale tokens (`conn.managed_*` error codes).

Managed realtime discovery includes `nats_url`, repeated as `relay_url` for `conn-server 0.6.6`, when the Gateway offers [JetStream replay](/reference/events#jetstream-replay). The target uses its registered environment ID, existing service credential and current generation to read revocations. Enrolment accepts the same environment IDs as registration.

## Thread index

`GET /api/v1/conn/threads` lists threads from registered host and container servers that the caller can access. `POST /api/v1/conn/environments/{environment}/threads` records a thread before the next poll; its body is `{thread_id, title}`, and it answers `201` with the row, or `200` when the row existed. A host thread has no `instance_id`; its `project_id` is its Conn filing, or `null` for General. A Project filter matches the host thread's filing or the container's Project. An Instance filter excludes host threads.

The Gateway stores host rows separately so enabling host indexing does not rewrite the existing container index.

While Conn and the Gateway queue are enabled, the scheduler queues a host poll every five seconds. It is the fallback for a push that never came: it adds the threads of a host whose Conn Server does not push. It also keeps each host row's activity and Conn filing current, including a manual move or unfiling in Conn. `ORBIT_CONN_THREAD_INDEX_POLL=true` also enables the separate container poll: `conn:threads:read` runs every minute on the `problems` queue. A failed read keeps that server's last rows and reports the failure in `meta.environments[].read_error`.

### The thread librarian

The librarian files a new top-level General thread on a registered host Conn Server (0.5.2 or later) into an Orbit Project. Its trigger is the push. When a thread gets its first user message, the host Conn Server calls `POST /api/v1/conn/environments/{environment}/threads` with `{thread_id, title}`, authenticated as its Node by its WireGuard address. The Gateway records the row, queues `DiscoverConnThreadJob`, and answers; it does not read the Conn Server inside the request. A call for a container server queues nothing. Once a POST is accepted, a failure to queue the job never changes its response.

The host poll is the fallback: it finds a thread whose push never came once the shell lists a user-authored message. Push and poll apply one rule, and an eligible thread gets one `ClassifyConnThreadJob`, unique per thread:

- it was created at or after the host's cutoff;
- it is top-level, not delegated or archived, and has no Orbit filing;
- its Conn project is the scratch project;
- it has no completed decision.

Only the host's first librarian poll sets its permanent cutoff, the time that poll began. Threads created before it are out of scope. A push that arrives before that poll records its row and gets the same response, but it sets no cutoff and queues no classification.

A thread outside the scratch project is refused once and not read again. A completed decision is never revisited, so a push and a poll, or two pushes, classify a thread at most once. A missing model setting, an unreachable Conn Server, or Conn disabled after the POST makes the push's job do nothing; the poll still finds the thread later.

A push can arrive before its thread or first message is readable. The job then reads the thread again, every 2 seconds, four reads in all, and judges each read on that read's thread. The wait is not a failure: when the message stays unreadable, the thread stays undecided, and a later push or poll classifies it, using its first user message even after more turns.

The model gets only the title (255 characters), the first user-authored message (4,000 characters), and the Orbit Projects visible to the host's Node. Each Project includes its ID, slug, name, and a short description based on its repository or Node.

Set `ANTHROPIC_BASE_URL` to a model endpoint on [Orbit's AI router](/reference/ai-router) reachable from the Gateway, and `ORBIT_MODEL_KEY` to the credential for that endpoint. The job calls `claude-haiku-5-5` at medium effort through the router's Claude subscription pool. It needs no Anthropic API key. Without the model settings, host indexing continues without classification. The Gateway's session on the Conn Server needs `orchestration:read` and `orchestration:operate`.

The thread index exposes the librarian's `classification`: `existing` with a Project ID and a short reason, `new` with a suggested name and slug, or `none`. Only an `existing` answer can change Conn. Already-filed threads and threads manually returned to General are skipped. The Gateway retains the answer across archiving and never creates a Project from a suggestion. It doesn't store the message.

A model outage or invalid answer leaves the thread unfiled. The job has at most three attempts, with retries after 15 seconds and then 60 seconds. On exhaustion the index shows `given_up` with the last `error_code`, and later pushes and polls do not restart the job.

### Thread usage

Conn Server pushes each thread's usage with `POST /api/v1/conn/environments/{environment}/threads/{threadId}/usage` (`conn:thread:usage:record`). It reads the usage back with `GET` on the same path (`conn:thread:usage:show`). Both take the access of `conn:thread:record` and record no Activity.

The body is the snapshot of one thread: `{thread_id, parent_thread_id, root_thread_id, revision, driver, provider_instance_id, model, usage}`. The `usage` object holds `status`, `tokens`, `input_tokens`, `cached_input_tokens`, `cache_creation_tokens`, `output_tokens`, `reasoning_tokens`, `peak_context_tokens`, `model_calls`, `tool_uses`, `turn_count`, `duration_ms`, `cost_usd` and `by_model`. `by_model` is an object keyed by model name holding the same counts and `cost_usd` for each model. `tokens`, `input_tokens`, `cached_input_tokens`, `output_tokens` and `model_calls` are required integers; the other counts and `cost_usd` may be null. `input_tokens` includes `cached_input_tokens`.

A root names itself as `root_thread_id` and has no parent. A child names both. A body whose `thread_id` differs from the path's fails with `conn.thread_usage_thread_mismatch` (422).

The Gateway hashes the submitted body for replay and conflict detection, estimates any missing `cost_usd` at the accepted revision's single Gateway timestamp, and stores the resulting snapshot in `conn_thread_usages`, one row per environment and thread:

- A higher `revision` replaces the row and freezes its stored cost (or `null`) at that revision's Gateway timestamp.
- A lower revision changes nothing and answers `200` with the stored row.
- An identical submitted body again changes nothing and answers `200`, keeping the frozen stored cost (including `null`).
- The same revision with another submitted body fails with `conn.thread_usage_conflict` (409).
- A thread's first snapshot answers `201`.
- `GET` answers `conn.thread_usage_missing` (404) for a thread with no snapshot.

The answer holds the stored row and its `family`. The family has its root, its `revision`, its number of `threads`, and its `usage` total over every stored row with that root. The family revision is the sum of its members' revisions. The total's peak context is the largest member's. Its cost sums each member's stored cost once, ignores zero-usage members, and is `null` when any member with usage has no stored cost.

Every accepted push (higher revision) recomputes the family total from the stored rows, one recompute per root at a time; lower revisions and identical replays return early without recomputing. When a push changes a thread's `root_thread_id`, both affected families are locked and recomputed, clearing an emptied root's Conn-projected usage. Recompute updates the task agent threads on the environment's Node:

- The agent thread of the root takes the family total. A former root whose own row names another root takes its own row.
- The agent thread of a child takes only its own row.
- Within an unchanged family, an agent thread keeps the highest revision it took; a membership move can legitimately lower a former root's family sum.

So children that arrive before their root get counted, and an agent thread that links to its Conn thread after the pushes gets its stored usage immediately without waiting for another push.

An agent thread's `input_tokens` excludes the cache, as [task insights](/reference/tasks#task-insights) read it. A group's insights skip a child's tokens when the root of its family is in the same group, so each token counts once.

### Model prices

When a Conn usage push or a copy turn reports tokens without a provider `cost_usd`, the `conn` extension estimates an API-equivalent USD cost through the `App\Domain\Tasks\ModelCostEstimator` plug-in point. Provider-supplied costs (including `0`) are always kept as sent.

List prices (USD per 1M tokens) live in the append-only, effective-dated `conn_model_prices` table (`model`, `effective_from` stored in UTC, `input`, `cached_input`, `cache_creation`, `output`, `source_url`), unique on `(model, effective_from)` and seeded with the fleet models' list prices. Operators with Gateway access list prices with `GET /api/v1/conn/model-prices` (`conn:model-price:list`, optional `?model=`) and append new effective-dated rows with `POST /api/v1/conn/model-prices` (`conn:model-price:create`; `effective_from` requires an explicit UTC offset, duplicates return `conn.model_price_exists` 409). Existing rows never change.

Each accepted revision takes one Gateway timestamp and prices its token counts against the newest row at or before that timestamp: uncached input is `input_tokens - cached_input_tokens - cache_creation_tokens`, cache reads and writes use their own rates, and reasoning tokens are included in `output_tokens`.

The estimate is then frozen on the stored row: identical replays keep the frozen value (including `null`), and a copy turn at an equal revision never reprices. If any used model has no price in effect, required splits are missing, cache exceeds input, or `conn` is disabled, the estimate is `null` (never `0`). A family sums each member's stored cost once, is `null` if any member with usage has no cost, and ignores zero-usage members.

## Tasks panel

When the `tasks` extension is enabled, Conn reads tasks and detail snapshots via `GET /api/v1/conn/tasks` and `GET /api/v1/conn/tasks/{task}` and stays current through [task realtime events](/reference/events#tasks).

## Threads in an Orbit Project

A General thread is tagged to a Project from the [Project summary](/reference/projects#project-summary) of `GET /api/v1/projects`, which also lists the [generic Projects](/reference/projects#generic-projects) about a reachable Node; Conn keeps no Project registry of its own. Conn lists cloneable Projects via `GET /api/v1/conn/projects` (pass `include_unavailable=1` to see readiness failures across 14 ordered checks), lists branches via `GET /api/v1/conn/projects/{project}/branches`, checks clone feasibility via `GET /api/v1/conn/projects/{project}/instances/check`, and creates a container clone via `POST /api/v1/conn/projects/{project}/instances`.

Clone creation runs stable step names (`clone-container`, `clone-t3`, `clone-session-copy`, `clone-register`) and hands off to `instance.complete`. Inspect workspace git state via `GET /api/v1/conn/instances/{instance}/work`.

### Retry a completion

If `instance.complete` fails after clone creation, `POST /api/v1/conn/instances/{instance}/complete` retries completion on the retained `source_resolved` clone.

### Cancel a create or a completion

`GET /api/v1/conn/operations/{operation}` returns `instance.create`, `instance.complete`, Conn-started `instance.destroy`, and (for the admitting Node) a reservation's `instance.finalize`. `POST /api/v1/conn/operations/{operation}/cancel` requests cancellation of an active clone create or completion Operation (returning HTTP `404` for destroy and finalize).

### Remove an Instance

`POST /api/v1/conn/instances/{instance}/destroy` destroys a user's development clone after verifying no unpushed work would be lost unless forced. The accepted Operation stops the clone’s native Schedules before teardown. If Schedule cleanup fails, the Operation records the error. Retrying its idempotency key returns that same Operation.

### Remove a clone whose create runs

If a user deletes a clone while `instance.create` is still running, Conn cancels the create and schedules destroy once the create settles.

## Reserve a clone

A Conn device can pre-warm a clone while the user types a new thread ([finalize chart](https://github.com/hardimpactdev/orbit/blob/main/docs/cli/instance/finalize.mmd)). `POST /projects/{id}/reservations` with `{}` admits `instance.create` under a `draft-<8 hex>` name and returns HTTP 202 (or 200 for the caller's existing open reservation).

| Field | Meaning |
| --- | --- |
| `id`, `project_id`, `instance_id` | Reservation UUID, Project ID, and reserved clone ID. |
| `state`, `expires_at`, `error_code` | `preparing`, `ready`, `finalizing`, `finalized`, `failed`, `expired`, or `released`; expiry timestamp; failure code. |
| `create_operation_id`, `finalize_operation_id`, `destroy_operation_id` | Associated lifecycle Operation IDs. |
| `environment_id`, `pairing` | Clone T3 server ID from `ready` on, and one-time `IssuedConnPairingData` (`Cache-Control: no-store`, issued by the create or minted after `ready`, read once on `GET /reservations/{id}`). |

Rules:

- One open reservation per device, profile, and Project (max three per device; a fourth releases and destroys the oldest).
- Open reservations expire 10 minutes after creation or last read, destroying the clone and cancelling any open [fleet wait](/reference/development-containers#a-clone-starts-its-fleet).
- Open reservations keep the clone awake (`conn_reservation`). Submitting the thread finalizes the clone's name and branch via `instance.names` and live-reloads Conn Server (`SIGHUP`).

When the Node's agent reports `instance.t3_pairing` in `features`, the reserved clone's engine create issues the reserving device's pairing link in its `t3` step beside the Gateway's sessions so `ready` arrives with it. If omitted or refused, a background job admits `conn.pairing_create` after `ready`.

### Remove a clone whose completion runs

If a user deletes a clone while `instance.complete` is running, Conn admits `instance.destroy` with `after_operation_id` pointing at the completion Operation so destroy waits cleanly and starts immediately when completion ends.

## Durable launches v1

Durable launches (`POST /api/v1/conn/launches`, `GET /api/v1/conn/launches`, `GET /api/v1/conn/launches/{launch}`, `cancel`, `retry`) coordinate waking or creating a container Instance, preparing its T3 server, and delivering the first user message (with `model_selection` capped at 16,384 bytes) under one durable Gateway record.

Launches pin child Operation versions at admission, never lock the parent synchronously from inside a child's terminal transaction, and recover missed settlements inside `ReconcileSwampOperations`. Conflicting scope edits return `409 conn.launch_scope_changed`; retrying or cancelling after handoff commits returns `409 conn.launch_handoff_committed`.

## Push notifications

iOS push notifications for Conn threads that need attention sit behind `orbit.conn.push` (`ORBIT_CONN_PUSH`, off by default). While the switch is off, every push route returns `conn.push_disabled` (404) and `SendConnPushJob` sends nothing.

### Device registration and attention events

An iOS device registers, reads, and removes its token through `PUT /api/v1/conn/me/push-device`, `GET /api/v1/conn/me/push-device?device_id=<uuid>`, and `DELETE /api/v1/conn/me/push-device/{device_id}`. These routes use the same WireGuard peer, `conn` extension, and collection node-access checks as `GET /api/v1/conn/me`. Registrations upsert on `(node_id, device_id)` in `conn_push_devices`. The APNs device token is stored encrypted and never appears in API responses or Activity.

Native Conn Servers report events to `POST /api/v1/conn/environments/{environment}/attention` behind `RequireNodeAccess` and `ConnServerAccess::assert`, with `thread_title` redacted from Activity. Managed (container) Conn Servers report events to `POST /api/v1/conn/managed/attention` behind `RequireConnManagedTargets`, `RequireConnPush`, and `AuthenticateConnManagedTarget`, and record no Activity.

Both attention routes verify that `environment_id` matches the authenticated server and that `thread_id` does not belong to another environment. Each server is limited to 120 events per minute (`conn.attention_rate_limited`, 429). Events are deduplicated by unique ULID `event_id`: a repeat returns 200 as a no-op, and a new event returns 202, stores a row in `conn_attention_events` (pruned after 7 days by `conn:push:prune-events`), and queues `SendConnPushJob`.

### Audience, delivery, and cleanup

`SendConnPushJob` runs on the `tasks` queue ([Gateway queue](/reference/gateway-queue#queues)). At delivery time, `ConnPushDeliverer` drops events older than 1 hour and resolves recipients through `ConnServerAccess` (`NodeAccessAuthorizer`, as `conn:thread:list`), matching profile bindings, per-kind preferences (`approval`, `input`, `turn_finished`, `turn_failed`), and `hide_titles`. It enforces alert rate limits of one alert per thread per 30 seconds per device, and at most 30 alerts per device per hour followed by one summary alert. Background `attention_cleared` pushes bypass alert rate limits.

`HttpApnsClient` sends HTTP/2 requests with ES256 provider JWTs (renewed every 40 minutes) to `api.sandbox.push.apple.com` or `api.push.apple.com` according to each device's `apns_environment`. One `.p8` key serves both hosts. It sends `apns-push-type` (`alert` or `background`), `apns-topic` (`bundle_id`), `apns-priority` (`10` for `approval`/`input`, `5` otherwise), `apns-expiration` (`now + 1h`), and `apns-collapse-id` (SHA-256 of `environment_id:thread_id`), with only `environment_id`, `thread_id`, and `kind` in `userInfo`. Transient `429`/`500`/`503` failures retry with backoff up to 3 tries; `403 ExpiredProviderToken` renews the JWT once; `410 Unregistered`, `400 BadDeviceToken`, and `400 DeviceTokenNotForTopic` delete the device row and record the reason in `conn_push_sends`. Every delivery is recorded in `conn_push_sends` (`event_id`, device row id, APNs status, `apns-id`, and deletion reason) without tokens, JWTs, or titles, and pruned after 7 days.

Device rows are deleted when a Node is removed (`ConnNodeRemoval`), loses its last access edge (`ConnNodeAccessRemoval`), or has its last live pairing revoked (`ConnOperationCompletion`; routine held-session renewals leave a live pairing in place, so devices stay).

### APNs credentials

Store the Apple APNs `.p8` key in Orbit's encrypted Gateway settings with [`orbit conn:push-credentials:set`](/cli/conn/push-credentials-set) (or `php artisan conn:push-credentials:set --key-id <id> --team-id <id>` on the Gateway; key read from stdin) or `PUT /api/v1/conn/push-credentials` (Gateway access, `private_key` redacted from Activity). [`orbit conn:push-credentials:show`](/cli/conn/push-credentials-show), `php artisan conn:push-credentials:show`, and `GET /api/v1/conn/push-credentials` return only `configured`, `key_id`, and `team_id`.

## API

All Conn endpoints live under `/api/v1/conn` and are summarized below:

| Route | Purpose |
| --- | --- |
| `GET /me`, `PUT /me/profile` | Caller identity, profile binding, and profile event key |
| `PUT/GET /me/push-device`, `DELETE /me/push-device/{device}` | iOS push device registration, lookup, and removal (behind `ORBIT_CONN_PUSH`) |
| `GET /realtime` | NATS WebSocket endpoint discovery (`data.nats_url`, nullable) for `PROFILE_NOTICES` |
| `GET/PUT /profiles/{profile}/panels`, `DELETE /profiles/{profile}/panels/{panel_id}` | List, upsert or remove [profile panels](#panels) |
| `GET/POST /profiles`, `GET/PUT/PATCH /profiles/{profile}/settings` | Profile creation, listing, and settings document management |
| `GET/POST /environments`, `DELETE /environments/{env}` | T3 server listing, registration, and idempotent host-server unregistration (`conn.environment_is_instance` 409 for container servers) |
| `GET/POST /environments/{env}/pairings`, `GET /environments/{env}/pairings/{pairing}`, `POST /environments/{env}/pairings/revoke` | Device pairing creation, lookup, and revocation |
| `GET /environments/{env}/session` | Held session retrieval |
| `GET /threads`, `POST /environments/{env}/threads` | Thread index reads and recording |
| `GET/POST /environments/{env}/threads/{thread}/usage` | [Thread usage](#thread-usage) snapshots and family totals |
| `POST /environments/{env}/attention`, `POST /managed/attention` | Native and managed Conn Server attention event ingestion (behind `ORBIT_CONN_PUSH`) |
| `GET /projects`, `GET /projects/{project}/branches`, `GET /projects/{project}/instances/check`, `POST /projects/{project}/instances` | Project discovery, branch listing, and clone creation |
| `GET /instances/{instance}/work`, `POST /instances/{instance}/{complete,destroy}` | Clone workspace inspection, completion, and removal |
| `GET /operations/{operation}`, `POST /operations/{operation}/cancel` | Conn Operation reads and cancellation |
| `GET/POST /launches`, `GET /launches/{launch}`, `POST /launches/{launch}/{cancel,retry}` | Durable launch lifecycle |
| `GET /tasks`, `GET /tasks/{task}` | Tasks panel reads |
