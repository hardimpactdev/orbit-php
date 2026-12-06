<?php

declare(strict_types=1);

use App\Actions\Processes\CreateProcessAction;
use App\Actions\Processes\RestartProcessAction;
use App\Actions\Processes\StartProcessAction;
use App\Actions\Processes\StopProcessAction;
use App\Data\Processes\AddProcessData;
use App\Domain\Agents\AgentStateView;
use App\Domain\Engine\RustHostControl;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessControlEngineFlow;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessTargetType;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Queue;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

const ProcessControlActions = [
    ProcessControlEngineFlow::UnitAction, ProcessControlEngineFlow::ContainerAction, ProcessControlEngineFlow::UnitReadAction,
    ProcessControlEngineFlow::UnitRestartAction, ProcessControlEngineFlow::ContainerReadAction, ProcessControlEngineFlow::ContainerRestartAction,
];
const ProcessControlFeatures = [
    ...ProcessControlEngineFlow::UnitFeatures, ...ProcessControlEngineFlow::UnitReadFeatures, ...ProcessControlEngineFlow::UnitRestartFeatures,
    ...RustProcessLifecycle::ContainerControlReadFeatures, ...RustProcessLifecycle::ContainerConvergeFeatures, ...RustProcessLifecycle::ContainerRestartFeatures,
];

beforeEach(function (): void {
    Queue::fake();
    $this->executor = RustExecutorFixture::install(['process.start.r1', 'process.stop.r1', 'process.restart.r1'], ProcessControlActions,
        ProcessControlFeatures, $this->beforeApplicationDestroyed(...));
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'apps', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.5',
        'public_ssh_host' => '10.44.0.5', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fingerprint',
    ]));
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $view = new CacheAgentStateView(Cache::store('array'));
    app()->instance(AgentStateView::class, $view);
    $view->putSubscriber(true, true, 1);
    $view->putNode($this->node->id, [], 'absent', 1, CacheAgentStateView::now(), null);
});

function processControlProcess(Node $node, string $runtime = 'systemd', string $desired = 'running'): Process
{
    return Process::withoutEvents(fn (): Process => Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => $runtime === 'docker' ? 'cache' : 'worker', 'runtime' => $runtime,
        'runtime_config' => $runtime === 'docker' ? ['image' => 'redis:7', 'command' => ['redis-server']] : ['command' => ['/usr/bin/sleep', 'infinity']],
        'restart_policy' => 'always', 'desired_state' => $desired, 'status' => 'active',
    ]));
}

function processControlAdmit(string $verb, Process $process): Operation
{
    return match ($verb) {
        'start' => app(StartProcessAction::class)->admit($process),
        'stop' => app(StopProcessAction::class)->admit($process),
        'restart' => app(RestartProcessAction::class)->admit($process),
    };
}

/** @return array<string, array<string,mixed>> */
function processControlSteps(Operation $operation): array
{
    return json_decode((string) DB::table('operations')->where('id', $operation->id)->value('state'), true)['engine']['receipt_plan']['steps'];
}

it('routes only a Node\'s own plain unit or container control to the executor', function (array $process, array $input, bool $engine): void {
    $model = new Process(['runtime' => $input['runtime'] ?? 'systemd', 'runtime_config' => $process['runtime_config'] ?? ['command' => ['/bin/true']]]);
    $model->owner_type = $process['owner_type'] ?? Node::class;
    $model->owner_id = 7;
    $model->source_definition_id = $process['source_definition_id'] ?? null;
    $base = ['node_id' => 7, 'runtime' => 'systemd', 'variant' => 'systemd', 'on_demand' => false, 'vite' => null];

    expect(RustProcessLifecycle::engineControl($model, [...$base, ...$input]))->toBe($engine);
})->with([
    'Node systemd' => [[], [], true],
    'Node docker' => [[], ['runtime' => 'docker', 'variant' => 'docker', 'image' => 'redis:7'], true],
    'docker without an admitted image' => [[], ['runtime' => 'docker', 'variant' => 'docker'], false],
    'Instance owner (slice B)' => [['owner_type' => 'instance'], [], false],
    'another Node' => [[], ['node_id' => 8], false],
    'container placement' => [[], ['container' => ['instance_id' => 3]], false],
    'Vite plan' => [[], ['vite_plan' => ['listener' => []]], false],
    'host Vite' => [[], ['variant' => 'vite', 'vite' => ['path' => '/x']], false],
    'release layout' => [[], ['directory' => '/srv/app'], false],
    'production release' => [[], ['production_control' => ['release' => 1]], false],
    'preset' => [['runtime_config' => ['command' => ['/bin/true'], 'preset' => 'vp-dev']], [], false],
    'Project definition' => [['source_definition_id' => 4], [], false],
    'on demand' => [[], ['on_demand' => true], false],
]);

it('admits a Node unit control as one Rust receipt plan with the engine\'s steps and no Swamp start', function (string $verb, array $names): void {
    $operation = processControlAdmit($verb, processControlProcess($this->node, desired: $verb === 'start' ? 'stopped' : 'running'));
    $steps = processControlSteps($operation);

    expect($operation->kind)->toBe('process.'.$verb)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and(RustHostControl::owns($operation))->toBeFalse()
        ->and(array_keys($steps))->toBe($names);
    if ($verb === 'restart') {
        expect($steps['read'])->toMatchArray(['action' => 'systemd.unit.read', 'receipt_expect' => []])
            ->not->toHaveKey('observe')
            ->and($steps['read']['input']['replay'])->toBe('first')
            ->and($steps['restart']['input_from'])->toBe(['step' => 'read', 'field' => 'invocation_id', 'target' => 'expect_invocation'])
            ->and($steps['restart']['receipt_expect'])->toBe([])
            ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->pluck('success', 'name')->all())
            ->toEqual(['read' => 'output', 'restart' => 'output']);
    } else {
        expect($steps['converge']['input'])->toBe(['unit' => 'orbit-process-'.$operation->target_id.'-worker.service', 'enabled' => $verb === 'start',
            'state' => $verb === 'start' ? 'running' : 'stopped', 'budget_ms' => 20_000, 'strict' => true, ...($verb === 'stop' ? ['final_stop' => true] : [])]);
    }
    Queue::assertNothingPushed();
})->with(['start' => ['start', ['converge']], 'stop' => ['stop', ['converge']], 'restart' => ['restart', ['read', 'restart']]]);

it('pins the owned container after create settlement without sending an image', function (string $verb): void {
    $this->executor->plans[] = 'process.create.r1';
    $this->executor->actions = [...ProcessControlActions, ...RustProcessLifecycle::ContainerActions];
    $this->executor->features = [...ProcessControlFeatures, ...RustProcessLifecycle::ContainerFeatures];
    $create = app(CreateProcessAction::class)->admit(new AddProcessData(ProcessTargetType::Node, $this->node->id, 'cache',
        ProcessRuntime::Docker, ['redis-server'], 'redis:7', null, [], [], [], 'always', $verb !== 'start'));
    $settled = processControlSettle($create, 'succeeded');
    expect($settled->status)->toBe(OperationStatus::Succeeded)
        ->and(data_get($settled->state, 'engine.receipt_plan.steps'))->toBeNull();

    $process = Process::query()->findOrFail($create->target_id);
    $operation = processControlAdmit($verb, $process);
    $steps = processControlSteps($operation);
    $name = 'orbit-process-'.$process->id.'-cache';

    expect($operation->state['engine']['owner'])->toBe('rust')
        ->and($steps['read'])->toMatchArray([
            'action' => 'docker.container.read',
            'input' => ['name' => $name, 'timeout_seconds' => 20, 'replay' => 'first', 'labels' => ['orbit.process.id']],
            'receipt_expect' => ['labels' => ['orbit.process.id' => (string) $process->id]],
        ])->not->toHaveKey('observe');
    if ($verb === 'restart') {
        expect($steps['restart']['input'])->toBe(['parity' => true, 'name' => $name, 'timeout_seconds' => 20, 'restart_seconds' => 60])
            ->and($steps['restart']['input_from'])->toBe([['step' => 'read', 'field' => 'id', 'target' => 'expect.id'],
                ['step' => 'read', 'field' => 'started_at', 'target' => 'expect.started_at']]);
    } else {
        expect($steps['converge']['input'])->toBe(['parity' => true, 'name' => $name, 'timeout_seconds' => 20,
            'state' => $verb === 'start' ? 'running' : 'stopped'])
            ->and($steps['converge']['input_from'])->toBe(['step' => 'read', 'field' => 'id', 'target' => 'expected_id']);
    }
})->with(['start', 'stop', 'restart']);

it('keeps Node controls on Swamp outside app-dev placement', function (array $roles): void {
    $this->node->roles()->delete();
    foreach ($roles as $role) {
        $this->node->roles()->create(['role' => $role, 'status' => 'active']);
    }

    $operation = processControlAdmit('start', processControlProcess($this->node, 'docker', 'stopped'));

    expect(data_get($operation->state, 'engine.owner'))->toBeNull()
        ->and($operation->state)->toHaveKey('swamp_start');
})->with([
    'no app roles' => [[]],
    'both app roles' => [[RoleName::AppDev, RoleName::AppProd]],
]);

it('refuses with process.executor_unavailable and records nothing when the executor cannot run the control', function (string $gap): void {
    $process = processControlProcess($this->node);
    match ($gap) {
        'worker without the plan' => $this->executor->plans = [],
        'Node without the strict unit' => $this->executor->features = array_values(array_diff(ProcessControlFeatures, ['systemd.unit.strict_parity'])),
        'Node without the restart' => $this->executor->actions = array_values(array_diff(ProcessControlActions, ['systemd.unit.restart'])),
    };

    expect(fn () => processControlAdmit($gap === 'Node without the restart' ? 'restart' : 'stop', $process))
        ->toThrow(ResourceOperationException::class, 'cannot run the Process control');
    expect(Operation::query()->count())->toBe(0)->and($process->refresh()->status)->toBe(LifecycleStatus::Active);
})->with(['worker without the plan', 'Node without the strict unit', 'Node without the restart']);

/** Ends the admitted plan as the Rust worker would, then the Gateway's settlement. */
function processControlSettle(Operation $operation, string $status, ?string $failedStep = null, ?string $code = null): Operation
{
    foreach (OperationEngineStep::query()->where('operation_id', $operation->id)->get() as $step) {
        $step->forceFill($step->name === $failedStep ? ['status' => 'failed', 'error_code' => $code] : ['status' => $failedStep === null ? 'done' : 'pending'])->save();
    }
    $engine = $operation->state['engine'];
    $engine['receipt_plan']['steps'] = null;
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => [...$operation->state, 'engine' => [...$engine,
        'started_ms' => (int) now()->subSecond()->getTimestampMs(), 'finished_ms' => (int) now()->getTimestampMs(),
        'receipt_outcome' => ['status' => $status, ...($failedStep === null ? [] : ['failed_step' => $failedStep])]]]])->save();
    app(RustReceiptSettlement::class)->apply($operation->id);

    return $operation->refresh();
}

it('settles a control as the engine did: the Process active with its state, or failed with the family\'s step and code', function (): void {
    $process = processControlProcess($this->node, desired: 'stopped');
    $started = processControlSettle(processControlAdmit('start', $process), 'succeeded');
    expect($started->status)->toBe(OperationStatus::Succeeded)
        ->and($started->result)->toBe(['ready' => true, 'state' => 'active'])
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Active);

    $stopped = processControlSettle(processControlAdmit('stop', $process->refresh()), 'failed', 'converge', 'unit.missing');
    expect($stopped->error_code)->toBe('operation.native_failed')
        ->and($stopped->failed_step)->toBe('Stop the Process')
        ->and($stopped->state['native_failure']['detail'])->toBe('process.ensure_state process.unit_missing')
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Failed);
});

it('settles a missing Docker container read under the requested control', function (string $verb, string $label, string $action): void {
    $process = processControlProcess($this->node, 'docker', $verb === 'start' ? 'stopped' : 'running');
    $operation = processControlSettle(processControlAdmit($verb, $process), 'failed', 'read', 'docker.container_missing');

    expect($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('operation.native_failed')
        ->and($operation->failed_step)->toBe($label)
        ->and($operation->state['native_failure']['detail'])->toBe($action.' process.container_missing')
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Failed);
})->with([
    'start' => ['start', 'Start the container', 'process.ensure_state'],
    'stop' => ['stop', 'Stop the container', 'process.ensure_state'],
    'restart' => ['restart', 'Restart the container', 'process.read_instance'],
]);
