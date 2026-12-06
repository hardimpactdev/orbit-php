<?php

declare(strict_types=1);

use App\Actions\DatabaseServers\CreateDatabaseServerAction;
use App\Data\DatabaseServers\CreateDatabaseServerData;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseServers\DatabaseServerCommands;
use App\Domain\DatabaseServers\DatabaseServerCreateProjection;
use App\Domain\Nodes\RoleName;
use App\Domain\Processes\ProcessTargetResolver;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\DatabaseExecutionIntent;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Http;
use Symfony\Component\Process\Process as ShellProcess;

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

it('renders the ACL command, mounts and health probe from the stored Process during server repair', function (): void {
    $server = valkeyImageUpdateServer();
    // Historical state from before direct updates were disabled.
    $process = $server->process;
    $process->update(['runtime_config' => [...$process->runtime_config, 'image' => 'valkey/valkey:8.2']]);
    $healthcheck = ['--health-cmd', 'valkey-cli PING', '--health-interval', '2s', '--health-timeout', '5s',
        '--health-retries', '3', '--health-start-period', '300s'];
    $expectedCommand = ['valkey-server', '--appendonly', 'yes', '--dir', '/data', '--aclfile', '/data/users.acl'];

    $repair = app(CreateDatabaseServerAction::class)->execute(new CreateDatabaseServerData(
        $server->slug, $server->node_id, DatabaseDriver::Redis, $server->tag, $server->port,
    ));
    $intent = DatabaseExecutionIntent::recorded($repair->input['intent_id'])->payload['admission']['input'];
    $commands = app(DatabaseServerCommands::class)->render($intent);

    expect($intent['created'])->toBeFalse()
        ->and($intent['container_input']['image'])->toBe('valkey/valkey:8.2')
        ->and($intent['container_input']['healthcheck_arguments'])->toBe($healthcheck)
        ->and($intent['container_input']['mounts'])->toBe([['source' => 'orbit-database-data', 'target' => '/data', 'read_only' => false]]);
    expect(array_slice($commands['start'], -8))->toBe(['valkey/valkey:8.2', ...$expectedCommand]);
    expect(array_slice($commands['scrub'], -8))->toBe(['valkey/valkey:8.2', ...$expectedCommand]);
    expect(array_slice($commands['start'], array_search('--health-cmd', $commands['start'], true), 10))->toBe($healthcheck);
    expect(array_slice($commands['scrub'], array_search('--health-cmd', $commands['scrub'], true), 10))->toBe($healthcheck);
    expect($commands['wait'])->toBe(['timeout', '60', 'sh', '-c',
        'until [ "$(docker inspect --format "{{.State.Health.Status}}" "$1")" = healthy ]; do sleep 1; done',
        'sh', $intent['container']]);
    $repair->forceFill(['state' => [...$repair->state, 'swamp_run_id' => 'valkey-repair']])->save();
    app(DatabaseServerCreateProjection::class)->apply($repair, [
        'status' => 'succeeded', 'run_id' => 'valkey-repair',
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['steps' => ['Check the admin login' => ['stdout' => "PONG\n"]]],
    ]);

    expect($repair->refresh()->status->value)->toBe('succeeded');
    expect($server->refresh()->status->value)->toBe('active');
    expect($server->process->status->value)->toBe('active');
    expect($server->process->runtime_config['image'])->toBe('valkey/valkey:8.2');
    expect($server->tag)->toBe('8.1');
});

it('keeps the updated MySQL image through repair with or without an existing container', function (int $inspectStatus, array $startedCommand): void {
    $server = valkeyImageUpdateServer('mysql');
    $process = $server->process;
    $process->update(['runtime_config' => [...$process->runtime_config, 'image' => 'mysql:8.4.6']]);
    $folder = sys_get_temp_dir().'/mysql-repair-'.bin2hex(random_bytes(5));
    mkdir($folder);
    file_put_contents($folder.'/docker', <<<'SH'
#!/bin/sh
if [ "$1" = container ] && [ "$2" = inspect ]; then
    exit "$ORBIT_TEST_CONTAINER_INSPECT_STATUS"
fi
[ "$1" = run ] || exit 99
printf '%s\n' "$@"
SH);
    chmod($folder.'/docker', 0o755);

    $repair = app(CreateDatabaseServerAction::class)->execute(new CreateDatabaseServerData(
        $server->slug, $server->node_id, DatabaseDriver::Mysql, $server->tag, $server->port,
    ));
    $intent = DatabaseExecutionIntent::recorded($repair->input['intent_id'])->payload['admission']['input'];
    $commands = app(DatabaseServerCommands::class)->render($intent);
    $start = new ShellProcess($commands['start'], env: [
        'PATH' => $folder.':'.getenv('PATH'),
        'ORBIT_TEST_CONTAINER_INSPECT_STATUS' => (string) $inspectStatus,
    ]);
    $start->mustRun();

    expect($intent['created'])->toBeFalse()
        ->and($intent['initialize'])->toBeFalse()
        ->and($intent['container_input']['image'])->toBe('mysql:8.4.6');
    expect(array_slice($commands['start'], -2))->toBe(['mysql:8.4.6', 'mysqld']);
    expect(array_slice($commands['scrub'], -2))->toBe(['mysql:8.4.6', 'mysqld']);
    expect(array_slice(array_filter(explode("\n", trim($start->getOutput()))), -2))->toBe($startedCommand);
    $repair->forceFill(['state' => [...$repair->state, 'swamp_run_id' => 'mysql-repair']])->save();
    app(DatabaseServerCreateProjection::class)->apply($repair, [
        'status' => 'succeeded', 'run_id' => 'mysql-repair',
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['steps' => ['Check the admin login' => ['stdout' => "1\n"]]],
    ]);

    expect($repair->refresh()->status->value)->toBe('succeeded');
    expect($server->refresh()->process->runtime_config['image'])->toBe('mysql:8.4.6');
    expect($server->tag)->toBe('8.4');
})->with([
    'container present' => [0, []],
    'container missing' => [1, ['mysql:8.4.6', 'mysqld']],
]);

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
