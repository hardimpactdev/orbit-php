# Paired offline Node removal proof

Retired. This pair proved the narrow offline-peer path (`RustNodeRemoval`), which node.remove's engine plan replaced. Its nested harness and the stage branch are deleted; the evidence stays as the ledger's record. The proof job `node:remove` (`swamp/proof/node/remove.cases.yaml`) proves node.remove now.

The pair uses two isolated copies of the Gateway database in the disposable nested Gateway. Each copy runs the real WireGuard interface, dnsmasq backend and private DNS listener in its own namespaces. The fleet has one Hub, a departing roleless unpinned peer, and one unrelated peer. The DNS backend serves an authoritative negative answer for the departing name.

Build the Gateway worker and executor from the tested source, then run the paired Swamp workflow with the pinned NATS archive. Hold the host lock for the entire stage command, including setup and teardown.

```sh
NODE_NESTED_PROOF=remove flock -w 60 /srv/workspace/.git/wave12-nested-gateway.lock \
  apps/gateway-rust/swamp/node/worker_known_hosts/nested/stage \
  <source-commit> <orbit-agent> <rust-gateway-worker> <nats-2.15.2-linux-amd64.tar.gz>
```

The pair submits the same keyed HTTP deletion to each Gateway and compares the terminal result, replay, and independent Hub state. The workflow verifies both fixture directories and their process namespaces are gone. The stage script also removes the outer Swamp repository.
