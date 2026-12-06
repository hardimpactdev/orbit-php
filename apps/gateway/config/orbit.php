<?php

declare(strict_types=1);

// A copy turn agent key that is unset or empty keeps its shipped default.
$copyAgent = static function (string $key, string $default): string {
    $value = env($key);

    return is_string($value) && $value !== '' ? $value : $default;
};
$configuredHome = env('ORBIT_HOME');
$userHome = getenv('HOME');
$orbitHome = base_path('.orbit');

if (is_string($userHome) && $userHome !== '') {
    $orbitHome = $userHome.'/.orbit';
}

if (is_string($configuredHome) && $configuredHome !== '') {
    $orbitHome = $configuredHome;
}

// A path relative to the Gateway checkout, or an absolute one.
$gatewayPath = static fn (string $path): string => str_starts_with($path, '/') ? $path : base_path($path);

return [
    'rust_socket' => env('ORBIT_RUST_SOCKET', '/run/orbit-gateway-rust/http.sock'),
    'rust_direct_broadcast' => (bool) env('ORBIT_RUST_DIRECT_BROADCAST', false),
    'rust_families' => env('ORBIT_RUST_FAMILIES', ''),
    'rust_excluded_operations' => env('ORBIT_RUST_EXCLUDED_OPERATIONS', 'ai_router.task_guard,instance.start,node.add,instance.fleet'),
    'rust_held_fleet_reboot' => env('ORBIT_RUST_HELD_FLEET_REBOOT', false),
    // The Rust worker's Caddy capture script (the Rust route.caddy_converge plan reads the same variable). Without it a Node
    // Caddy build runs the native Route publication even when the Route family routes to Rust.
    'rust_caddy_capture' => (string) env('SPIKE_ROUTE_CADDY_CAPTURE', ''),
    'rust_engine_socket' => env('ORBIT_RUST_ENGINE_SOCKET', is_file('/etc/systemd/system/orbit-gateway-rust-worker.service')
        ? '/run/orbit-gateway-rust-worker/engine.sock' : ''),
    'rust_host_control' => (bool) env('ORBIT_RUST_HOST_CONTROL', false),
    'node_converge_bundle' => env('ORBIT_NODE_CONVERGE_BUNDLE'),
    'rust_conn_server_rollout_nodes' => array_values(array_filter(explode(',', (string) env('ORBIT_RUST_CONN_SERVER_ROLLOUT_NODES', '')))),
    'rust_observer_rollout_nodes' => array_values(array_filter(explode(',', (string) env('ORBIT_RUST_OBSERVER_ROLLOUT_NODES', '')))),
    'rust_retained_release_sha' => (string) env('ORBIT_RUST_RETAINED_RELEASE_SHA', ''),
    'rust_fleet_cli_nodes' => array_values(array_filter(explode(',', (string) env('ORBIT_RUST_FLEET_CLI_NODES', '')))),
    'rust_task_turn_recipients' => json_decode((string) env('ORBIT_RUST_TASK_TURN_RECIPIENTS', ''), true) ?? [],
    'rust_task_publish_recipients' => json_decode((string) env('ORBIT_RUST_TASK_PUBLISH_RECIPIENTS', ''), true) ?? [],
    'rust_receipt_plans' => array_values(array_filter(explode(',', (string) env('ORBIT_RUST_RECEIPT_PLANS', '')))),
    'schedule_due_concurrency' => (int) env('ORBIT_SCHEDULE_DUE_CONCURRENCY', 1),
    // The Gateway's Schedule material key (docs/reference/gateway-recovery.md#preserve-a-complete-state-set). A set
    // ORBIT_SCHEDULE_MATERIAL_KEY_FILE wins, so an existing key keeps opening the commands it sealed; otherwise the key lives
    // with the rest of the Gateway's durable state, which release containers share.
    'schedule_material_key_file' => is_string($materialKey = env('ORBIT_SCHEDULE_MATERIAL_KEY_FILE')) && $materialKey !== ''
        ? $materialKey : rtrim($orbitHome, '/').'/gateway.schedule-material-key',
    'schedule_transient_recipients' => env('ORBIT_SCHEDULE_TRANSIENT_RECIPIENTS', '{}'),
    'rust_tool_key_hosts' => array_values(array_filter(explode(',', (string) env('ORBIT_RUST_TOOL_KEY_HOSTS', '')))),
    'rust_cluster_router_unset_socket' => env('ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET', ''),
    'rust_tasks_sync' => (bool) env('ORBIT_RUST_TASKS_SYNC', false),
    'rust_conn_operations_socket' => env('ORBIT_RUST_CONN_OPERATIONS_SOCKET'),
    'rust_analytics_disable_socket' => env('ORBIT_RUST_ANALYTICS_DISABLE_SOCKET', ''),
    'rust_vault_cli' => env('ORBIT_RUST_VAULT_CLI', ''),
    'recipe_snapshot_cache' => env('ORBIT_RECIPE_SNAPSHOT_CACHE'),
    'ssh_mux_directory' => env('ORBIT_GATEWAY_SSH_MUX'),
    // Set by the Gateway release container runtime. A container Gateway decides serving from the host inventory.
    'gateway_container' => (bool) env('ORBIT_GATEWAY_CONTAINER', false),
    // The pinned agent and its command contract (docs/reference/node-agent.md#commands).
    'agent' => [
        'contract' => $gatewayPath((string) env('ORBIT_AGENT_CONTRACT', 'resources/agent/frozen-commands.json')),
        // The release checkout holds the manifest CI wrote with the tested artifacts; it is not tracked in Git.
        'delivery' => $gatewayPath((string) env('ORBIT_AGENT_DELIVERY', '../agent/delivery/manifest.json')),
    ],
    'home' => rtrim(string: $orbitHome, characters: '/'),
    'gateway_checkout' => rtrim(
        string: env(key: 'ORBIT_GATEWAY_CHECKOUT', default: '/home/orbit/orbit/apps/gateway'),
        characters: '/',
    ),
    // The Gateway queue (docs/reference/gateway-queue.md): the slug of a Redis Database connection, and its database index.
    'gateway_queue' => [
        'connection' => (string) env('ORBIT_GATEWAY_QUEUE_CONNECTION', ''),
        'redis_database' => (int) env('ORBIT_GATEWAY_QUEUE_REDIS_DATABASE', 1),
    ],
    // Gateway release limits (docs/reference/gateway-recovery.md#release-layout).
    'gateway_releases' => [
        // The most releases deploy keeps, the current and the previous one included; at least 2, so the way back stays.
        'keep' => (int) env('ORBIT_GATEWAY_RELEASES_KEEP', 3),
        // Automatic releases ship the newest commit of this branch whose check run of this name passed.
        // The repository is the origin of the shared release repository.
        'branch' => env(key: 'ORBIT_GATEWAY_RELEASE_BRANCH', default: 'main'),
        'check' => env(key: 'ORBIT_GATEWAY_RELEASE_CHECK', default: 'Required checks'),
    ],
    'gateway_web' => rtrim(
        string: env(key: 'ORBIT_GATEWAY_WEB', default: '/home/orbit/web'),
        characters: '/',
    ),
    // Where the Gateway finds the CLI release of its own commit (ADR 0202): the public repository whose CI publishes
    // `cli-v0.N.0`, and the Git checkout whose history counts N. The checkout is the running Gateway's own.
    'cli_releases' => [
        'repository' => env(key: 'ORBIT_CLI_RELEASE_REPOSITORY', default: 'https://github.com/hardimpactdev/orbit'),
        'git_directory' => base_path(),
        // The Sigstore trust root that release provenance is verified against. Override it only to recover from a
        // key rotation the committed root does not hold yet (docs/reference/gateway-recovery.md#release-provenance).
        'trusted_root' => trim((string) env('ORBIT_CLI_RELEASE_TRUSTED_ROOT', '')) ?: resource_path('sigstore/trusted_root.json'),
    ],
    // The public repository whose `metadata: read` App token development containers give Composer
    // (docs/reference/development-containers.md#github-read-token). GitHub must report it public, and the App must cover it.
    'github_public_read' => [
        'repository' => env(key: 'ORBIT_GITHUB_PUBLIC_READ_REPOSITORY', default: 'https://github.com/hardimpactdev/orbit'),
    ],
    // PHP-FPM and Caddy end a Gateway request after 600 seconds. The command deadline ends remote
    // work 30 seconds earlier, so a slow command fails with an error and records its Activity.
    'command_timeout' => 570.0,
    // PHP-FPM checks its 600-second request limit on a heartbeat of a third of it, so a Gateway request
    // ends by about 800 seconds. An Activity still `running` at 900
    // seconds belongs to a request that was killed.
    'activity_interrupted_after' => 900,
    // The Gateway's Ed25519 public keys that each executor Node pins in /etc/orbit/executor/gateway.pub (ADR 0266): one, or two
    // during a rotation, base64, comma-separated. `signing_key` is the secret half that signs every order: the base64 64-byte
    // libsodium secret key, readable only by `orbit` (docs/reference/executor.md#rollout). Never log or print it.
    'executor' => [
        'wake_enabled' => (bool) env('ORBIT_EXECUTOR_WAKE_ENABLED', false),
        'power_enabled' => (bool) env('ORBIT_EXECUTOR_POWER_ENABLED', false),
        'public_keys' => array_values(array_filter(array_map(trim(...), explode(',', (string) env('ORBIT_EXECUTOR_PUBLIC_KEYS', ''))))),
        'signing_key' => env('ORBIT_EXECUTOR_SIGNING_KEY'),
        // The shared publish-and-wait budget of a container wake request (ADR 0266 slice 6). Valkey needs hz 100.
        'wait_ms' => (int) env('ORBIT_EXECUTOR_WAIT_MS', 500),
        // A visit to a sleeping Instance is held while it wakes. 30 s covers the 14–19 s resume of a container the old Python path froze.
        'visit_wait_seconds' => (float) env('ORBIT_VISIT_WAKE_WAIT_SECONDS', 30),
    ],

    // The Gateway state machine and its machine bus (ADR 0271; docs/reference/gateway-engine.md).
    'engine' => [
        // The Operation kinds that run on the state machine instead of Swamp; a kind moves as a whole.
        'kinds' => array_values(array_filter(array_map(trim(...), explode(',', (string) env('ORBIT_ENGINE_KINDS', ''))))),
        'nats' => [
            'port' => (int) env('ORBIT_NATS_PORT', 4222),
            'ws_port' => (int) env('ORBIT_NATS_WS_PORT', 4223),
            'ws_cert' => env('ORBIT_NATS_WS_CERT'),
            'ws_key' => env('ORBIT_NATS_WS_KEY'),
            // The account nkey seed (`orbit:engine-keys`): it signs the auth callout's answers, and the Gateway's user derives from it.
            'seed' => env('ORBIT_NATS_SEED'),
        ],
    ],

    'websocket' => [
        'repository' => env(key: 'ORBIT_WEBSOCKET_REPOSITORY', default: 'https://github.com/hardimpactdev/orbit-reverb.git'),
        // Role convergence installs this Gateway release's server, never a moving branch.
        'ref' => '713bceace83d314cbafc707c341e4f8d5e19c3aa',
        'install_path' => env(key: 'ORBIT_WEBSOCKET_INSTALL_PATH', default: '/opt/orbit/websocket'),
        'port' => max(1, (int) env('ORBIT_WEBSOCKET_PORT', 8790)),
    ],
    'analytics' => [
        // The Plausible Community Edition release a new analytics role runs; `analytics:update` pins another.
        'plausible_version' => env(key: 'ORBIT_ANALYTICS_PLAUSIBLE_VERSION', default: '3.2.1'),
    ],
    'git' => [
        // Transports a credentialed development checkout fetch may use. Tests add `file` for local origins.
        'checkout_protocols' => ['https'],
    ],
    'tasks' => [
        // Operator-owned repair trust: github.com owner/repository and positive integer account IDs, as
        // `owner/repo:id,id;owner/repo:id`. Empty disables review feedback. No logins, wildcards, roles, or
        // branch-provided settings. TaskReviewTrust reads it.
        'github_reviewers' => (string) env('ORBIT_TASKS_GITHUB_REVIEWERS', ''),
        // ADR 0203: numeric GitHub account IDs whose pull requests Orbit reviews and merges, per repository, in the
        // same form.
        'pull_request_authors' => (string) env('ORBIT_TASKS_PULL_REQUEST_AUTHORS', ''),
        // Comma-separated GitHub logins requested as reviewers after a task pull request is opened or reused.
        // Unset or empty requests no one. The pull request author is omitted at request time.
        'review_request_logins' => (string) env('ORBIT_TASKS_REVIEW_REQUEST_LOGINS', ''),
        // The Gateway's agent of a new thread in a task copy, per role: the last fallback after the group and the Project
        // (TaskAgent). The provider and the effort pick the copy's T3 provider instance; a role its provider cannot honour is refused.
        'copy_agents' => [
            'implementer' => [
                'provider' => $copyAgent('ORBIT_TASKS_COPY_IMPLEMENTER_PROVIDER', 'claude'),
                'model' => $copyAgent('ORBIT_TASKS_COPY_IMPLEMENTER_MODEL', 'claude-opus-5-5'),
                'effort' => $copyAgent('ORBIT_TASKS_COPY_IMPLEMENTER_EFFORT', 'medium'),
            ],
            'reviewer' => [
                'provider' => $copyAgent('ORBIT_TASKS_COPY_REVIEWER_PROVIDER', 'claude'),
                'model' => $copyAgent('ORBIT_TASKS_COPY_REVIEWER_MODEL', 'claude-opus-5-5'),
                'effort' => $copyAgent('ORBIT_TASKS_COPY_REVIEWER_EFFORT', 'high'),
            ],
        ],
        // A group reserved longer than this returns to todo on the next tick. Keep it well above the slowest workspace provision.
        'reserved_timeout_seconds' => max(60, (int) env('ORBIT_TASKS_RESERVED_TIMEOUT_SECONDS', 3600)),
        // An upper bound on the nested-fleet task copies (docs/cli/task/start.mmd) one Node holds at once, counted at each task start. The
        // Node's real isolated ID ranges decide first (docs/reference/development-containers.md#isolated-id-ranges). Set in the Gateway's .env.
        'copies_max' => max(0, (int) env('ORBIT_TASKS_COPIES_MAX', 1)),
        // Default per-Node cap on tasks in motion across automatic and manual modes when a Node does not set tasks_max (ADR 0276).
        'node_tasks_max' => max(0, (int) env('ORBIT_TASKS_NODE_MAX', 1)),
        // The mode of a task copy's group when neither the group nor its Project sets one: review_before_pr or pr_when_done
        // (docs/reference/tasks.md#task-group-modes). TaskPrMode::gateway() refuses any other value.
        'pr_mode' => (string) (env('ORBIT_TASKS_PR_MODE') ?: 'review_before_pr'),
    ],
    // Release alerts always write Activity and a problem. The signed webhook is skipped unless both values are set.
    'releases' => [
        'alert_webhook_url' => env('ORBIT_RELEASE_ALERT_WEBHOOK_URL'),
        'alert_webhook_secret' => env('ORBIT_RELEASE_ALERT_WEBHOOK_SECRET'),
    ],
    // The outer loop neither counts nor files a listed fingerprint or a source path under a prefix.
    'problems' => [
        'suppressed_fingerprints' => [],
        'suppressed_path_prefixes' => [],
    ],
    'hibernation' => [
        'idle_seconds' => max(1, (int) env('ORBIT_HIBERNATION_IDLE_SECONDS', 3600)),
        'sweep_seconds' => max(60, (int) env('ORBIT_HIBERNATION_SWEEP_SECONDS', 600)),
        'wake_timeout_seconds' => max(5, (int) env('ORBIT_HIBERNATION_WAKE_TIMEOUT_SECONDS', 60)),
        'dependency_idle_seconds' => max(1, (int) env('ORBIT_HIBERNATION_DEPENDENCY_IDLE_SECONDS', 604800)),
        'cold_wake_timeout_seconds' => max(60, (int) env('ORBIT_HIBERNATION_COLD_WAKE_TIMEOUT_SECONDS', 1800)),
        // Which development containers the idle sleep acts on: false (none), without_t3 or true (all). ContainerSleepScope reads it.
        'container_sleep' => env('ORBIT_HIBERNATION_CONTAINER_SLEEP', false),
        // Instance ids the idle sleep never puts to sleep, comma-separated.
        'container_never_sleep' => array_values(array_filter(array_map('intval', explode(',', (string) env('ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP', ''))), static fn (int $id): bool => $id > 0)),
    ],
    // The Conn thread index (docs/reference/conn.md#thread-index): its reads of container T3 servers, the minute poll, the list's
    // read-through and the last read before a sleep, are off until the operator turns them on. The routes and write-through always run.
    'conn' => [
        'thread_index_poll' => (bool) env('ORBIT_CONN_THREAD_INDEX_POLL', false),
        'librarian' => [
            'router_url' => env('ANTHROPIC_BASE_URL'),
            'router_key' => env('ORBIT_MODEL_KEY'),
        ],
        // The held sessions a new clone's server gets for the creating profile's Nodes before their first read
        // (docs/reference/conn.md#held-sessions): off until the operator turns it on. The session handle, renewal and revoke always run.
        'held_session_premint' => (bool) env('ORBIT_CONN_HELD_SESSION_PREMINT', false),
        // The routes of managed grant revocation (docs/reference/conn.md#managed-grant-revocation): off by default. Edge removal
        // records managed revisions for every enrolled target whether this is on or off.
        'managed_targets' => (bool) env('ORBIT_CONN_MANAGED_TARGETS', false),
        // How long notice publication and rotation of one managed target wait for each other before they fail safe.
        'managed_target_lock_wait_seconds' => 10,
        // iOS push notifications for Conn threads that need attention (docs/reference/conn.md#push-notifications): off by default.
        'push' => (bool) env('ORBIT_CONN_PUSH', false),
        // The notice that the Conn Server rollout sends before it restarts a Node whose record asks for one
        // (docs/reference/development-containers.md#conn-server-rollout): a URL that gets a JSON POST, or a command run on the Swamp
        // worker with the Node id and the version as its last arguments. Neither is set by default, so no notice is sent.
        'server_rollout_notice' => [
            'url' => env('ORBIT_CONN_SERVER_ROLLOUT_NOTICE_URL') ?: null,
            'command' => ($command = (string) env('ORBIT_CONN_SERVER_ROLLOUT_NOTICE_COMMAND', '')) === '' ? null : array_values(array_filter(explode(' ', $command), static fn (string $word): bool => $word !== '')),
        ],
    ],
];
