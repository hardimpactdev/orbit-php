<?php

declare(strict_types=1);

use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Instances\Environment\InstanceEnvironmentContext;
use App\Domain\Instances\Environment\NativeInstanceEnvironmentSync;
use App\Domain\Instances\Environment\RustInstanceEnvironmentSync;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

require_once __DIR__.'/ContainerInstanceHelpers.php';

const HOST_SYNC_ACTIONS = ['account.ensure', 'account.read', 'file.ensure', 'file.read'];
const HOST_SYNC_FEATURES = ['account.ensure_assigned', 'account.read_group', 'file.ensure.account', 'file.ensure_metadata'];

/** The Node's answers to the admission reads, in the order admission asks them: the account, the group, then each file. */
final class HostSyncReads implements NodeReadBus
{
    /** @param list<array<string,mixed>> $answers */
    public function __construct(private array $answers) {}

    public function capabilities(int $node, float $deadline): array
    {
        return [];
    }

    public function features(int $node, float $deadline): ?array
    {
        return null;
    }

    public function content(int $node, string $content, float $deadline): ?array
    {
        return null;
    }

    public function read(int $node, SignedExecutorOrder $order, float $deadline): ?array
    {
        return null;
    }

    public function readAll(int $node, array $orders, float $deadline): array
    {
        $actions = ['account.read', 'account.read', 'file.read', 'file.read'];

        return array_map(fn (SignedExecutorOrder $order, int $index): array => ['status' => 'output', 'action' => $actions[$index],
            'operation' => $order->operation, 'target' => (string) $node, 'stdout' => json_encode($this->answers[$index], JSON_THROW_ON_ERROR)],
            array_values($orders), array_keys(array_values($orders)));
    }
}

/** @param list<string> $actions
 * @param  list<string>  $features
 */
function hostSyncFixture(array $actions = HOST_SYNC_ACTIONS, array $features = HOST_SYNC_FEATURES): void
{
    RustExecutorFixture::install(['instance.sync_environment.r1'], $actions, $features, test()->beforeApplicationDestroyed(...));
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
}

/** @param list<array<string,mixed>> $answers */
function hostSyncReads(array $answers): void
{
    app()->instance(NodeReadBus::class, new HostSyncReads($answers));
}

/** @return array{0:InstanceEnvironmentContext,1:Instance} */
function hostSyncContext(string $environment = 'development', string $user = 'orbit'): array
{
    $node = containerDefaultNode();
    $project = containerDefaultProject();
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'host',
        'checkout_path' => '/home/orbit/host', 'root' => '.', 'status' => 'active', 'provisioning_step' => 'active',
        'source_is_laravel' => false, 'first_setup_pending' => false]);

    return [new InstanceEnvironmentContext(instanceId: $instance->id, projectId: $project->id, nodeId: $node->id, environment: $environment,
        path: $environment === 'production' ? '/home/orbit-app-16' : '/home/orbit/host', executionUser: $user, laravel: false,
        routeId: null, routeDomain: null, nodeStatus: 'active', node: $node), $instance];
}

/** @param array<string,mixed>|null $testing
 * @param  array<string,mixed>|null  $runtime
 * @return array<string,mixed>
 */
function hostSyncInput(Instance $instance, ?array $testing = null, ?array $runtime = null): array
{
    return ['instance_id' => $instance->id, 'direct_environment' => ['instance_id' => $instance->id, 'node_id' => $instance->node_id,
        'keys' => ['APP_NAME'], 'owned_keys' => [], 'sha256' => str_repeat('a', 64), 'testing' => $testing,
        'testing_skipped' => null, 'runtime' => $runtime]];
}

/** @return array<string,array<string,mixed>> */
function hostSyncSteps(Operation $operation): array
{
    return $operation->refresh()->state['engine']['receipt_plan']['steps'];
}

$account = ['state' => 'present', 'user' => 'orbit', 'uid' => 1000];
$group = ['state' => 'group', 'group' => 'orbit-env', 'gid' => 990];
$file = ['state' => 'present', 'type' => 'file', 'uid' => 1000];

it('binds a development checkout with .env.testing to one write, group and check per file, with no Swamp run', function () use ($account, $group, $file): void {
    hostSyncFixture();
    [$context, $instance] = hostSyncContext();
    hostSyncReads([$account, $group, $file, ['state' => 'absent']]);

    $operation = app(RustInstanceEnvironmentSync::class)->admit($context,
        hostSyncInput($instance, ['sha256' => str_repeat('b', 64), 'test_database' => 'testing']), 'operator', null);
    $steps = hostSyncSteps($operation);

    expect(array_keys($steps))->toBe(['ensure-environment-group', 'read-environment-group', 'write-environment', 'write-environment-group',
        'write-environment-verify', 'write-testing', 'write-testing-group', 'write-testing-verify'])
        ->and($steps['write-environment']['input'])->toMatchArray(['state' => 'account_file', 'path' => '/home/orbit/host/.env', 'uid' => 1000, 'mode' => '0640'])
        ->and($steps['write-testing']['input']['content'])->toBe(['blob' => ['sha256' => str_repeat('b', 64)]])
        ->and($steps['write-testing-verify']['expect'])->toMatchArray(['uid' => 1000, 'gid' => 990, 'sha256' => str_repeat('b', 64)])
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state)->not->toHaveKey('swamp_start');
});

it('writes as root through a root-owned file when the execution user is root, and makes a missing orbit-env group', function () use ($file): void {
    hostSyncFixture();
    [$context, $instance] = hostSyncContext(user: 'root');
    hostSyncReads([['state' => 'present', 'user' => 'root', 'uid' => 0], ['state' => 'absent'], [...$file, 'uid' => 0]]);

    $steps = hostSyncSteps(app(RustInstanceEnvironmentSync::class)->admit($context, hostSyncInput($instance), 'operator', null));

    expect($steps['ensure-environment-group']['input'])->toBe(['state' => 'group', 'group' => 'orbit-env', 'presence' => 'present', 'assign' => true])
        ->and($steps['read-environment-group']['expect'])->toBe(['state' => 'group', 'group' => 'orbit-env'])
        ->and($steps['write-environment']['input'])->toMatchArray(['state' => 'file', 'owner' => ['user' => 'root', 'group' => 'orbit-env', 'mode' => '0640']])
        ->and($steps['write-environment-verify']['expect'])->toMatchArray(['uid' => 0])->not->toHaveKey('gid');
});

it('refreshes a production home in the SSH order: config cache, PHP-FPM reload, then each Process', function () use ($group): void {
    hostSyncFixture([...HOST_SYNC_ACTIONS, 'laravel.config.cache', 'systemd.unit.signal', 'systemd.unit.restart', 'docker.container.restart'],
        [...HOST_SYNC_FEATURES, 'laravel.config.cache_node']);
    [$context, $instance] = hostSyncContext('production', 'orbit-app-16');
    hostSyncReads([['state' => 'present', 'user' => 'orbit-app-16', 'uid' => 1016], $group, ['state' => 'absent']]);
    $runtime = ['config' => ['user' => 'orbit-app-16', 'home' => '/home/orbit-app-16', 'version' => '8.4', 'application' => '/home/orbit-app-16/current'],
        'fpm_service' => 'orbit-orbit-app-16-php8.4-fpm.service',
        'processes' => [['id' => 7, 'runtime' => 'systemd', 'name' => 'orbit-process-7-queue.service'], ['id' => 8, 'runtime' => 'docker', 'name' => 'orbit-process-8']]];

    $steps = hostSyncSteps(app(RustInstanceEnvironmentSync::class)->admit($context, hostSyncInput($instance, runtime: $runtime), 'operator', null));

    expect(array_slice(array_keys($steps), -4))->toBe(['refresh-config', 'refresh-fpm', 'refresh-process-7', 'refresh-process-8'])
        ->and($steps['refresh-config']['input'])->toBe(['application' => '/home/orbit-app-16/current', 'php' => '/usr/bin/php8.4',
            'user' => 'orbit-app-16', 'timeout_seconds' => 120])
        ->and($steps['refresh-fpm']['input'])->toBe(['unit' => 'orbit-orbit-app-16-php8.4-fpm.service', 'signal' => 'SIGUSR2', 'budget_ms' => 60_000])
        ->and($steps['refresh-process-7']['action'])->toBe('systemd.unit.restart')
        ->and($steps['refresh-process-8'])->toMatchArray(['action' => 'docker.container.restart', 'input' => ['name' => 'orbit-process-8', 'timeout_seconds' => 120]]);
});

it('refuses with nothing recorded when the executor lacks an action the runtime needs', function () use ($account, $group): void {
    hostSyncFixture();
    [$context, $instance] = hostSyncContext('production', 'orbit');
    hostSyncReads([$account, $group, ['state' => 'absent']]);
    $runtime = ['config' => null, 'fpm_service' => 'orbit-orbit-php8.4-fpm.service', 'processes' => []];

    expect(fn () => app(RustInstanceEnvironmentSync::class)->admit($context, hostSyncInput($instance, runtime: $runtime), 'operator', null))
        ->toThrow(fn (ResourceOperationException $error) => expect([$error->errorCode, $error->status])->toBe(['env.executor_unavailable', 409]))
        ->and(Operation::query()->count())->toBe(0);
});

it('refuses an environment file of another owner, or one that is not a plain file, with env.file_unsafe and nothing recorded', function (array $found) use ($account, $group): void {
    hostSyncFixture();
    [$context, $instance] = hostSyncContext();
    hostSyncReads([$account, $group, $found]);

    expect(fn () => app(RustInstanceEnvironmentSync::class)->admit($context, hostSyncInput($instance), 'operator', null))
        ->toThrow(fn (ResourceOperationException $error) => expect([$error->errorCode, $error->status])->toBe(['env.file_unsafe', 409]))
        ->and(Operation::query()->count())->toBe(0);
})->with([
    'another owner' => [['state' => 'present', 'type' => 'file', 'uid' => 0]],
    'a folder' => [['state' => 'present', 'type' => 'directory', 'uid' => 1000]],
]);

it('settles a failed runtime step as env.runtime_refresh_failed', function (): void {
    [, $instance] = hostSyncContext('production', 'orbit-app-16');
    $lock = OperationStore::lockKey('instance', $instance->id);
    $operation = app(OperationStore::class)->create(RustInstanceEnvironmentSync::Kind, 'instance', $instance->id, $instance->node_id,
        ['direct_environment' => ['keys' => ['APP_NAME'], 'testing' => null, 'runtime' => ['config' => null, 'fpm_service' => 'x.service', 'processes' => []]]],
        'operator', null, lockKey: $lock, prepareNativeStart: false);
    $now = now()->getTimestampMs();
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'engine-'.$operation->id,
        'engine' => ['owner' => 'rust', 'started_ms' => $now, 'finished_ms' => $now + 50,
            'receipt_plan' => ['kind' => RustInstanceEnvironmentSync::Kind, 'fence' => $lock], 'receipt_outcome' => ['status' => 'failed']]]])->saveOrFail();
    OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => 'refresh-fpm', 'node_id' => $instance->node_id,
        'action' => 'systemd.unit.signal', 'target' => (string) $instance->node_id, 'after' => [], 'status' => 'failed', 'budget_ms' => 1000, 'resend_ms' => 100]);

    app(RustReceiptSettlement::class)->apply($operation->id);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('env.runtime_refresh_failed');
});

it('settles the .env.testing write beside the .env write', function (): void {
    [, $instance] = hostSyncContext();
    $lock = OperationStore::lockKey('instance', $instance->id);
    $operation = app(OperationStore::class)->create(RustInstanceEnvironmentSync::Kind, 'instance', $instance->id, $instance->node_id,
        ['direct_environment' => ['keys' => ['APP_NAME'], 'testing' => ['sha256' => str_repeat('b', 64), 'test_database' => 'testing'], 'runtime' => null]],
        'operator', null, lockKey: $lock, prepareNativeStart: false);
    $now = now()->getTimestampMs();
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'engine-'.$operation->id,
        'engine' => ['owner' => 'rust', 'started_ms' => $now, 'finished_ms' => $now + 50,
            'receipt_plan' => ['kind' => RustInstanceEnvironmentSync::Kind, 'fence' => $lock], 'receipt_outcome' => ['status' => 'succeeded']]]])->saveOrFail();
    foreach ([RustInstanceEnvironmentSync::Write => '0', RustInstanceEnvironmentSync::WriteTesting => '1'] as $name => $output) {
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => $instance->node_id,
            'action' => 'file.ensure', 'target' => (string) $instance->node_id, 'after' => [], 'status' => 'done', 'output' => $output,
            'budget_ms' => 1000, 'resend_ms' => 100]);
    }

    app(RustReceiptSettlement::class)->apply($operation->id);

    expect($operation->refresh()->result)->toMatchArray(['changed' => true, 'environment_changed' => false, 'testing_status' => 'written', 'test_database' => 'testing']);
});

it('never binds the host unregister plan to a production Instance, though app-prod reports the host actions', function (): void {
    hostSyncFixture(['file.ensure', 'file.read'], []);
    $node = containerDefaultNode('app-prod', '10.44.0.9');
    $node->roles()->update(['role' => RoleName::AppProd]);
    $instance = Instance::query()->create(['project_id' => containerDefaultProject()->id, 'node_id' => $node->id, 'name' => 'prod',
        'checkout_path' => '/home/orbit-app-1', 'root' => '.', 'status' => 'active', 'provisioning_step' => 'active',
        'source_is_laravel' => false, 'first_setup_pending' => false]);
    request()->attributes->set('orbit.instance_rust_admission', 'instance:unregister');
    $input = ['members' => [['route_id' => null, 'run_teardown' => false]], 'additional_route_ids' => [], 'after_operation_id' => null,
        'direct_destroy' => ['teardown' => [['steps' => []]], 'runtime' => ['processes' => [], 'schedules' => []], 'routes' => [],
            'database' => ['connection_ids' => [], 'servers' => [], 'sqlite' => []]],
        'native_destroy' => ['native_runtime' => ['processes' => [], 'schedules' => []]]];

    expect($instance->refresh()->placedOnAppDev())->toBeFalse()
        ->and(app(RustInstanceAdmission::class)->unregister($instance, $input, 'operator', null))->toBeNull()
        ->and(Operation::query()->count())->toBe(0);
});

it('plans no host PHP runtime for a production Instance that records none, and validates one that records it', function (): void {
    [$context, $instance] = hostSyncContext('production', 'orbit-app-16');
    $instance->forceFill(['selected_php_version' => '8.4', 'production_user' => 'orbit-app-16', 'production_home' => '/home/orbit-app-16'])->saveOrFail();
    $runtime = (new ReflectionMethod(NativeInstanceEnvironmentSync::class, 'runtime'));

    expect($runtime->invoke(app(NativeInstanceEnvironmentSync::class), $instance->refresh()))
        ->toBe(['config' => null, 'fpm_service' => null, 'processes' => []]);

    $instance->forceFill(['production_php_service' => 'orbit-orbit-app-16-php8.4-fpm.service'])->saveOrFail();
    expect(fn () => $runtime->invoke(app(NativeInstanceEnvironmentSync::class), $instance->refresh()))
        ->toThrow(ResourceOperationException::class);
});

/** A serving-release sync Operation whose engine run ended with `$outcome`, the planner's `$result` and these steps. */
function releaseSyncSettled(array $outcome, array $result, array $steps = [], bool $instanceId = false): Operation
{
    [, $instance] = hostSyncContext('production', 'orbit');
    if ($instanceId) {
        $result['instance_id'] = $instance->id;
    }
    $lock = OperationStore::lockKey('instance', $instance->id);
    $operation = app(OperationStore::class)->create(RustInstanceEnvironmentSync::Kind, 'instance', $instance->id, $instance->node_id,
        ['production_control' => ['instance_id' => $instance->id, 'release' => str_repeat('f', 40)],
            'direct_environment' => ['keys' => ['APP_KEY'], 'testing' => null, 'runtime' => null]],
        'operator', null, lockKey: $lock, prepareNativeStart: false);
    $now = now()->getTimestampMs();
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'engine-'.$operation->id,
        'engine' => ['owner' => 'rust', 'started_ms' => $now, 'finished_ms' => $now + 50, 'receipt_result' => $result,
            'receipt_plan' => ['kind' => RustInstanceEnvironmentSync::Kind, 'fence' => $lock, 'dynamic' => true], 'receipt_outcome' => $outcome]]])->saveOrFail();
    foreach ($steps as $name => $status) {
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => $instance->node_id,
            'action' => 'file.ensure', 'target' => (string) $instance->node_id, 'after' => [], 'status' => $status, 'budget_ms' => 1000, 'resend_ms' => 100]);
    }
    app(RustReceiptSettlement::class)->apply($operation->id);

    return $operation->refresh();
}

it('settles a serving-release sync from the planner result, naming the files it wrote', function (): void {
    $operation = releaseSyncSettled(['status' => 'succeeded'], ['release' => str_repeat('f', 40), 'environment_changed' => true,
        'testing_status' => null, 'restarted_process_ids' => [7], 'written' => ['/srv/workspace/current/.env']], instanceId: true);

    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toMatchArray(['environment_changed' => true, 'restarted_process_ids' => [7],
            'written' => ['/srv/workspace/current/.env'], 'runtime_refresh' => 'refreshed']);
});

it('settles a failed config cache as env.runtime_refresh_failed, naming what was and was not written', function (): void {
    $operation = releaseSyncSettled(['status' => 'failed', 'failed_step' => 'config-cache'],
        ['written' => ['/srv/workspace/current/.env'], 'unwritten' => ['/srv/workspace/current/admin/.env']]);

    expect($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('env.runtime_refresh_failed')
        ->and($operation->result)->toMatchArray(['error_code' => 'env.runtime_refresh_failed', 'failed_step' => 'config-cache',
            'written' => ['/srv/workspace/current/.env'], 'unwritten' => ['/srv/workspace/current/admin/.env']]);
});

it('settles a planner refusal before any write with its own code and nothing written', function (): void {
    $operation = releaseSyncSettled(['status' => 'failed', 'error_code' => 'env.sync_would_drop_keys'], ['written' => [], 'unwritten' => ['/srv/workspace/current/.env']]);

    expect($operation->error_code)->toBe('env.sync_would_drop_keys')
        ->and($operation->result['written'])->toBe([]);
});
