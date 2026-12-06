<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Actions\Operations\ExpireOperationAction;
use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\AiRouter\Domain\AiRouterSecrets;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;

function requireObservation(bool $matches, string $check): void
{
    if (! $matches) {
        fwrite(STDERR, "task-guard fixture: {$check}\n");
        exit(1);
    }
}

function gateway(string $path, string $method = 'GET', array $input = [], ?string $key = null): Response
{
    $request = Http::acceptJson()->withoutRedirecting()->timeout(30)->withOptions(['proxy' => '']);
    if ($key !== null) {
        $request = $request->withHeader('Idempotency-Key', $key)->withBody(json_encode($input, JSON_THROW_ON_ERROR), 'application/json');
    }

    return $request->send($method, 'http://10.44.0.1:8080/api/v1/'.$path);
}

try {
    [, $mode, $base] = $argv;
    requireObservation(preg_match('#\A/home/orbit/task-guard-[A-Za-z0-9]{8}/legs/(stock-php|rust)\z#D', $base) === 1
        && getenv('ORBIT_HOME') === "$base/orbit" && getenv('DB_DATABASE') === "$base/gateway.sqlite", 'disposable-store-required');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    if ($mode === 'seed') {
        [$type, $key] = explode(' ', trim((string) file_get_contents("$base/host.pub")));
        $pin = base64_decode($key, true);
        requireObservation($type === 'ssh-ed25519' && is_string($pin) && $pin !== '', 'host-key');
        $node = static fn (string $name, string $address): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => $name, 'wireguard_ip' => $address, 'public_ssh_host' => $address,
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', $pin, true)), '='),
        ]));
        $witness = $node('gateway', '10.44.0.1');
        foreach (['gateway', 'swamp'] as $role) {
            $witness->roles()->create(['role' => $role, 'status' => 'active']);
        }
        $router = $node('guard', '10.44.0.3');
        requireObservation($witness->id === 1 && $router->id === 2, 'seed-node-ids');
        app(ExtensionStore::class)->set('ai-router', true);
        app(AiRouterState::class)->enable($router->id, 'fixture', 'http://10.44.0.3:8317',
            bin2hex(random_bytes(32)), bin2hex(random_bytes(32)), bin2hex(random_bytes(32)));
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
        file_put_contents("$base/keys/router-recipient", sodium_crypto_box_secretkey($recipient));
        $recorded = DB::table('nodes')->where('id', 2)->update([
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
        try {
            $client->connect(new WebSocketEndpoint('127.0.0.4', 443, 'swamp.orbit', '/', config('swamp.ca_path'), config('swamp.run_token')), 5);
        } finally {
            $client->close();
        }
        exit;
    }

    if ($mode === 'executor-ready') {
        $bus = app(EngineBus::class);
        $bus->ensureNode(1);
        $bus->ensureNode(2);
        $deadline = hrtime(true) + 20_000_000_000;
        do {
            if ($bus->supportsNodePlan(1, ['tcp.connect.read'], []) && $bus->supportsNodePlan(2,
                ['config.apply', 'http.local_bearer.read', 'file.sealed.ensure', 'ufw.rule.list'], ['ufw.ensure_rule_placed'])) {
                exit;
            }
            usleep(300_000);
        } while (hrtime(true) < $deadline);
        requireObservation(false, 'executor-capabilities');
    }

    $owner = $argv[3] ?? '';
    requireObservation(in_array($mode, ['apply', 'remove'], true) && in_array($owner, ['stock-php', 'rust'], true), 'owner');
    $path = 'ai-router/task-guard';
    $input = ['remove' => $mode === 'remove'];
    $requestKey = 'fixture-task-guard-'.$mode;
    $started = hrtime(true);
    $first = gateway($path, 'POST', $input, $requestKey);
    $id = $first->json('data.id');
    if ($first->status() !== 202 && is_string($code = $first->json('error.code'))
        && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $code)) {
        fwrite(STDERR, 'task-guard fixture: admission-'.$code.PHP_EOL);
    }
    requireObservation($first->status() === 202 && is_int($id), 'ordinary-admission');
    $operation = Operation::query()->findOrFail($id);
    requireObservation(($operation->state['engine']['owner'] ?? null) === ($owner === 'rust' ? 'rust' : null), 'worker-owner');
    $deadline = hrtime(true) + 185_000_000_000;
    while (! $operation->status->terminal() && hrtime(true) < $deadline) {
        if ($owner === 'stock-php') {
            app(ReconcileSwampOperations::class)->settleOne($id, app(SwampCommandStep::class), app(ExpireOperationAction::class));
        }
        usleep(650_000);
        $operation->refresh();
    }
    if ($operation->status->value === 'failed' && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $operation->error_code ?? '')) {
        fwrite(STDERR, 'task-guard fixture: '.$operation->error_code.PHP_EOL);
    }
    $terminal = gateway('operations/'.$id);
    $expected = ['origin' => 'http://10.44.0.3:8318'];
    requireObservation($terminal->ok() && $terminal->json('data.status') === 'succeeded' && $terminal->json('data.result') === $expected, 'ordinary-terminal');
    $replay = gateway($path, 'POST', $input, $requestKey);
    requireObservation($replay->accepted() && $replay->json('data.id') === $id
        && Operation::query()->where('kind', 'ai_router.task_guard')->count() === ($mode === 'remove' ? 2 : 1), 'same-operation');
    $lockReleased = ! Operation::query()->where('lock_key', 'ai_router_guard:2')->whereIn('status', ['queued', 'running'])->exists();
    requireObservation($lockReleased, 'lock-released');
    $secrets = app(AiRouterSecrets::class);
    foreach ([$secrets->task(), $secrets->anchor('http://10.44.0.3:8317')] as $value) {
        foreach ([$first->body(), $terminal->body(), $replay->body(), json_encode($operation->input, JSON_THROW_ON_ERROR)] as $public) {
            requireObservation(! str_contains($public, $value), 'public-redaction');
        }
    }
    echo json_encode(['http_status' => 202, 'result' => $expected, 'run_id' => $operation->state['swamp_run_id'],
        'same_operation' => true, 'lock_released' => true, 'redacted' => true,
        'engine_steps' => DB::table('operation_engine_steps')->where('operation_id', $id)->count(),
        'terminal_ms' => (int) ((hrtime(true) - $started) / 1e6)], JSON_THROW_ON_ERROR);
} catch (Throwable $failure) {
    fwrite(STDERR, 'task-guard fixture: exception-line-'.$failure->getLine().PHP_EOL);
    exit(1);
}
