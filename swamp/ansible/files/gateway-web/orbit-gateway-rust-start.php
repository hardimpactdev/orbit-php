<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RealtimeConnection;
use App\Domain\Broadcasting\RealtimeConnectionData;
use App\Domain\GatewayReleases\GatewayReleaseLayout;
use App\Domain\GitHub\RepositoryReadAccess;
use App\Domain\Instances\InstanceDestroyReplicationSlots;
use App\Domain\Instances\InstanceFolderPlan;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Routes\ContributedPrivateHostnames;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Caddy\Build\CaddyContributions;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Orbit\Extensions\Conn\Domain\ConnInstanceWorkState;
use Symfony\Component\Process\Process;

try {
    $command = $argv[1] ?? '';
    if (! in_array($command, ['serve', 'listener-config', 'engine:worker', 'check-release', 'broadcast-config', 'caddy-contributions', 'dns-contributions', 'node-work-waits', 'agent-instructions-digest', 'refresh-agent-instructions', 'conn-work-state', 'check-replication-slots', 'repository-read'], true)) {
        throw new RuntimeException('Invalid Rust Gateway service command.');
    }

    if ($command === 'serve') {
        // Only the worker boots Laravel. systemd mounts this allowlisted manifest into the listener.
        $manifest = $argv[2] ?? '/run/orbit-gateway-rust-worker/listener.json';
        $environment = json_decode(file_get_contents($manifest), true, flags: JSON_THROW_ON_ERROR);
        $environment += array_intersect_key(getenv(), array_flip(['NOTIFY_SOCKET', 'PATH', 'RUST_LOG', 'SPIKE_TRACE_FAMILY_INGRESS']));
        pcntl_exec('/usr/local/libexec/orbit-gateway-rust', ['serve'], $environment);
        throw new RuntimeException('Gateway Rust listener could not start.');
    }

    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    if ($command === 'conn-work-state') {
        $id = filter_var($argv[2] ?? null, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if (count($argv) !== 3 || $id === false) {
            throw new RuntimeException('An admitted Instance ID is required.');
        }

        $instance = Instance::query()->findOrFail($id);
        echo json_encode($app->make(ConnInstanceWorkState::class)->read($instance), JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'check-replication-slots') {
        $payload = json_decode($argv[2] ?? '', true, flags: JSON_THROW_ON_ERROR);
        if (count($argv) !== 3 || ! is_array($payload)) {
            throw new RuntimeException('A prepared removal database payload is required.');
        }
        try {
            $app->make(InstanceDestroyReplicationSlots::class)->assertNone($payload);
            echo json_encode(['ok' => true], JSON_THROW_ON_ERROR);
        } catch (ResourceOperationException $exception) {
            echo json_encode([
                'ok' => false,
                'status' => $exception->status,
                'error_code' => $exception->errorCode,
                'message' => $exception->getMessage(),
                'details' => $exception->details,
            ], JSON_THROW_ON_ERROR);
        }
        exit(0);
    }

    if ($command === 'repository-read') {
        $project = Project::query()->findOrFail((int) ($argv[2] ?? 0));
        $origin = $project->repositoryUrl();
        $read = $app->make(RepositoryReadAccess::class)->for($origin, $project->source_access);
        echo json_encode(['origin' => $origin, 'source_access' => $project->source_access->value,
            'token' => $read->githubToken()], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'agent-instructions-digest' || $command === 'refresh-agent-instructions') {
        $id = filter_var($argv[2] ?? null, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if (count($argv) !== 3 || $id === false) {
            throw new RuntimeException('An admitted Project ID is required.');
        }

        $project = Project::query()->findOrFail($id);
        if ($command === 'refresh-agent-instructions') {
            RefreshDefaultAgentInstructions::dispatch($project->id)->beforeCommit();
            echo json_encode(['dispatched' => true], JSON_THROW_ON_ERROR);
            exit(0);
        }

        echo json_encode(['digest' => RefreshDefaultAgentInstructions::wanted($project)], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'node-work-waits') {
        $nodes = json_decode($argv[2] ?? '', true, flags: JSON_THROW_ON_ERROR);
        if (count($argv) !== 3 || ! is_array($nodes) || ! array_is_list($nodes)
            || $nodes === [] || array_any($nodes, static fn (mixed $node): bool => ! is_int($node) || $node < 1)) {
            throw new RuntimeException('Admitted Node IDs are required.');
        }

        $waits = array_map(static fn (int $node): array => [
            'node_id' => $node,
            'holders' => NodeWorkAdmission::waitingHolders($node),
        ], $nodes);
        echo json_encode(['waits' => $waits], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'caddy-contributions') {
        $id = filter_var($argv[2] ?? null, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if (count($argv) !== 3 || $id === false) {
            throw new RuntimeException('An admitted Node ID is required.');
        }

        $sites = $app->make(CaddyContributions::class)->sites(Node::query()->findOrFail($id));
        echo json_encode(['node_id' => $id, 'sites' => $sites], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'dns-contributions') {
        $records = [];
        /** @var ContributedPrivateHostnames $source */
        foreach ($app->tagged(ContributedPrivateHostnames::class) as $source) {
            foreach ($source->hostnames() as $name => $address) {
                if ($address !== null) {
                    $records[] = ['name' => (string) $name, 'address' => $address];
                }
            }
        }
        echo json_encode($records, JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'broadcast-config') {
        try {
            $connections = $app->make(RealtimeConnection::class)->all();
            $reverbError = false;
        } catch (Throwable) {
            $connections = [];
            $reverbError = true;
        }
        $destinations = array_map(static fn (RealtimeConnectionData $connection): array => [
            'REVERB_APP_ID' => $connection->appId,
            'REVERB_APP_KEY' => $connection->key,
            'REVERB_APP_SECRET' => $connection->secret,
            'REVERB_SCHEME' => $connection->scheme,
            'REVERB_HOST' => $connection->host,
            'REVERB_PORT' => $connection->port,
            'ca' => $connection->caCertificatePath,
            'address' => $connection->resolveAddress,
        ], $connections);
        echo json_encode([
            'destinations' => $destinations,
            'reverb_error' => $reverbError,
            'nats_seed' => GatewayBus::enabled() ? GatewayBus::realtimeSeed() : null,
        ], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($command === 'check-release' && RustGatewayRouting::enabledFamilies() === []) {
        echo "optional\n";
        exit(0);
    }

    if ($command !== 'listener-config') {
        $signingKey = config('orbit.executor.signing_key');
        if (! is_string($signingKey) || $signingKey === '') {
            fwrite(STDERR, "Gateway Rust needs ORBIT_EXECUTOR_SIGNING_KEY.\n");
            exit(1);
        }
        if (GatewayBus::seed() === '') {
            fwrite(STDERR, "Gateway Rust needs ORBIT_NATS_SEED.\n");
            exit(1);
        }
        if ($command === 'check-release') {
            echo "required\n";
            exit(0);
        }

        $address = GatewayBus::address();
        if ($address === null) {
            fwrite(STDERR, "Gateway Rust needs an active Gateway WireGuard address.\n");
            exit(1);
        }
    }
    $runtime = getenv('RUNTIME_DIRECTORY');
    if ($runtime === false) {
        throw new RuntimeException('Gateway Rust runtime directory is missing.');
    }
    $peer = posix_getpwnam(getenv('ORBIT_RUST_PHP_USER') ?: 'orbit');
    if ($peer === false) {
        throw new RuntimeException('Gateway web worker account is missing.');
    }

    $environment = $command === 'listener-config'
        ? array_intersect_key(getenv(), array_flip([
            'ORBIT_HOME',
            'ORBIT_RUST_CONN_OPERATIONS_SOCKET', 'ORBIT_RUST_RECEIPT_PLANS',
            'ORBIT_CONN_LAUNCH_RECIPIENTS',
            'ORBIT_RUST_NODE_SSH_CONTROL_NODE',
        ]))
        : getenv();
    // Public WebSocket admission receives ciphertext prepared by PHP and runs without the encryption keys.
    unset($environment['APP_KEY'], $environment['APP_PREVIOUS_KEYS'],
        $environment['ORBIT_RUST_BROADCAST_PROJECTOR'], $environment['ORBIT_RUST_BROADCAST_PHP'],
        $environment['ORBIT_SWAMP_RUN_TOKEN'], $environment['ORBIT_SWAMP_READ_TOKEN'],
        $environment['ORBIT_RUST_SWAMP_ENVIRONMENT'], $environment['ORBIT_RUST_CADDY_PROVIDER'],
        $environment['ORBIT_RUST_CADDY_PHP']);
    $environment = array_replace($environment, [
        'DB_DATABASE' => config()->string('database.connections.sqlite.database'),
        'ORBIT_RUST_BUS_ENABLED' => GatewayBus::enabled() ? '1' : '0',
        'ORBIT_ENGINE_KINDS' => implode(',', config()->array('orbit.engine.kinds')),
        'ORBIT_RUST_FAMILIES' => config()->string('orbit.rust_families'),
        'ORBIT_RUST_METRICS_PACKAGE_VERSIONS' => json_encode(config('metrics.rust_package_versions'), JSON_THROW_ON_ERROR),
        'ORBIT_SWAMP_SSH_PUBLIC_KEY' => config()->string('swamp.ssh_public_key'),
        'ORBIT_RUST_ENGINE_SOCKET' => config()->string('orbit.rust_engine_socket'),
        'ORBIT_RUST_PHP_UID' => (string) $peer['uid'],
        'SPIKE_NATIVE_DB' => $runtime.'/native.sqlite',
    ]);
    if (config()->boolean('orbit.rust_direct_broadcast')) {
        $environment['ORBIT_RUST_DIRECT_BROADCAST'] = '1';
    }
    $listenerUser = getenv('ORBIT_RUST_LISTENER_USER');
    if ($listenerUser !== false) {
        $listener = posix_getpwnam($listenerUser);
        if ($listener === false || $listener['uid'] === $peer['uid']) {
            throw new RuntimeException('Gateway listener requires a separate account.');
        }
    }
    if ($command === 'listener-config') {
        if (! isset($listener)) {
            throw new RuntimeException('Gateway listener account is missing.');
        }
        $database = $environment['DB_DATABASE'];
        $engine = $environment['ORBIT_RUST_ENGINE_SOCKET'];
        // The worker pins a WAL connection until it stops. SQLite must share all three inodes.
        foreach (['store' => $database, 'store-wal' => $database.'-wal', 'store-shm' => $database.'-shm',
            'public-engine.sock' => $engine] as $name => $source) {
            (new Process(['/usr/bin/setfacl', '-m', 'u:'.$listener['uid'].':rw', '--', $source]))->mustRun();
            $link = $runtime.'/'.$name;
            if (is_link($link)) {
                unlink($link);
            }
            if (! symlink($source, $link)) {
                throw new RuntimeException('Gateway listener mount source could not be staged.');
            }
        }
        $environment['DB_DATABASE'] = '/run/orbit-gateway-db/gateway.sqlite';
        $environment['ORBIT_RUST_ENGINE_SOCKET'] = $runtime.'/public-engine.sock';
        $environment['ORBIT_RUST_LISTEN_SOCKET'] = config()->string('orbit.rust_socket');
        $environment['SPIKE_NATIVE_DB'] = dirname($environment['ORBIT_RUST_LISTEN_SOCKET']).'/native.sqlite';
        $manifest = $runtime.'/listener.json';
        if (file_put_contents($manifest, json_encode($environment, JSON_THROW_ON_ERROR)) === false
            || ! chmod($manifest, 0644)) {
            throw new RuntimeException('Gateway listener configuration could not be staged.');
        }
        exit(0);
    }
    if ($listenerUser !== false) {
        $environment['ORBIT_RUST_LISTENER_UID'] = (string) $listener['uid'];
    }
    $seedFile = tempnam($runtime, 'nats-');
    if ($seedFile === false || file_put_contents($seedFile, GatewayBus::gatewaySeed(), LOCK_EX) === false
        || ! rename($seedFile, $runtime.'/nats.seed')) {
        throw new RuntimeException('Gateway bus credential could not be staged.');
    }

    $environment = array_replace($environment, [
        'ORBIT_EXECUTOR_SIGNING_KEY' => $signingKey,
        'SPIKE_NATS_URL' => 'nats://'.$address.':'.GatewayBus::port(),
        'SPIKE_NATS_SEED_FILE' => $runtime.'/nats.seed',
    ]);
    if (config()->boolean('orbit.rust_direct_broadcast')) {
        $environment['ORBIT_RUST_BROADCAST_PROJECTOR'] = __FILE__;
        $environment['ORBIT_RUST_BROADCAST_PHP'] = PHP_BINARY;
    }
    $layout = $app->make(GatewayReleaseLayout::class);
    $environment['SPIKE_ANALYTICS_DISABLE_GATEWAY'] = $app->basePath();
    $environment['ORBIT_RUST_CADDY_PROVIDER'] = __FILE__;
    $environment['ORBIT_RUST_CADDY_PHP'] = PHP_BINARY;
    $environment['ORBIT_RUST_SWAMP_ENVIRONMENT'] = $layout->isPlainCheckout()
        ? $layout->applicationPath.'/.env'
        : $layout->environmentPath();
    $environment['ORBIT_SWAMP_ADDRESS'] = config()->string('swamp.address');
    $environment['ORBIT_SWAMP_CA_PATH'] = config()->string('swamp.ca_path');
    $environment['ORBIT_ANALYTICS_PLAUSIBLE_VERSION'] = config()->string('orbit.analytics.plausible_version');
    $environment['ORBIT_RUST_RECEIPT_PLANS'] = implode(',', config()->array('orbit.rust_receipt_plans'));
    $environment['ORBIT_AGENT_DELIVERY'] = config()->string('orbit.agent.delivery');
    $environment['ORBIT_GATEWAY_CHECKOUT'] = config()->string('orbit.gateway_checkout');
    $environment['ORBIT_GATEWAY_WEB'] = config()->string('orbit.gateway_web');
    $environment['ORBIT_WEBSOCKET_PORT'] = (string) config()->integer('orbit.websocket.port', 8081);
    $environment['ORBIT_INSTANCES_MAILPIT_PROCESS'] = (string) config('instances.mailpit.process', '');
    $environment['ORBIT_INSTANCES_MAILPIT_PORT'] = (string) config('instances.mailpit.port', '');
    $environment['ORBIT_GIT_CHECKOUT_PROTOCOLS'] = implode(',', config()->array('orbit.git.checkout_protocols', ['https']));
    $folders = $app->make(CurrentRecipe::class)->currentRecipe()->instances;
    if ($folders !== null) {
        $shifted = InstanceFolderPlan::for($folders, true);
        $unshifted = InstanceFolderPlan::for($folders, false);
        $environment['ORBIT_INSTANCE_RUNTIME_VERSION_SHIFTED'] = $shifted['runtime']['version'];
        $environment['ORBIT_INSTANCE_AGENT_VERSION_SHIFTED'] = $shifted['agent']['version'];
        $environment['ORBIT_INSTANCE_RUNTIME_VERSION_UNSHIFTED'] = $unshifted['runtime']['version'];
        $environment['ORBIT_INSTANCE_AGENT_VERSION_UNSHIFTED'] = $unshifted['agent']['version'];
    }
    if ($command === 'engine:worker') {
        // The worker also serves the private Task cancel writer; PHP's task_cancel.rust_socket defaults to this path.
        $environment['ORBIT_RUST_TASK_CANCEL_SOCKET'] = $runtime.'/task-cancel.sock';
    }
    $environment['APP_KEY'] = config()->string('app.key');
    $environment['APP_PREVIOUS_KEYS'] = implode(',', config()->array('app.previous_keys'));

    pcntl_exec('/usr/local/libexec/orbit-gateway-rust', [$command], $environment);
    throw new RuntimeException('Gateway Rust binary could not be executed.');
} catch (Throwable) {
    // Bootstrap exceptions can include configuration or secret contents.
    fwrite(STDERR, "Gateway Rust service could not load its Gateway configuration or start.\n");
    exit(1);
}
