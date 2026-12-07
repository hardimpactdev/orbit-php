<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Domain\Processes\ProcessTargetResolver;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Http::preventStrayRequests();
    app()->instance(SwampDispatch::class, new class
    {
        public function start(Operation $operation): void {}
    });
});

function valkeyImageUpdateServer(string $driver = 'redis', string $desired = 'running'): DatabaseServer
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
    $node->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $node->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    test()->withServerVariables(['REMOTE_ADDR' => $node->wireguard_ip]);
    $process = Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => 'database',
        'runtime' => 'docker', 'working_directory' => '/data',
        'runtime_config' => [
            'image' => $driver === 'redis' ? 'valkey/valkey:8.1' : 'mysql:8.4',
            'command' => $driver === 'redis'
                ? ['valkey-server', '--appendonly', 'yes', '--dir', '/data', '--aclfile', '/data/users.acl']
                : ['mysqld'],
            'environment' => [],
            'ports' => [$driver === 'redis' ? '10.44.0.1:6379:6379' : '10.44.0.1:3306:3306'],
            'volumes' => [['source' => 'orbit-database-data', 'target' => '/data', 'read_only' => false]],
        ],
        'restart_policy' => 'unless-stopped', 'keep_alive' => true, 'restart_on_deploy' => false,
        'desired_state' => $desired, 'status' => 'active',
    ]);

    return DatabaseServer::query()->create([
        'slug' => 'database', 'driver' => $driver, 'node_id' => $node->id, 'process_id' => $process->id,
        'tag' => $driver === 'redis' ? '8.1' : '8.4', 'port' => $driver === 'redis' ? 6379 : 3306,
        'status' => 'active', 'root_password' => 'image-update-admin-password',
    ])->refresh();
}

it('refuses a valid image-only Valkey update without recording intent', function (string $desired): void {
    $server = valkeyImageUpdateServer(desired: $desired);
    $process = $server->process;
    $before = $process->getAttributes();
    $serverBefore = $server->getAttributes();

    $this->patchJson('/api/v1/processes/'.$process->id, ['image' => 'valkey/valkey:8.1.3-alpine'])
        ->assertConflict()->assertJsonPath('error.code', 'process.required_by_database_server')
        ->assertHeader('X-Orbit-Request-Id');

    expect($process->refresh()->getAttributes())->toBe($before)
        ->and($server->refresh()->getAttributes())->toBe($serverBefore)
        ->and(Operation::query()->count())->toBe(0);
})->with(['running', 'stopped']);

it('returns 409 without mutation for every other Valkey Process update', function (array $body): void {
    $server = valkeyImageUpdateServer();
    $process = $server->process;
    $before = $process->getAttributes();
    $serverBefore = $server->getAttributes();

    $this->patchJson('/api/v1/processes/'.$process->id, $body)
        ->assertConflict()->assertJsonPath('error.code', 'process.required_by_database_server');

    expect($process->refresh()->getAttributes())->toBe($before);
    expect($server->refresh()->getAttributes())->toBe($serverBefore);
    expect(Operation::query()->count())->toBe(0);
})->with([
    'one-character tag' => [['image' => 'valkey/valkey:8']],
    '128-character tag' => [['image' => 'valkey/valkey:'.str_repeat('a', 128)]],
    'leading whitespace' => [['image' => ' valkey/valkey:8.2']],
    'trailing whitespace' => [['image' => 'valkey/valkey:8.2 ']],
    'another repository' => [['image' => 'redis:8.2']],
    'repository prefix' => [['image' => 'valkey/valkey-other:8.2']],
    'registry prefix' => [['image' => 'docker.io/valkey/valkey:8.2']],
    'repository case' => [['image' => 'Valkey/valkey:8.2']],
    'digest-only reference' => [['image' => 'valkey/valkey@sha256:'.str_repeat('a', 64)]],
    '129-character tag' => [['image' => 'valkey/valkey:'.str_repeat('a', 129)]],
    'untagged' => [['image' => 'valkey/valkey']],
    'empty tag' => [['image' => 'valkey/valkey:']],
    'digest' => [['image' => 'valkey/valkey:8.2@sha256:'.str_repeat('a', 64)]],
    'invalid tag' => [['image' => 'valkey/valkey:-8.2']],
    'command drops ACL file' => [['image' => 'valkey/valkey:8.2', 'command' => ['valkey-server']]],
    'environment override' => [['image' => 'valkey/valkey:8.2', 'environment' => ['VALKEY_EXTRA_FLAGS' => '--aclfile /tmp/open.acl']]],
    'volume removed' => [['image' => 'valkey/valkey:8.2', 'volumes' => []]],
    'ports changed' => [['image' => 'valkey/valkey:8.2', 'ports' => ['10.44.0.1:6380:6379']]],
    'working directory changed' => [['image' => 'valkey/valkey:8.2', 'working_directory' => '/tmp']],
    'runtime provided' => [['image' => 'valkey/valkey:8.2', 'runtime' => 'docker']],
    'restart policy changed' => [['image' => 'valkey/valkey:8.2', 'restart_policy' => 'never']],
    'unchanged extra field' => [['image' => 'valkey/valkey:8.2', 'restart_policy' => 'unless-stopped']],
    'unknown extra field' => [['image' => 'valkey/valkey:8.2', 'extra' => true]],
    'no image' => [['command' => ['valkey-server']]],
    'no fields' => [[]],
]);

it('refuses a direct MySQL server Process update', function (): void {
    $server = valkeyImageUpdateServer('mysql');
    $process = $server->process;
    $config = $process->runtime_config;

    $this->patchJson('/api/v1/processes/'.$process->id, [
        'image' => 'mysql:8.4.6', 'command' => ['mysqld', '--max-connections=200'],
    ])->assertConflict()->assertJsonPath('error.code', 'process.required_by_database_server');

    expect($process->refresh()->runtime_config)->toBe($config)
        ->and(Operation::query()->count())->toBe(0);
});

it('validates malformed requests before the Valkey ownership guard with HTTP 422', function (array $body, string $field): void {
    $server = valkeyImageUpdateServer();
    $process = $server->process;
    $before = $process->getAttributes();
    $serverBefore = $server->getAttributes();

    $this->patchJson('/api/v1/processes/'.$process->id, $body)
        ->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed')
        ->assertJsonStructure(['error' => ['details' => [$field]]]);

    expect($process->refresh()->getAttributes())->toBe($before);
    expect($server->refresh()->getAttributes())->toBe($serverBefore);
    expect(Operation::query()->count())->toBe(0);
})->with([
    'user' => [['image' => 'valkey/valkey:8.2', 'user' => 'orbit'], 'user'],
    'start' => [['image' => 'valkey/valkey:8.2', 'start' => true], 'start'],
    'empty command' => [['image' => 'valkey/valkey:8.2', 'command' => []], 'command'],
    'runtime change' => [['image' => 'valkey/valkey:8.2', 'runtime' => 'systemd'], 'image'],
    'internal whitespace' => [['image' => 'valkey/valkey:8 .2'], 'image'],
]);

it('renders the stored Valkey image with its ACL command, mount and health probe', function (): void {
    $server = valkeyImageUpdateServer();
    // Historical state from before direct updates were disabled.
    $process = $server->process;
    $process->update(['runtime_config' => [...$process->runtime_config, 'image' => 'valkey/valkey:8.2']]);
    $target = app(ProcessTargetResolver::class)->forInstallation($process);
    $definition = app(DockerProcessRenderer::class)->containerInput($process, $target);

    expect($definition['image'])->toBe('valkey/valkey:8.2')
        ->and($definition['command'])->toBe(['valkey-server', '--appendonly', 'yes', '--dir', '/data', '--aclfile', '/data/users.acl'])
        ->and($definition['mounts'])->toBe([['source' => 'orbit-database-data', 'target' => '/data', 'read_only' => false]])
        ->and($definition['healthcheck_arguments'])->toBe([
            '--health-cmd', 'valkey-cli PING', '--health-interval', '2s', '--health-timeout', '5s',
            '--health-retries', '3', '--health-start-period', '300s',
        ]);
});

it('keeps ordinary Docker definitions free of Database server health options', function (): void {
    $server = valkeyImageUpdateServer();
    $process = $server->process;
    $renderer = app(DockerProcessRenderer::class);
    $target = app(ProcessTargetResolver::class)->forInstallation($process);
    $managedHash = $renderer->specHash($process, $target);
    $server->delete();

    $definition = $renderer->containerInput($process, $target);

    expect($definition)->not->toHaveKey('healthcheck_arguments');
    expect($renderer->specHash($process, $target))->not->toBe($managedHash);
});
