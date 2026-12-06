---
title: "Read the rollout base inventory"
description: "Collect fixed, read-only evidence before and after a bounded Node base rollout."
covers:
  - apps/gateway/app/{Actions,Domain}/Nodes/*BaseInventory*
  - apps/gateway-rust/src/families/node_tool/{inventory,inventory_receipt}.rs
  - apps/agent/crates/firewall/src/netread.rs
  - apps/gateway/app/Http/Controllers/Api/NodeBaseInventoryController.php
  - swamp/workflows/workflow-operation-node-base-inventory.yaml
  - swamp/extensions/behaviors/operations/node-base-inventory/**
---

# Read the rollout base inventory

Send a bodyless `POST /api/v1/nodes/{node}/base-inventory`, or call the MCP tool `node-base-inventory`, to collect read-only evidence around a bounded Node base rollout. Any query string or request body returns `422 validation.failed`. The endpoint requires an active WireGuard caller with access to the target Node. It returns HTTP `202` with an [Operation](/reference/operations). Use a new `Idempotency-Key` per capture.

## The profile

The Node's active roles choose the profile, in this order:

1. **services:** a `database`, `websocket` or `analytics` role.
2. **router:** a `router` role.
3. **swamp:** a `swamp` role.

A Node with none of these roles returns `422 node.base_inventory_unsupported`. In the production fleet the order keeps Node 4 as router, Node 17 as services and Node 209 as swamp.

The services and router profiles run on the Node's executor. The swamp profile retires with Swamp and returns `409 node.executor_unavailable`.

The router profile reads the common files and units, plus Caddy, the Node worker, Docker, Incus, dnsmasq, systemd-resolved and the Cluster DNS unit. It lists the active PHP-FPM pools, Process units, Incus units, and Orbit's DNS and ingress units. Instead of the services profile's WebSocket and container fields, it answers three digests:

- `wireguard`: the `orbit` device's public key, port and peers, and the link's MTU, state, addresses and routes;
- `firewall`: the whole `nf_tables` ruleset;
- `publication`: the Caddyfile, when its first line says Orbit's Node Caddy build wrote it.

## Refusals

The Gateway refuses a capture it cannot run before it records an Operation:

| Code | When |
| --- | --- |
| `422 node.base_inventory_unsupported` | The Node has none of the profile roles, or it is not an active, managed Linux Node. |
| `503 node.base_inventory_unavailable` | The Node has no recorded agent verifier, or the Gateway has no WebSocket port. |
| `409 node.executor_unavailable` | The profile is swamp, or the Node's executor lacks one of its profile's reads below. Run `orbit node:converge <node> --base`. |

Nothing is recorded for a refusal.

## How it works

<div className="flow-at" data-chart="node/base-inventory"></div>

The Gateway freezes the expected base file digests, the WebSocket port and the backing database and analytics containers. The Rust engine then sends typed, signed point reads to the Node's executor over NATS and builds the receipt from their answers. No program runs on the Node for the capture beyond what each read action does itself.

| Evidence | Read |
| --- | --- |
| Base files: owner, group, mode, type and digest against the intent | `file.read`, with names from `/etc/passwd` and `/etc/group` |
| Platform, kernel, boot id, uptime and kernel policy | `platform.read`, `machine.kernel.read`, `machine.boot.read`, and `file.read` of `/proc` |
| Units, the running agent and executor | `systemd.unit.read` (runtime and restart count), `systemd.unit.executable.read` |
| Active database and analytics services | `systemd.unit.active_list` |
| Packages and the APT cache age | `package.read`, `file.stat` |
| The managed CLI link and releases | `file.read` with `entries` |
| Containers: run, process, restart count and start | `docker.container.read` with `runtime`, and `file.read` of `/proc/<pid>/stat` |
| The WebSocket listener | `http.probe` with `status: "any"` |
| The agent key | `file.private.match`: only a boolean leaves the Node |
| Router: the WireGuard device and link | `wireguard.device.read` and `network.link.read`, over netlink; never a private key |
| Router: the firewall | `nft.ruleset.read`, one digest over netlink ([Router network reads](/reference/executor#router-network-reads)) |
| Router: the Caddy publication | `file.read` of the Caddyfile's first line and its digest |

The agent key matches when the file holds the recorded verifier or, while a rekey is unsettled, its [pending key](/reference/node-agent#the-pending-secret). The verifiers travel encrypted in the Operation's private input and leave it when the capture ends. A missing file, unit or container is reported as `missing`, and a failed read as `read_error`.

The receipt keeps the stock shape, and these observations changed:

- Units report no monotonic start or trigger times.
- A package's `state` is `installed` for any installed package.
- A file digest needs a root-owned plain file; the read does not check the file's link count.
- The agent key match also requires the file to be owned by root with mode `0600`, because `file.private.match` checks owner and mode with the digest.
- The router's `wireguard` and `firewall` digests hash the netlink reads, not the `ip`, `wg` and `nft --json` output.
- A router digest that the Python collector took does not compare with a new one.
- The `firewall` digest leaves out the elements of timeout and dynamic sets, and every counter, so traffic alone never changes it.

Take one capture before admission and one after settlement. Then compare public file digests, kernel policy, service starts, and network or publication digests.

## Read the Doctor evidence

The Operation result includes targeted Doctor and agent liveness evidence with original observation and confirmation timestamps. On host facts, `confirmed_at` uses `root_confirmed_at` and `observed_at` uses the `/` mount sample.

Facts count as fresh (`doctor_fresh_for_capture`) when all hold:

- Observed within 11 minutes (660 seconds) of host capture.
- `agent_state` is `online`.
- `agent_seen_at` and `checked_at` are within `AgentStateView::FreshSeconds` of capture.
- `doctor.unverifiable` is `0`.

Treat missing or unreadable required items as unresolved evidence; the collector performs no host mutations.
