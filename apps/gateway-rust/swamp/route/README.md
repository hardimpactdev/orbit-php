# Paired Route proofs

Each workflow creates separate PHP and Rust Gateway databases, signing keys, NATS stores, network namespaces and target Caddy instances on `nested-gateway`. The requests enter through the ordinary PHP front door. The Route socket selects Rust for the Rust leg, and the proof verifies the recorded engine owner before comparing the terminal result, catalog, and trusted HTTPS response.

Build the Gateway candidate and `orbit-agent` with `CARGO_TARGET_DIR=/home/agent/cargo-target`. Run the [Firewall staging script](../firewall/stage-parity) first to stage the pinned NATS server, migrated schema and Gateway archive. Stage the Route bundle from the checkout and run the workflow in its Swamp repository.

```sh
bash apps/gateway-rust/swamp/route/stage-parity route-proof-59 firewall-proof-59 /home/agent/cargo-target/debug/orbit-agent
incus exec nested-gateway -- runuser -u orbit -- env HOME=/home/orbit SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key \
  bash -c 'cd "$1/repo"; exec swamp workflow run core-route-create-paired --input bundle="$1" --input fixture=route-create-59 --json' _ /home/orbit/route-proof-59
```

Use a fresh bundle name for staging and a fresh fixture name on every run. The other workflows are `core-route-update-paired` and `core-route-destroy-paired`. The update starts from a published primary site. The destroy starts from two published sites, removes the secondary one and checks that the sibling still serves. The final job removes both fixture trees and checks that their process scopes have stopped.

## Manual Caddy publication and web-root retargeting

These workflows use separate Gateway and target namespaces for both legs. The PHP leg runs the stock Swamp workflow with a private worker. The Rust leg starts the private Route listener and the Rust engine. A target for either Rust operation must report `config.caddy_staged_publication`.

```sh
bash apps/gateway-rust/swamp/route/caddy_converge/stage-parity core-cc-example core-rt-example /home/agent/cargo-target/debug/orbit-gateway caddy_converge /home/agent/cargo-target/debug/orbit-agent
incus exec nested-gateway -- runuser -u orbit -- env HOME=/home/orbit SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key \
  bash -c 'cd "$1/repo"; exec swamp workflow run core-route-caddy-converge-paired --timeout 150 --input bundle="$1" --input fixture=ccexample --json' _ /home/orbit/core-cc-example
```

For retargeting, pass `target_set` as the fourth staging argument and run `core-route-target-set-paired` with `--timeout 275`. Use a new bundle name and a new fixture name for each run. These two fixture names accept only lowercase letters and digits. After the run, save sanitized evidence and remove the staged bundle.

## Managed certificate directory ownership

After staging the Route bundle, run the ownership case as `orbit` inside the disposable nested Gateway. Use the same candidate Gateway and agent as the staged bundle.

```sh
bash /home/orbit/route-proof-59/route/create/account-certificate-ownership /home/orbit/route-proof-59 cert-owner-59
```

Pass `php` as the third argument to run the same case through the PHP engine. The case uses the ordinary Route API. It starts with a root-owned account certificate tree, creates a Route, and publishes a second certificate through a hostname update. It verifies both sites over TLS, checks the account files and directory modes, and asks the Agent to create a fresh key and signing request as the managed account.
