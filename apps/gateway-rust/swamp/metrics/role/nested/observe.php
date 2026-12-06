<?php

declare(strict_types=1);

use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Nodes\RoleName;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Http\Client\Response;
use Illuminate\Process\Exceptions\ProcessTimedOutException;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Process;

const VOLUMES = ['orbit-metrics-prometheus-data', 'orbit-metrics-grafana-data'];
const CONTAINERS = ['orbit-metrics-prometheus', 'orbit-metrics-grafana'];

function requireObservation(bool $matches, string $check): void
{
    if (! $matches) {
        fwrite(STDERR, "metrics fixture: {$check}\n");
        exit(1);
    }
}

function gateway(string $path, string $method = 'GET', array $input = [], ?string $key = null): Response
{
    $request = Http::acceptJson()->withoutRedirecting()->timeout(6)
        ->withOptions(['verify' => getenv('ORBIT_HOME').'/ca/root.pem', 'proxy' => '']);
    if ($key !== null) {
        $request = $request->withHeader('Idempotency-Key', $key)->withBody(json_encode($input, JSON_THROW_ON_ERROR), 'application/json');
    }

    return $request->send($method, 'https://gateway.orbit/api/v1/'.$path);
}

function stockSwampStatus(string $base): array
{
    $connected = false;
    $client = StreamWebSocketClient::forSwamp();
    try {
        $client->connect(new WebSocketEndpoint(config('swamp.address'), 443, 'swamp.orbit', '/',
            config('swamp.ca_path'), config('swamp.run_token')), 5);
        $connected = true;
    } catch (Throwable) {
        // Keep the terminal proof independent of the supplemental observation.
    } finally {
        $client->close();
    }

    $command = ['/usr/bin/setpriv', '--reuid=orbit', '--regid=orbit', '--init-groups', '--',
        '/usr/bin/env', 'HOME=/home/orbit', 'USER=orbit', 'LOGNAME=orbit', 'swamp'];
    $diagnostics = ['authenticated_tls_upgrade' => $connected];
    foreach ([
        'disable_workflow_visible_to_run_principal' => ['workflow', 'search', 'operation-metrics-disable', 'user-run', 'operation-metrics-disable'],
        'worker_registered' => ['worker', 'list', 'serve-driver', 'swamp'],
    ] as $check => $args) {
        $expected = array_pop($args);
        $principal = array_pop($args);
        try {
            $result = Process::timeout(8)->run([...$command, ...$args, '--server', 'ws://127.0.0.1:9418',
                '--token-file', "$base/$principal.token", '--json']);
            $diagnostics[$check] = $result->successful() && str_contains($result->output(), $expected);
        } catch (ProcessTimedOutException) {
            $diagnostics[$check] = false;
        }
    }

    return $diagnostics;
}

function follow(string $kind, int $node, string $owner, object $app): array
{
    $start = hrtime(true);
    $method = $kind === 'enable' ? 'POST' : 'DELETE';
    $input = $kind === 'enable' ? ['node_id' => $node] : ['force' => true, 'purge_data' => false];
    $key = 'metrics-role-proof-'.$kind;
    $first = gateway('metrics', $method, $input, $key);
    $id = $first->json('data.id');
    if ($first->status() !== 202) {
        $code = $first->json('error.code');
        if (is_string($code) && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $code)) {
            fwrite(STDERR, 'metrics fixture: admission-'.$code.PHP_EOL);
        }
    }
    requireObservation($first->status() === 202 && is_int($id), "$kind-ordinary-admission");
    $operation = Operation::query()->findOrFail($id);
    requireObservation(($operation->state['engine']['owner'] ?? null) === ($owner === 'rust' ? 'rust' : null), "$kind-worker-owner");
    $deadline = hrtime(true) + 185_000_000_000;
    while (! $operation->status->terminal() && hrtime(true) < $deadline) {
        if ($owner === 'stock-php') {
            $app->call([new ReconcileSwampOperations, 'handle']);
        }
        usleep(650_000);
        $operation->refresh();
    }
    $terminal = gateway('operations/'.$id);
    if ($operation->status->value === 'failed' && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $operation->error_code ?? '')) {
        fwrite(STDERR, 'metrics fixture: '.$operation->error_code.PHP_EOL);
        $startFailure = match ($operation->result['error']['message'] ?? null) {
            'The native workflow start could not connect.' => 'swamp-start-connect',
            'The native workflow start is not configured.' => 'swamp-start-config',
            'The native workflow start is unavailable.' => 'swamp-start-exception',
            default => null,
        };
        if ($startFailure !== null) {
            fwrite(STDERR, 'metrics fixture: '.$startFailure.PHP_EOL);
        }
        if ($owner === 'rust') {
            $steps = DB::table('operation_engine_steps')->where('operation_id', $id)->get(['name', 'action', 'status', 'error_code']);
            fwrite(STDERR, 'metrics receipt count: '.$steps->count().PHP_EOL);
            foreach ($steps as $step) {
                if ($step->status === 'failed' && preg_match('/\A[a-z0-9._-]{1,100}\z/D', $step->name)
                    && preg_match('/\A[a-z0-9._-]{1,64}\z/D', $step->action)
                    && preg_match('/\A[a-z0-9._-]{1,128}\z/D', $step->error_code ?? '')) {
                    fwrite(STDERR, "metrics receipt: {$step->name} {$step->action} {$step->error_code}\n");
                }
            }
        }
    }
    requireObservation($terminal->status() === 200 && $terminal->json('data.status') === 'succeeded', "$kind-ordinary-terminal");
    $replay = gateway('metrics', $method, $input, $key);
    $same = $replay->status() === 202 && $replay->json('data.id') === $id && Operation::query()->where('kind', "metrics.$kind")->count() === 1;
    $released = $operation->lock_key === null
        && ! Operation::query()->where('lock_key', MetricsMutationFence::LockKey)->exists()
        && ! DB::table('route_publication_holds')->where('operation_id', $id)->exists();
    requireObservation($same && $released, "$kind-durable-receipt-and-fences");

    return [
        'http_status' => 202,
        'status' => 'succeeded',
        'result' => $terminal->json('data.result'),
        'run_id' => $operation->state['swamp_run_id'] ?? null,
        'host_engine_steps' => DB::table('operation_engine_steps')->where('operation_id', $id)->count(),
        'same_receipt' => $same,
        'fences_released' => $released,
        'terminal_ms' => (int) ((hrtime(true) - $start) / 1e6),
    ];
}

function verifyZfsPoolAlerts(string $base): bool
{
    $timer = 'orbit-zfs-pools.timer';
    $output = '/var/lib/prometheus/node-exporter/orbit_zfs_pools.prom';
    $script = '/etc/orbit/service-metrics/zfs-pools.sh';
    requireObservation(Process::run(['systemctl', 'is-enabled', $timer])->successful(), 'zfs-timer-enabled');
    requireObservation(Process::run(['systemctl', 'is-active', $timer])->successful(), 'zfs-timer-active');
    requireObservation(Process::run(['systemctl', 'stop', $timer, 'orbit-zfs-pools.service'])->successful(), 'zfs-timer-stop-for-test');

    $tool = "$base/zpool";
    $collect = static fn (string $device) => Process::env(['PATH' => "$base:/usr/sbin:/usr/bin:/bin"])
        ->timeout(5)->run(['/bin/sh', $script, $output, $device]);
    try {
        file_put_contents($output, 'stale');
        requireObservation($collect("$base/non-zfs-device")->successful() && ! is_file($output), 'zfs-no-device');
        foreach ([850 => 'warning', 950 => 'critical'] as $allocated => $expected) {
            file_put_contents($tool, "#!/bin/sh\nprintf 'orbit-instances\\t1000\\t{$allocated}\\ntank\\t1000\\t300\\n'\n");
            chmod($tool, 0700);
            requireObservation($collect('/dev/null')->successful(), 'zfs-pool-collection');
            $deadline = hrtime(true) + 35_000_000_000;
            do {
                $active = Http::withoutRedirecting()->withOptions(['proxy' => ''])->timeout(3)
                    ->get('http://127.0.0.1:9090/api/v1/query', [
                        'query' => 'ALERTS{alertname=~"OrbitZfsPoolFill.*",alertstate="firing"}',
                    ])->json('data.result');
                if (is_array($active) && count($active) === 1
                    && data_get($active, '0.metric.pool') === 'orbit-instances'
                    && data_get($active, '0.metric.severity') === $expected) {
                    continue 2;
                }
                usleep(300_000);
            } while (hrtime(true) < $deadline);
            requireObservation(false, 'zfs-alert-'.$expected);
        }
    } finally {
        if (is_file($tool)) {
            unlink($tool);
        }
        if (is_file($output)) {
            unlink($output);
        }
        Process::run(['systemctl', 'start', $timer]);
    }

    return true;
}

function ownedVolumes(string $base): array
{
    $paths = [];
    foreach (VOLUMES as $name) {
        $inspect = Process::timeout(5)->run(['docker', 'volume', 'inspect', '--format', '{{.Mountpoint}}', $name]);
        $path = trim($inspect->output());
        requireObservation($inspect->successful() && $path === "$base/docker-data/volumes/$name/_data", 'owned-volume-mount');
        $labels = Process::timeout(5)->run(['docker', 'volume', 'inspect', '--format', '{{json .Labels}}', $name]);
        $decoded = json_decode($labels->output(), true);
        $service = substr($name, strlen('orbit-metrics-'), -strlen('-data'));
        requireObservation($labels->successful() && ($decoded['com.orbit.managed'] ?? null) === 'metrics'
            && ($decoded['com.orbit.metrics.volume'] ?? null) === $service, 'owned-volume-labels');
        $paths[$name] = $path;
    }

    return $paths;
}

function exporterTargets(): bool
{
    $deadline = hrtime(true) + 45_000_000_000;
    do {
        $response = Http::acceptJson()->withoutRedirecting()->timeout(4)->withOptions(['proxy' => ''])->get('http://127.0.0.1:9090/api/v1/query', [
            'query' => 'up{job=~"orbit-node-exporter|orbit-cadvisor"}',
        ]);
        $up = [];
        foreach ($response->json('data.result') ?? [] as $result) {
            if (($result['value'][1] ?? null) === '1') {
                $up[] = $result['metric']['job'] ?? '';
            }
        }
        if (in_array('orbit-node-exporter', $up, true) && in_array('orbit-cadvisor', $up, true)) {
            return true;
        }
        usleep(500_000);
    } while (hrtime(true) < $deadline);

    return false;
}

function caddyServesMetrics(): bool
{
    $adapt = Process::timeout(5)->run(['/usr/bin/caddy', 'adapt', '--config', '/etc/caddy/Caddyfile', '--adapter', 'caddyfile']);
    requireObservation($adapt->successful(), 'caddy-adapt');
    $document = json_decode($adapt->output(), true, flags: JSON_THROW_ON_ERROR);
    $hostMatchers = data_get($document, 'apps.http.servers.*.routes.*.match.*.host', []);
    foreach ($hostMatchers as $hosts) {
        if (is_array($hosts) && in_array('metrics.orbit', $hosts, true)) {
            return true;
        }
    }

    return false;
}

try {
    [$script, $mode, $base] = $argv;
    $address = getenv('GATEWAY_ADDRESS');
    requireObservation(preg_match('#\A/home/orbit/metrics-role-[A-Za-z0-9]{8}/legs/(stock-php|rust)\z#D', $base) === 1
        && getenv('ORBIT_HOME') === "$base/orbit" && getenv('DB_DATABASE') === "$base/gateway.sqlite"
        && $address === '10.44.0.1', 'disposable-store-required');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    if ($mode === 'seed') {
        [$type, $key] = explode(' ', trim((string) file_get_contents("$base/host.pub")));
        $pin = base64_decode($key, true);
        requireObservation($type === 'ssh-ed25519' && is_string($pin) && $pin !== '', 'host-key');
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'gateway', 'wireguard_ip' => $address, 'public_ssh_host' => $address,
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', $pin, true)), '='),
        ]));
        foreach ([RoleName::Gateway, RoleName::Swamp] as $role) {
            $node->roles()->create(['role' => $role, 'status' => 'active']);
        }
        $rendered = app(NodeCaddyfileRenderer::class)->render($node);
        requireObservation($node->id === 1 && $rendered->buildable(), 'base-caddy');
        echo $rendered->content;
        exit;
    }
    if ($mode === 'executor-keys') {
        $signing = sodium_crypto_sign_keypair();
        $recipient = sodium_crypto_box_keypair();
        $seed = NatsCredentials::newSeed();
        file_put_contents("$base/keys/account", $seed);
        file_put_contents("$base/keys/gateway", NatsCredentials::userSeed($seed, 'gateway'));
        file_put_contents("$base/keys/signing", base64_encode(sodium_crypto_sign_secretkey($signing)));
        file_put_contents("$base/keys/public", base64_encode(sodium_crypto_sign_publickey($signing)));
        file_put_contents("$base/keys/recipient.key", sodium_crypto_box_secretkey($recipient));
        $recorded = DB::table('nodes')->where('id', 1)->update([
            'executor_database_recipient' => base64_encode(sodium_crypto_box_publickey($recipient)),
        ]);
        requireObservation($recorded === 1, 'recipient-recorded');
        exit;
    }
    if ($mode === 'nats-config') {
        echo str_replace('/var/lib/nats', "$base/jetstream", GatewayBus::config());
        exit;
    }
    if ($mode === 'swamp-ready') {
        $client = StreamWebSocketClient::forSwamp();
        $address = config('swamp.address');
        $ca = config('swamp.ca_path');
        $token = config('swamp.run_token');
        requireObservation(is_string($address) && $address !== '' && is_string($ca) && is_readable($ca)
            && is_string($token) && $token !== '', 'swamp-connection-input');
        try {
            $client->connect(new WebSocketEndpoint($address, 443, 'swamp.orbit', '/', $ca, $token), 5);
        } catch (Throwable $failure) {
            $code = $failure->getCode();
            requireObservation(false, 'swamp-websocket-'.(is_int($code) ? $code : 0));
        } finally {
            $client->close();
        }
        exit;
    }
    if ($mode === 'executor-ready') {
        $bus = app(EngineBus::class);
        $bus->ensureNode(1);
        $deadline = hrtime(true) + 15_000_000_000;
        do {
            if ($bus->supportsNodePlan(1, ['docker.promtool.validate', 'docker.volume.read', 'file.sealed.ensure', 'tls.ensure_csr', 'ufw.ensure_rule'], ['file.sealed.ensure_numeric_owner', 'ufw.ensure_rule_untagged_input'])) {
                exit;
            }
            usleep(200_000);
        } while (hrtime(true) < $deadline);
        requireObservation(false, 'executor-capabilities');
    }
    $owner = $argv[3] ?? '';
    requireObservation($mode === 'lifecycle' && in_array($owner, ['stock-php', 'rust'], true), 'lifecycle-mode');
    $node = Node::query()->where('wireguard_ip', $address)->sole();
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Node, $node->id);
    $key = NativeMetricsCredentialManager::ActivePasswordKey;
    $baselineCaddy = file_get_contents('/etc/caddy/Caddyfile');
    requireObservation(is_string($baselineCaddy) && ! caddyServesMetrics(), 'caddy-baseline');
    file_put_contents('/etc/orbit/metrics-fixture-unrelated', 'unrelated sentinel');
    $enabled = follow('enable', $node->id, $owner, $app);
    requireObservation(caddyServesMetrics(), 'caddy-metrics-site-enabled');
    $password = $settings->get($scope, $key);
    requireObservation(is_string($password) && $password !== '', 'protected-credential');
    $login = Http::withoutRedirecting()->withOptions(['proxy' => ''])->timeout(5)
        ->withBasicAuth('admin', $password)->get("http://$address:3000/api/user");
    $ready = Http::withoutRedirecting()->withOptions(['proxy' => ''])->timeout(5)->get('http://127.0.0.1:9090/-/ready');
    $site = Http::withoutRedirecting()->withOptions(['proxy' => '', 'verify' => "$base/orbit/ca/root.pem"])->timeout(5)->get('https://metrics.orbit/');
    $paths = ownedVolumes($base);
    $running = 0;
    foreach (CONTAINERS as $name) {
        $inspection = Process::timeout(5)->run(['docker', 'inspect', '--format', '{{.State.Running}}', $name]);
        if ($inspection->successful() && trim($inspection->output()) === 'true') {
            $running++;
        }
    }
    foreach ($paths as $path) {
        file_put_contents("$path/metrics-fixture-sentinel", 'retained proof data');
    }
    $enabled['host'] = [
        'grafana_login' => $login->status() === 200 && $login->json('login') === 'admin' && $login->json('isGrafanaAdmin') === true,
        'prometheus_ready' => $ready->status() === 200,
        'exporters_ready' => exporterTargets(),
        'https_verified' => $site->status() >= 100,
        'owned_containers' => $running,
        'owned_volumes' => count($paths),
    ];

    if (is_file(__DIR__.'/zfs-proof')) {
        $enabled['host']['zfs_pool_alerts'] = verifyZfsPoolAlerts($base);
    }

    $enableCheckpoint = ['enable' => $enabled];
    if ($owner === 'stock-php') {
        $enableCheckpoint['before_disable'] = stockSwampStatus($base);
    }
    file_put_contents("$base/enable.observed.json", json_encode($enableCheckpoint, JSON_THROW_ON_ERROR));
    $disabled = follow('disable', $node->id, $owner, $app);
    $paths = ownedVolumes($base);
    $retained = count(array_filter($paths, static fn (string $path): bool => is_file("$path/metrics-fixture-sentinel")
        && file_get_contents("$path/metrics-fixture-sentinel") === 'retained proof data'));
    $remaining = 0;
    foreach (CONTAINERS as $name) {
        if (Process::timeout(5)->run(['docker', 'container', 'inspect', '--format', '{{.Id}}', $name])->successful()) {
            $remaining++;
        }
    }
    $caddy = file_get_contents('/etc/caddy/Caddyfile');
    $tls = Process::timeout(7)->run(['/usr/bin/curl', '--noproxy', '*', '--silent', '--output', '/dev/null',
        '--connect-timeout', '3', '--max-time', '5', '--cacert', "$base/orbit/ca/root.pem",
        '--resolve', "metrics.orbit:443:$address", 'https://metrics.orbit/']);
    $gatewayStillServed = Http::withoutRedirecting()->withOptions(['proxy' => '', 'verify' => "$base/orbit/ca/root.pem"])
        ->timeout(5)->get('https://gateway.orbit/up');
    $rules = Process::timeout(5)->run(['/usr/sbin/ufw', 'status']);
    $exporter = Process::timeout(5)->run(['/usr/bin/dpkg-query', '-W', '-f', '${db:Status-Abbrev}', 'prometheus-node-exporter']);
    $disabled['host'] = [
        'owned_containers' => $remaining,
        'owned_volumes' => count($paths),
        'retained_sentinels' => $retained,
        'protected_credential_retained' => $settings->get($scope, $key) === $password,
        'configuration_absent' => ! file_exists('/etc/orbit/metrics'),
        'metrics_certificate_absent' => ! file_exists('/etc/caddy/orbit-metrics-cert-current'),
        'site_withdrawn' => ! caddyServesMetrics(),
        'metrics_tls_withdrawn' => in_array($tls->exitCode(), [35, 60], true),
        'caddy_restored' => $caddy === $baselineCaddy,
        'gateway_still_served' => $gatewayStillServed->status() === 200,
        'unrelated_retained' => file_get_contents('/etc/orbit/metrics-fixture-unrelated') === 'unrelated sentinel',
        'firewall_cleared' => $rules->successful() && ! preg_match('/\b(?:3000|9100|9102|9103|9114)\/tcp\b/', $rules->output()),
        // The package stays unless the Gateway records that Orbit installed it (ExporterPackageOwnership); Orbit's own files go.
        'exporter_package_retained' => str_starts_with($exporter->output(), 'ii'),
        'exporter_files_removed' => ! file_exists('/usr/local/bin/orbit-cadvisor')
            && ! file_exists('/etc/systemd/system/orbit-cadvisor.service')
            && ! file_exists('/etc/systemd/system/prometheus-node-exporter.service.d/orbit.conf'),
        'exporter_directories_retained' => is_dir('/etc/systemd/system/prometheus-node-exporter.service.d')
            && is_dir('/etc/orbit/service-metrics'),
    ];
    if (is_file(__DIR__.'/zfs-proof')) {
        $timer = 'orbit-zfs-pools.timer';
        $disabled['host']['zfs_collector_removed'] =
            ! Process::run(['systemctl', 'is-enabled', $timer])->successful()
            && ! Process::run(['systemctl', 'is-active', $timer])->successful()
            && array_all([
                '/etc/systemd/system/orbit-zfs-pools.timer',
                '/etc/systemd/system/orbit-zfs-pools.service',
                '/etc/orbit/service-metrics/zfs-pools.sh',
                '/var/lib/prometheus/node-exporter/orbit_zfs_pools.prom',
            ], static fn (string $path): bool => ! file_exists($path) && ! is_link($path));
    }
    echo json_encode(['owner' => $owner, 'enable' => $enabled, 'disable' => $disabled], JSON_THROW_ON_ERROR).PHP_EOL;
} catch (Throwable) {
    fwrite(STDERR, "metrics fixture: unexpected-failure\n");
    exit(1);
}
