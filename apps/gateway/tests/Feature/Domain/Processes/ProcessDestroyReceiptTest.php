<?php

declare(strict_types=1);

use App\Actions\Processes\DestroyProcessAction;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessControlProjection;
use App\Domain\Processes\RustProcessDestroy;
use App\Domain\Shared\LifecycleStatus;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Queue;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

const ProcessDestroyActions = ['process.environment.prune', 'file.read', 'file.ensure', 'systemd.unit.ensure',
    'systemd.manager.ensure', 'systemd.unit.read', 'docker.container.read', 'docker.container.ensure'];
const ProcessDestroyFeatures = ['file.read_root', 'file.read.owned_revision', 'file.ensure.expected_revision', 'systemd.unit.ensure_guarded_stop',
    'systemd.manager.ensure_force', 'systemd.unit.read_runtime', 'docker.container.read_replay', 'docker.container.read_owner_labels',
    'docker.container.expected_id'];

beforeEach(function (): void {
    Queue::fake();
    $this->executor = RustExecutorFixture::install(['process.destroy.r2'], ProcessDestroyActions, ProcessDestroyFeatures, $this->beforeApplicationDestroyed(...));
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'apps', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.5',
        'public_ssh_host' => '10.44.0.5', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fingerprint',
    ]));
    $this->read = $this->mock(NodeReadBus::class);
    $this->read->shouldReceive('readAll')->byDefault()->andReturnUsing(
        static fn (int $node, array $orders): array => array_map(
            static fn (SignedExecutorOrder $order): array => [
                'status' => 'output',
                'action' => 'file.read',
                'operation' => $order->operation,
                'target' => (string) $node,
                'stdout' => '{"state":"present","type":"directory"}',
            ], $orders,
        ),
    );
});

function destroyReceiptProcess(Node $node, array $attributes = []): Process
{
    return Process::withoutEvents(fn (): Process => Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => 'worker', 'runtime' => 'systemd',
        'runtime_config' => ['command' => ['/bin/sleep', 'infinity']],
        'restart_policy' => 'never', 'desired_state' => 'stopped', 'status' => 'active', ...$attributes,
    ]));
}

it('routes only the app-dev Node host shapes to Rust', function (array $roles, array $attributes, array $intent, bool $eligible): void {
    foreach ($roles as $role) {
        $this->node->roles()->create(['role' => $role, 'status' => 'active']);
    }
    $process = destroyReceiptProcess($this->node, $attributes);
    expect(RustProcessDestroy::eligible($process, $this->node, [
        'runtime' => $process->runtime->value, 'variant' => $process->runtime->value,
        'on_demand' => false, 'preserve_record' => false, ...$intent,
    ]))->toBe($eligible);
})->with([
    'app-dev systemd' => [[RoleName::AppDev], [], [], true],
    'app-dev Docker' => [[RoleName::AppDev], ['runtime' => 'docker'], [], true],
    'app-prod' => [[RoleName::AppProd], [], [], false],
    'dual' => [[RoleName::AppDev, RoleName::AppProd], [], [], false],
    'roleless' => [[], [], [], false],
    'CI-only' => [[RoleName::CiRunner], [], [], false],
    'Gateway release' => [[RoleName::AppDev], [], ['container' => ['release' => '42']], false],
    'host Horizon drain' => [[RoleName::AppDev], ['runtime_config' => ['command' => ['php', 'artisan', 'horizon']]], [], false],
    'Instance host' => [[RoleName::AppDev], ['owner_type' => 'instance'], [], false],
    'Instance guest' => [[RoleName::AppDev], ['owner_type' => 'instance'], ['container' => ['instance_id' => 5]], false],
    'Vite' => [[RoleName::AppDev], [], ['vite' => ['path' => '/tmp/vite.env']], false],
    'preserved record' => [[RoleName::AppDev], [], ['preserve_record' => true], false],
]);

it('pins both runtime identities from the host and retains the Process fence until terminal settlement', function (): void {
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $process = destroyReceiptProcess($this->node, ['status' => 'removing', 'runtime' => 'docker',
        'runtime_config' => ['image' => 'busybox:1.36', 'command' => ['sleep', 'infinity']]]);
    $process->forceFill(['retired_runtime' => 'systemd'])->save();
    $operation = app(DestroyProcessAction::class)->admit($process);
    $engine = $operation->state['engine'];
    $steps = $engine['receipt_plan']['steps'];

    expect($engine['owner'])->toBe('rust')
        ->and($operation->lock_key)->toBe("process:{$process->id}")
        ->and($operation->input['retired_name'])->toBe("orbit-process-{$process->id}-worker.service")
        ->and($steps['check-container']['input']['owner_labels'])->toBe(['orbit.process.id' => (string) $process->id])
        ->and($steps['remove-container']['input_from']['step'])->toBe('check-container')
        ->and($steps['check-unit-file']['input']['owned_revision']['line'])->toBe("X-Orbit-Process-ID={$process->id}")
        ->and(array_key_last($steps))->toBe('prune-environment');

    $operation->forceFill(['status' => OperationStatus::Running, 'state' => [...$operation->state, 'engine' => [...$engine,
        'started_ms' => 1000, 'finished_ms' => 2000, 'receipt_outcome' => ['status' => 'cancelled'],
    ]]])->save();
    app(ProcessControlProjection::class)->applyReceipt($operation);
    expect($operation->refresh()->status)->toBe(OperationStatus::Cancelled)
        ->and($operation->lock_key)->toBeNull()
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Removing);

    $retry = app(DestroyProcessAction::class)->admit($process);
    expect($retry->id)->not->toBe($operation->id)->and($retry->input['retired_runtime'])->toBe('systemd');
});

it('refuses HTTP and MCP without a matching worker, action or live executor and leaves no Operation', function (string $gap): void {
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $process = destroyReceiptProcess($this->node);
    match ($gap) {
        'worker' => $this->executor->plans = ['process.destroy.r1'],
        'action' => $this->executor->actions = array_values(array_diff(ProcessDestroyActions, ['process.environment.prune'])),
        'feature' => $this->executor->features = array_values(array_diff(ProcessDestroyFeatures, ['file.ensure.expected_revision'])),
        'live' => $this->read->shouldReceive('readAll')->andReturn([]),
    };
    $caller = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.1',
        'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $caller->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip]);
    $this->deleteJson("/api/v1/processes/{$process->id}", [], ['Idempotency-Key' => 'destroy-http-key'])
        ->assertConflict()->assertJsonPath('error.code', 'process.executor_unavailable')->assertHeader('X-Orbit-Request-Id');
    $reply = $this->postJson('/mcp', ['jsonrpc' => '2.0', 'method' => 'tools/call', 'id' => 1,
        'params' => ['name' => 'process-destroy', 'arguments' => ['process' => $process->id, 'Idempotency-Key' => 'destroy-mcp-key']],
    ], ['Accept' => 'application/json, text/event-stream'])->assertOk()->assertJsonPath('result.isError', true);
    $error = json_decode($reply->json('result.content.0.text'), true, flags: JSON_THROW_ON_ERROR);
    expect($error['status'])->toBe(409)->and($error['error']['code'])->toBe('process.executor_unavailable');
    expect(Operation::query()->where('kind', 'process.destroy')->count())->toBe(0)
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Active);
})->with(['worker', 'action', 'feature', 'live']);

it('projects a named destroy failure without dropping the Process or its retry obligation', function (string $step, string $code, string $public): void {
    Event::fake([RecordBroadcast::class]);
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $process = destroyReceiptProcess($this->node, str_contains($step, 'container') ? ['runtime' => 'docker'] : []);
    $operation = app(DestroyProcessAction::class)->admit($process);
    OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $step)->update(['status' => 'failed', 'error_code' => $code]);
    $engine = $operation->state['engine'];
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => [...$operation->state, 'engine' => [...$engine,
        'started_ms' => 1000, 'finished_ms' => 2000, 'receipt_outcome' => ['status' => 'failed', 'failed_step' => $step],
    ]]])->save();
    app(ProcessControlProjection::class)->applyReceipt($operation);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->error_code)->toBe($public)
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Removing)->and($process->error_code)->toBe($public);
    Event::assertDispatched(RecordBroadcast::class, fn (RecordBroadcast $event): bool => $event->type === RecordEventType::ProcessStatus
        && $event->id === $process->id && $event->data['id'] === $process->id
        && $event->data['status'] === 'removing' && $event->data['error_code'] === $public);
})->with([
    ['check-unit-file', 'owned_revision_conflict', 'process.unit_foreign'],
    ['check-container', 'docker.container_owner_mismatch', 'process.container_foreign'],
    ['prune-environment', 'process.env_entry_invalid', 'process.env_entry_invalid'],
]);
