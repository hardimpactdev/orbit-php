<?php

declare(strict_types=1);

use App\Domain\Instances\Environment\DevelopmentMailUpdate;
use App\Domain\Instances\InstanceContainer;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure) use ($phase): never {
    fprintf(STDERR, "Fixture %s failed: %s at line %d\n", $phase, $failure::class, $failure->getLine());
    exit(1);
});

function fact(bool $ok, string $check): void
{
    if (! $ok) {
        throw new RuntimeException($check);
    }
}

fact(DB::connection()->getDatabaseName() === $base.'/gateway.sqlite', 'private_database');
$guest = json_decode(file_get_contents($base.'/guest.json'), true, flags: JSON_THROW_ON_ERROR);
$owner = trim(file_get_contents($base.'/owner'));
if ($phase === 'seed') {
    [$type, $key] = explode(' ', trim(file_get_contents($base.'/keys/node-host.pub')));
    $fingerprint = 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key, true), true)), '=');
    $createNode = static fn (int $id, string $name, string $ip): Node => Node::withoutEvents(static fn () => Node::query()->forceCreate([
        'id' => $id, 'name' => $name, 'user' => 'orbit', 'status' => 'active', 'wireguard_ip' => $ip,
        'public_ssh_host' => $ip, 'platform' => 'linux', 'architecture' => 'x86_64',
        'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'ssh_host_fingerprint' => $fingerprint,
        'instance_bridge' => $id === 2 ? $guest['bridge'] : null,
    ]));
    $gateway = $createNode(1, 'fixture-gateway', '10.45.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $node = $createNode(2, 'fixture-app-dev', '10.45.0.2');
    $node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $node->accessibleNodes()->attach($node);
    $project = Project::withoutEvents(static fn () => Project::query()->forceCreate([
        'name' => 'Mail proof', 'slug' => 'mail-proof', 'code' => 'MLP', 'type' => 'laravel-app',
        'php_version' => '8.5', 'root' => 'public',
        'repository_url' => 'https://example.invalid/proof', 'repository_identity' => 'example.invalid/proof',
        'default_branch' => 'main',
    ]));
    $instance = Instance::withoutEvents(static fn () => Instance::query()->forceCreate([
        'id' => $guest['id'], 'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => '/home/orbit/apps/mail-proof/default', 'root' => '.', 'status' => 'active',
        'branch' => 'main', 'source_layout' => 'checkout', 'first_setup_pending' => false,
        'provisioning_step' => 'active', 'source_is_laravel' => false,
    ]));
    InstanceRuntime::query()->create([
        'instance_id' => $instance->id, 'node_id' => $node->id,
        'incus_project' => $guest['project'], 'container_name' => $guest['guest'],
        'bridge_address' => $guest['address'], 'runtime_version' => 'proof', 'agent_version' => 'proof', 'power_state' => 'running',
    ]);
    Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => 'mailpit', 'runtime' => 'docker',
        'runtime_config' => ['image' => 'axllent/mailpit:v1.34.1', 'ports' => ['0.0.0.0:1025:10250/tcp']],
        'restart_policy' => 'unless-stopped', 'desired_state' => 'running', 'status' => 'active',
    ]);
    $intent = app(InstanceContainer::class)->intent($instance, $instance->runtime()->sole());
    fact($intent['web_config'] !== null && $intent['php'] === '/opt/orbit-runtime/current/php/8.5/bin/php'
        && $intent['mail']['port'] === 1025 && count($intent['mail_units']) === 4, 'scope');

    return;
}

if ($phase === 'keys') {
    $signing = sodium_crypto_sign_keypair();
    file_put_contents($base.'/keys/nats', NatsCredentials::newSeed());
    file_put_contents($base.'/keys/signing', base64_encode(sodium_crypto_sign_secretkey($signing)));
    file_put_contents($base.'/keys/executor.pub', base64_encode(sodium_crypto_sign_publickey($signing))."\n");

    return;
}
if ($phase === 'nats') {
    $config = GatewayBus::config() ?? throw new RuntimeException('fixture_nats');
    file_put_contents($base.'/nats.conf', str_replace('/var/lib/nats', $base.'/jetstream', $config));
    file_put_contents($base.'/keys/worker', GatewayBus::gatewaySeed());

    return;
}
if ($phase === 'capabilities') {
    fact(app(RustReceiptPlan::class)->available(DevelopmentMailUpdate::Kind, 2,
        ['account.read', 'file.read', 'file.ensure', 'systemd.unit.read', 'systemd.unit.ensure',
            'systemd.manager.ensure', 'tcp.listen.read', 'incus.acl.read', 'incus.acl.ensure',
            'incus.bridge_endpoint.ensure', 'dotenv.ensure', 'laravel.config.clear'],
        ['file.read_guest_prefix', 'file.ensure.guest_path_guard', 'systemd.unit.read_effective', 'systemd.unit.read_unit_drop_ins',
            'systemd.unit.ensure_expected_identity', 'systemd.unit.ensure_reset_failed',
            'systemd.unit.ensure_try_restart_at', 'systemd.manager.ensure_force_at', 'tcp.listen.read_at', 'dotenv.ensure_guest_literal']), 'mail_capabilities');

    return;
}
if ($phase === 'settle') {
    $app->call([new ReconcileSwampOperations, 'handle']);

    return;
}

fact($phase === 'observe', 'phase');
$operation = Operation::query()->sole();
$data = json_decode(file_get_contents($base.'/terminal.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
$run = $operation->state['swamp_run_id'] ?? '';
fact($owner === 'rust' ? RustReceiptPlan::owns($operation) && $run === 'engine-'.$operation->id
    : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'worker_owner');
$result = $data['result'];
fact($data['kind'] === DevelopmentMailUpdate::Kind && $data['status'] === 'succeeded' && $data['id'] === $operation->id, 'operation_terminal');
fact($result['mail']['status'] === 'applied' && $result['mail']['ports'] === [1025, 2525]
    && $result['mailer']['status'] === 'changed' && $result['mailer']['lines'] === [2], 'result_scope');
$evidence = [
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'result' => $result,
    'elapsed_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => ['owner_verified' => true, 'terminal_projection' => true],
];
if ($owner === 'rust') {
    $steps = DB::table('operation_engine_steps')->where('operation_id', $operation->id)->get()->keyBy('name');
    fact($steps->isNotEmpty() && $steps->every(static fn ($row): bool => $row->node_id === 2 && $row->status === 'done'), 'signed_receipts');
    foreach (['bridge-endpoint', 'update-container-acl', 'reload-manager', 'verify-1025', 'verify-2525', 'edit-mailer', 'mailer-clear-cache', 'mailer-restart-0'] as $name) {
        fact($steps->has($name), 'expected_step');
    }
    $evidence['orders'] = $steps->count();
}
echo json_encode($evidence, JSON_THROW_ON_ERROR), "\n";
