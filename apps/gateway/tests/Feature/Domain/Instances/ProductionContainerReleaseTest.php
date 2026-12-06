<?php

declare(strict_types=1);

use App\Actions\Instances\ListInstanceReleasesAction;
use App\Actions\Instances\StartInstanceDeployAction;
use App\Actions\Instances\StartInstanceEnvironmentImportAction;
use App\Actions\Instances\StartInstanceEnvironmentSyncAction;
use App\Actions\Instances\StartInstanceRollbackAction;
use App\Domain\DatabaseConnections\DatabaseConnectionEnvProjection;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Instances\ContainerProcessCommands;
use App\Domain\Instances\Deployment\AutomaticDeployFailure;
use App\Domain\Instances\Deployment\ContainerHostPaths;
use App\Domain\Instances\Deployment\InstanceRollbackProjection;
use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Instances\Deployment\ProductionContainerUnits;
use App\Domain\Instances\Deployment\SharedPaths;
use App\Domain\Instances\Environment\InstanceEnvironmentContextResolver;
use App\Domain\Instances\Environment\NativeInstanceEnvironmentImportProjection;
use App\Domain\Instances\Environment\NativeInstanceEnvironmentSync;
use App\Domain\Instances\Environment\ProductionDatabaseEndpoints;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Processes\ProcessLifecycleInput;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessOperationSecrets;
use App\Domain\Schedules\ScheduleControlProjection;
use App\Domain\Schedules\ScheduleTargetResolver;
use App\Domain\Schedules\ScheduleTargetType;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AppDev\DevelopmentCaddyConfigRenderer;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\DatabaseConnection;
use App\Models\DatabaseConnectionTarget;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\InstanceDeployment;
use App\Models\InstanceDeployStep;
use App\Models\InstanceEnvironmentValue;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use App\Models\Route;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Queue::fake();
    Http::fake(fn ($request) => Http::response(['full_name' => 'example/'.basename($request->url()), 'private' => false]));
    SwampNodeFixture::ensure();
    $this->prod = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'prod-release-test', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.7', 'public_ssh_host' => '10.44.0.7', 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
    $this->prod->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
});

function appProdReleasePlacement(Node $node, string $name, ?string $legacy = null): Instance
{
    $project = Project::query()->create(['name' => $name, 'slug' => $name, 'type' => 'node-package', 'repository_url' => "https://github.com/example/{$name}.git",
        'default_branch' => 'main', 'root' => 'public', 'is_laravel' => false, 'source_facts_captured_at' => now()]);
    $home = '/home/orbit-app-'.$project->id;

    $instance = Instance::query()->forceCreate(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'production',
        'status' => 'active', 'provisioning_step' => 'active', 'branch' => 'main', 'source_is_laravel' => false,
        'production_home' => $legacy === null ? null : $home, 'production_user' => $legacy === null ? null : basename($home),
        'checkout_path' => $legacy === null ? '/var/lib/orbit/instances/'.$project->id : $home.'/releases/initial', 'starting_commit' => $legacy]);
    InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => 'APP_NAME', 'env_value' => $name]);

    $route = Route::query()->create(['project_id' => $project->id, 'node_id' => $node->id,
        'provenance' => 'explicit', 'publication' => 'private', 'domain' => $name.'.test', 'status' => 'pending']);
    $instance->routes()->attach($route->id, ['position' => 0]);
    $route->update(['status' => 'active']);

    return $instance;
}

/** A managed server on its Node's private address, one login on it attached under the prefix, and its projected env values.
 * @param  list<string>  $ports
 * @param  array<string,mixed>  $login
 * @return array{values:array<string,string>,process:Process,server:DatabaseServer,connection:DatabaseConnection,target:DatabaseConnectionTarget}
 */
function appProdReleaseDatabase(Node $node, Instance $instance, string $driver, string $prefix, int $port, array $ports, array $login = []): array
{
    $process = Process::query()->create(['owner_type' => Node::class, 'owner_id' => $node->id, 'name' => $driver.'-'.$port,
        'runtime' => 'docker', 'runtime_config' => ['ports' => $ports], 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active']);
    $server = DatabaseServer::query()->create(['slug' => $driver.'-'.$port, 'driver' => $driver, 'node_id' => $node->id,
        'tag' => '8', 'port' => $port, 'root_password' => 'fixture', 'status' => 'active', 'process_id' => $process->id]);
    $slug = strtolower($prefix).'-'.$instance->id;
    $connection = DatabaseConnection::query()->forceCreate(['slug' => $slug, 'driver' => $driver, 'node_id' => $node->id,
        'database_server_id' => $server->id, 'host' => $node->wireguard_ip, 'port' => $port, 'database' => $driver === 'redis' ? null : $slug, 'username' => $slug,
        'password' => 'private-'.$slug, ...$login]);
    $target = DatabaseConnectionTarget::query()->create(['instance_id' => $instance->id, 'database_connection_id' => $connection->id,
        'prefix' => $prefix, 'network' => 'wireguard']);
    $values = app(DatabaseConnectionEnvProjection::class)->project($connection, $prefix)['values'];
    foreach ($values as $key => $value) {
        InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => $key, 'env_value' => $value]);
    }

    return ['values' => $values, 'process' => $process, 'server' => $server, 'connection' => $connection, 'target' => $target];
}

/** The call refuses with the production database endpoint error and nothing else. */
function appProdReleaseEndpointRefused(Closure $call): void
{
    try {
        $call();
        test()->fail('The database endpoint was admitted.');
    } catch (ResourceOperationException $error) {
        expect($error->errorCode)->toBe('deployment.database_endpoint_unconfirmed')->and($error->status)->toBe(409);
    }
}

function appProdReleaseReceipt(Operation $operation, array $overrides = [], string $status = 'succeeded', array $failure = []): Operation
{
    $run = 'native-release-'.$operation->id;
    $operation->forceFill(['state' => [...$operation->state, 'swamp_run_id' => $run]])->save();
    $release = $operation->input['production_release'];
    $receipt = [...['node_id' => $operation->node_id, 'instance_id' => $operation->target_id, 'operation_id' => $operation->id,
        'live' => $release['sha'], 'old' => $release['expected_live'], 'artifact' => 'sha256:'.str_repeat('4', 64)], ...$overrides];

    return app(DirectOperation::class)->projection($operation)->apply($operation, ['run_id' => $run,
        'status' => $status, 'started_at' => now()->toISOString(), 'finished_at' => now()->toISOString(),
        'failure' => $failure, 'error_code' => $status === 'failed' ? 'deployment.after_activation_failed' : null, 'result' => ['receipt' => json_encode($receipt, JSON_THROW_ON_ERROR)]]);
}

describe('production container deployments', function (): void {
    it('holds an Instance alone, fences receipts and selects only its own rollback', function (): void {
        $first = appProdReleasePlacement($this->prod, 'one');
        $other = appProdReleasePlacement($this->prod, 'two');
        $deploy = app(StartInstanceDeployAction::class);
        $a = str_repeat('a', 40);
        $b = str_repeat('b', 40);
        $run = $deploy->execute($first, 'operator', null, $a);
        expect(app(DirectOperation::class)->workflowFor($run))->toBe('production-release')
            ->and(fn () => $deploy->execute($first, 'operator', null, $b))->toThrow(ResourceOperationException::class);
        $otherRun = $deploy->execute($other, 'operator', null, $b);
        $bad = appProdReleaseReceipt($otherRun, ['instance_id' => $first->id]);
        expect($bad->error_code)->toBe('deployment.selection_unconfirmed')->and($other->refresh()->production_release)->toBeNull();
        appProdReleaseReceipt($run);
        $second = $deploy->execute($first, 'operator', null, $b);
        $failed = appProdReleaseReceipt($second, status: 'failed');
        expect($failed->error_code)->toBe('deployment.after_activation_failed')
            ->and(app(ListInstanceReleasesAction::class)->execute($first)->releases)->toBe([substr($b, 0, 12), substr($a, 0, 12)]);
        $rollback = app(StartInstanceRollbackAction::class);
        expect(fn () => $rollback->execute($first, substr($b, 0, 12), 'operator', null))->toThrow(ResourceOperationException::class);
        $back = $rollback->execute($first, substr($a, 0, 12), 'operator', null);
        expect(app(DirectOperation::class)->workflowFor($back))->toBe('production-release');
        appProdReleaseReceipt($back);
        expect($first->refresh()->production_release['live'])->toBe($a)->and($first->production_release['old'])->toBe($b);
    });

    it('reports a Rust rollback restore: restored when the live release came back, unstable when it crash-loops', function (string $code, ?array $receipt, ?bool $restored, string $step): void {
        $instance = appProdReleasePlacement($this->prod, 'restore-'.substr(md5($code.json_encode($receipt)), 0, 8));
        $deploy = app(StartInstanceDeployAction::class);
        [$a, $b] = [str_repeat('a', 40), str_repeat('b', 40)];
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $a));
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $b));
        $before = $instance->refresh()->production_release;
        $back = app(StartInstanceRollbackAction::class)->execute($instance, substr($a, 0, 12), 'operator', null);
        $now = now()->getTimestampMs();
        $back->forceFill(['state' => [...$back->state, 'swamp_run_id' => EngineRun::runIdOf($back->id), 'engine' => [
            'owner' => 'rust', 'started_ms' => $now - 100, 'finished_ms' => $now,
            'receipt_plan' => ['kind' => 'instance.rollback', 'fence' => $back->lock_key],
            'receipt_outcome' => ['status' => 'failed', 'timed_out' => false, 'error_code' => $code],
            'receipt_result' => $receipt === null ? [] : [...$receipt, 'live' => $b, 'old' => $a, 'artifact' => $before['artifact']],
        ]]])->save();
        app(InstanceRollbackProjection::class)->applyReceipt($back);

        $back->refresh();
        $row = InstanceDeployment::findOrFail($back->state['deployment_id']);
        expect($back->status->value)->toBe('failed')
            ->and($back->error_code)->toBe($code)
            ->and($back->result['failed_step'])->toBe($step)
            ->and($back->result['restored'] ?? null)->toBe($restored)
            ->and($row->failed_step)->toBe($step)
            ->and($row->selected_release)->toBe($code === 'deployment.restore_unstable' ? null : substr($b, 0, 12))
            ->and($instance->refresh()->production_release)->toBe($before);
    })->with([
        'restored after a failed switch' => ['deployment.not_ready', ['restored' => true], true, 'Check the Instance candidate'],
        'restore crash-loops' => ['deployment.restore_unstable', null, false, 'Restore the serving release'],
        'failed before the switch' => ['deployment.not_ready', [], null, 'Check the Instance candidate'],
    ]);

    it('dispatches one private input to the admitted Instance and refuses changed placement material', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'private-material');
        foreach (['DB_CONNECTION' => 'sqlite', 'DB_DATABASE' => '/home/orbit-app-'.$instance->project_id.'/database.sqlite'] as $key => $value) {
            InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => $key, 'env_value' => $value]);
        }
        $instance->project->update(['type' => 'laravel-app', 'root' => null]);
        $instance->unsetRelation('project');
        $sha = str_repeat('f', 40);
        $operation = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, $sha);
        $frames = new ArrayObject;
        $socket = Mockery::mock(WebSocketClient::class);
        $socket->shouldReceive('connect', 'close')->andReturnNull();
        $socket->shouldReceive('isConnected')->andReturnTrue();
        $socket->shouldReceive('send')->andReturnUsing(fn (array $frame) => $frames->append($frame));
        $socket->shouldReceive('receive')->andReturnUsing(function () use ($frames): array {
            $message = $frames[count($frames) - 1];

            return [['id' => $message['id'], 'type' => 'vault.put', 'payload' => ['data' => ['vaultName' => $message['payload']['vaultName'],
                'secretKey' => $message['payload']['key'], 'vaultType' => 'local_encryption']]]];
        });
        app()->instance(WebSocketClient::class, $socket);
        config(['swamp.address' => '192.0.2.209', 'swamp.ca_path' => __FILE__, 'swamp.run_token' => 'fixture',
            'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' test']);
        $direct = app(DirectOperation::class);
        $inputs = $direct->workflowInputs($operation);
        $key = 'production-release-operation-'.$operation->id;
        $private = json_decode($frames[0]['payload']['value'], true, flags: JSON_THROW_ON_ERROR);
        expect($inputs['intent']['target'])->toBe('instance-'.$instance->id)
            ->and($inputs['intent']['ssh']['target']['node_id'])->toBe($instance->node_id)
            ->and($inputs['execution_secrets'])->toBe(['release' => ['vault' => 'orbit-control-inputs', 'key' => $key]])
            ->and($private)->toMatchArray(['sha' => $sha, 'instance_id' => $instance->id, 'operation_id' => $operation->id, 'node_id' => $instance->node_id, 'expected_live' => null, 'legacy' => null])
            ->and($private['environment'])->toContain('APP_NAME=', '/srv/shared/database.sqlite')->not->toContain('/home/orbit-app-')
            ->and($private['routes'][0]['domain'])->toBe('private-material.test')
            ->and($private['routes'][0]['web_root'])->toBe('public')->and($private['shared_paths'])->toBe(['storage'])
            ->and(json_encode([$inputs, $operation->input], JSON_THROW_ON_ERROR))->not->toContain('APP_NAME=');
        $instance->update(['deployment_branch' => 'changed']);
        expect(fn () => $direct->workflowInputs($operation))->toThrow(ResourceOperationException::class)
            ->and(count($frames))->toBe(1);
    });

    it('admits configured shared paths on a fresh placement and still uses them for rollback', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'persistent-uploads');
        $instance->update(['shared_paths' => ['uploads', 'var/media']]);
        expect(SharedPaths::forProduction($instance))->toBe(['uploads', 'var/media']);
        $deploy = app(StartInstanceDeployAction::class);
        $a = str_repeat('a', 40);
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $a));
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, str_repeat('b', 40)));
        $rollback = app(StartInstanceRollbackAction::class)->execute($instance, substr($a, 0, 12), 'operator', null);
        $input = $rollback->input['production_release'];
        expect($input['retained'])->toBeTrue()->and($input['sha'])->toBe($a);
        $instance->refresh()->update(['shared_paths' => ['other']]);
        expect(fn () => app(DirectOperation::class)->workflowInputs($rollback))->toThrow(ResourceOperationException::class);
    });

    it('bounds best-effort results to the admitted steps and allows their full execution time', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'long-steps');
        foreach (['one', 'two', 'three', 'last'] as $index => $name) {
            InstanceDeployStep::query()->create(['instance_id' => $instance->id, 'name' => $name,
                'command' => 'true', 'phase' => $name === 'last' ? 'after_activation' : 'before_activation',
                'timeout_seconds' => 900, 'position' => $index, 'required' => $name !== 'one']);
        }
        $operation = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, str_repeat('a', 40));
        expect($operation->input['production_release'])->toMatchArray(['build_timeout_seconds' => 5160, 'after_timeout_seconds' => 980])
            ->and($operation->input['run_budget_seconds'])->toBe(13940);
        appProdReleaseReceipt($operation, ['best_effort_steps' => [
            ['name' => 'one', 'phase' => 'before_activation', 'exit_code' => 42],
            ['name' => 'two', 'phase' => 'before_activation', 'exit_code' => 99],
            ['name' => 'one', 'phase' => 'after_activation', 'exit_code' => 1],
        ]]);
        expect(InstanceDeployment::findOrFail($operation->state['deployment_id'])->best_effort_steps)->toBe([['name' => 'one', 'exit_code' => 42]]);
    });

    it('lets automatic deploy retry capacity refusal and preserves other failed chart steps', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'capacity-failure');
        $sha = str_repeat('b', 40);
        $operation = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, $sha);
        appProdReleaseReceipt($operation, ['live' => null], 'failed', ['detail' => 'deployment.node_capacity: release pool is full', 'failed_step' => 'Build the Instance release']);
        $row = InstanceDeployment::findOrFail($operation->state['deployment_id']);
        expect($row->error_code)->toBe('deployment.node_capacity')->and($row->failed_step)->toBe('preparation')
            ->and(AutomaticDeployFailure::isTransient($row))->toBeTrue();
        $other = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, $sha);
        appProdReleaseReceipt($other, ['live' => null], 'failed', ['failed_step' => 'Check the Instance candidate']);
        $row = InstanceDeployment::findOrFail($other->state['deployment_id']);
        expect($row->failed_step)->toBe('Check the Instance candidate')->and(AutomaticDeployFailure::isTransient($row))->toBeFalse();
    });

    it('never falls back to host control during an uncertain first switch and restores it only with a matching receipt', function (): void {
        $sha = str_repeat('b', 40);
        $instance = appProdReleasePlacement($this->prod, 'legacy-resume', $sha);
        $deploy = app(StartInstanceDeployAction::class);
        $operation = $deploy->execute($instance, 'operator', null);
        $target = fn () => ProductionContainerRelease::target($instance->refresh());
        expect($target)->toThrow(ResourceOperationException::class);
        appProdReleaseReceipt($operation, ['live' => null, 'legacy_restored' => true, 'legacy_commit' => str_repeat('e', 40)], 'failed');
        expect($target)->toThrow(ResourceOperationException::class);
        $retry = $deploy->execute($instance, 'operator', null);
        appProdReleaseReceipt($retry, ['live' => null, 'legacy_restored' => true, 'legacy_commit' => $sha], 'failed');
        expect($target())->toBeNull()->and($instance->production_release_started_at)->toBeNull();
    });

    it('targets only the verified serving container for ordinary Process controls', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'process-control');
        $sha = str_repeat('d', 40);
        appProdReleaseReceipt(app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, $sha));
        $process = Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id,
            'name' => 'worker', 'runtime' => 'systemd', 'working_directory' => $instance->checkout_path,
            'runtime_config' => ['command' => ['php', 'artisan', 'queue:work']], 'desired_state' => 'running',
            'restart_policy' => 'always', 'status' => 'active']);
        $admission = app(ProcessOperationAdmission::class);
        $update = $admission->execute($process, 'update');
        $selected = $update->input['container'];
        expect($selected)->toMatchArray(['project' => 'orbit-releases', 'instance_id' => $instance->id,
            'node_id' => $instance->node_id, 'release' => $sha, 'name' => 'instance-'.$instance->id.'-'.substr($sha, 0, 12)]);
        $secret = app(ProcessOperationSecrets::class)->resolve($update, $process->id, '', 'installation')->value;
        expect($secret['content'])->toContain('WorkingDirectory=/srv/workspace/current', 'User=orbit');
        expect(fn () => app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, str_repeat('f', 40)))->toThrow(ResourceOperationException::class);
        $stale = clone $update;
        $input = $stale->input;
        unset($input['container']);
        $stale->setAttribute('input', $input);
        expect(fn () => app(ProcessLifecycleInput::class)->forOperation($stale))->toThrow(ResourceOperationException::class);
    });

    it('binds environment sync, import and Schedule creation to the confirmed live release', function (): void {
        $sha = str_repeat('c', 40);
        $instance = appProdReleasePlacement($this->prod, 'live-controls');
        appProdReleaseReceipt(app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, $sha));
        $target = ProductionContainerRelease::target($instance->refresh());
        $schedule = app(ScheduleTargetResolver::class)->placement(ScheduleTargetType::Instance, $instance->id);
        expect($schedule->container)->toBe($target)->and($schedule->workingDirectory)->toBe('/srv/workspace/current')
            ->and($schedule->user)->toBe('orbit');
        config(['orbit.rust_families' => 'instance', 'orbit.rust_socket' => '/test/rust.sock', 'orbit.rust_engine_socket' => '/test/engine.sock',
            'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
        $bus = $this->mock(MachineBus::class);
        $bus->shouldReceive('nodeFeatures')->with($instance->node_id)->andReturn([]);
        $bus->shouldReceive('nodeActions', 'nodeTargetActions')->with($instance->node_id)->andReturn(['account.read', 'file.read', 'incus.instance.read']);
        expect(fn () => app(StartInstanceEnvironmentImportAction::class)->execute($instance, true))
            ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('env.executor_unavailable'));
        expect(Operation::query()->where('kind', 'instance.env_import')->exists())->toBeFalse();
        $bus = $this->mock(MachineBus::class);
        $bus->shouldReceive('nodeFeatures')->with($instance->node_id)->andReturn(['file.read_at', 'file.read_sealed', 'file.read_link_revision', 'file.read_content']);
        $bus->shouldReceive('nodeActions', 'nodeTargetActions')->with($instance->node_id)->andReturn(['account.read', 'file.read', 'incus.instance.read']);
        $bus->shouldReceive('publishStart')->once();
        $import = app(StartInstanceEnvironmentImportAction::class)->execute($instance, true);
        expect($import->input)->toMatchArray(['replace' => true, 'production_control' => $target,
            'direct_import' => ['node_id' => $instance->node_id, 'base' => '/srv/workspace/current', 'user' => 'orbit']])
            ->and($import->state['engine'])->toMatchArray(['owner' => 'rust', 'instance_plan' => 'instance.env_import.host'])
            ->and($import->state)->not->toHaveKey('swamp_start');
        $projection = app(NativeInstanceEnvironmentImportProjection::class);
        $import->update(['lock_key' => null, 'status' => 'succeeded']);
        // The serving release syncs only through the engine's planner: an executor without its actions refuses, recording nothing.
        expect(fn () => app(StartInstanceEnvironmentSyncAction::class)->execute($instance))
            ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('env.executor_unavailable'));
        expect(Operation::query()->where('kind', 'instance.sync_environment')->exists())->toBeFalse();
        $instance->forceFill(['production_release' => ['live' => str_repeat('d', 40)]])->save();
        expect(fn () => $projection->assertPlacement($import))->toThrow(ResourceOperationException::class);
    });

    it('projects only this Instance’s attached private SQL publications, including same-port databases', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'sql-placement');
        $other = appProdReleasePlacement($this->prod, 'sql-sibling');
        $secret = 'private-fixture-password';
        $serverProcess = Process::query()->create(['owner_type' => Node::class, 'owner_id' => $this->prod->id,
            'name' => 'postgres', 'runtime' => 'docker', 'runtime_config' => ['ports' => ['10.44.0.7:55432:5432']],
            'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active']);
        $server = DatabaseServer::query()->create(['slug' => 'local-pg', 'driver' => 'pgsql', 'node_id' => $this->prod->id,
            'tag' => '18', 'port' => 55432, 'root_password' => 'fixture', 'status' => 'active', 'process_id' => $serverProcess->id]);
        $values = [];
        foreach (['DB', 'REPORT'] as $prefix) {
            $database = strtolower($prefix).'_owner';
            $connection = DatabaseConnection::query()->forceCreate(['slug' => str_replace('_', '-', $database), 'driver' => 'pgsql',
                'node_id' => $this->prod->id, 'database_server_id' => $server->id, 'host' => '127.0.0.1', 'port' => 55432,
                'database' => $database, 'username' => $database, 'password' => $secret]);
            DatabaseConnectionTarget::query()->create(['instance_id' => $instance->id, 'database_connection_id' => $connection->id,
                'prefix' => $prefix, 'network' => 'wireguard']);
            $fields = app(DatabaseConnectionEnvProjection::class)->project($connection, $prefix)['values'];
            foreach ($fields as $key => $value) {
                InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => $key, 'env_value' => $value]);
            }
            $values += $fields;
        }
        $endpoints = app(ProductionDatabaseEndpoints::class);
        expect(fn () => $endpoints->project($other->id, $values))->toThrow(ResourceOperationException::class)
            ->and(fn () => $endpoints->project($instance->id, [...$values, 'DB_PASSWORD' => 'override']))->toThrow(ResourceOperationException::class)
            ->and(fn () => $endpoints->project($instance->id, [...$values, 'DATABASE_URL' => 'override']))->toThrow(ResourceOperationException::class);
        $run = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, str_repeat('e', 40));
        $files = app(NativeInstanceEnvironmentSync::class)->admittedFiles($run);
        expect($files['sql'])->toHaveCount(2)->and($files['sql'][0]['host'])->toBe('10.44.0.7')
            ->and($files['sql'][0]['listen'])->not->toBe($files['sql'][1]['listen'])
            ->and($files['sql'][0]['password'])->toBe($secret)
            ->and($files['content'])->toContain($files['sql'][0]['listen'], $files['sql'][1]['listen'])
            ->and(json_encode($run->input, JSON_THROW_ON_ERROR))->not->toContain($secret, '127.0.0.1');
        $serverProcess->update(['runtime_config' => ['ports' => ['127.0.0.1:55432:5432']]]);
        expect(fn () => $endpoints->project($instance->id, $values))->toThrow(ResourceOperationException::class)
            ->and(fn () => app(NativeInstanceEnvironmentSync::class)->admittedFiles($run))->toThrow(ResourceOperationException::class);
    });

    it('projects a managed Valkey user onto its own guest loopback and rewrites only its host and port', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-placement');
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379'], ['database' => '2']);
        $projected = app(ProductionDatabaseEndpoints::class)->project($instance->id, $valkey['values']);
        $listen = long2ip(0x7F000000 | (0x400000 + $valkey['target']->id));
        expect($projected['values'])->toBe([...$valkey['values'], 'REDIS_HOST' => $listen, 'REDIS_PORT' => '56379'])
            ->and($projected['values']['REDIS_PASSWORD'])->toBe('private-redis-'.$instance->id)
            ->and($projected['values']['REDIS_USERNAME'])->toBe('redis-'.$instance->id)
            ->and($projected['values']['REDIS_DATABASE'])->toBe('2')
            ->and($projected['sql'])->toBe([['target_id' => $valkey['target']->id, 'connection_id' => $valkey['connection']->id, 'prefix' => 'REDIS', 'driver' => 'redis',
                'host' => '10.44.0.7', 'port' => 56379, 'listen' => $listen, 'database' => '2',
                'username' => 'redis-'.$instance->id, 'password' => 'private-redis-'.$instance->id]]);
        $run = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, str_repeat('e', 40));
        $files = app(NativeInstanceEnvironmentSync::class)->admittedFiles($run);
        expect($files['sql'])->toBe($projected['sql'])->and($files['content'])->toContain($listen)->not->toContain('10.44.0.7')
            ->and(json_encode($run->input, JSON_THROW_ON_ERROR))->not->toContain('private-redis-'.$instance->id);
    });

    it('refuses a Valkey user whose server is unverified, missing, public-only or unmanaged', function (): void {
        $refused = function (int $instanceId, array $values): void {
            try {
                app(ProductionDatabaseEndpoints::class)->project($instanceId, $values);
                $this->fail('The Valkey endpoint was admitted.');
            } catch (ResourceOperationException $error) {
                expect($error->errorCode)->toBe('deployment.database_endpoint_unconfirmed');
            }
        };
        $instance = appProdReleasePlacement($this->prod, 'valkey-refusals');
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        foreach ([['127.0.0.1:56379:6379'], ['0.0.0.0:56379:6379'], ['56379:6379'], ['10.44.0.7:56379:6380'], ['10.44.0.7:56379:6379/udp'], []] as $ports) {
            $valkey['process']->update(['runtime_config' => ['ports' => $ports]]);
            $refused($instance->id, $valkey['values']);
        }
        $valkey['process']->update(['runtime_config' => ['ports' => ['10.44.0.7:56379:6379']]]);
        $valkey['server']->update(['status' => 'failed']);
        $refused($instance->id, $valkey['values']);
        $valkey['server']->update(['status' => 'active']);
        $valkey['process']->update(['runtime' => 'systemd']);
        $refused($instance->id, $valkey['values']);
        $valkey['process']->update(['runtime' => 'docker']);
        $this->prod->update(['wireguard_ip' => '203.0.113.7']);
        $refused($instance->id, $valkey['values']);
        $this->prod->update(['wireguard_ip' => '10.44.0.7']);
        expect(app(ProductionDatabaseEndpoints::class)->project($instance->id, $valkey['values'])['sql'])->toHaveCount(1);
        $valkey['connection']->forceFill(['database_server_id' => null])->save();
        $refused($instance->id, $valkey['values']);
    });

    it('accepts a Valkey user without an index while SQL still needs a database name', function (): void {
        $endpoints = app(ProductionDatabaseEndpoints::class);
        foreach ([null, ''] as $index => $database) {
            $instance = appProdReleasePlacement($this->prod, 'valkey-index-'.$index);
            $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379 + $index, ['10.44.0.7:'.(56379 + $index).':6379'], ['database' => $database]);
            $rows = $endpoints->project($instance->id, $valkey['values'])['sql'];
            expect($rows)->toHaveCount(1)->and($rows[0]['database'])->toBe($database);
            foreach (['mysql' => 3306, 'pgsql' => 5432] as $driver => $native) {
                $instance = appProdReleasePlacement($this->prod, $driver.'-empty-'.$index);
                $port = 50000 + $native + $index;
                $sql = appProdReleaseDatabase($this->prod, $instance, $driver, 'DB', $port, ['10.44.0.7:'.$port.':'.$native], ['database' => $database]);
                expect(fn () => $endpoints->project($instance->id, $sql['values']))->toThrow(ResourceOperationException::class, 'verified private server endpoint');
                $sql['connection']->forceFill(['database' => 'app'])->save();
                $values = app(DatabaseConnectionEnvProjection::class)->project($sql['connection']->refresh(), 'DB')['values'];
                expect($endpoints->project($instance->id, $values)['sql'])->toHaveCount(1);
            }
        }
    });

    it('refuses a URL or socket override of an attached Valkey prefix', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-override');
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        $endpoints = app(ProductionDatabaseEndpoints::class);
        foreach (['REDIS_URL' => 'redis://10.44.0.9:6379', 'REDIS_SOCKET' => '/run/valkey.sock'] as $key => $value) {
            expect(fn () => $endpoints->project($instance->id, [...$valkey['values'], $key => $value]))
                ->toThrow(ResourceOperationException::class, 'verified private server endpoint')
                ->and($endpoints->project($instance->id, [...$valkey['values'], $key => ''])['sql'])->toHaveCount(1);
        }
        expect($endpoints->project($instance->id, [...$valkey['values'], 'CACHE_URL' => 'redis://elsewhere'])['sql'])->toHaveCount(1);
    });

    it('keeps an SQL login’s loopback and device when a Valkey user joins it', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-beside-sql');
        $sql = appProdReleaseDatabase($this->prod, $instance, 'pgsql', 'DB', 55432, ['10.44.0.7:55432:5432']);
        $endpoints = app(ProductionDatabaseEndpoints::class);
        $alone = $endpoints->project($instance->id, $sql['values']);
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        $cache = DatabaseConnection::query()->forceCreate(['slug' => 'cache-'.$instance->id, 'driver' => 'redis', 'node_id' => $this->prod->id,
            'database_server_id' => $valkey['server']->id, 'host' => '10.44.0.7', 'port' => 56379, 'database' => '1', 'username' => 'cache', 'password' => 'private-cache']);
        $second = DatabaseConnectionTarget::query()->create(['instance_id' => $instance->id, 'database_connection_id' => $cache->id,
            'prefix' => 'CACHE_REDIS', 'network' => 'wireguard']);
        $cacheValues = app(DatabaseConnectionEnvProjection::class)->project($cache, 'CACHE_REDIS')['values'];
        $both = $endpoints->project($instance->id, [...$sql['values'], ...$valkey['values'], ...$cacheValues]);
        expect($both['sql'][0])->toBe($alone['sql'][0])
            ->and($both['values']['DB_HOST'])->toBe($alone['values']['DB_HOST'])
            ->and($both['sql'][0]['listen'])->toBe(long2ip(0x7F000000 | (0x400000 + $sql['target']->id)))
            ->and(array_column($both['sql'], 'target_id'))->toBe([$sql['target']->id, $valkey['target']->id, $second->id])
            ->and(count(array_unique(array_column($both['sql'], 'listen'))))->toBe(3)
            ->and($both['sql'][1]['host'].':'.$both['sql'][1]['port'])->toBe($both['sql'][2]['host'].':'.$both['sql'][2]['port']);
    });

    it('rolls back to a release without a later Valkey attachment with neither its listener nor its keys', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-rollback');
        $deploy = app(StartInstanceDeployAction::class);
        [$a, $b] = [str_repeat('a', 40), str_repeat('b', 40)];
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $a));
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        $withValkey = $deploy->execute($instance->refresh(), 'operator', null, $b);
        $member = $valkey['target']->id.':'.$valkey['connection']->id;
        expect($withValkey->input['direct_environment']['sql_members'])->toBe([$member]);
        appProdReleaseReceipt($withValkey);
        $back = app(StartInstanceRollbackAction::class)->execute($instance->refresh(), substr($a, 0, 12), 'operator', null);
        $files = app(NativeInstanceEnvironmentSync::class)->admittedFiles($back);
        expect($back->input['direct_environment']['release_members'])->toBe([])
            ->and($files['sql'])->toBe([])->and($files['content'])->not->toContain('REDIS_', '127.64.');
        appProdReleaseReceipt($back);
        expect($instance->refresh()->production_release['members'])->toBe([$a => [], $b => [$member]]);
        $forward = app(StartInstanceRollbackAction::class)->execute($instance->refresh(), substr($b, 0, 12), 'operator', null);
        expect(array_column(app(NativeInstanceEnvironmentSync::class)->admittedFiles($forward)['sql'], 'target_id'))->toBe([$valkey['target']->id]);
    });

    it('refuses Valkey URL and socket overrides in Process and Instance environments before mapping host paths', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-process-override');
        appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        $deploy = fn () => app(StartInstanceDeployAction::class)->execute($instance->refresh(), 'operator', null, str_repeat('e', 40));
        foreach (['REDIS_URL' => 'redis://10.44.0.9:6379', 'REDIS_SOCKET' => '/opt/orbit/valkey.sock'] as $key => $value) {
            $process = Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'worker',
                'runtime' => 'systemd', 'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
                'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => [$key => $value]]]);
            appProdReleaseEndpointRefused($deploy);
            $process->delete();
            $stored = InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => $key, 'env_value' => $value]);
            appProdReleaseEndpointRefused($deploy);
            $stored->delete();
        }
        expect($deploy()->input['direct_environment']['sql_members'])->toHaveCount(1);
    });

    it('refuses a stopped Valkey server and a LAN attachment whose Node lost its LAN address', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-stopped');
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379', '192.168.40.7:56379:6379']);
        $endpoints = app(ProductionDatabaseEndpoints::class);
        $valkey['process']->update(['desired_state' => 'stopped']);
        appProdReleaseEndpointRefused(fn () => $endpoints->project($instance->id, $valkey['values']));
        $valkey['process']->update(['desired_state' => 'running', 'status' => 'failed']);
        appProdReleaseEndpointRefused(fn () => $endpoints->project($instance->id, $valkey['values']));
        $valkey['process']->update(['status' => 'active']);
        $this->prod->update(['lan_ip' => '192.168.40.7']);
        $valkey['target']->update(['network' => 'lan']);
        $lan = app(DatabaseConnectionEnvProjection::class)->project($valkey['connection'], 'REDIS', 'lan', $this->prod->refresh())['values'];
        expect($endpoints->project($instance->id, $lan)['sql'][0]['host'])->toBe('192.168.40.7');
        $this->prod->update(['lan_ip' => null]);
        appProdReleaseEndpointRefused(fn () => $endpoints->project($instance->id, $lan));
    });

    it('admits a sole Valkey attachment under a DB_ prefix and keeps a zero-padded index as recorded', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-db-prefix');
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'DB_CACHE', 56379, ['10.44.0.7:56379:6379'], ['database' => '01']);
        $projected = app(ProductionDatabaseEndpoints::class)->project($instance->id, $valkey['values']);
        expect($projected['values']['DB_CACHE_DATABASE'])->toBe('01')->and($projected['sql'][0]['database'])->toBe('01')
            ->and($projected['values']['DB_CACHE_HOST'])->toBe($projected['sql'][0]['listen']);
        appProdReleaseEndpointRefused(fn () => app(ProductionDatabaseEndpoints::class)->project($instance->id, [...$valkey['values'], 'DB_HOST' => '10.44.0.9']));
        $valkey['connection']->forceFill(['database' => '1000'])->save();
        appProdReleaseEndpointRefused(fn () => app(ProductionDatabaseEndpoints::class)->project($instance->id, $valkey['values']));
    });

    it('rolls back without a Valkey connection that replaced the one its release served under the same target', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-replaced');
        $deploy = app(StartInstanceDeployAction::class);
        [$a, $b] = [str_repeat('a', 40), str_repeat('b', 40)];
        $first = appProdReleaseDatabase($this->prod, $instance, 'redis', 'CACHE', 56379, ['10.44.0.7:56379:6379']);
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $a));
        $second = appProdReleaseDatabase($this->prod, appProdReleasePlacement($this->prod, 'valkey-replaced-other'), 'redis', 'OTHER', 56380, ['10.44.0.7:56380:6379']);
        $first['target']->update(['database_connection_id' => $second['connection']->id]);
        foreach (app(DatabaseConnectionEnvProjection::class)->project($second['connection'], 'CACHE')['values'] as $key => $value) {
            InstanceEnvironmentValue::query()->where('instance_id', $instance->id)->where('env_key', $key)->update(['env_value' => Crypt::encryptString($value)]);
        }
        appProdReleaseReceipt($deploy->execute($instance->refresh(), 'operator', null, $b));
        $back = app(StartInstanceRollbackAction::class)->execute($instance->refresh(), substr($a, 0, 12), 'operator', null);
        $files = app(NativeInstanceEnvironmentSync::class)->admittedFiles($back);
        expect($back->input['direct_environment']['release_members'])->toBe([$first['target']->id.':'.$first['connection']->id])
            ->and($files['sql'])->toBe([])->and($files['content'])->not->toContain('CACHE_', '56380');
    });

    it('keeps the Valkey routes of a release that went live before a later step failed', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-failed-after');
        $deploy = app(StartInstanceDeployAction::class);
        [$a, $b] = [str_repeat('a', 40), str_repeat('b', 40)];
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $a));
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        appProdReleaseReceipt($deploy->execute($instance->refresh(), 'operator', null, $b), status: 'failed');
        expect($instance->refresh()->production_release['live'])->toBe($b);
        appProdReleaseReceipt(app(StartInstanceRollbackAction::class)->execute($instance, substr($a, 0, 12), 'operator', null));
        $forward = app(StartInstanceRollbackAction::class)->execute($instance->refresh(), substr($b, 0, 12), 'operator', null);
        expect(array_column(app(NativeInstanceEnvironmentSync::class)->admittedFiles($forward)['sql'], 'target_id'))->toBe([$valkey['target']->id]);
    });

    it('applies the selected release membership to .env.testing and to the next environment sync', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-testing');
        $deploy = app(StartInstanceDeployAction::class);
        [$a, $b] = [str_repeat('a', 40), str_repeat('b', 40)];
        appProdReleaseDatabase($this->prod, $instance, 'pgsql', 'DB', 55432, ['10.44.0.7:55432:5432'],
            ['owner_instance_id' => $instance->id, 'test_database' => 'db_test']);
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $a));
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        $withValkey = $deploy->execute($instance->refresh(), 'operator', null, $b);
        expect(app(NativeInstanceEnvironmentSync::class)->admittedFiles($withValkey)['testing']['content'])->toContain('REDIS_PASSWORD');
        appProdReleaseReceipt($withValkey);
        $back = app(StartInstanceRollbackAction::class)->execute($instance->refresh(), substr($a, 0, 12), 'operator', null);
        $files = app(NativeInstanceEnvironmentSync::class)->admittedFiles($back);
        expect($files['testing']['content'])->toContain('DB_DATABASE="db_test"')->not->toContain('REDIS_', $valkey['values']['REDIS_PASSWORD'])
            ->and($files['content'])->not->toContain('REDIS_');
        appProdReleaseReceipt($back);
        InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => 'APP_DEBUG', 'env_value' => 'false']);
        // The sync's plan, as admission records it for the engine's planner (which this in-memory test cannot reach).
        $target = ProductionContainerRelease::target($instance->refresh());
        $context = app(InstanceEnvironmentContextResolver::class)->resolve($instance, true, productionContainer: true);
        $sync = (new Operation)->forceFill(['kind' => 'instance.sync_environment', 'target_id' => $instance->id, 'node_id' => $instance->node_id,
            'input' => ['instance_id' => $instance->id, 'production_control' => $target, 'force' => false,
                'direct_environment' => app(NativeInstanceEnvironmentSync::class)->plan($context, includeRuntime: false,
                    releaseMembers: ProductionContainerRelease::members($instance, $target['release']))]]);
        $synced = app(NativeInstanceEnvironmentSync::class)->admittedFiles($sync);
        expect($sync->input['direct_environment']['release_members'])->toBe($instance->production_release['members'][$a])
            ->and(array_column($synced['sql'], 'prefix'))->toBe(['DB'])
            ->and($synced['content'])->toContain('APP_DEBUG="false"')->not->toContain('REDIS_')
            ->and($synced['testing']['content'])->not->toContain('REDIS_');
    });

    it('keeps SQL and SQLite admission and Process overrides exactly as before', function (): void {
        $sqlite = appProdReleasePlacement($this->prod, 'sqlite-worker');
        foreach (['DB_CONNECTION' => 'sqlite', 'DB_DATABASE' => '/srv/shared/database.sqlite'] as $key => $value) {
            InstanceEnvironmentValue::query()->create(['instance_id' => $sqlite->id, 'env_key' => $key, 'env_value' => $value]);
        }
        $worker = fn (Instance $instance, array $environment): Process => Process::query()->create(['owner_type' => Instance::MorphAlias,
            'owner_id' => $instance->id, 'name' => 'worker-'.count($environment).'-'.$instance->id, 'runtime' => 'systemd', 'working_directory' => $instance->checkout_path,
            'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
            'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => $environment]]);
        $worker($sqlite, ['DATABASE_URL' => 'sqlite:///srv/shared/other.sqlite', 'DB_URL' => 'x', 'DB_SOCKET' => '/run/x.sock']);
        expect(app(StartInstanceDeployAction::class)->execute($sqlite, 'operator', null, str_repeat('e', 40)))->toBeInstanceOf(Operation::class);
        $instance = appProdReleasePlacement($this->prod, 'sql-contract');
        $report = appProdReleaseDatabase($this->prod, $instance, 'pgsql', 'REPORT', 55432, ['10.44.0.7:55432:5432']);
        $worker($instance, ['REPORT_URL' => 'pgsql://elsewhere', 'REPORT_SOCKET' => '/run/pg.sock']);
        expect(app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, str_repeat('e', 40)))->toBeInstanceOf(Operation::class);
        $endpoints = app(ProductionDatabaseEndpoints::class);
        $report['process']->update(['desired_state' => 'stopped', 'status' => 'provisioning']);
        expect($endpoints->project($instance->id, $report['values'])['sql'])->toHaveCount(1);
        $report['target']->update(['network' => 'lan']);
        expect(fn () => $endpoints->project($instance->id, $report['values']))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('database.lan_unavailable'));
    });

    it('lets a worker stop or be destroyed despite a Valkey override that blocks every control that runs it', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-worker-controls');
        appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        appProdReleaseReceipt(app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, str_repeat('d', 40)));
        $admission = app(ProcessOperationAdmission::class);
        $create = fn (array $environment): Process => Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id,
            'name' => 'worker-'.md5(json_encode($environment, JSON_THROW_ON_ERROR)), 'runtime' => 'systemd', 'working_directory' => $instance->checkout_path,
            'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
            'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => $environment]]);
        $process = $create(['REDIS_URL' => 'redis://10.44.0.9:6379']);
        appProdReleaseEndpointRefused(fn () => $admission->execute($process, 'restart'));
        expect($admission->execute($process, 'stop')->kind)->toBe('process.stop');
        $process->refresh()->update(['status' => 'active']);
        Operation::query()->where('target_type', 'process')->update(['status' => 'succeeded', 'lock_key' => null]);
        expect($admission->execute($process->refresh(), 'destroy')->kind)->toBe('process.destroy');
    });

    it('lets a worker name only the attached listener as its Valkey host and port', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-worker-host');
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'REDIS', 56379, ['10.44.0.7:56379:6379']);
        $listen = ProductionDatabaseEndpoints::listener($valkey['target']->id);
        $deploy = fn () => app(StartInstanceDeployAction::class)->execute($instance->refresh(), 'operator', null, str_repeat('e', 40));
        foreach ([['REDIS_HOST' => '10.44.0.9'], ['REDIS_PORT' => '6381'], ['REDIS_HOST' => $listen, 'REDIS_PORT' => '6381'], ['REDIS_HOST' => '10.44.0.7'],
            ['REDIS_HOST' => ''], ['REDIS_PORT' => ''], ['REDIS_HOST' => $listen, 'REDIS_PORT' => '']] as $environment) {
            $process = Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'worker',
                'runtime' => 'systemd', 'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
                'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => $environment]]);
            appProdReleaseEndpointRefused($deploy);
            $process->delete();
        }
        Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'worker',
            'runtime' => 'systemd', 'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
            'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => ['REDIS_HOST' => $listen, 'REDIS_PORT' => '56379', 'REDIS_URL' => '']]]);
        expect($deploy()->input['direct_environment']['sql_members'])->toHaveCount(1);
    });

    it('admits a worker naming a Valkey listener only while the selected container serves it', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-worker-release');
        $deploy = app(StartInstanceDeployAction::class);
        $admission = app(ProcessOperationAdmission::class);
        [$a, $b] = [str_repeat('a', 40), str_repeat('b', 40)];
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $a));
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'CACHE', 56379, ['10.44.0.7:56379:6379']);
        $listen = ProductionDatabaseEndpoints::listener($valkey['target']->id);
        $process = Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'worker',
            'runtime' => 'systemd', 'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
            'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => ['CACHE_HOST' => $listen, 'CACHE_PORT' => '56379', 'QUEUE' => 'default']]]);
        // A still serves without the Valkey proxy: no control may install a unit that names its listener.
        foreach (['update', 'start', 'restart'] as $verb) {
            appProdReleaseEndpointRefused(fn () => $admission->execute($process->refresh(), $verb));
        }
        appProdReleaseReceipt($deploy->execute($instance->refresh(), 'operator', null, $b));
        $restart = $admission->execute($process->refresh(), 'restart');
        expect($restart->kind)->toBe('process.restart');
        Operation::query()->whereKey($restart->id)->update(['status' => 'succeeded', 'lock_key' => null]);
        $process->refresh()->update(['status' => 'active']);
        $back = app(StartInstanceRollbackAction::class)->execute($instance->refresh(), substr($a, 0, 12), 'operator', null);
        $units = (fn (): array => $this->material($instance->refresh(), true))->call(app(ProductionContainerRelease::class))['units'];
        $worker = collect($units)->firstWhere('name', app(SystemdProcessRenderer::class)->unitName($process));
        expect(json_encode($worker, JSON_THROW_ON_ERROR))->not->toContain($listen, 'CACHE_')->toContain('QUEUE')
            ->and(app(NativeInstanceEnvironmentSync::class)->admittedFiles($back)['sql'])->toBe([]);
        appProdReleaseReceipt($back);
        appProdReleaseEndpointRefused(fn () => $admission->execute($process->refresh(), 'restart'));
        expect($admission->execute($process->refresh(), 'stop')->kind)->toBe('process.stop');
    });

    it('admits unrelated worker environment values containing 127.64+ addresses', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-worker-no-proxy');
        $deploy = app(StartInstanceDeployAction::class);
        $sha = str_repeat('a', 40);
        Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'worker',
            'runtime' => 'systemd', 'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
            'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => [
                'NO_PROXY' => '127.64.0.0/10', 'METRICS_URL' => 'http://127.99.0.1:9090', 'BUILD_LABEL' => 'build-127.900.1.2']]]);
        $run = $deploy->execute($instance, 'operator', null, $sha);
        expect($run->kind)->toBe('instance.deploy');
    });

    it('refuses a worker URL or socket for a Valkey attachment that the rollback omits, and drops the rest of its keys', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-worker-login');
        $deploy = app(StartInstanceDeployAction::class);
        [$a, $b] = [str_repeat('a', 40), str_repeat('b', 40)];
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null, $a));
        $valkey = appProdReleaseDatabase($this->prod, $instance, 'redis', 'CACHE', 56379, ['10.44.0.7:56379:6379'], ['database' => '3']);
        appProdReleaseReceipt($deploy->execute($instance->refresh(), 'operator', null, $b));
        $login = ['CACHE_CONNECTION' => 'redis', 'CACHE_DATABASE' => '3', 'CACHE_USERNAME' => 'cache-'.$instance->id, 'CACHE_PASSWORD' => 'private-cache-'.$instance->id,
            'CACHE_HOST' => ProductionDatabaseEndpoints::listener($valkey['target']->id), 'CACHE_PORT' => '56379', 'QUEUE' => 'default'];
        $process = Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'worker',
            'runtime' => 'systemd', 'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
            'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => $login]]);
        foreach (['CACHE_URL' => 'redis://10.44.0.9:6379', 'CACHE_SOCKET' => '/run/valkey.sock'] as $key => $value) {
            $process->update(['runtime_config' => [...$process->runtime_config, 'environment' => [...$login, $key => $value]]]);
            appProdReleaseEndpointRefused(fn () => app(StartInstanceRollbackAction::class)->execute($instance->refresh(), substr($a, 0, 12), 'operator', null));
        }
        $process->update(['runtime_config' => [...$process->runtime_config, 'environment' => [...$login, 'CACHE_URL' => '']]]);
        $back = app(StartInstanceRollbackAction::class)->execute($instance->refresh(), substr($a, 0, 12), 'operator', null);
        $units = (fn (): array => $this->material($instance->refresh(), true))->call(app(ProductionContainerRelease::class))['units'];
        $worker = json_encode(collect($units)->firstWhere('name', app(SystemdProcessRenderer::class)->unitName($process)), JSON_THROW_ON_ERROR);
        expect($worker)->not->toContain('CACHE_', $login['CACHE_PASSWORD'])->toContain('QUEUE');
        appProdReleaseReceipt($back);
        appProdReleaseEndpointRefused(fn () => app(ProcessOperationAdmission::class)->execute($process->refresh(), 'update'));
        $process->update(['runtime_config' => [...$process->runtime_config, 'environment' => array_diff_key($login, array_flip(['CACHE_HOST', 'CACHE_PORT']))]]);
        $update = app(ProcessOperationAdmission::class)->execute($process->refresh(), 'update');
        expect(json_encode(app(ProcessOperationSecrets::class)->resolve($update, $process->id, '', 'installation')->value, JSON_THROW_ON_ERROR))
            ->not->toContain('CACHE_', $login['CACHE_PASSWORD'])->toContain('QUEUE');
    });

    it('installs a timer whatever the Valkey routes of a worker it neither installs nor starts', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'valkey-timer');
        $process = Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'worker',
            'runtime' => 'systemd', 'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
            'runtime_config' => ['command' => ['php', 'artisan', 'queue:work'], 'environment' => ['CACHE_PORT' => '']]]);
        appProdReleaseReceipt(app(StartInstanceDeployAction::class)->execute($instance, 'operator', null, str_repeat('a', 40)));
        appProdReleaseDatabase($this->prod, $instance, 'redis', 'CACHE', 56379, ['10.44.0.7:56379:6379']);
        appProdReleaseEndpointRefused(fn () => app(ProcessOperationAdmission::class)->execute($process->refresh(), 'restart'));
        $schedule = Schedule::query()->create(['target_type' => Instance::MorphAlias, 'target_id' => $instance->id, 'host_node_id' => $this->prod->id,
            'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'php artisan schedule:run', 'timeout_seconds' => 60,
            'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'node']);
        $operation = Operation::query()->create(['kind' => 'schedule.create', 'target_type' => 'instance_schedules', 'target_id' => $instance->id,
            'node_id' => $this->prod->id, 'status' => 'queued', 'input' => ['id' => $schedule->id, 'production_control' => ProductionContainerRelease::target($instance->refresh())]]);
        $frames = new ArrayObject;
        $socket = Mockery::mock(WebSocketClient::class);
        $socket->shouldReceive('connect', 'close')->andReturnNull();
        $socket->shouldReceive('isConnected')->andReturnTrue();
        $socket->shouldReceive('send')->andReturnUsing(fn (array $frame) => $frames->append($frame));
        $socket->shouldReceive('receive')->andReturnUsing(function () use ($frames): array {
            $message = $frames[count($frames) - 1];

            return [['id' => $message['id'], 'type' => 'vault.put', 'payload' => ['data' => ['vaultName' => $message['payload']['vaultName'],
                'secretKey' => $message['payload']['key'], 'vaultType' => 'local_encryption']]]];
        });
        app()->instance(WebSocketClient::class, $socket);
        config(['swamp.address' => '192.0.2.209', 'swamp.ca_path' => __FILE__, 'swamp.run_token' => 'fixture']);
        app(ScheduleControlProjection::class)->input($operation);
        $plan = json_decode($frames[0]['payload']['value'], true, flags: JSON_THROW_ON_ERROR);
        expect(array_column($plan['units'], 'name'))->toBe(['orbit-schedule-'.$schedule->id.'.service', 'orbit-schedule-'.$schedule->id.'.timer']);
    });

    it('refuses an unmanaged database before it admits the first switch', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'unmanaged-sql', str_repeat('a', 40));
        foreach (['DB_HOST' => 'private-host', 'DB_PASSWORD' => 'private-sentinel'] as $name => $value) {
            InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => $name, 'env_value' => $value]);
        }
        try {
            app(StartInstanceDeployAction::class)->execute($instance, 'operator', null);
            $this->fail('The unmanaged SQL endpoint was admitted.');
        } catch (ResourceOperationException $error) {
            expect($error->errorCode)->toBe('deployment.database_endpoint_unconfirmed')
                ->and($error->getMessage())->not->toContain('private-host', 'private-sentinel');
        }
        expect($instance->refresh()->production_release_started_at)->toBeNull()->and($instance->production_release)->toBeNull();
    });

    it('hands a fresh clone releases/initial to the first move as the checkout it adopts', function (): void {
        $sha = str_repeat('c', 40);
        $instance = appProdReleasePlacement($this->prod, 'fresh-clone', $sha);
        $home = '/home/orbit-app-'.$instance->project_id;
        $operation = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null);
        $frames = new ArrayObject;
        $socket = Mockery::mock(WebSocketClient::class);
        $socket->shouldReceive('connect', 'close')->andReturnNull();
        $socket->shouldReceive('isConnected')->andReturnTrue();
        $socket->shouldReceive('send')->andReturnUsing(fn (array $frame) => $frames->append($frame));
        $socket->shouldReceive('receive')->andReturnUsing(function () use ($frames): array {
            $message = $frames[count($frames) - 1];

            return [['id' => $message['id'], 'type' => 'vault.put', 'payload' => ['data' => ['vaultName' => $message['payload']['vaultName'],
                'secretKey' => $message['payload']['key'], 'vaultType' => 'local_encryption']]]];
        });
        app()->instance(WebSocketClient::class, $socket);
        config(['swamp.address' => '192.0.2.209', 'swamp.ca_path' => __FILE__, 'swamp.run_token' => 'fixture',
            'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' test']);
        $direct = app(DirectOperation::class);
        $inputs = $direct->workflowInputs($operation);
        $key = 'production-release-operation-'.$operation->id;
        app(DirectOperation::class)->workflowInputs($operation);
        $private = json_decode($frames[0]['payload']['value'], true, flags: JSON_THROW_ON_ERROR);
        expect($private['legacy'])->toMatchArray(['home' => $home, 'checkout' => $home.'/releases/initial', 'commit' => $sha]);
    });

    it('serves an undeployed clone preview the fixed unavailable response and no checkout file until a release serves it', function (): void {
        $candidate = appProdReleasePlacement($this->prod, 'clone-candidate', str_repeat('b', 40));
        $instance = appProdReleasePlacement($this->prod, 'undeployed-preview', str_repeat('c', 40));
        $instance->forceFill(['clone_candidate_id' => $candidate->id])->save();
        $route = $instance->routes()->firstOrFail();
        $render = fn (): string => app(DevelopmentCaddyConfigRenderer::class)->render(collect([app(DevelopmentSiteRepository::class)->workloadSite($instance->refresh(), $route)]));
        $undeployed = $render();
        $site = substr($undeployed, (int) strpos($undeployed, 'route {'));
        expect($site)->toContain("import /var/lib/orbit/production/{$instance->id}/selected/*.caddy")
            ->and($site)->toContain(DevelopmentCaddyConfigRenderer::UndeployedResponse)
            ->and(strpos($site, 'respond "Orbit Route unavailable" 503'))->toBeLessThan(strpos($site, 'file_server'))
            ->and(strpos($site, 'import /var/lib/orbit/production/'))->toBeLessThan(strpos($site, 'respond "Orbit Route unavailable'));
        $instance->forceFill(['production_release' => ['live' => str_repeat('c', 40), 'old' => null]])->save();
        expect($render())->not->toContain('Orbit Route unavailable')
            ->and(app(DevelopmentCaddyConfigRenderer::class)->render(collect([app(DevelopmentSiteRepository::class)->workloadSite($candidate, $candidate->routes()->firstOrFail())])))
            ->not->toContain('Orbit Route unavailable');
    });

    it('adopts an existing checkout at the proven serving commit', function (): void {
        $serving = str_repeat('c', 40);
        $instance = appProdReleasePlacement($this->prod, 'legacy', $serving);
        $deploy = app(StartInstanceDeployAction::class);
        expect(fn () => $deploy->execute($instance, 'operator', null, str_repeat('d', 40)))->toThrow(ResourceOperationException::class);
        $operation = $deploy->execute($instance, 'operator', null);
        expect($operation->input['commit'])->toBe($serving)
            ->and($operation->input['production_release']['expected_live'])->toBeNull();
    });

    it('discovers ad hoc container Schedule timers for release handover', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'ad-hoc-timers', str_repeat('c', 40));
        $enabled = Schedule::query()->create([
            'target_type' => Instance::MorphAlias, 'target_id' => $instance->id, 'host_node_id' => $instance->node_id,
            'name' => 'enabled', 'trigger' => 'container', 'calendar' => 'minutely', 'command' => 'true',
            'desired_timer_state' => 'enabled', 'status' => 'active',
        ]);
        $disabled = Schedule::query()->create([
            'target_type' => Instance::MorphAlias, 'target_id' => $instance->id, 'host_node_id' => $instance->node_id,
            'name' => 'disabled', 'trigger' => 'container', 'calendar' => 'minutely', 'command' => 'false',
            'desired_timer_state' => 'disabled', 'status' => 'active',
        ]);

        $work = app(ProductionContainerUnits::class)->forInstance($instance);
        expect($work['timers'])->toBe(['orbit-schedule-'.$enabled->id.'.timer'])
            ->and(array_column($work['units'], 'desired', 'name'))
            ->toMatchArray(['orbit-schedule-'.$enabled->id.'.timer' => 'running', 'orbit-schedule-'.$disabled->id.'.timer' => 'stopped'])
            ->and($work['host_units'])->toContain('orbit-schedule-'.$enabled->id.'.timer', 'orbit-schedule-'.$disabled->id.'.timer');
    });

    it('maps exact host paths in Process argv, Process environment and the rendered environment to the container', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'host-paths', str_repeat('c', 40));
        $home = '/home/orbit-app-'.$instance->project_id;
        Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'ssr', 'runtime' => 'systemd',
            'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
            'runtime_config' => ['command' => ['/usr/bin/php8.5', 'artisan', 'inertia:start-ssr', '--runtime=/opt/orbit/vite-plus/js_runtime/node/24.22.1/bin/node',
                '--bundle='.$home.'/current/bootstrap/ssr/ssr.mjs'], 'environment' => ['SSR_NODE' => '/opt/orbit/vite-plus/js_runtime/node/24.22.1/bin/node']]]);
        InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => 'OG_IMAGE_NODE_BINARY', 'env_value' => '/opt/orbit/vite-plus/js_runtime/node/24.22.1/bin/node']);

        $unit = app(ProductionContainerUnits::class)->forInstance($instance)['units'][0];
        expect($unit['content'])->toContain('ExecStart="/opt/orbit-runtime/current/php/8.5/bin/php" "artisan" "inertia:start-ssr" "--runtime=/opt/orbit-runtime/current/bin/node" "--bundle=/srv/workspace/current/bootstrap/ssr/ssr.mjs"')
            ->not->toContain('/opt/orbit/')->not->toContain($home)
            ->and($unit['environment_file']['content'] ?? '')->not->toContain('/opt/orbit/');
        $operation = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null);
        expect(app(NativeInstanceEnvironmentSync::class)->admittedFiles($operation)['content'])
            ->toContain('OG_IMAGE_NODE_BINARY="/opt/orbit-runtime/current/bin/node"')->not->toContain('/opt/orbit/');
    });

    it('refuses an unmappable host path before any change and names the Process argument or environment key', function (): void {
        foreach (['process' => 'Process [', 'environment' => 'Environment key [OG_IMAGE_CHROME_PATH]'] as $where => $named) {
            $instance = appProdReleasePlacement($this->prod, 'host-refusal-'.$where, str_repeat('c', 40));
            if ($where === 'process') {
                Process::query()->create(['owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id, 'name' => 'og', 'runtime' => 'systemd',
                    'working_directory' => $instance->checkout_path, 'desired_state' => 'running', 'restart_policy' => 'always', 'status' => 'active',
                    'runtime_config' => ['command' => ['php', 'artisan', 'og:serve', '--chrome=/opt/orbit/chrome/chrome']]]);
            } else {
                InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => 'OG_IMAGE_CHROME_PATH', 'env_value' => '/opt/orbit/chrome/chrome']);
            }
            try {
                app(StartInstanceDeployAction::class)->execute($instance, 'operator', null);
                $this->fail('A host-only path was admitted.');
            } catch (ResourceOperationException $error) {
                expect($error->errorCode)->toBe('deployment.host_path_unsupported')
                    ->and($error->getMessage())->toContain($named, '[/opt/orbit/chrome/chrome]');
            }
            expect(Operation::query()->where('target_id', $instance->id)->where('kind', 'instance.deploy')->exists())->toBeFalse()
                ->and($instance->refresh()->production_release_started_at)->toBeNull();
        }
    });

    it('maps a Vite+ Node path only at the runtime folder Node version and refuses another version with both versions', function (): void {
        $paths = app(ContainerHostPaths::class);
        $instance = appProdReleasePlacement($this->prod, 'host-node-version', str_repeat('c', 40));
        $runtime = app(ContainerProcessCommands::class)->version('node');
        expect($runtime)->toMatch('/\A[0-9]+[.][0-9]+[.][0-9]+\z/');
        foreach (['node', 'npm', 'npx'] as $tool) {
            expect($paths->map("/opt/orbit/vite-plus/js_runtime/node/{$runtime}/bin/{$tool}", $instance, '8.5', 'Process [1:ssr] argument'))
                ->toBe("/opt/orbit-runtime/current/bin/{$tool}");
            expect(fn () => $paths->map("--runtime=/opt/orbit/vite-plus/js_runtime/node/22.11.0/bin/{$tool}", $instance, '8.5', 'Process [1:ssr] argument [--runtime]'))
                ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('deployment.host_path_unsupported')
                    ->and($error->getMessage())->toContain('Process [1:ssr] argument [--runtime]', 'Node [22.11.0]', "Node [{$runtime}]"));
        }
    });

    it('maps only the Node\'s managed headless Chrome version and release folders to the runtime folder\'s Chrome and refuses every other Chrome path', function (): void {
        $instance = appProdReleasePlacement($this->prod, 'host-chrome', str_repeat('c', 40));
        $container = '/opt/orbit-runtime/current/chrome-headless-shell/chrome-headless-shell-linux64/chrome-headless-shell';
        $host = '/opt/orbit/chrome-headless-shell/150.0.7871.24/chrome-headless-shell-linux64/chrome-headless-shell';
        InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => 'OG_IMAGE_CHROME_PATH', 'env_value' => $host]);
        InstanceEnvironmentValue::query()->create(['instance_id' => $instance->id, 'env_key' => 'OG_IMAGE_NODE_BINARY', 'env_value' => '/opt/orbit/vite-plus/js_runtime/node/'.app(ContainerProcessCommands::class)->version('node').'/bin/node']);

        $operation = app(StartInstanceDeployAction::class)->execute($instance, 'operator', null);
        expect(app(NativeInstanceEnvironmentSync::class)->admittedFiles($operation)['content'])
            ->toContain("OG_IMAGE_CHROME_PATH=\"{$container}\"", 'OG_IMAGE_NODE_BINARY="/opt/orbit-runtime/current/bin/node"')->not->toContain('/opt/orbit/');
        $paths = app(ContainerHostPaths::class);
        foreach (['/opt/orbit/chrome-headless-shell/releases/'.str_repeat('a', 64).'/chrome-headless-shell-linux64/chrome-headless-shell',
            '/opt/orbit/chrome-headless-shell/157.0.8103.78/chrome-headless-shell-linux64/chrome-headless-shell'] as $path) {
            expect($paths->map("--chrome={$path}", $instance, '8.5', 'Process [3:og] argument'))->toBe("--chrome={$container}");
        }
        $binary = 'chrome-headless-shell-linux64/chrome-headless-shell';
        foreach (['/opt/orbit/chrome-headless-shell/150.0.7871.24/chrome-headless-shell-linux64/libEGL.so', '/opt/orbit/chrome-headless-shell/current',
            "/opt/orbit/chrome-headless-shell/custom/{$binary}", "/opt/orbit/chrome-headless-shell/current/{$binary}",
            "/opt/orbit/chrome-headless-shell/../{$binary}", "/opt/orbit/chrome-headless-shell/releases/current/{$binary}",
            '/opt/orbit/chrome-headless-shell/releases/'.str_repeat('a', 63)."/{$binary}", '/opt/orbit/chrome-headless-shell/releases/'.str_repeat('A', 64)."/{$binary}",
            '/opt/orbit/chrome-headless-shell/releases/'.str_repeat('a', 65)."/{$binary}", "/opt/orbit/chrome-headless-shell/releases/150.0.7871.24/{$binary}",
            "/opt/orbit/chrome-headless-shell/150.0.7871.24-beta/{$binary}", "/opt/orbit/chrome-headless-shell/150..24/{$binary}",
            '/opt/orbit/vite-plus/bin/chrome-headless-shell'] as $path) {
            expect(fn () => $paths->map($path, $instance, '8.5', 'Process [3:og] argument'))
                ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('deployment.host_path_unsupported'));
        }
        $refused = appProdReleasePlacement($this->prod, 'host-chrome-custom', str_repeat('c', 40));
        InstanceEnvironmentValue::query()->create(['instance_id' => $refused->id, 'env_key' => 'OG_IMAGE_CHROME_PATH', 'env_value' => "/opt/orbit/chrome-headless-shell/custom/{$binary}"]);
        expect(fn () => app(StartInstanceDeployAction::class)->execute($refused, 'operator', null))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('deployment.host_path_unsupported')
                ->and($error->getMessage())->toContain('OG_IMAGE_CHROME_PATH'));
    });

    it('finds host paths after shell operators, assignments and quotes in a shell command string', function (): void {
        $paths = app(ContainerHostPaths::class);
        $instance = appProdReleasePlacement($this->prod, 'host-shell', str_repeat('c', 40));
        $php = '/opt/orbit-runtime/current/php/8.5/bin/php';
        foreach ([
            'test -s input&&/usr/bin/php8.5 artisan queue:work' => "test -s input&&{$php} artisan queue:work",
            'true;/usr/bin/php8.5 artisan a' => "true;{$php} artisan a",
            'false||/usr/bin/php8.5 a' => "false||{$php} a",
            'echo x|/usr/bin/php8.5 a' => "echo x|{$php} a",
            '(/usr/bin/php8.5 a)' => "({$php} a)",
            'v=`/usr/bin/php8.5 -v`' => "v=`{$php} -v`",
            'v=$(/usr/bin/php8.5 -v)' => "v=\$({$php} -v)",
            'PHP_BIN=/usr/bin/php8.5 exec run' => "PHP_BIN={$php} exec run",
            'exec "/usr/bin/php8.5" a' => "exec \"{$php}\" a",
            "exec '/usr/bin/php8.5' a" => "exec '{$php}' a",
            '/srv/opt/orbit/x /tmp/usr/bin/php8.5' => '/srv/opt/orbit/x /tmp/usr/bin/php8.5',
        ] as $command => $mapped) {
            expect($paths->map($command, $instance, '8.5', 'Process [2:work] argument'))->toBe($mapped);
        }
        foreach (['a;/opt/orbit/chrome/chrome', 'a&&/opt/orbit/chrome/chrome', 'a||/opt/orbit/chrome/chrome', 'a|/opt/orbit/chrome/chrome',
            '(/opt/orbit/chrome/chrome)', 'x=`/opt/orbit/chrome/chrome`', 'x=$(/opt/orbit/chrome/chrome)', 'CHROME=/opt/orbit/chrome/chrome run',
            'run "/opt/orbit/chrome/chrome"', "run '/opt/orbit/chrome/chrome'", 'run --chrome=/opt/orbit/chrome/chrome'] as $command) {
            expect(fn () => $paths->map($command, $instance, '8.5', 'Process [2:work] argument'))
                ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('deployment.host_path_unsupported')
                    ->and($error->getMessage())->toContain('Process [2:work] argument', '[/opt/orbit/chrome/chrome]'));
        }
    });

    it('refuses a host path that a shell expansion, a glob or a word continues instead of mapping a prefix of it', function (): void {
        $paths = app(ContainerHostPaths::class);
        $instance = appProdReleasePlacement($this->prod, 'host-expansion', str_repeat('c', 40));
        foreach ([
            'exec /usr/bin/php${PHP_VERSION} artisan queue:work' => '/usr/bin/php${PHP_VERSION}',
            'exec /usr/bin/php$PHP_VERSION artisan queue:work' => '/usr/bin/php$PHP_VERSION',
            'exec /usr/bin/php$(cat .php-version) artisan a' => '/usr/bin/php$',
            'exec /usr/bin/php`cat .php-version` artisan a' => '/usr/bin/php',
            'exec "/usr/bin/php"8.5 artisan a' => '/usr/bin/php',
            'exec /usr/bin/php8.* artisan a' => '/usr/bin/php8.*',
            'exec /usr/bin/php8.? artisan a' => '/usr/bin/php8.?',
            'exec /usr/bin/php[78].4 artisan a' => '/usr/bin/php[78].4',
            'CHROME=/opt/orbit/chrome/${CHROME_VERSION}/chrome run' => '/opt/orbit/chrome/${CHROME_VERSION}/chrome',
            'cd /home/orbit-app-7/current/$DIR && run' => '/home/orbit-app-7/current/$DIR',
        ] as $command => $token) {
            expect(fn () => $paths->map($command, $instance, '8.5', 'Process [2:work] argument'))
                ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('deployment.host_path_unsupported')
                    ->and($error->getMessage())->toContain('Process [2:work] argument', "[{$token}]", 'shell expansion'));
        }
        // An exact PHP path maps to the runtime layout's `bin/php`, which the runtime folder ships for each version.
        expect($paths->map('/usr/bin/php8.5', $instance, '8.5', 'Process [2:work] argument'))->toBe('/opt/orbit-runtime/current/php/8.5/bin/php')
            ->and($paths->map('/usr/bin/php', $instance, '8.5', 'Process [2:work] argument'))->toBe('/opt/orbit-runtime/current/php/8.5/bin/php');
    });

    it('confirms a first move that recovery completed forward, so rollback, Process update and deploy reopen', function (): void {
        $sha = str_repeat('c', 40);
        $instance = appProdReleasePlacement($this->prod, 'forward-recovery', $sha);
        $deploy = app(StartInstanceDeployAction::class);
        // The first move failed after its migration commit: the Node had not yet recorded the new live.
        appProdReleaseReceipt($deploy->execute($instance, 'operator', null), ['live' => null, 'old' => null, 'artifact' => null], 'failed');
        expect(fn () => app(StartInstanceRollbackAction::class)->execute($instance->refresh(), $sha, 'operator', null))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('deployment.selection_unconfirmed'));
        // After `recover`, the next deploy adopts the recovered release on the Node and reports its receipt.
        $confirm = $deploy->execute($instance->refresh(), 'operator', null);
        expect($confirm->input['commit'])->toBe($sha)->and($confirm->input['production_release']['expected_live'])->toBeNull();
        appProdReleaseReceipt($confirm);
        expect($instance->refresh()->production_release)->toBe(['live' => $sha, 'old' => null, 'artifact' => 'sha256:'.str_repeat('4', 64), 'members' => [$sha => []]])
            ->and(ProductionContainerRelease::target($instance)['release'])->toBe($sha);
        expect(fn () => app(StartInstanceRollbackAction::class)->execute($instance, $sha, 'operator', null))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('rollback.release_not_retained'));
        $next = $deploy->execute($instance, 'operator', null, str_repeat('d', 40));
        expect($next->input['production_release'])->toMatchArray(['expected_live' => $sha, 'legacy_commit' => null]);
    });
});
