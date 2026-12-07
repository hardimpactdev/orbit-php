---
title: "Firewall on nftables"
description: "How the Gateway computes a Node's whole firewall policy for Orbit's nftables table, moves a Node from ufw to it, and reads it back live."
covers:
  - apps/gateway-rust/src/{firewall_policy.rs,firewall_policy_tests.rs,firewall_migrate.rs,firewall_migrate_tests.rs}
  - apps/gateway/database/migrations/2027_04_07_000000_add_nftables_firewall_to_nodes.php
  - swamp/proof/batches.yaml
---

Phase 1 moves a Node's firewall from ufw to one nftables table, `inet orbit_firewall`, that the Gateway owns whole. The executor loads and reads it ([The nftables policy](/reference/executor#the-nftables-policy)). Docker's published ports are filtered too, because Docker bypasses ufw.

A Node keeps ufw until `firewall:migrate` moves it. Its backend is recorded on the Node (`nodes.firewall_backend`, `ufw` or `nft`), and the firewall family follows it:

| Backend | `firewall:allow`, `firewall:deny`, `firewall:remove` | The executor action |
| --- | --- | --- |
| `ufw` | One ufw rule | `ufw.ensure_rule` |
| `nft` | The Node's whole policy, computed again | `firewall.policy.apply` |

A Node's report must list the action its backend needs, else `409 firewall.executor_unavailable` with reason `unsupported` ([firewall errors](/cli/firewall#error-codes)).

In phase 1 only nested-fleet Nodes inside the firewall proof batches are migrated, and the Gateway enforces it ([Migration](#migration)). The other ufw writers (Ansible tasks, the agent's `firewall rules` and `firewall route`, the instance crate's `ufw route`) move in PR 2, and ufw is removed in PR 3. Until then, real Nodes stay on ufw.

## The policy

The Gateway computes the policy from committed state, in the transaction that admits the change, under the Node's firewall lock: the role catalog (`NodeFirewallRuleCatalog`) and the Node's firewall rules that are `provisioning` or `active`. One total order, first match wins:

1. **Operator rules**, in `FirewallRuleOrder`: a rule sits above every earlier broader rule it overlaps (one address above a CIDR above anywhere).
2. **Managed pairs**: each managed deny, preceded by the managed allows it guards, such as `orbit:proof-seed` before `orbit:proof-seed-deny`.
3. **Broad managed allows**: every other catalog rule, `orbit:wireguard-members` among them.
4. On the forward hook, the hand-off to Docker's bridges (`docker0`, `br-*`), then the table's policy drop.

An operator rule renders on the input hook. It renders on the forward hook too, by its pre-DNAT tuple, so it also governs a container's published port. Traffic from Docker's own bridges is exempt there (hairpin). A managed allow guards a managed deny when both share the hook, the interface and the destination, their ports overlap, and the allow's source is narrower.

The executor's lockout floor comes before all of it. An operator rule is named `orbit:rule-<id>` in the table; its label stays in the record, so a label change never changes the Node. A rule with protocol `any` and a port renders once for TCP and once for UDP.

The policy carries a generation. The Gateway keeps the last generation and the hash of the policy's content on the Node (`firewall_generation`, `firewall_policy_sha`). A change that leaves the content as it was sends the same generation, and the executor answers 0 changes: the Operation succeeds with `skipped: firewall.rule_exists`. A removal always changes the content, so it never skips on `nft`.

The policy is computed once per Operation and kept in its state, so a resend of the step signs the same policy. The order carries it as a blob in the Node's content store, because a whole policy outgrows an order's 4096 bytes; the blob's digest is its content's, so a resend names the same blob.

A catalog rule the policy cannot express refuses the change with `409 firewall.policy_unrenderable`.

## Migration

`POST /api/v1/nodes/{node}/firewall/migrate` (MCP tool `firewall-migrate`) moves one Linux Node. Its body takes `soak_seconds`, 1 to 86400, default 86400. Only the Rust Gateway serves it. The Node must be on the migration list: in phase 1 that is the nested proof fleet's `WireGuard` network, `10.45.0.0/24`. Any other Node is refused with `409 firewall.migration_not_allowed`, and nothing is recorded. A Node already on `nft` answers a succeeded Operation with `skipped: firewall.backend_nft`.

Admission runs the **complete-diff gate** over the agent's last `ufw` fact. Each live ufw rule (both families of one tuple are one rule) is sorted:

| Class | The rule | What happens |
| --- | --- | --- |
| `catalog` | Its comment is a rule the catalog renders | Rendered from the catalog |
| `row` | It matches a recorded firewall rule | Rendered from the record |
| `floor` | The `WireGuard` port from anywhere, or SSH (TCP 22) on the `WireGuard` interface; nothing else on that interface | The executor's floor holds it |
| `retire` | A catalog allow covers it | Dropped, with its note in the result |
| `adopt` | Another rule Orbit's firewall rules can express: allow or deny, in, no interface, any destination, TCP, UDP or any, a port, a range or any (as `1:65535`) | Recorded as an `active` firewall rule with `origin` `ufw-adopted` and its comment as label |
| `unsupported` | Anything else: an unreadable rule, an Orbit comment the catalog does not render, a deny Orbit can't express, a colliding or single-family `any` rule, or a rule whose order against an overlapping opposite-action rule would change | Refuses the migration |

A deny Orbit can't express has an interface, a destination, a source port or another protocol. The gate refuses the migration for it, because a catalog, recorded or adopted allow comes before the drop policy and could admit the traffic the deny dropped. It also verifies that the rendered nftables order (lockout floor, `FirewallRuleOrder` operator rows, and managed catalog order) preserves the exact effective decision of every live ufw rule across overlapping allows and denies.

Any unsupported rule refuses the migration with `409 firewall.migration_unsupported_rule` and `details.rules`; nothing is recorded and ufw stays the Node's firewall. A Node whose agent never reported ufw is refused with `409 firewall.migration_fact_missing`.

Then the run, each step after the one before:

| Step | Action | What it does |
| --- | --- | --- |
| `docker-forward` | `json.ensure` | Only with Docker: `ip-forward-no-drop` in `/etc/docker/daemon.json`, so a Docker restart keeps the forward policy at accept |
| `boot-unit`, `boot-enable` | `file.ensure`, `systemd.unit.ensure` | `orbit-firewall.service`, after `nftables.service` and before the network, runs `firewall-restore` |
| `shadow` | `firewall.policy.apply` | The policy in shadow mode: it records what it would drop and drops nothing |
| `soak` | `firewall.policy.read` | `soak_seconds` after the shadow policy loaded: the would-drop record |
| `enforce` | `firewall.policy.apply` | Only when the soak recorded no would-drop at all (`firewall.migration_would_drop`): the enforcing policy, pending for 60 s |
| `confirm` | `firewall.policy.confirm` | Only after the Gateway opened a new TCP connection to the Node's SSH over `WireGuard` (`firewall.migration_ssh_unreachable`); without the confirm the executor restores the shadow policy by itself |
| `ufw-off` | `systemd.unit.ensure` | `ufw.service` stopped (ufw flushes its chains and sets their policies to accept) and disabled |
| `flag` | `file.ensure` | `/etc/orbit/firewall-backend` reads `nft`: from here ufw and its writers are refused |

ufw is off before the flag is written. On success the Node's backend is `nft`, and the result names the generation, the adopted rule ids and every sorted rule. A failure leaves the backend `ufw`; the shadow table, if loaded, drops nothing.

The shadow chains run at `filter + 5`, after ufw's chains, so a packet ufw already dropped never reaches them: a would-drop is traffic ufw accepted and the new policy would not. The soak waits on the engine's deadline schedule, so a day's soak holds no worker.

## The live view

On an `nft` Node, `firewall:list --live` reads the agent's `firewall` fact. Its `rules` are the Gateway's rules as the table holds them. The executor reads them back from their expressions and leaves out its floor, its shadow rules, the Docker hand-off and the pre-DNAT twin of an operator rule.

The rules have the shape of the `ufw` fact's rules, so the comparison is the same. An operator rule matches by its name `orbit:rule-<id>` and its tuple, a managed rule by its comment. A rule someone added to the table by hand is `unmanaged`. A recorded rule whose rule is gone is `missing`. A rule with a recorded rule's name and another tuple is `drift`.

Doctor reads the same fact on an `nft` Node:

| Issue | When |
| --- | --- |
| `firewall.table_drift` | The table does not carry the applied policy, or is absent |
| `firewall.policy_rolled_back` | The executor restored the previous policy (a confirm expired, the executor restarted, or the Node rebooted while a policy was pending) |
| `firewall.table_fallback` | The Node booted without its saved policy and runs the lockout floor alone |
| `firewall.legacy_backend_active` | ufw's chains are still loaded beside the table |

## Proof

The firewall cases run on the `nft-*` batches (`swamp/proof/batches.yaml`). Each batch's setup migrates every nested Node through `firewall:migrate` with a 5 s soak. The next batch's fleet reset puts every Node back on ufw, so no other family's job sees an `nft` Node. The proof network's allowance on the nested fleet, the ufw rule `proof-network`, is adopted as an operator rule. A fixture that blocks a port records a deny from the smallest network that holds the probing Nodes, which `FirewallRuleOrder` places above that allowance and below a rule for one of them.

On an `nft` Node a partly applied rule, an interrupted reorder or a rule without a record cannot exist, so those ufw cases have no counterpart. The executor's netns tests prove the atomic batch.
