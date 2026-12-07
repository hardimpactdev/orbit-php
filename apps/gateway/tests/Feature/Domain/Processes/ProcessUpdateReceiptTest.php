<?php

declare(strict_types=1);

use App\Domain\Agents\AgentStateView;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessControlProjection;
use App\Domain\Processes\ProcessRuntimeDigest;
use App\Domain\Processes\ProcessTarget;
use App\Domain\Processes\RustProcessUpdate;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Models\Activity;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\Queue;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Queue::fake();
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
    $this->nodeResponds = true;
    $this->nodeAccount = '{"state":"present","user":"orbit","uid":1000,"home":"/home/orbit"}';
    $this->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(function (int $node, array $orders): array {
        return array_map(fn (SignedExecutorOrder $order): ?array => $this->nodeResponds ? [
            'status' => 'output', 'action' => 'account.read', 'target' => (string) $node, 'operation' => $order->operation,
            'stdout' => $this->nodeAccount,
        ] : null, $orders);
    });
    $this->executor = RustExecutorFixture::install(
        ['process.update.r1'],
        ['systemd.unit.file.converge', 'process.environment.prune', 'account.read', 'file.read', 'systemd.unit.read'],
        ['systemd.unit.read_effective'],
        $this->beforeApplicationDestroyed(...),
    );
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'apps', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.5',
        'public_ssh_host' => '10.44.0.5', 'user' => 'orbit',
    ]));
    $caller = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'operator', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.6',
        'public_ssh_host' => '10.44.0.6', 'user' => 'orbit',
    ]));
    $caller->accessibleNodes()->attach($this->node);
    $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip]);
    $view = new CacheAgentStateView(Cache::store('array'));
    app()->instance(AgentStateView::class, $view);
    $view->putSubscriber(true, true, 1);
    $view->putNode($this->node->id, [], 'absent', 1, CacheAgentStateView::now(), null);
});

function installedUpdateUnit(Node $node): Process
{
    return Process::withoutEvents(fn (): Process => Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => 'work', 'runtime' => 'systemd',
        'runtime_config' => ['command' => ['/bin/sleep', 'infinity']], 'working_directory' => '/home/orbit',
        'restart_policy' => 'never', 'desired_state' => 'running', 'status' => 'active',
    ]));
}

it('selects only the plain app-dev host placement for public Rust updates', function (
    array $roles, array $placement, array $existing, array $command, bool $owned,
): void {
    foreach ($roles as $role) {
        $this->node->roles()->create(['role' => $role, 'status' => 'active']);
    }
    $process = installedUpdateUnit($this->node);
    $process->forceFill($existing);
    $target = new ProcessTarget($this->node, 'orbit', '/home/orbit', ...$placement);

    expect(RustProcessUpdate::selects($process, $target, $command ?: ['/bin/true']))->toBe($owned);
})->with([
    'app-dev' => [[RoleName::AppDev], [], [], [], true],
    'app-prod' => [[RoleName::AppProd], [], [], [], false],
    'both' => [[RoleName::AppDev, RoleName::AppProd], [], [], [], false],
    'roleless' => [[], [], [], [], false],
    'CI-only' => [[RoleName::CiRunner], [], [], [], false],
    'Instance host checkout' => [[RoleName::AppDev], [], ['owner_type' => Instance::class], [], false],
    'guest' => [[RoleName::AppDev], ['container' => ['instance_id' => 6, 'project' => 'orbit', 'name' => 'guest']], [], [], false],
    'release layout' => [[RoleName::AppDev], ['productionReleaseLayout' => true], [], [], false],
    'release container' => [[RoleName::AppDev], ['container' => ['instance_id' => 6, 'project' => 'orbit', 'name' => 'release', 'release' => 'known']], [], [], false],
    'Vite' => [[RoleName::AppDev], [], ['runtime_config' => ['preset' => 'vp-dev']], [], false],
    'host Horizon drain' => [[RoleName::AppDev], [], ['runtime_config' => ['command' => ['php', 'artisan', 'horizon']]], [], false],
    'patch to host Horizon' => [[RoleName::AppDev], [], [], ['php', 'artisan', 'horizon'], false],
]);

it('binds a guarded update under the Process fence and persists the activation obligation', function (): void {
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $process = installedUpdateUnit($this->node);
    $response = $this->withHeader('Idempotency-Key', 'guarded-unit-update')
        ->patchJson('/api/v1/processes/'.$process->id, ['command' => ['/bin/sleep', '300']])
        ->assertAccepted()->assertJsonPath('data.kind', 'process.update')->assertJsonPath('data.target_id', $process->id);
    $operation = Operation::query()->sole();
    $plan = $operation->state['engine']['receipt_plan']['steps'];

    expect($operation->lock_key)->toBe('process:'.$process->id)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and($process->refresh()->systemd_activation_pending)->toBeTrue()
        ->and($plan['activate-unit']['input']['installation']['pending'])->toBeTrue()
        ->and($plan['first-stability-read']['expect_from'])->toBe(['step' => 'activate-unit', 'field' => 'invocation_id'])
        ->and(array_key_last($plan))->toBe('prune-environment');
    $this->patchJson('/api/v1/processes/'.$process->id, ['command' => ['/bin/sleep', '300']])
        ->assertAccepted()->assertJsonPath('data.id', $response->json('data.id'));
    expect(Operation::query()->count())->toBe(1);
});

it('projects an update that timed out before dispatch without a failed step', function (): void {
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $process = installedUpdateUnit($this->node);
    $this->patchJson('/api/v1/processes/'.$process->id, ['command' => ['/bin/sleep', '300']])->assertAccepted();

    $operation = Operation::query()->sole();
    $state = $operation->state;
    $state['engine'] = [
        ...$state['engine'],
        'start_pending' => false,
        'started_ms' => 1000,
        'finished_ms' => 1001,
        'receipt_outcome' => ['status' => 'failed', 'timed_out' => true, 'failed_step' => null, 'published' => false],
    ];
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => $state])->save();

    app(ProcessControlProjection::class)->applyReceipt($operation);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('operation.timed_out')
        ->and($operation->result)->toBe(['error_code' => 'operation.timed_out'])
        ->and($operation->lock_key)->toBeNull()
        ->and($process->refresh()->status->value)->toBe('failed')
        ->and($process->systemd_activation_pending)->toBeTrue();
});

it('refuses an update when the selected systemd user is absent', function (): void {
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $this->nodeAccount = '{"state":"absent","user":"proof-update-missing"}';
    $process = installedUpdateUnit($this->node);
    $before = $process->refresh()->getAttributes();

    $this->patchJson('/api/v1/processes/'.$process->id, ['user' => 'proof-update-missing'])
        ->assertUnprocessable()
        ->assertJsonPath('error.code', 'process.user_unavailable')
        ->assertHeader('X-Orbit-Request-Id');

    $activity = Activity::query()->where('command', 'process:update')->sole();
    expect($activity->status)->toBe('failed')
        ->and($activity->error_code)->toBe('process.user_unavailable')
        ->and($process->refresh()->getAttributes())->toBe($before)
        ->and(Operation::query()->count())->toBe(0);
});

it('writes and keeps the single keyed environment file used by a Docker replacement', function (): void {
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $public = sodium_crypto_box_publickey(sodium_crypto_box_keypair());
    $this->node->forceFill(['executor_database_recipient' => base64_encode($public)])->save();
    $this->executor->actions = [...$this->executor->actions, 'file.sealed.digest.ensure',
        'docker.image.pull', 'docker.container.process.replace', 'docker.container.read'];
    $process = installedUpdateUnit($this->node);
    $process->update(['runtime' => 'docker', 'runtime_config' => [
        'command' => ['sleep', 'infinity'], 'image' => 'busybox:1.36', 'environment' => ['PROOF_MODE' => 'fixture-old-env-value'],
    ]]);
    $next = 'fixture-new-env-value';

    $this->patchJson('/api/v1/processes/'.$process->id, ['environment' => ['PROOF_MODE' => $next]])
        ->assertAccepted()->assertDontSee($next);
    $operation = Operation::query()->sole();
    $plan = $operation->state['engine']['receipt_plan']['steps'];
    $path = ProcessRuntimeDigest::environmentPath($process->id, "PROOF_MODE={$next}\n");

    expect($plan['write-environment']['input']['path'])->toBe($path)
        ->and($plan['create-container']['input']['environment_file'])->toBe($path)
        ->and($plan['prune-environment']['input'])->toBe(['process_id' => $process->id, 'keep_digest' => basename($path, '.env')])
        ->and($plan['prune-environment']['receipt_expect'])->toBe([])
        ->and(json_encode($operation->getAttributes(), JSON_THROW_ON_ERROR))->not->toContain($next, 'fixture-old-env-value');
});

it('refuses HTTP and MCP when the app-dev executor cannot run an update', function (bool $reportsActions): void {
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $process = installedUpdateUnit($this->node);
    $before = $process->refresh()->getAttributes();
    if ($reportsActions) {
        $this->nodeResponds = false;
    } else {
        $this->executor->actions = [];
    }
    $command = ['/bin/sleep', '300'];

    $this->patchJson('/api/v1/processes/'.$process->id, ['command' => $command])
        ->assertConflict()->assertJsonPath('error.code', 'process.executor_unavailable')->assertHeader('X-Orbit-Request-Id');
    $result = $this->postJson('/mcp', ['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
        'params' => ['name' => 'process-update', 'arguments' => ['process' => $process->id, 'command' => $command]]])
        ->assertOk()->assertJsonPath('result.isError', true)->json('result.content.0.text');
    expect(json_decode($result, true, flags: JSON_THROW_ON_ERROR)['error']['code'])->toBe('process.executor_unavailable')
        ->and($process->refresh()->getAttributes())->toBe($before)
        ->and(Operation::query()->count())->toBe(0);
})->with(['missing actions' => [false], 'stale report' => [true]]);
