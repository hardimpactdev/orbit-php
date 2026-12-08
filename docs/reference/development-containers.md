---
title: "Instance containers"
description: "How development Instances and task copies run in unprivileged Incus containers cloned from a Project's default Instance, with networking, ACLs, egress, sleep/wake, and nested fleets."
covers:
  - apps/gateway/app/{Console/Commands/SyncKnownHostsCommand,Infrastructure/Ssh/KnownHostsStore,Infrastructure/Ssh/KnownHostsRepository,Models/ProofSeed,Domain/Proof/ProofSeeds,Models/InstanceRuntime,Actions/Nodes/AllocateInstanceBridgeAction,Domain/Nodes/NodeBridges,Console/Commands/RefreshNestedFleetsCommand,Console/Commands/InstanceIdMapSizeCommand,Console/Commands/InstanceInnerVolumeCommand,Console/Commands/InstancePhpIndexCommand,Domain/Tasks/TaskTurn,Domain/Tasks/TaskTurnProjection}.php
  - apps/gateway/app/Domain/Instances/{InstanceRuntimePowerState,ContainerNodes,InstanceHostIntent,InstanceImage,InstanceFolderPlan,InstanceNotes,InstanceAgentInstructions,InstanceContainer,InstanceEgress,DevelopmentMail,DevelopmentInstanceCreateProjection,ClonePublication,NestedFleetIntent,NestedFleetRefresh,PhpSymbolIndex,PhpSymbolIndexRefresh,IsolatedIdRanges,InstanceOperationAlerts,InstanceModelRoute,InstanceGitHubKey,PublicGitHubReadToken}.php
  - apps/gateway/app/Domain/{InstanceMigration/**,Instances/Environment/DevelopmentCreateEnvironment.php,Instances/Deployment/{ContainerDeployOutcome,DevelopmentDeploySteps}.php}
  - apps/gateway/database/migrations/2027_02_{04_000000_add_seed_commit_to_instance_runtimes,04_000002_add_operation_owner_to_instance_runtimes,05_000001_clear_completed_container_default_projections,05_000002_clear_completed_container_default_projections_by_route_target,25_000000_create_proof_seeds,26_000000_add_ci_bridge_to_nodes,26_000001_release_an_unused_instance_bridge,27_000000_add_seed_sender_id_to_nodes,28_000000_allow_a_proof_copy_clone_on_its_seed_node}.php
  - swamp/{tests/instance_github_token_test.py,ansible/{files/instance-github-token.py,instance-container.yml,instance_php_index.py,instance-container-destroy.yml,instance_node_runtime.py,instance_fleet_shrink.py,instance_fleet_runtime.py,tasks/instance-fleet-runtime.yml,instance_migrate_git.py,tasks/instance-node-runtime.yml,tasks/instance-container-phase.yml,tasks/instance-container-run-phase.yml},scripts/instance_clone{,_guest}.py,ansible/instance_{bridge,network,node_services}.py,extensions/behaviors/operations/instance-dev-command/result.ts,ansible/task-copy-turn.yml,workflows/workflow-operation-{task-copy-turn,instance-php-index}.yaml,extensions/behaviors/operations/task-copy-turn/*}
  - apps/gateway/{config/instances.php,database/migrations/{2027_02_03_000000_create_instance_runtimes,2027_02_11_000001_add_workspace_baseline_to_instance_runtimes,2027_02_12_000000_add_idle_watch_started_at_to_instance_runtimes,2027_02_15_000000_add_t3_port_last_to_nodes,2027_02_16_000000_add_idmap_size_to_instance_runtimes,2027_02_16_000001_add_id_ranges_to_nodes}.php,resources/instances/{notes/**,frankenphp.Caddyfile,workspace-git-read.py,id-map-read.py},app/Infrastructure/Instances/{ContainerWorkspaceRead,NodeIdMapRead}.php,app/Http/{Controllers/Api/InstanceGitHubTokenController,Middleware/RequireInstanceGitHubKey}.php,routes/api/github-token.php,database/migrations/2027_04_01_000000_add_github_key_to_instance_runtimes.php}
  - swamp/ansible/tasks/{instance-host,instance-folder,instance-image,instance-egress,instance-network-check,instance-network-nic-check,instance-network-move,instance-network-move-nic,instance-bridge-rules,instance-bridge-refresh,instance-mail}.yml
  - '{bin/{conn-release-pin,rust-pin},tools/{check_rust_pins,test_ci_rust_pins}.py,apps/gateway/app/{Domain/ConnServer/**,Models/ConnServerNode.php,Http/Requests/Fleet/AdmitConnServerRolloutRequest.php,Infrastructure/MachineSoftware/ConnServerRelease*.php},apps/gateway/resources/machine-software/conn-server-releases.yaml,apps/gateway/database/migrations/{2027_03_25_000000_create_conn_server_nodes_table,2027_03_26_000000_rename_node_8_conn_server_service,2027_03_27_000001_add_conn_server_withdrawal}.php,swamp/{workflows/workflow-operation-fleet-conn-server-rollout.yaml,ansible/{t3_copy_rpc.mjs,conn-server-rollout.yml,files/conn-server-probe.py,tasks/conn-server-*.yml},tests/workflow_conn_server_rollout_test.ts}}'
---

# Instance containers

Every new development Instance and task copy runs inside an unprivileged Incus system container on its `app-dev` Node ([ADR 0250](/decisions/0250-run-instances-and-task-groups-in-incus-containers)). Non-default Instances are ZFS clones of their Project's default Instance seed snapshot, so clones start with dependencies and databases pre-built. Production releases use [Production containers](/reference/production-containers).

## What is built

All development container features are active on `app-dev` and CI proof Nodes. This covers host preparation, egress and ACLs, default creation, seed retakes, two-phase clone creation, forced non-default destroy, checkout migration, sleep and wake (Python helper and Rust executor), task copies, and nested-fleet proof hosts.

## Nodes

`ContainerNodes` qualifies an `app-dev` Node as a container host when its `instance_host` setting is enabled, it is a nested fleet Node, it already hosts a container runtime, or its agent reports `instance_bridge` health.

### Prepare a Node

`app-dev` role convergence (and `ci-runner` on `ciOnly` Nodes) prepares the Incus host:

- Verifies the `orbit-instances` ZFS pool (or creates a btrfs pool on `nested-app-dev`).
- Allocates bridge `orbitinst0` (a `/24` from `10.253.0.0/16` avoiding `orbitci0` and VPN; `.1` gateway, `.2`–`.253` guests, `.254` image builder; `raw.dnsmasq=port=0`).
- Installs bridge ACL `orbitinst0-egress`, NIC ACL `orbitinst0-proxy`, Squid egress proxy on `<gateway>:3128`, the bridge refresh timer (every 15 s under `/var/lib/orbit/instance-bridge/writer.lock`, writing `/var/lib/orbit/instance-bridge/health.json`), and shared folders.
- Installs `/usr/local/libexec/orbit-instance-power` and fast-wake units, and builds the stock (and optional nested-fleet) container images.

### The roles phase bound

A converge bounds its `roles` phase at 900 s. The converge of a Node that runs the container branch above (`InstanceHostIntent::role` names the selected role: `app-dev`, or `ci-runner` on a `ciOnly` Node) sends `intent.roles_seconds: 1800` instead, whether the Node is a nested-fleet Node or any other container host. That phase may rebuild the stock, Instance and nested-fleet images and the runtime folder: a change to the [image packages](#image-packages) makes a new alias, and each build waits about 2 minutes for cloud-init, then about 2 minutes for apt, before it publishes. The workflow takes `roles_seconds` from 900 to 1800 and refuses any other value.

### Admission

### Container-only admission

New development Instances always admit as containers; `instance:register` refuses new host-checkout registrations. Existing host checkouts remain supported until migrated via [`instance:migrate`](/cli/instance/migrate).

### Existing instances

Converging an `app-dev` Node leaves existing host-checkout Instances untouched and skips containers deleted concurrently during a converge walk.

## Records

`InstanceRuntime` stores each container's Incus project (`orbit-instances` or `orbit-instances-nested`), container name (`instance-<id>`), IPv4 address, T3 port (allocated from `3800`–`3999` via `nodes.t3_port_last`), `seed_commit`, `idmap_size`, `power_state`, `idle_watch_started_at`, and `workspace_baseline`.

## Container environment

Each unprivileged container receives 4 CPUs, 4,096 processes, 40 GiB root disk (80 GiB default for nested-fleet defaults via `ORBIT_INSTANCES_NESTED_DEFAULT_ROOT_SIZE`), 8 GiB RAM (12 GiB nested), `hidepid=invisible`, and `user.max_user_namespaces=0` (non-nested).

### Image packages

The container image adds `acl`, `git`, `nftables`, `sudo`, and `bind9-dnsutils` (`dig`, which the Swamp fixtures run, as CI runners have it) to the stock Ubuntu image. It also adds the C toolchain that the [pinned Rust](#the-rust-toolchain) links with: `gcc` (the `cc` that `rustc` calls, and that C build scripts compile with), `libc6-dev` and `binutils` (`InstanceImage::BuildPackages`). It adds no `pkg-config`: the Rust Gateway builds without it. A nested-fleet image adds `wireguard-tools`, `sqlite3`, `zstd`, and `btrfs-progs`. A change to the list is a new image alias that a Node converge builds.

### Isolated ID ranges

`IsolatedIdRanges` assigns each container an isolated block of subordinate UIDs and GIDs on the host (`65,536` IDs for normal containers) so two containers never share host UIDs.

#### The ID map size

Containers that run a nested fleet require larger ID maps (`2,000,000` by default, or `1,165,536` for converted defaults). Adjust a default's map size on the Gateway with `php artisan gateway:instance-idmap-size <id> <2000000|1165536>` (other values refuse with `instance.idmap_size_invalid`).

### Users

Each container has two application accounts:

- `www-data` (`33:33`): Runs FrankenPHP and Instance Processes.
- `agent` (`2750:2750`): Member of `www-data` with passwordless sudo (`/etc/sudoers.d/orbit-agent`), owns `/srv/workspace` (mode `2770`, default ACL `g:www-data:rwX`).

### Shared folders

Incus mounts two recipe folders built on the host read-only into every container (`/opt/orbit-runtime` and `/opt/orbit-agent`, idmapped on real hosts and `shift=false` on third-level fleet Nodes).

#### Fetching the pinned artifacts

The host downloads each part with `curl` through the `orbit_artifact` module, verifies the part's pinned digest, and publishes the file only when it matches. A download that fails in transport keeps the bytes it had, beside the destination and for that URL and that pin alone, and the fetch task retries through the tool's own keywords: three more attempts, five seconds apart (`retries`, `delay` and `until`). Each attempt asks `curl` to continue (`--continue-at -`), so a dropped connection costs only what it had not yet fetched. A transfer that moves less than 10 KB/s for a minute counts as stalled and ends the same way.

Only a failure that can pass is retried. The module reports `retryable` for a transport failure such as DNS, a refused or dropped connection or a timeout, and for an HTTP 408, 429 or 5xx. Curl's HTTP/2 stream and framing errors (92 and 16) count too: downloads from GitHub and its CDNs can end with them mid-transfer.

A 404, a wrong digest, a full disk, a download over the size limit or any other error stops the part at once. Its partial file goes with it. A server that cannot resume loses its partial file and starts the next attempt from nothing. A partial file belongs to one pin. A destination named for the tool, as the Tool Manager's are, never resumes a new pin onto the bytes of an old one. The partial files of other pins and URLs go before a fetch starts.

A part may name `mirrors`, HTTPS URLs for the same bytes that the host tries before the pin's own URL. A mirror that fails in transport falls through to the next URL within the run, and another URL never resumes a partial file. A wrong digest stops the part, from any URL, so a mirror is trusted with nothing.

The time of a part is one budget. The part's `max_seconds`, from 120 to 1600 and 600 when it sets none, covers all its attempts, URLs and delays. The task gives each of its four runs a quarter, and the candidates of a run share that quarter. A mirror leaves the pin 35 seconds of the run, so a mirror that fails or hangs never takes the pin's attempt. A run too short for both, under 65 seconds, tries only the pin. A candidate with less than 30 seconds left is not tried.

All parts share the time left in the phase. The phase's playbook notes the phase's end on the host's clock when the phase starts: the roles phase's `roles_seconds` (1,800 on an Instance host) in a converge, and the 900 seconds of the node step in a role add. Every fetch ends 300 seconds before that end, which the unpacking, the installers and the rest of the phase keep.

A run takes no more than the fetch time left, none starts with less than 30 seconds, and a failure that leaves less than that is not retried. A cached part needs no time, so a host that fetched a part once never spends it again. The Rust release, 211 MB, has 1600: four runs of 400 seconds, so a resumed run is not cut where the first was, while the phase still has the time.

A download is never over 512 MiB, however many runs resume it. Curl is allowed what is left of the limit, and a file that grew past it goes. A failed fetch names every URL, curl's exit code and curl's own message, such as `All artifact candidates failed in transport: https://...: curl exit 18: curl: (18) transfer closed with 100 bytes remaining to read`, and for an error that is no transport failure, the URL, the code and the message. The Tool Manager's fetches share the module and its partial files, and retry only where their task sets the keywords.

### The pinned shape tools

The shared folders supply pinned static PHP, Composer, Vite+, Node.js, pnpm, Bun, ripgrep, `laravel-lsp`, `phpactor`, Rust (`rustc`, `cargo`, Clippy, `rustfmt`), `cargo-nextest`, `t3`, `conn-server`, `claude-code`, `codex`, `antigravity`, `chrome-headless-shell`, and `agent-browser` without installing copies inside each container.

#### The Rust toolchain

An agent that starts in a new Instance installs no toolchain. The runtime folder carries the standalone Rust release `1.100.1` (`rustc`, `cargo`, `rustdoc`, `rustfmt`, `cargo-fmt`, `cargo-clippy`, `clippy-driver`, with the `x86_64-unknown-linux-gnu` standard library) and `cargo-nextest` `0.9.105` as the `dev_only` parts `rust` and `cargo-nextest`, so their programs are on every container's `PATH` and an `app-prod` Node's [production runtime folder](/reference/production-containers#the-pinned-runtime) has neither. The release is the standalone `rust-<version>-x86_64-unknown-linux-gnu.tar.xz` from `static.rust-lang.org`, pinned by its SHA-256 at the dated URL of its release, not `rustup`: `rustup` needs a writable home and the network, and the folder is read-only. `rustc` finds its standard library from the real path of its own binary, so the links in `current/bin` work.

The toolchain links with the container's `cc`, from the [image packages](#image-packages). Its Cargo home and `target` folder are the project's own, in a writable place such as `$HOME/.cargo` or the workspace; nothing writes into the runtime folder. Crates download through the [egress proxy](#egress-and-dns).

CI builds with the same compiler. The recipe's pin is the one version: a CI step reads it with `bin/rust-pin rust` (the agent's cache action does), or names it exactly. `tools/check_rust_pins.py`, in the CI policy tests (`tools/test_ci_rust_pins.py`), fails when no CI file selects a toolchain, when a selection is a channel such as `stable`, a loose version or a value it cannot trace, and when an exact version differs from the recipe's.

It reads the agent's cache action and the release workflow, which it parses as YAML job by job. A `dtolnay/rust-toolchain` step there with no `toolchain` input, which floats to `stable`, fails it. So does a step output that no earlier step of the same job writes, under exactly that key, from a strict read of `bin/rust-pin rust`.

The release workflow's `ORBIT_RUST_FALLBACK`, for release commits that predate the reader, must be workflow-level `env` and equal the recipe's pin.

CI that runs `cargo nextest` must install it the same way (`bin/rust-pin cargo-nextest`, or an exact `get.nexte.st/<version>/linux`), and the check fails when it does not. While no CI file runs nextest, the check prints that its pin is not tied yet. To move Rust, change the recipe pin: CI follows it, and a CI file that names its own version changes in the same commit.

#### Parts that ship an installer

A part with an `install` object (`FolderPin::$install`) pins an archive whose programs only its own installer places, as the Rust release's `install.sh` does. `argv` is an argument vector: a program name from the host's `PATH` first, then arguments. `remove` lists the installer's own records to delete afterwards.

Only the scratch folder the installer runs in and the part's folder are for it to write. `{part}`, the part's folder, is the one absolute location an argument may name, and the vector must use it. Every other path in an argument, the value of a `--name=` option included, is relative to the scratch folder. The recipe loader refuses a space, a quote, `..`, an absolute path (`--bindir=/usr/local/bin`), a path attached to a short option (`-C/etc`), another placeholder, or a part that is not a tarball or ZIP.

The loader cannot confine the installer script itself: that is code from the archive, which the pinned SHA-256 vouches for, and it runs with an environment of its own (`env -i`, a minimal `PATH`, `HOME` in the scratch folder).

The host unpacks the archive into a scratch folder under the staging version (`.<version>.stage/.install/<part>`) and runs the vector there. The scratch folder goes before the version is made whole, so what the installer left out, 1.9 GiB for the Rust release, never reaches the shared volume. A part's `bin` paths are relative to the part's folder, so Rust's `rust/bin/cargo` is what `--prefix={part}/rust` wrote. A failing installer fails the run with the staging version unfinished, and `current` stays where it was. The vector and `remove` are part of the folder version's digest.

An installer records where it installed, and the staging path is different in every version. Rust's `install.log` and `manifest-*` files would make each version of the same pin differ byte for byte, and the comparison of the version in use with the new one would restart the Orbit Processes of every running container. So the host deletes each `remove` path (a `*` only in the last segment) and fails when one matches nothing. It then fails the build if any file of the part still holds the staging path, or any link points into it. Two builds of one pin therefore give identical trees.

#### A default that already runs

A Node converge builds the runtime folder, so every container sees the Rust toolchain once its Node converges. The `gcc` packages come with the image, and an image is built once per alias: a default that runs an older alias does not get them. It also refreshes in place and never gets a new image. The runtime folder carries a program for that, `install-build-toolchain`, in the `bin` of development Nodes only (`InstanceFolderPlan::buildToolchain`, built from `InstanceImage::BuildPackages`). Converge the Node, then run it as one development deploy step in that Project, by its absolute path:

```bash
orbit project:dev-deploy-step:create build-toolchain --project=<project-id> --command="/opt/orbit-runtime/current/bin/install-build-toolchain" --timeout=600
```

The program returns at once when every package has the dpkg status `install ok installed`. `dpkg -s` would also pass for a package that a timeout left unpacked or half configured, so the program asks `dpkg-query -W -f='${Status}'`. Otherwise it runs `dpkg --configure -a` to finish any unfinished setup. When that fails, as for an unpacked package that lacks a dependency, it runs `apt-get -f install` and configures again. It then installs with `sudo apt-get`, and fails unless every package is then installed. A deploy step runs as `agent`, whose passwordless sudo is the one root path.

The step is required, so a Node that has not converged (no program, `command not found`) or an install that fails fails the deployment and does not pass silently. It has no `inputs` because the status check is the guard.

The step runs at the default's next deployment (`orbit instance:deploy <default-instance-id>` starts one). The default takes its seed after the deploy steps, and clones are ZFS clones of that seed, so the clones made after that deployment carry the packages. A container made from the new image has them already and the step does nothing.

#### Laravel language server

The recipe pins the official [laravel/lsp](https://github.com/laravel/lsp) PHAR (`laravel-lsp` `0.0.32`) as a part of the runtime folder, so every container, a clone of a Laravel default included, has `laravel-lsp` on its `PATH` with nothing installed per clone. It runs on the container's `php`, the Project's PHP version, and boots the application from its own `vendor/`. No unit starts it: a client starts one server over stdio, as `agent`, when it needs one, and the server loads framework data on demand.

The server takes the folder with `artisan` as its root URI. `laravel-lsp-root [path]`, a program of the same folder, prints that folder. It takes the first of these:

1. The application folder that a Laravel clone's `/etc/orbit/instance` names in `ORBIT_APPLICATION`: the Project root without `public`.
2. The nearest folder at or above `path` with `artisan`. The working folder is the default `path`.
3. The one folder at any depth below `path` with `artisan`, skipping `vendor`, `node_modules`, and `.git`.

It exits `1` when it finds none, or two with nothing to pick one. The Project holds no Orbit setting for it.

#### PHP symbol index

The recipe pins the [Phpactor](https://github.com/phpactor/phpactor) PHAR (`phpactor` `2026.11.22.0`, by SHA-256) as a part of the runtime folder, as it pins `laravel-lsp`. A Laravel default prepares Phpactor's index of its PHP classes before each seed, so a clone's first class lookup reads an index that is already built. The PHP symbol index and the [Laravel language server](#laravel-language-server) keep separate caches: `laravel-lsp` builds no index on disk and loads its framework data on demand.

Only the Project's `default`, of a Laravel source, on a Node whose one app role is an active `app-dev`, gets the work: its container intent has `php_index` (`PhpSymbolIndex`). A clone, a non-Laravel source, a production Instance, an `app-prod` Node, a Node with no app role, such as a CI Node, and an `app-dev` role that is not active get none. The recipe marks `phpactor` and `laravel-lsp` `dev_only`, so an `app-prod` Node's [production runtime folder](/reference/production-containers#the-pinned-runtime) has neither PHAR, their programs or `laravel-lsp-root`.

The `php_index` phase runs right before the `seed` phase: in the create's seed step, and in "Finish the container" of each deployment, after the checkout, the deploy steps (Composer's install and any generated PHP among them) and the `processes` phase. `agent` runs `phpactor index:build` at the application's folder, the one with `artisan` that `laravel-lsp-root` prints, with the deploy steps' environment. Orbit passes Phpactor no setting and writes no file in the Project.

Phpactor finds its index by itself. The folder it is started in, or the root URI its language server gets, is its project root, and its index is `~/.cache/phpactor/index/<folder name>-<first 6 hex of the MD5 of the folder's path>`. A clone has the same home and application path as its default, so a fresh Phpactor in the clone finds the seed's index: `phpactor index:build`, or a language-server session started at `laravel-lsp-root`, reindexes only the files that changed since the seed.

The run is incremental and bounded:

- Phpactor reindexes a PHP file whose ctime is not older than the index's last update. A build on an index that exists reads only what changed, and nothing resets it.
- The run records a fingerprint in `~/.cache/orbit-php-index.json`. It covers the `phpactor` and `php` paths, the folder, and the index's timestamp files.
- A new fingerprint waits in `~/.cache/orbit-php-index.pending.json` until the seed phase has taken the seed that holds the index. After a failed snapshot it stays pending, so the next run builds again and retakes the seed.
- The fingerprint also covers each PHP file and folder below the application's folder, with its ctime and size. `.git` is left out.
- An unchanged fingerprint starts no Phpactor, as at a repeat refresh of the same commit.
- The build runs at `nice -n 19` and `ionice -c 3`, as one Phpactor process, within 600 s (`PhpSymbolIndex::Seconds`).
- The step's bound holds 630 s for the phase: the 600 s and 30 s for the exec. Only an intent with `php_index` adds the 630 s to the run's budget.
- No unit, timer or daemon runs Phpactor. A clone's boot starts nothing.

A build that fails or runs past its bound fails the phase with `instance.php_index_failed`. Its detail names Phpactor's exit code or the bound, with the end of Phpactor's output. The seed is not taken, so the old seed stays, and the run records no fingerprint, so the next deployment builds again. Orbit fails the deployment rather than warn: a seed whose index is missing or half built would hand every clone a lookup that is silently wrong.

A Node whose runtime folder predates Phpactor skips the work rather than fail the run. The intent's `php_index` names that folder (`/opt/orbit-runtime/current`), and the phase skips only when it has neither the `phpactor` part folder nor its `bin/phpactor` link. The phase then starts nothing and records nothing, and the run's result names the reason in `php_index_skipped`. The seed is taken as without an index. A missing `php` always fails, and so does a runtime folder that ships Phpactor whose `bin/phpactor` is missing or not executable, with `instance.php_index_failed`. This is the [rollout window](#prepare-the-index-of-a-running-default) between a release and the Node's converge.

The index needs no Composer install. A default without `vendor/` gets an index of its own source, and a later `composer install` adds the packages at the next build, incrementally.

A legacy host checkout, such as a default that `instance:migrate` has not moved into a container, has no seed and no `php_index` phase. Its clones get no inherited index until it is a container default.

#### Prepare the index of a running default

A deployment is not the way to add the index to a default that already runs. Its `checkout` phase removes every untracked file that Git does not ignore from the default's tree (`instance_default_clean.py`), also at the same commit. `instance.php_index` instead runs only the container's `php_index` and `seed` phases in one play (`PhpSymbolIndexRefresh`, workflow `operation-instance-php-index`). It runs no fetch, checkout, clean, reset or deploy step, so the working tree, its untracked files included, stays as it is. The seed it may retake holds the clones' [agent folder](#agent-instructions), so admission reads the Project's agent instructions before its transaction, which cannot read document bodies.

The intent carries the seed that the Gateway records for clones, `seed_commit`. The `php_index` phase first requires that the container's HEAD is that commit. A default whose HEAD moved past it, as after a deployment that failed after its checkout, is refused with `instance.php_index_seed_moved` before any build or snapshot. Its seed phase would otherwise take `seed-<HEAD>` and delete the seed that clones copy. The next passed deployment moves the HEAD and the seed together.

A commit can also land in the running default during the build. So the seed phase checks again, right before it creates or deletes any snapshot, that the commit it names the seed after is `seed_commit`. Otherwise it fails with `instance.php_index_seed_moved` and changes no snapshot.

The seed phase retakes `seed-<HEAD>` only when the index changed. A second run on an unchanged tree starts no Phpactor and takes no snapshot. The retake stops and starts the default's Processes around the snapshot, as a deployment's seed does. The Operation's budget is 900 s and its step's bound 750 s.

Admission refuses each of these with its code:

- An Instance that gets no index (`instance.php_index_ineligible`): not a Laravel default, or not on an active `app-dev` Node.
- A host checkout with no container (`operation.kind_unavailable`).
- A default with no seed yet or with an unfinished Operation (`instance.lifecycle_busy`).
- A stopped container (`process.target_inactive`): the run never starts one.
- A running default whose HEAD is not its recorded seed (`instance.php_index_seed_moved`), refused by the run before it touches anything.
- A nested-fleet or proof default in the nested Incus project (`instance.php_index_unsupported`). Only its deployment builds its index, with the rules its seed needs.

To prepare the index in existing Laravel defaults:

1. Right after the Gateway release, before any deployment, converge each `app-dev` Node: `orbit node:converge <node>`. Its runtime folder then holds `phpactor`.
2. On the Gateway host, admit the runs: `php artisan instances:php-index <instance-id> [<instance-id>...]`.

Between the release and a Node's converge, the release's intents already carry `php_index` while the Node's runtime folder has no `phpactor`. A Laravel default deployment on that Node passes and takes its seed without an index, and its result has `php_index_skipped`. So does an `instances:php-index` run, which then retakes no seed. Run it again after the converge.

The command prints one JSON line per Instance: `{"instance":<id>,"operation":<id>}` when admitted, or `{"instance":<id>,"skipped":"<code>","reason":"..."}`, and exits `1` when any was skipped. Follow each Operation with `orbit operation:show <id>`. A failed build ends it with `instance.php_index_failed`, and the old seed stays.

### PHP

Containers serve web traffic with FrankenPHP (`orbit-frankenphp.service`, port `8080`) using the shared static PHP build and trusting only the Node's proxy headers.

### Processes

Instance Processes run as `orbit-*` systemd units inside the container ordered after `network.target`.

### Trust

Clone preparation installs the Orbit root CA from `/etc/orbit/agent/ca.pem` into the container's system trust bundle and Chromium's p11-kit NSS store.

### Agent instructions

`InstanceAgentInstructions` renders up to 32 files (32 KiB total) into the agent folder `/home/agent/.config/orbit/agent`, owned by root, with the Project's skills under `.skills` (an empty folder when it has none) ([ADR 0259](/decisions/0259-deliver-per-project-agent-instructions-from-documents)).

The container default holds the folder and the four links of Claude Code and Codex (`~/.claude/CLAUDE.md` and `~/.codex/AGENTS.md` to its `AGENTS.md`, `~/.claude/skills` and `~/.agents/skills` to its `.skills`). Its seed phase places them before the snapshot, and the [seed manifest](#the-seed-manifest) records them. A clone inherits them from the seed: its create carries no folder content and no instruction link, and its prepare writes, rewrites or links no instruction file.

A default's first create and its first migrate place the folder, its skills and the four links before its first seed, as every later seed run does. A seed run leaves an unchanged folder as it is.

A clone is admitted only from a seed that holds the instructions as they render now. The create reads them before its transaction, and admission compares their digest with `seed_agent_digest`. When they differ, the create waits with `instance.default_seed_in_flight` (409) and the refresh is queued at once. Instructions that break a limit admit the last good seed.

`seed_agent_digest` is the digest that the promoted seed's own manifest holds: the seed placement reads the folder and the links into it from disk (`agent_digest` in the [seed manifest](#the-seed-manifest)). The play reads it right before the snapshot and reports it only when that snapshot becomes the seed. A run that promotes no seed records nothing, and a run that started before the current seed was taken never overwrites it.

`RefreshDefaultAgentInstructions` keeps the seed on the current Documents. A Document change or removal, an extension switch, a default's first seed and a sweep every 30 minutes queue it. It compares the digest of the folder and links that the Documents render now with `seed_agent_digest`.

When they differ, it starts the seed refresh: `instance.php_index` with `seed_refresh` (`triggered_by` `agent-instructions`), at the seed's commit. That run never builds the PHP index. It places the clone files, stops the Processes, [retakes the seed](#a-retake-keeps-the-seed) and starts them again; it runs no fetch, checkout, clean or deploy step.

The job checks again a minute later and stops when the digests are equal. A busy default and a store that does not answer wait and try again, for up to six hours per pass.

A failed refresh waits before the next one, and each failure since the seed was last taken doubles the wait, from a minute to an hour. The wait is counted from the refresh operations themselves, so every pass in flight shares it: a refused clone dispatches a pass each time, and a dozen passes start one refresh per wait.

A refresh that failed with `instance.php_index_seed_moved` is not tried again until a seed is taken. The default's HEAD is then a commit whose deployment failed (the automatic deployment's `commit_failed`), and nothing in a refresh moves it. The next passed deployment moves the HEAD and the seed together and places the instructions in the new seed, and a clone is refused with `instance.default_seed_in_flight` until then.

A sleeping default is woken through the wake path (`instance.wake`), and the refresh follows once it runs. A nested-fleet or proof default takes the refresh too: the run asks for the [seed hold](#the-seed-hold) as its deployment does, and seeds the fleet as it is. Instructions that break a limit keep the last good seed. A create admitted before this rule still names the four links; both clone paths skip any link into the agent folder.

The cutover rule: the Gateway release that carries this rule starts only when no `instance.create` or `tasks.start` create work is in flight, with no queued Swamp create and no issued `instance.prepare` order. Such work was packaged with the agent folder and its links. The executor refuses an older order that still names the folder (`instance.prepare_input_invalid`), but a queued Swamp guest would still write it. The release owner's drain gate checks this before each release.

Every link writer keeps a correct link: the seed placement on the default, the Swamp clone and the executor's `instance.prepare` compare the resolved target, so a relative and an absolute form of the same file are equal. They write only a missing or different link, and a failed inspection fails the run instead of counting as a missing link. The manifest records resolved targets.

### The machine name

Each container writes its presented machine name into `/etc/hostname`, `/etc/machine-info`, and `/etc/hosts` (`127.0.1.1`).

## Network, egress, and services

### Network

Every container's `eth0` enforces `security.ipv4_filtering=true`, `security.mac_filtering=true`, the shared `orbitinst0-proxy` NIC ACL, and a per-container `instance-<id>` default-reject ACL. Host-level UFW rules under `orbit:instance-<id>-` expose the container's T3 proxy port over WireGuard and allow attached database servers. Clone creation verifies that UFW saved each forwarding rule before it reports success.

### Private names of the access plan

Container `/etc/hosts` includes private hostnames from the Instance's access plan so local services resolve without exposing VPN DNS inside the container.

### Egress and DNS

Containers have no direct DNS (`raw.dnsmasq=port=0`). All outbound HTTP/HTTPS goes through the Node's Squid egress proxy (`<gateway>:3128`). Host nftables table `orbit_instance_egress` rejects all private/special IPv4, WireGuard, local addresses, and IPv6, admitting only `127.0.0.53:53` (and parent proxy on nested fleet Nodes).

Three files in each container name that proxy: apt's `90orbit-egress`, and `90-orbit-runtime.conf` and `90-orbit-runtime.sh`, the environment of units and of login shells. They come from `InstanceImage::proxyFiles`, with the address of the Node's own Instance bridge. A clone writes them before its first start. A clone made from a seed of another Node, such as a CI Node's copy of the default's seed, so names its own Node's proxy and never the seed's.

The Node converge writes them into every existing container too, running, stopped or frozen. In a running container it also asks the manager what it holds (`systemctl show-environment`), and when that lacks an assignment of the environment file it runs `systemctl daemon-reload`, which makes systemd read `DefaultEnvironment` again. Units that start afterwards take the new environment; a unit that already runs, T3 and its agents among them, keeps its old one until its restart.

A container that was frozen at the write, or whose reload failed, is reloaded by the next converge that finds it running. A stopped container reads the file at its next boot. Apt and login shells read their files at once.

### GitHub read token

Every container on a Node leaves through the Node's one egress address. Composer downloads GitHub dists through `api.github.com`, so anonymous containers would share that address's 60 calls an hour. Each container's Composer uses a token of Orbit's [GitHub App](/reference/github-app) instead. npm and Bun install from their registries and never call `api.github.com`, so they get no token.

#### The GitHub key

A clone's model environment (`~/.config/orbit/model.env`) holds `ORBIT_GITHUB_KEY` and `ORBIT_GITHUB_API`. Clones are every task copy and dev Instance. Each create, clone and migrate of one writes a new key. The key opens only the token route; a task copy's [copy key](#the-copy-key) stays apart. The Gateway keeps only its SHA-256 hash on the runtime, and a destroy deletes it.

#### The token route

`GET /orbit/v1/github/token` on the Node's [model forwarder](/reference/ai-router#orbit-routes-for-task-copies) goes to `/api/v1/github/token`. The route requires the container's key, sent from its own Node's WireGuard address. It allows 12 calls an hour per container.

The answer holds `token` and `expires_at`. The token is an App installation token with only `metadata: read`. Its one repository must be public on GitHub: `ORBIT_GITHUB_PUBLIC_READ_REPOSITORY`, by default `hardimpactdev/orbit`. Such a token reads only public data, at the App's rate limit. Composer's public dists need no `contents` scope. Each request mints its own token, which no other container holds. The Gateway checks the repository's visibility with the token it just minted, never anonymously, and remembers a public repository for an hour. For a private repository it revokes the token and refuses.

#### The refresher

`agent` runs `/usr/local/libexec/orbit-github-token` from `orbit-github-token.timer`, 5 seconds after boot and then every 40 minutes. It asks the token route and sets `github-oauth.github.com` in `agent`'s global Composer `auth.json`, which Composer uses to authenticate GitHub API downloads. The token is never a command argument. Other entries in the file stay.

The refresher writes only inside `agent`'s home, after it resolves every link. It skips a Composer home under the workspace, inside any Git checkout (including when `agent`'s home is itself a checkout or lies inside one), or outside the home, such as one that `COMPOSER_HOME` names, and logs why.

It never overrides a credential of `agent`'s own. Composer ranks `auth.json` above `config.json`, so before every rotation, and again just before it writes, the refresher looks for a `github.com` credential in `config.json` in the global home that Composer names, or in `COMPOSER_AUTH`, which Composer ranks above `auth.json`.

If it finds one, Orbit stands down: it removes only its own entry from `auth.json`, the one whose hash is in its record, records the stand-down and why, and writes no token while that credential is set. If `agent`'s global `auth.json` is a link, Orbit stands down too: it writes no token, removes nothing, and records why.

The refresher's unit sets no `COMPOSER_AUTH` or other Composer setting of its own. A `COMPOSER_AUTH` that `agent` sets only in a shell does not reach the timer's run, and it needs no stand-down: Composer ranks it above `auth.json`, so `agent`'s own Composer runs use it. Otherwise it asks Composer which `github-oauth.github.com` credential Composer would use, from `auth.json` or `config.json`. It writes only when Composer has none, or the credential is one of Orbit's. Just before it writes, it asks Composer again, so a credential that `agent` sets during the fetch wins.

`~/.local/state/orbit/github-token.json` records the SHA-256 hash and expiry of each token the refresher wrote, never the token itself. The record is written first, then the credential; if the record cannot be written, nothing is. A credential whose hash is in the record is Orbit's, so the refresher can still rotate or remove it after an interrupted run or a reboot. The refresher locates the global home directly from `COMPOSER_HOME` or Composer’s Linux home-directory rules. Before running Composer or contacting the token route, it removes its own expired or malformed entry. If the route is unavailable, Composer can still run and download anonymously.

#### Limits

- Only `agent`'s Composer gets the token. Composer that runs as `www-data` or `orbit`, such as a deployment's, stays anonymous.
- A Composer run in the first seconds after boot, before the first refresh, may be anonymous.
- A nested fleet's guests get no token, and their Composer reads GitHub anonymously.
- A Project's default gets no key: it runs no agent, so it has no model environment and no reader of the token.
- A clone created before this release gets its key at its next migrate or recreate. Until then its refresher finds no key and leaves Composer anonymous.

The image and the Node converge write the program and its units, and a seed retake writes them into the seed. A clone gets the units with its boot files, and the program from its seed. A container that was running at the converge starts the timer at its next boot.

### Model access

Containers reach AI models through the Node's [container model forwarder](/reference/ai-router#container-model-forwarder) at `<gateway>:8319`. Inside the container, nftables restricts `:8319` to uid `2750` (`agent`) and `:3773` to uid `0`/`2750`.

#### Antigravity

Antigravity (`agy`) uses the Gemini routes on the model forwarder with `X-Goog-Api-Key` and the placeholder key rendered into the container's settings.

The container's provider instances and its `GOOGLE_GEMINI_BASE_URL` come from the ai-router extension's one client mapping, which agent Nodes share ([Routed agent clients](/reference/ai-router#routed-agent-clients)).

### Agent development servers

Host nftables table `orbit_instance_dev_ports` redirects WireGuard TCP ports `1024`–`65535` (excluding host-bound ports) to Caddy `:444` so developers can reach dev servers running inside containers.

### The own site from inside

Containers reach their own Route from inside via `<gateway>:443` and dev-server band `5173`–`5199` -> `:444` (`instance.dev_band_reserved` protects that band).

### Development mail

Loopback socket proxies on `127.0.0.1:1025` and `127.0.0.1:2525` forward container mail to the Node's Mailpit (`instances.mailpit`, default `mailpit:1025`).

## Container server and T3

### Container server

Projects select `container_server` (`conn` by default, or `t3`; task copies always use `conn`). The core recipe pins the Linux Conn Server tarball, T3, and `chrome-headless-shell`. The Conn launch check uses the contract version reported by the pinned release. `/etc/orbit/instance` gates `t3.service` so default Instances never boot T3.

#### Conn Server pin

The agent folder part `conn-server` in `core.yaml` pins the Linux x64 asset and its SHA-256. Container hosts unpack it into the shared agent folder and link `bin/conn-server` to `conn-server-<X>-linux-x64/conn-server`. Changing this pin changes the container agent folder plan and digest. Changing or removing a host Conn installation does not.

#### Conn Server rollout

`POST /api/v1/fleet/conn-server/rollout` starts `fleet.conn_server_rollout` for Conn Servers running outside containers. It requires `dry_run` and `scope`; `node_ids` is only valid with scope `nodes`. Tool and container convergence cannot trigger this rollout.

In file mode, the active Tool catalog must define the release even for a configured service without a [Tool membership](/reference/tools#host-conn-server-membership). In database mode, a member's desired release governs; for a configured service not yet enrolled, pass `version` or omit it for the release catalog default. The rollout does not enroll those services.

If an explicit `version` disagrees with policy, Orbit refuses with `conn_server.release_conflict`. For earlier releases without a canary gate, all selected Nodes must desire the same release; select Nodes explicitly if their versions differ. An unavailable release returns `conn_server.pin_unavailable`.

The Gateway release ships `conn-server-releases.yaml`, which gives each host release its exact Linux x64 and macOS arm64 asset URLs and SHA-256 checksums. The macOS entry also names the signed `Conn Server.app` bundle and Developer ID team. The app uses the hardened runtime and is not notarized. The host catalog is not an input to container digests.

Each such Node has a `conn_server_nodes` record: `platform` (`mac` or `linux`), `path` (the `.app` bundle, which may start with `~/`, or the Linux `current` link), `service` (the LaunchAgent label or the systemd unit), `port` (of `/health`), `user` (the user that runs it; on a Mac, the SSH user), `canary` and `notify_before_restart`.

Withdrawing the Tool membership excludes the Node from later release rollouts without changing the running service. An explicit Node selection of a withdrawn member is refused. Enrolling the configured service again restores its eligibility.

To retire the withdrawn Linux service, send `{"scope":"nodes","node_ids":[ID],"withdraw":true,"dry_run":true}` to the rollout endpoint. The dry run verifies the configured unit, active release layout, and current health without stopping it. Repeat with `dry_run: false` to notify users of the withdrawal, disable and stop the service, and unlink `current`. No replacement release or download is needed.

Orbit retains the old release and a root-owned recovery record in the installation directory. It attempts to restore the old service and its enablement if stopping or unlinking fails. If the run is interrupted after the record is written, repeat the explicit withdrawal; Orbit verifies the recorded service and completes the stop or unlink without sending another notice.

Repeating a completed withdrawal checks it again. If that check fails, for example because another service answers on the old port, the Node fails with `conn_server.withdraw_failed`, and Orbit leaves the withdrawn service stopped and unlinked.

If the unit is inactive and has no matching recovery record, Orbit refuses with `conn_server.withdraw_recovery_required`. Verify and restore the configured service before trying again.

Withdrawal does not modify a container or uninstall its shared Conn Server. The endpoint refuses Mac service withdrawal; use the service owner's procedure for retiring its LaunchAgent. Restore the configured Linux unit and release before reenrolling a physically withdrawn service.

A Gateway migration changes Node 8's recorded LaunchAgent label from `com.nckrtl.t3-headless` to `com.nckrtl.conn-server`. It leaves other service records and the loaded job itself alone.

A Gateway migration makes Node 1842, the primary `agent` Node, the designated canary in place of Node 45. It clears every other record's `canary` flag and changes no service. It changes nothing when Node 1842 has no record.

A Gateway migration enrolls Node 9 (`beast`), a Linux host, as a non-canary Conn Server: path `/opt/conn-server/current`, unit `conn-server`, port 3773, user `nckrtl`. It changes nothing when Node 9 is missing or already has a record.

Scope `canary` reaches the canary alone. Scope `fleet` reaches the canary first on an ungated release and the eligible followers on a reviewed release. Scope `nodes` reaches one to four IDs in request order; on a reviewed release it can check but not update. An unknown or repeated ID fails validation. Fleet and canary runs require a configured, nonwithdrawn canary (`conn_server.canary_unset`).

##### Reviewed releases and promotion

`bin/conn-release-pin` checks the tagged commit and verifies both published files against their SHA-256 manifests and GitHub asset digests. It updates the host release catalog, the Linux pin in `core.yaml`, the container launch transcript, and the Gateway convergence fixture. It retains prior host releases and does not change `tools.yaml` or any Node's desired version. A repeat verifies the existing pins; older proposals and different bytes under the same version are refused.

A generated host release sets `release_canary: true`. The Gateway release fleet pass starts a dry run only when the designated canary is a Tool member and desires that exact release under the active policy. Otherwise, including when no Node is the designated canary, it proceeds without changing any standalone Conn service. Without a designated, enrolled canary it does not read the Tool catalog, so an unavailable catalog cannot fail the release. A missing, unreadable, or invalid serving host catalog blocks the fleet phase with `conn_server.release_catalog_unavailable`. To start independently of a Gateway release, enroll the canary at the reviewed coordinate and run `scope: canary` with `dry_run: true`, then `dry_run: false`.

The update reads a known thread through the authenticated local CLI before accepting the new service. As the Conn Server user, create `~/.config/orbit/conn-canary.json` with `thread_id` and the absolute `state_dir` containing `server-runtime.json`. The probe compares the authenticated response's thread ID and omits the thread contents.

On Linux, Orbit starts the probe as root, and the probe reads the file and the thread as the Conn Server user, so the Node needs no `acl` package. The probe accepts a recorded origin on loopback or on the unit's `--host` address. Failure holds the release and, after a swap, restores and verifies the prior service. To retry a failed stage, submit its ID in `retry_operation_id`.

A canary update proves the release only if it is newer than the latest canary dry run and that dry run passed. Any later finished run whose own outcome for the canary is a failure also counts as a failed check, whatever its scope or stage, for example a `scope: nodes` dry run. A follower's failure, a `not_reached` canary, or a run cancelled before it ran is no evidence about the canary. An update run that may have reached the canary without reporting it counts as a failure.

After a failed check, neither the canary nor promotion advances, and `scope: canary` returns that failed run. Retry it with its ID in `retry_operation_id`. Once a fresh check passes, `scope: canary` with `dry_run: false` starts a new canary update, and promotion needs that new receipt.

With no follower, a fleet dry run is the canary check, with the same receipt and retry. Repeating a retry request returns the retry it already started, whether it is still running or finished, for the canary check, canary update and promotion alike. A retry ID that does not name the latest finished attempt of the stage being retried is refused with `conn_server.retry_stale`; Orbit never substitutes another receipt.

The fleet dry run checks only enrolled, nonwithdrawn followers whose exact desired version matches the canary's. Run `scope: fleet` with `dry_run: true` to read that result. If the targets or their settings change, rerun the check using its prior ID in `retry_operation_id`. Then promote with `{"scope":"fleet","dry_run":false,"canary_operation_id":<successful canary ID>}`. A changed artifact or canary requires new proof. A different desired pin, a withdrawn membership, and a service without membership are not promoted.

To continue a failed promotion, send its ID as `retry_operation_id` with the same canary receipt. Orbit skips installations already recorded as updated, matching Node, Tool membership, platform, service and path. Changed SSH or notice settings alone do not make an updated installation eligible again. Orbit holds retries when results are incomplete or a changed Node did not roll back; inspect those Nodes before a manual repair.

Replaying an `Idempotency-Key` with identical input returns the first Operation even if a later stage is ready. Use a new key for a new stage or explicit retry; a reused key with different input returns `409 operation.idempotency_conflict`.

The run is one Ansible phase, `conn-server-rollout.yml`, that visits the admitted Nodes one at a time, in the admitted order. A dry run reports each Node even when an earlier check fails. During an update a failure stops the run. A held canary or a hold during promotion also stops it. Later Nodes report `not_reached`.

The phase's deadline, 13,620 s, covers at most four Nodes of 3,380 s each: every Node's worst case, the sum of its task timeouts through a failed start and its rollback, with the health wait bounded by time. So the deadline never cuts a rollback. A run with more Nodes fails before it reaches one (`conn_server.too_many_nodes`).

On a Mac, before staging any files, Orbit runs `launchctl print gui/<uid>/<label>` for the configured LaunchAgent. A missing job fails the Node with `conn_server.service_not_loaded` in both dry runs and rollouts. Orbit keeps the command output out of the logs because it can contain the job's environment.

The phase then checks the release:

1. downloads the zip into a staging folder beside the bundle and checks its SHA-256 (`conn_server.hash_mismatch`);
2. checks `codesign --verify --strict --deep` (`conn_server.signature_invalid`), the selected release's `TeamIdentifier` (`conn_server.team_mismatch`) and bundle id (`conn_server.bundle_mismatch`);
3. reads the running server's version from `/health`, as below (`conn_server.health_unreachable`);
4. compares `codesign -dr -` of the staged and the installed bundle. A difference holds the Node (`held`, `designated_requirement_changed`) and installs nothing, because the TCC grants would reset;
5. stops here in a dry run (`checked`).

Then the swap and the restart. The phase:

6. sends the notice, when the record asks for one;
7. makes a new backup folder for the run. `mkdir` refuses one that exists (`conn_server.backup_exists`).
8. moves the installed bundle into the backup folder, and the staged bundle onto the same path. The TCC grants stay.
9. runs `launchctl kickstart -k gui/<uid>/<label>`, never a start from the SSH session itself;
10. reads a pending `UserNotificationCenter` prompt through System Events in each round of the health wait.
11. clicks **Allow** only on a prompt that names Conn Server and an expected permission. Any other prompt fails the Node (`conn_server.unexpected_prompt`).
12. waits up to about 3 minutes for a valid `/health` response with the selected release's exact version. No round starts after 180 s.

From the move into the backup on, any failure before `/health` answers puts the backup back on the path and kickstarts again. That covers a failed move, a failed or timed-out kickstart or **Allow** click, and a `/health` that never names the version. A move that renamed the bundle and then failed, timed out or lost SSH also starts rollback. The Node stays held when Orbit cannot reconnect and verify recovery. The Node fails with its cause, `conn_server.health_check_failed` when `/health` never names the version, and `rolled_back` is true when a valid response reports the exact preflight version.

Every command has a task timeout, because a pending prompt blocks `open()`. The run never reads or prints a LaunchAgent plist. Before any change, and in a dry run too, a Linux Node checks the layout the flow assumes: the unit's `ExecStart` program is `<current>/conn-server`, and the tarball holds `conn-server-<X>-linux-x64/conn-server`. Any other layout fails the Node with `conn_server.layout_mismatch`, and nothing is installed.

A Linux Node then reads `/health` on the address its unit listens on: `--host=<addr>` or `--host <addr>` in the `ExecStart` argv, or 127.0.0.1 when there is none or it is `0.0.0.0` or `::`. Linux disables proxies and redirects for every health read.

A Mac reads `/health` on 127.0.0.1 with proxies and redirects disabled. A valid Mac response has HTTP status 200, `server: conn-server` and a version string with at least one non-whitespace character. Before any change, including in a dry run, the running server must report its version so a rollback can check it. Linux also requires HTTP 200, `server: conn-server` and a version in this check. Any other answer, or none, fails the Node with `conn_server.health_unreachable`, and nothing is installed or restarted.

A Linux Node makes the `releases` folder beside `current` when it does not exist yet, as on a Node set up before this rollout; a failure to make it is `conn_server.step_failed`. It unpacks the tarball into a new `releases/<X>-<run>` folder, which `mkdir` without `-p` refuses when it exists (`conn_server.backup_exists`). Root owns the release, not the service user, because the Node agent runs only a [root-owned `conn-server`](/reference/executor#the-conn-server-primitives). The Node then moves `current` to it with one rename, restarts the unit and checks `/health` in the same way. Any failure from the relink until `/health` answers points `current` back and restarts again.

`orbit.conn.server_rollout_notice` configures notices for a restart or withdrawal. `ORBIT_CONN_SERVER_ROLLOUT_NOTICE_URL` gets a JSON POST of `node_id`, `version`, and `event`. A restart sends `conn_server.restart` and the replacement version; withdrawal sends `conn_server.withdrawal` and the verified running version. `ORBIT_CONN_SERVER_ROLLOUT_NOTICE_COMMAND` runs on the Swamp worker with the Node ID and version appended to its arguments, followed by `conn_server.withdrawal` for a withdrawal only. With neither set, no notice is sent. A failed notice fails the Node with `conn_server.notice_failed` before anything changes. Orbit keeps the URL, command, and their output out of the logs.

The workflow runs the phase with `-i localhost,`, so `localhost` is an inventory host that would take the ssh connection. The tasks that the phase delegates to the Swamp worker, each Node's result and the notice, therefore set a local connection; a test runs the phase this way, over the ssh connection plugin.

The result names the replacement `version` (null on withdrawal), `dry_run`, and each Node's `outcome` (`updated`, `checked`, `held`, `withdrawn`, `failed` or `not_reached`) with its `reason` when applicable. A failed run keeps its `conn_server.*` code; a run that names none fails with `conn_server.rollout_failed`.

#### Switching an existing T3 container to Conn

An existing container runtime that records `t3` can switch one way to `conn` through [`instance:server:switch`](/cli/instance/server-switch) (`POST /api/v1/instances/{instance}/server-switch`, MCP `instance-server-switch`). Both servers use `/home/agent/.t3/userdata`. On its first start, when `engine.sqlite` is absent beside T3's `statev2.sqlite`, the Conn Server imports every project, thread, message, session, and pairing in one transaction while opening `statev2.sqlite` read-only and leaving it unchanged. No Instance, container, database, or Route is removed or recreated.

**Running container.** Before admitting `instance.server_switch`, the Gateway checks that no agent turn, pending runtime request, held reservation, or active task is running (`instance.container_server_busy`, 409). Right before writing `/etc/systemd/system/t3.service.d/20-orbit-server.conf` and restarting `t3.service`, Swamp re-checks `t3.service` processes with `t3-service-processes.j2` and refuses `instance.container_server_busy` if a terminal or command is active. After the restart, it waits up to 600 seconds for `/.well-known/t3/environment`, because the Conn Server listens only once its import has finished. That takes minutes on a large home.

It then checks that the answer reports the `serverVersion` that `bin/conn-server --version` states, and the Gateway records `container_server = conn` and updates `conn_environments.server_version`. A run can fail after it has written the drop-in (`instance.t3_unready`, `instance.container_server_version_mismatch`). Its result then names `container_server: conn`, and the Gateway records `conn` too, so the record and the unit agree. Nothing restarts the import, and a retry is refused.

**Stopped container.** A stopped container records `container_server = conn` immediately (`switch: deferred`) and writes `20-orbit-server.conf` through the Incus file API before boot on its next [`instance:wake`](/cli/instance/wake). Every wake path that boots writes the recorded drop-in first. The wake reads the container's real state just before the boot, so this covers a stopped container and a frozen one whose silent resume was force-stopped (`restarted_after_resume`). A frozen container that resumes takes the workflow wake path, updates `20-orbit-server.conf`, and restarts `t3.service`.

A wake that applies the switch waits up to 600 seconds for the Conn Server's import before T3's usual 30-second wait (`server_import_seconds`). Every wake of a clone then checks that the reported `serverVersion` matches the recorded server's `--version`. If it does not, the wake fails with `instance.container_server_version_mismatch` and the switch stays pending for the next wake. When the versions match, the Gateway updates `conn_environments.server_version`. Clients keep their URL and pairings.

**Refusals and one-way rule.** A serverless runtime refuses with `instance.container_server_none` (409) and a `conn` runtime refuses with `instance.container_server_already_conn` (409). Trigger `instance_runtimes_container_server_update` allows only `t3` to `conn` and aborts `conn` to `t3` or any change on a serverless runtime. The `projects.container_server` column default is `conn`; existing Project rows keep their stored value.

### T3 registration and pairing

Clone creation starts T3 on its allocated host proxy port, creates the workspace project, registers the server with [Conn](/reference/conn#instance-servers), and returns sealed Gateway and Swamp sessions. On a Conn Server the Gateway session is issued with `--ttl 3650d`, so it is not renewed ([Session lifetimes](/reference/conn#session-lifetimes)). For a [reserved clone](/reference/conn#reserve-a-clone), when the agent supports `instance.t3_pairing`, the engine create's `t3` step also issues and seals the reserving device's pairing link (a refused link never fails the create).

### Threads

Developers interact with a clone's T3 server directly through Conn; task copies run turns via Swamp.

### Conn launch transport

[Durable Conn launches](/reference/conn#durable-launches-v1) wake or create the container, verify T3 readiness, and deliver the initial prompt over the sealed session.

### Swamp drives T3

`operation-task-copy-turn` drives container T3 turns using `swamp/ansible/t3_copy_rpc.mjs`.

The Gateway projects a turn's `usage` onto its agent thread through the shared thread usage mapper. A family snapshot applies only when its revision is strictly higher than the thread's (so equal-revision copy turns never reprice), and five legacy counts still apply on unversioned threads ([task:turn](/cli/task/turn), [Thread usage](/reference/conn#thread-usage)).

#### Idle task copies

A task copy runs Orbit's turns, and its user may also run turns of their own in it. When the Gateway builds a Node converge's input (`InstanceHostIntent`), it names in each copy's `t3_files` entry the runs that no Orbit turn owns any more: `abandoned` (`TaskTurn::abandoned`). Each comes from a `tasks.copy_turn` that ended unsettled, for example by a cancel, a failure or a timeout, and whose Swamp run has a recorded end.

Each is named by identity only, the way the next turn's settle names the run it stops: its T3 thread and the run it recorded. A turn cut before it recorded its run names none, because no identity ties a run in the copy to it. The Conn Server keeps no message ID of Orbit's: `thread send` takes none and makes its own, so a message cannot name the turn either. The list holds no time and is sorted. It changes only when a turn ends that way or a later turn settles it.

The converge's T3 restart ignores an open run only when its thread and run ID are on that list ([Skip a phase whose input did not change](/reference/node-provisioning#skip-a-phase-whose-input-did-not-change)). A run with the same text, or with a new ID on the same thread, is not the turn's run, and it defers.

### Turn model and effort

When creating a thread, the worker forwards the resolved model and its provider options to the copy's server. Antigravity takes its catalog model and a separate `thought_level` option ([Copy turn agents](/reference/tasks#copy-turn-agents)). A provider or model change starts a new role thread on the next turn and keeps the old thread in history. An effort-only change on the same provider and base model continues the existing role thread after reconfiguring its `modelSelection` (`thread.model-selection.set`) before sending the turn.

Before checkout or launch, `task-copy-turn.yml` verifies the provider instance's driver in `settings.json` (`tasks.copy_turn_model_unverified` if unreadable or unknown). Claude and Codex check `model-manifest.json` (plus the Codex probe for uncatalogued Codex models). Because `agy` discovers models dynamically at runtime and T3's static cached `model-manifest.json` omits newer models such as `gemini-4-neon` and `gemini-4-hydrogen`, Antigravity validates the model and effort directly against Orbit's admitted Antigravity model map (`InstanceContainer::AntigravityModels`), failing unoffered models or efforts with `tasks.copy_turn_model_unoffered`.

## Lifecycle

### The default Instance

Each Project has one default container Instance per `app-dev` Node, built from scratch and automatically deployed on each default-branch merge to keep its `seed-<commit>` snapshot current.

#### A retake keeps the seed

Every passing default deploy snapshots `next-<commit>` and atomically promotes it to `seed-<commit>` (retaining `base-<commit>` for nested fleets) so in-flight clones never see a half-written seed.

#### The default keeps a clean tree

Before deploy steps and the seed snapshot, a default deployment removes untracked non-ignored files (keeping `.env` and tracked/ignored files) and records `workspace_cleaned` (`removed_count`, first 20 `removed` names, `left_count`).

#### The seed manifest

Right before snapshotting `seed-<commit>`, the default writes shared clone files (`seed_files`) and records `/etc/orbit/seed-manifest.json` (`files`, `links`, `folders`, `bundles`, `nss`, `units`, `workspace_clean`, `services_digest`). Clone preparation reads the manifest and writes only what differs; task copies skip workspace cleaning when `workspace_clean` is true and the commit matches the seed.

`links` holds the agent instruction links, the two trust links in `/etc/ssl/certs`, and the `sockets.target.wants` links of the mail sockets that mail setup left in the default, read from disk; the seed placement enables no socket.

Clone preparation still renders the trust and mail-socket links, because the copy's trust and mail depend on them. A copy of a seed that holds them as rendered finds them in the manifest and writes nothing. A copy gets them placed only when its seed lacks them or differs, such as a seed taken before them or after the Node's Orbit root or mail changed. The agent folder and its links are only inherited.

The default's runtime records whether its seed is composable, `seed_composable`, when a seed take sets `seed_commit` and `seed_taken_at`. It is true when the run's result reports the manifest (`seed_manifest`) and a converted app account (`app_account_converted`). A result that reports neither leaves it null. Only a composable seed lets a clone run [the composed `instance.create` plan](/reference/gateway-engine#a-plan-inside-a-kind-chosen-per-project).

#### A completion with nothing left

When `instance.create` recorded `services: seed` (matching `services_digest`), [`instance.complete`](/reference/gateway-engine#instancecomplete) can end immediately on the Gateway engine with zero steps and move the clone to `active`. This requires no remaining work on the Node: no SQLite or server database fill, no Valkey ACL user, no deferred Route to publish, no custom Processes, and no nested fleet start. Otherwise completion runs on Swamp.

#### Spare volumes

Nested-fleet defaults keep a spare inner volume ready so `instance.create` can claim it via `copy_volume` while `spare` prepares the next one in parallel.

#### The seed hold

`instance_seed:<default-id>` serializes default seed retakes against CI seed copies (`instance.seed_copy`) without blocking ordinary clone reads.

#### Convert a default

Existing host-checkout defaults move to containers via [`instance:migrate`](/cli/instance/migrate), which preserves local Git state and re-seeds the container default.

### Create

Non-default container creation (`instance.create`) clones the default's `seed-<commit>` snapshot on the default's Node, or on another active `app-dev` Node that holds the default's current [proof seed](#the-seed-on-each-ci-node), sets up ACLs, NICs, T3 proxy, and branch checkout, and hands off to `instance.complete`.

#### The address during the create

`ClonePublication` publishes the clone's Route during `instance.create` when target Nodes are free; otherwise it defers Route publication to `instance.complete` with `route_publication_reason` (`nodes_held`, `share_cap`, `waiter_first`, `node_refused`, or `engine_completion`).

#### The environment of a clone

Clone checkout merges the default seed's `.env` with the Gateway's rendered clone variables, replacing default hostnames and dropping default connection credentials while adding `.env` to `.git/info/exclude`.

#### A clone's Valkey user

Each clone attached to a Valkey Database server receives its own scoped ACL user prefixed `orbit_instance_<id>_*`.

### Complete a clone

`instance.complete` finishes database fills and Route publication (if deferred), then transitions the clone from `source_resolved` to `active`.

### A clone starts its fleet

Nested-fleet clones start their inner fleet and operator tunnel at boot in parallel with `instance.complete` via the lockless [`instance.fleet`](/reference/gateway-engine#instancefleet) Operation, recording `fleet_ready_at`, `fleet_failed_at`, and `fleet_error_code` on the Instance. Destroying or sleeping the clone cancels an open `instance.fleet` wait.

### Workspace work state

The Gateway inspects container Git state (`ContainerWorkspaceRead`, `workspace-git-read.py`) over pinned SSH without running repository code to detect unpushed commits or dirty files before destroy or cancel. A Node that reports `instance.work_read` answers that [signed read](/reference/executor#signed-reads), built from fixed Git calls; for now it wins wherever the Node reports it. A Node without it whose executor reports the catalogue reads of [the workspace read](/reference/gateway-engine#the-workspace-read) answers it as signed reads that the Gateway composes. The answer is the same.

The create-time baseline is still recorded over SSH, before the create's end takes the database writer. A failed create records its copy's `power_state` in the same transaction as its end, so a failed write leaves the end to the engine's retry.

### Destroy

`instance:destroy <id> --yes --force` deletes the container, its `instance-<id>` ACL, UFW `orbit:instance-<id>-` rules, repository mirror (`/var/lib/orbit/instance-repositories/<id>.git`) and its seed staging (`<id>.git.seeding`), power helper files, and Route. Container removal currently requires `--force`; omitting it returns HTTP `409 instance.container_destroy_force_required`.

Destroying an active default container Instance requires the Project ID to be listed in `ORBIT_INSTANCES_DEFAULT_DESTROY_PROJECTS` (`503 operation.kind_unavailable` otherwise) and zero clones copying that default (`409 instance.default_has_copies` otherwise). A retained failed or cancelled default (`reserved` or `source_resolved`) can be destroyed with `--force` without listing the Project once no `instance.create` still holds its lock, including a timed-out create whose run has not settled.

### Migrate a checkout Instance

`instance:migrate` moves an existing host-checkout development Instance into a container while preserving branches, stashes, staging, untracked files, and verified file hashes.

#### Migration symlinks

Migration validates all symlinks before downtime using the same resolver as the final copied tree, refusing unsafe external links.

### Tasks in an Instance container

Task copies run inside standard development containers cloned from the Project's default Instance, using `/srv/workspace` as `agent`.

#### A task copy starts clean

Task copies start from the clean default seed commit with no leftover untracked edits, ensuring reproducible baseline checks.

#### The copy key

Each task copy receives `ORBIT_COPY_KEY` and `ORBIT_COPY_API` so it can call the three exact [Orbit copy routes](/reference/ai-router#orbit-routes-for-task-copies) on the model forwarder (`/orbit/v1/copy/{whoami,pull-request,handoff}`).

### When a play cannot say why it ended

Each run of `instance-container.yml` writes `result.json` in its run folder, and the Gateway reads the failure's code and detail from it. The play's own `rescue` writes it for a failed task. An unreachable Node is no failed task: nothing rescues it, Ansible ends with exit 4, and a swamp step that exits nonzero keeps no output. Before this was handled, the Gateway could say only that the result could not be read.

Every Swamp step that runs the play now runs it through `files/play_record.py`, shipped with the playbooks (`python -I play_record.py -- timeout N ansible-playbook ...`). The command's output and exit code pass through unchanged. After a nonzero exit that left no failure in `result.json`, it writes one. It tells whether the play wrote the file by looking at it before the run and after: another file, or other bytes, is the play's own, however recently the step before wrote the file it replaced.

A failure the play wrote stays. A result without a failure keeps its other fields, such as the phases that passed and the receipts, and the failure goes over its detail. Such a result may come from the step before, or from a phase of this play that passed, as in a `start,probe` run whose `probe` cannot reach the Node.

For exit 4 the code is `instance.host_unavailable` and the detail names the host, the last task and Ansible's own message, such as an SSH banner timeout, whether the message is a plain, quoted or block scalar. For the `timeout` exit 124 it names the last task and the time limit, and for any other exit the failed task's message. A failure that no step rewrote stays as it is. Either the play's own rescue wrote it, and Ansible leaves identical bytes alone, or an always-run step such as `stop` could not reach the Node and must not replace the failure it follows.

After a failed deployment the restore steps run the play again with the deployment's failure in `failed.json`. When one of them fails, the failure keeps its code, detail and receipts, and the step's own text goes under `restore_failure`, as the play's own rescue does for `fleet_resume`: the recorder's text, or the detail of a failure the play wrote itself. "Restore the old seed" puts `failed.json` back only after a success, and "Start on the old seed" keeps `restore_failure` when it adds its receipt, so the file the Gateway reads holds both.

A step that runs another play, or runs without `ORBIT_RUN`, writes nothing, and Ansible itself hides the output of a task with `no_log`. The Gateway redacts the detail again before it records it.

A loaded Node can take longer than Ansible's default of 10 seconds to open an SSH session, which ended a deployment with exit 4. The shipped `ansible.cfg` sets `timeout = 25`, the SSH connect timeout. It stays below 30 seconds, the shortest `timeout` of a step that runs a play, so a Node that does not answer is reported before the step's bound kills the run. The seven play steps of a deployment set `ANSIBLE_TIMEOUT` to 60. Ansible's SSH `retries` stay off: they run a command again when SSH exits 255, which is wrong for a command that is not safe to repeat.

A callback plugin would see more, but a plugin folder in the playbook bundle is code that the converge digest and the phase bundles cannot follow, and they refuse it.

## Sleep and wake

Idle development containers sleep by freezing and reclaiming memory to swap (via either the [Rust executor](/reference/executor#rust-sleep-and-discard) when signed power is enabled or the [Python power helper](/reference/prepared-restore)).

### The Node resumes a frozen container

When a visitor hits a sleeping Instance's Route, Caddy calls `/api/v1/runtime-activations/app-instance/<id>`, which wakes the container via signed executor order or the Node's fast-wake worker before answering.

## Nested fleet

Projects with `nested_fleet` enabled run an isolated three-Node Orbit fleet (`gateway` 4 GiB, `app-dev` 5 GiB, `app-prod` 2 GiB, total 11 GiB inside a 12 GiB outer container) inside Incus project `orbit-instances-nested`.

### The nested-fleet image

`app-dev` and `ciOnly` `ci-runner` converges build a dedicated nested-fleet image with inner Incus support, `wireguard` and `overlay` kernel modules, and `volmode=dev` on ZFS `custom` datasets.

### The inner volume

Each nested-fleet container attaches a dedicated btrfs-on-zvol volume (`inner-<id>`, managed via `php artisan gateway:instance-inner-volume`) for inner Incus storage.

### The fleet step

Deploying a nested-fleet default runs `instance-fleet-*.yml` to verify inner fleet rules, apply the checkout, reconcile Swamp grants, and snapshot `base`.

### Fleet rules

Inner fleet rules write `/etc/orbit/instance-fleet`, egress proxy config (`95orbit-nested-egress`), and Docker/executor proxy drop-ins; drift outside Orbit-owned rules refuses with `instance.container_fleet_drift`.

### Instance host in the fleet

Inside a nested fleet, `nested-app-dev` and `nested-app-prod` use btrfs pools (`orbit-instances`, `orbit-releases`) and route outbound traffic through the parent egress proxy.

### The Club key of the nested Gateway

The nested Gateway's Swamp Club key is delivered during the `start` phase of `Start the container` (or `clone-club-key` on clones) over pipelined stdin directly into `/run` tmpfs inside the container and never touches the host Node's disk.

### A stopped nested-fleet clone starts

Starting a stopped nested-fleet clone (`instance.start`) boots the outer container, verifies fleet rules, and brings up all three inner Nodes and the operator tunnel.

### Reset

Proof batches reset a nested-fleet copy back to its clean `base` snapshot via `proof-fleet-restore`.

### Refresh after a release

After a verified Gateway release settles `fleet: current`, `php artisan gateway:refresh-nested-fleets` refreshes nested-fleet defaults and retakes their seeds across three merged Ansible container steps (`Start the container` running `start` and `probe` in 180 s, `Prepare the container` running `php`, `fleet_start`, `seed`, and `fetch` in 920 s, and `Finish the container` in 4,500 s).

If the `probe` finds the default's checkout already past the release commit, the deploy ends after `Start the container` as a succeeded no-op (`already_newer`, `kept_commit`; [Development defaults](/reference/deployments#development-defaults)). The release publishes the seed only if it matches `kept_commit`, failing seed publication with `instance.release_seed_moved` otherwise.

If an ended deploy still holds the Instance lock because its executor result is unknown (`executor.result_unknown`), the refresh ends failed with `instance.refresh_fenced` (naming `fenced_by`) instead of retrying through the lock.

### What a refresh skips

Refresh compares `orbit:node-converge-digest --base` digests and skips converging inner Nodes whose base inputs did not change.

### The seed on each CI Node

`instance.seed_copy` pushes updated nested-fleet default seeds over WireGuard port `8444` (`incus copy --refresh --mode=push`) to every CI Node offering proof places ([The seed listener](/reference/node-provisioning#the-seed-listener)).

A seed holds the files that name its own Node's Instance bridge address: `/etc/nftables.conf`, apt's egress proxy in `/etc/apt/apt.conf.d/90orbit-egress`, and the runtime environment in `90-orbit-runtime.conf` and `90-orbit-runtime.sh`. So a copy made on another Node than its default's gets these files for its own Node's bridge before its first start: every copy writes the [proxy files](#egress-and-dns), and such a copy also writes the firewall. Without them, apt, the firewall and the units would use the default Node's address, which the copy's Node does not serve.

### The doctor warning

Doctor checks container bridge health (`node.instance_bridge_unhealthy`), host ID maps, and nested-fleet readiness on every container host.
