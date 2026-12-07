<?php

declare(strict_types=1);

use App\Actions\DatabaseServers\DestroyDatabaseServerAction;
use App\Actions\Instances\StartInstanceDestroyAction;
use App\Actions\Nodes\AdmitNodeRemovalOperationAction;
use App\Actions\Nodes\AdmitNodeRoleOperationAction;
use App\Actions\Processes\DestroyProcessAction;
use App\Actions\Processes\StartProcessAction;
use App\Actions\Schedules\CreateScheduleAction;
use App\Data\Schedules\AddScheduleData;
use App\Domain\Analytics\PlausibleProcess;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\StepSpec;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\NodeExecutorInput;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessControlEngineFlow;
use App\Domain\Processes\ProcessControlProjection;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessRuntimeStatusIndex;
use App\Domain\Processes\ProcessTarget;
use App\Domain\Processes\ProcessUpgradeProjection;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Processes\RustProcessUpgrade;
use App\Domain\Processes\VpDevPreset;
use App\Domain\Projects\ProjectType;
use App\Domain\Schedules\ScheduleTargetType;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Models\Cluster;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use App\Models\Project;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Queue;
use Orbit\Extensions\AiRouter\Domain\AiRouterProcess;
use Orbit\Extensions\AiRouter\Infrastructure\NativeAiRouterRuntimeLifecycle;
use Orbit\Extensions\AiRouter\Models\AiRouterProcessSource;

uses(LazilyRefreshDatabase::class);

/** A machine bus that keeps what the engine publishes and reports the actions a test gives the Node. */
final class ProcessEngineBus implements MachineBus
{
    /** @var list<SignedExecutorOrder> */
    public array $orders = [];

    /** @var list<int> */
    public array $starts = [];

    /** @var list<string> */
    public array $actions = ['systemd.unit.ensure', 'systemd.unit.read', 'systemd.unit.restart', 'docker.container.ensure', 'docker.container.read',
        'docker.container.restart'];

    /** @var list<string> */
    public array $features = ['systemd.unit.strict', 'systemd.unit.strict_parity', 'systemd.unit.read_replay', 'systemd.unit.restart_parity',
        'docker.container.parity', 'docker.container.read_replay', 'docker.container.restart_parity'];

    /** @var array<string, string> */
    public array $contents = [];

    public function publishOrder(int $node, SignedExecutorOrder $order, ?Closure $claim = null): void
    {
        if ($claim === null || $claim()) {
            $this->orders[] = $order;
        }
    }

    public function publishStart(int $operation): void
    {
        $this->starts[] = $operation;
    }

    public function scheduleDeadline(int $operation, string $step, int $sends, int $atMs): void {}

    public function nudge(int $operation, string $id): void {}

    public function putContent(int $node, string $content): array
    {
        $this->contents[$sha = hash('sha256', $content)] = $content;

        return ['sha256' => $sha];
    }

    public function nodeActions(int $node): array
    {
        return $this->actions;
    }

    public function nodeFeatures(int $node): array
    {
        return $this->features;
    }

    public function nodeTargetActions(int $node): array
    {
        return $this->actions;
    }

    public function nodeClock(int $node): ?bool
    {
        return null;
    }

    /** @return array<string, mixed> */
    public function payload(int $index): array
    {
        return json_decode((string) base64_decode(explode('.', $this->orders[$index]->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
    }
}

beforeEach(function (): void {
    Queue::fake();
    $pair = sodium_crypto_sign_keypair();
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey($pair)),
        'orbit.engine.kinds' => ['process.start', 'process.stop', 'process.restart', 'schedule.enable']]);
    $this->bus = new ProcessEngineBus;
    $this->app->instance(MachineBus::class, $this->bus);
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'app-dev', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $this->process = fn (array $command = ['php', 'artisan', 'queue:work'], string $runtime = 'systemd'): Process => Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $this->node->id, 'name' => 'web'.(Process::query()->count() ?: ''), 'runtime' => $runtime,
        'runtime_config' => $runtime === 'docker' ? ['image' => 'redis:7'] : ['command' => $command],
        'restart_policy' => 'always', 'desired_state' => 'stopped', 'status' => 'active']);
    $this->operation = function (Process $process, string $kind, array $input = []) {
        $name = $process->runtime->value === 'docker' ? "orbit-process-{$process->id}-web" : "orbit-process-{$process->id}-web.service";

        return Operation::query()->create(['kind' => $kind, 'target_type' => 'process', 'target_id' => $process->id, 'node_id' => $this->node->id,
            'status' => OperationStatus::Queued,
            'input' => [...['process_id' => $process->id, 'node_id' => $this->node->id, 'name' => $name, 'runtime' => $process->runtime->value,
                'variant' => $process->runtime->value, 'desired' => 'stopped', 'on_demand' => false, 'created' => false, 'preserve_record' => false,
                'caller_node_id' => null, 'vite' => null], ...($process->runtime->value === 'docker' ? ['image' => 'redis:7'] : []), ...$input]]);
    };
    // A receipt names the Node, the step, its action and its target, as the executor's receipts do; a fenced kind needs all four.
    $this->receipt = function (Operation $operation, string $step, array $line): void {
        $row = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $step)->firstOrFail();
        app(Engine::class)->onReceipt(['node' => $row->node_id, 'line' => ['action' => $row->action, 'target' => $row->target,
            'operation' => "{$operation->id}:{$step}", ...$line]]);
    };
    // The converge input as the engine builds it, from the action the flow binds.
    $this->input = function (Operation $operation): array {
        $flow = app(ProcessControlEngineFlow::class);
        $step = new OperationEngineStep(['name' => 'converge', 'action' => $flow->steps($operation)[0]->action]);

        return $flow->input($operation, 'converge', new EngineRun($operation->id, ['converge' => $step], 0, null));
    };
});

it('starts a host unit on the engine with one strict systemd.unit.ensure step and projects what a Swamp run projects', function (): void {
    $process = ($this->process)();
    $operation = ($this->operation)($process, 'process.start');
    app(StartSwampRun::class)->start($operation);

    expect($operation->refresh()->state['swamp_run_id'])->toBe('engine-'.$operation->id)
        ->and($this->bus->starts)->toBe([$operation->id])
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->pluck('name')->all())->toBe(['converge']);

    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $payload = $this->bus->payload(0);
    expect($payload['action'])->toBe('systemd.unit.ensure')
        ->and($payload['target'])->toBe("{$this->node->id}:process-{$process->id}")
        ->and($payload['operation'])->toBe("{$operation->id}:converge")
        ->and($payload['input'])->toBe(['unit' => "orbit-process-{$process->id}-web.service", 'enabled' => true, 'budget_ms' => 20_000, 'strict' => true,
            'state' => 'running']);

    // A lost receipt: at its resend deadline the step goes again with a fresh nonce and the same step ID; the executor's journal
    // answers the stored result.
    $this->travel(16)->seconds();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id, 'step' => 'converge']);
    expect($this->bus->orders)->toHaveCount(2)
        ->and($this->bus->payload(1)['operation'])->toBe($payload['operation'])
        ->and($this->bus->payload(1)['nonce'])->not->toBe($payload['nonce'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Running)
        ->and($operation->lock_key)->toBe('process:'.$process->id);
    ($this->receipt)($operation, 'converge', ['status' => 'applied', 'changes' => 2, 'repeat' => true]);

    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe(['ready' => true, 'state' => 'active'])
        ->and($operation->lock_key)->toBeNull()
        ->and($process->refresh()->desired_state->value)->toBe('running')
        ->and($process->status)->toBe(LifecycleStatus::Active)
        ->and($this->bus->orders)->toHaveCount(2);
});

it('stops a unit disabled at boot and fails the Process with the read-back code', function (): void {
    $process = ($this->process)();
    $operation = ($this->operation)($process, 'process.stop');
    expect(($this->input)($operation))->toBe(['unit' => "orbit-process-{$process->id}-web.service", 'enabled' => false, 'budget_ms' => 20_000, 'strict' => true,
        'state' => 'stopped', 'final_stop' => true]);

    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    ($this->receipt)($operation, 'converge', ['status' => 'failed', 'code' => 'unit.state_mismatch']);

    // The same failure through the Swamp result reader: a failed native check is `operation.native_failed`.
    $swamp = ($this->operation)($other = ($this->process)(), 'process.stop');
    $swamp->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'run-1']])->save();
    app(ProcessControlProjection::class)->apply($swamp, ['run_id' => 'run-1', 'started_at' => '2026-11-26T13:00:00.000Z', 'finished_at' => '2026-11-26T13:00:01.000Z', 'status' => 'failed', 'error_code' => 'operation.native_failed',
        'result' => ['error_code' => 'operation.native_failed'], 'failure' => ['failed_step' => 'Verify the state', 'detail' => 'assert', 'stderr_recorded' => false]]);

    $operation->refresh();
    $swamp->refresh();
    expect($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('operation.native_failed')->toBe($swamp->error_code)
        ->and($operation->result)->toBe(['error_code' => 'operation.native_failed'])->toBe($swamp->result)
        ->and($operation->failed_step)->toBe('Verify the state')->toBe($swamp->failed_step)
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->sole()->error_code)->toBe('unit.state_mismatch')
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Failed)
        ->and($process->error_code)->toBe($other->refresh()->error_code)
        ->and($process->desired_state->value)->toBe('stopped');
});

it('keeps an on-demand unit disabled at boot when it starts', function (): void {
    expect(($this->input)(($this->operation)(($this->process)(), 'process.start', ['on_demand' => true])))->toMatchArray(['state' => 'running', 'enabled' => false]);
});

it('converges a Docker container with one parity docker.container.ensure step by its name and admitted image', function (string $kind, string $state, array $result): void {
    $process = ($this->process)(runtime: 'docker');
    $operation = ($this->operation)($process, $kind);

    // The Gateway names the container and its image; each Docker request keeps the base's `timeout 20`.
    $order = ['parity' => true, 'name' => "orbit-process-{$process->id}-web", 'state' => $state, 'image' => 'redis:7', 'timeout_seconds' => 20];
    expect(($this->input)($operation))->toBe($order);

    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    expect($this->bus->payload(0))->toMatchArray(['action' => 'docker.container.ensure', 'input' => $order]);
    ($this->receipt)($operation, 'converge', ['status' => 'applied', 'changes' => 0]);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe($result);
})->with([
    'stop' => ['process.stop', 'stopped', ['ready' => true, 'state' => 'exited']],
    'start' => ['process.start', 'running', ['ready' => true, 'state' => 'running']],
]);

it('leaves every shape the primitive does not reproduce on Swamp', function (array $input, ?array $command = null): void {
    $operation = ($this->operation)(($this->process)($command ?? ['php', 'artisan', 'queue:work']), $input['kind'] ?? 'process.start', array_diff_key($input, ['kind' => 1]));

    expect(fn () => app(ProcessControlEngineFlow::class)->steps($operation))->toThrow(EngineUnsupported::class)
        ->and(app(EngineKinds::class)->routes($operation))->toBeFalse();
})->with([
    'host Horizon stop (drain wait)' => [['kind' => 'process.stop'], ['php', 'artisan', 'horizon']],
    'host Horizon start' => [[], ['php', 'artisan', 'horizon']],
    'Vite dev Process' => [['variant' => 'vite', 'vite' => ['path' => '/x', 'instance_id' => 3], 'vite_plan' => ['listener' => ['port' => 5173]]]],
    'production release layout' => [['directory' => '/home/orbit/apps/shop/current']],
    'Gateway release container' => [['container' => ['release' => str_repeat('a', 40), 'project' => 'orbit-releases', 'name' => 'gateway-'.str_repeat('a', 12)]]],
    'unit in an Instance container (its app-account move is a script)' => [['container' => ['instance_id' => 12, 'project' => 'orbit-instances', 'name' => 'instance-12',
        'app_account' => ['path' => '/usr/local/libexec/orbit-app-user', 'content' => "#!/bin/sh\n"]]]],
]);

it('takes the whole Swamp path when the Node does not report the action or the kind is off', function (): void {
    $operation = ($this->operation)(($this->process)(), 'process.start');
    $this->bus->actions = ['ufw.ensure_rule'];
    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();

    // A unit's start needs the strict unit primitive; the process family's own action no longer carries it.
    $this->bus->actions = ['process.ensure_state'];
    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
    $this->bus->actions = ['systemd.unit.ensure'];
    expect(app(EngineKinds::class)->routes($operation))->toBeTrue();
    // A Node whose unit primitive lacks the strict input keeps the whole Operation on Swamp.
    $this->bus->features = [];
    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
    // Agent 0.42.0 reports strict mode without its parity convergence (ORB-6436): the whole Operation stays on Swamp.
    $this->bus->features = ['systemd.unit.strict'];
    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
    $this->bus->features = ['systemd.unit.strict', 'systemd.unit.strict_parity'];
    expect(app(EngineKinds::class)->routes($operation))->toBeTrue();
    config(['orbit.engine.kinds' => ['process.stop']]);
    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
});

it('routes a container start or stop only to a Node that reports the docker primitive and its parity input', function (string $kind): void {
    $operation = ($this->operation)(($this->process)(runtime: 'docker'), $kind);

    // The process family's own action no longer carries a container's start or stop.
    $this->bus->actions = ['process.ensure_state', 'systemd.unit.ensure'];
    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
    $this->bus->actions = ['docker.container.ensure'];
    expect(app(EngineKinds::class)->routes($operation))->toBeTrue();
    // Agent 0.43.0 has the docker primitive without its parity input: the whole Operation stays on Swamp.
    $this->bus->features = ['systemd.unit.strict', 'systemd.unit.strict_parity'];
    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
    $this->bus->features = ['docker.container.parity'];
    expect(app(EngineKinds::class)->routes($operation))->toBeTrue()
        ->and(array_map(fn (StepSpec $spec): string => $spec->action, app(ProcessControlEngineFlow::class)->steps($operation)))->toBe(['docker.container.ensure']);
})->with(['process.start', 'process.stop']);

it('enables a host Node timer with one strict reporting systemd.unit.ensure step and settles it only on its read-back', function (): void {
    $schedule = Schedule::query()->create(['target_type' => Node::class, 'target_id' => $this->node->id, 'host_node_id' => $this->node->id,
        'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'node']);
    $operation = Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'node_schedules', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Queued, 'input' => ['id' => $schedule->id, 'node_id' => $this->node->id]]);

    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    expect($operation->refresh()->lock_key)->toBe('schedule:'.$schedule->id);
    $payload = $this->bus->payload(0);
    expect($payload['action'])->toBe('systemd.unit.ensure')
        ->and($payload['target'])->toBe("{$this->node->id}:schedule-{$schedule->id}")
        ->and($payload['input'])->toBe(['unit' => "orbit-schedule-{$schedule->id}.timer", 'enabled' => true, 'state' => 'running', 'budget_ms' => 20_000,
            'strict' => true, 'report' => true]);

    // A success that is not the timer's read-back settles nothing.
    ($this->receipt)($operation, 'timer', ['status' => 'output', 'stdout' => '{"changes":0,"load_state":"loaded","unit_file_state":"disabled","active_state":"active","next_elapse":""}']);
    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->sole()->error_code)->toBe('engine.receipt_invalid');
});

it('records the Schedule result Swamp records from the timer read-back', function (): void {
    $schedule = Schedule::query()->create(['target_type' => Node::class, 'target_id' => $this->node->id, 'host_node_id' => $this->node->id,
        'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'node']);
    $operation = Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'node_schedules', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Queued, 'input' => ['id' => $schedule->id, 'node_id' => $this->node->id]]);
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    ($this->receipt)($operation, 'timer', ['status' => 'output',
        'stdout' => '{"changes":0,"load_state":"loaded","unit_file_state":"enabled","active_state":"active","next_elapse":"Thu 2026-11-26 03:00:00 UTC"}']);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe(['ready' => true]);

    foreach ([['production_control' => ['instance_id' => 3, 'release' => 'current']], ['container' => ['instance_id' => 3]]] as $extra) {
        $other = $operation->replicate()->forceFill(['input' => [...$operation->input, ...$extra]]);
        expect(app(EngineKinds::class)->routes($other))->toBeFalse();
    }
    // A Node without the strict unit input, or with only the process family's timer action, keeps the timer on Swamp.
    $this->bus->features = [];
    expect(app(EngineKinds::class)->routes($operation->replicate()))->toBeFalse();
    $this->bus->features = ['systemd.unit.strict'];
    expect(app(EngineKinds::class)->routes($operation->replicate()))->toBeFalse();
    $this->bus->features = ['systemd.unit.strict', 'systemd.unit.strict_parity'];
    $this->bus->actions = ['schedule.ensure_timer'];
    expect(app(EngineKinds::class)->routes($operation->replicate()))->toBeFalse();
    $this->bus->actions = ['systemd.unit.ensure'];
    expect(app(EngineKinds::class)->routes($operation->replicate()))->toBeTrue();
    $schedule->update(['trigger' => 'swamp']);
    expect(app(EngineKinds::class)->routes($operation->replicate()))->toBeFalse();
});

it('records the public failure a base timer run records for each failed phase', function (string $code, string $step, string $detail): void {
    $schedule = Schedule::query()->create(['target_type' => Node::class, 'target_id' => $this->node->id, 'host_node_id' => $this->node->id,
        'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'node']);
    $operation = Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'node_schedules', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Queued, 'input' => ['id' => $schedule->id, 'node_id' => $this->node->id]]);
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    ($this->receipt)($operation, 'timer', ['status' => 'failed', 'code' => $code]);

    expect($operation->refresh()->failed_step)->toBe($step)
        ->and($operation->error_code)->toBe('operation.native_failed')
        ->and($operation->state['native_failure'])->toBe(['failed_step' => $step, 'detail' => $detail, 'stderr_recorded' => false])
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->sole()->error_code)->toBe($code);
})->with([
    'input' => ['host.input_invalid', 'timer', 'schedule.ensure_timer schedule.input_invalid'],
    'missing timer' => ['unit.missing', 'timer', 'schedule.ensure_timer schedule.timer_missing'],
    'change' => ['unit.apply_failed', 'timer', 'schedule.ensure_timer schedule.apply_failed'],
    'read-back read' => ['unit.read_failed', 'check_timer', 'schedule.ensure_timer schedule.read_failed'],
    'read-back state' => ['unit.state_mismatch', 'Check the timer', 'schedule.ensure_timer schedule.state_mismatch'],
    'invalid receipt' => ['engine.receipt_invalid', 'timer', 'schedule.ensure_timer engine.receipt_invalid'],
]);

it('fails a timer step bound to the deleted schedule.ensure_timer with main\'s public failure, sending no order (Engine::retire)', function (): void {
    $schedule = Schedule::query()->create(['target_type' => Node::class, 'target_id' => $this->node->id, 'host_node_id' => $this->node->id,
        'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'node']);
    $operation = Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'node_schedules', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Queued, 'input' => ['id' => $schedule->id, 'node_id' => $this->node->id]]);
    app(StartSwampRun::class)->start($operation);
    processBoundBeforeRelease($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    expect($this->bus->orders)->toBe([])
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->sole()->only(['status', 'error_code']))->toBe(['status' => 'failed', 'error_code' => 'schedule.apply_failed'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->lock_key)->toBeNull()
        ->and($operation->error_code)->toBe('operation.native_failed')->and($operation->failed_step)->toBe('timer')
        ->and($operation->state['native_failure'])->toBe(['failed_step' => 'timer', 'detail' => 'schedule.ensure_timer schedule.apply_failed', 'stderr_recorded' => false]);
});

it('keeps a timer outside an app-dev development placement on Swamp, whatever its intent carries', function (): void {
    $schedule = Schedule::query()->create(['target_type' => Node::class, 'target_id' => $this->node->id, 'host_node_id' => $this->node->id,
        'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'node']);
    $operation = Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'node_schedules', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Queued, 'input' => ['id' => $schedule->id, 'node_id' => $this->node->id]]);
    expect(app(EngineKinds::class)->routes($operation))->toBeTrue();

    // A production placement of the Instance the timer belongs to, with no production_control or container field.
    $prod = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'prod', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.4', 'public_ssh_host' => '10.44.0.4', 'user' => 'orbit']));
    $prod->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
    $project = Project::query()->create(['name' => 'shop', 'slug' => 'shop', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/nckrtl/shop.git',
        'default_branch' => 'main', 'root' => '.', 'is_laravel' => false]);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $prod->id, 'name' => 'live', 'checkout_path' => '/home/orbit/apps/live',
        'branch' => 'main', 'vite_port' => 5173, 'status' => 'active', 'provisioning_step' => 'active', 'first_setup_pending' => false, 'source_is_laravel' => false]);
    $schedule->update(['target_type' => $instance->getMorphClass(), 'target_id' => $instance->id]);
    expect(app(EngineKinds::class)->routes($operation->replicate()))->toBeFalse();

    // The Schedule's Node itself placed in production.
    $schedule->update(['target_type' => Node::class, 'target_id' => $this->node->id]);
    $this->node->roles()->where('role', RoleName::AppDev)->update(['role' => RoleName::AppProd]);
    expect(app(EngineKinds::class)->routes($operation->replicate()))->toBeFalse();
});

it('gates the process family on agent 0.31.0, which this tree builds or follows', function (): void {
    preg_match('/^\[package\]\nname = "orbit-agent"\nversion = "([0-9.]+)"/m', (string) file_get_contents(base_path('../agent/Cargo.toml')), $built);

    // The family shipped in 0.31.0; a later agent with more actions keeps it, so the gate never moves past the released agent.
    expect(NodeExecutorInput::FamilySince['process'])->toBe('0.31.0')
        ->and(version_compare($built[1] ?? '0', NodeExecutorInput::FamilySince['process'], '>='))->toBeTrue();
});

it('enables the process family on app-dev only, from the agent that knows it', function (): void {
    $intent = fn (string $version, RoleName $role): ?array => NodeExecutorInput::intent('7', 'orbit', 'executor', [$role],
        ['executor' => ['sha256' => str_repeat('a', 64), 'url' => 'https://example.test/x']], ['key'], $version);

    expect($intent('0.31.0', RoleName::AppDev)['enabled'])->toBe("firewall\ninstance\npower\nprocess\nproof\nroute\n")
        ->and($intent('0.30.0', RoleName::AppDev)['enabled'])->toBe("firewall\ninstance\npower\nproof\nroute\n")
        // app-prod runs no Process on the executor; its production clone families start with `route` at this delivery.
        ->and($intent('0.31.0', RoleName::AppProd)['enabled'])->toBe("firewall\nproof\nroute\n");
});

it('binds the run with its Process lock and fences competing Operations on both engines until a terminal receipt', function (): void {
    $process = ($this->process)();
    $start = ($this->operation)($process, 'process.start');
    app(StartSwampRun::class)->start($start);
    expect($start->refresh()->lock_key)->toBe('process:'.$process->id);

    // Admission of any other Process verb, on either engine, is refused while the run holds the lock.
    expect(fn () => app(ProcessOperationAdmission::class)->execute($process, 'stop'))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));

    // An engine run whose Process already has another open Operation, here a Swamp one, does not bind.
    $other = ($this->process)();
    $swamp = ($this->operation)($other, 'process.restart');
    $swamp->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'run-2']])->save();
    $engine = ($this->operation)($other, 'process.stop');
    expect(fn () => app(StartSwampRun::class)->start($engine))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    expect($engine->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($engine->lock_key)->toBeNull()
        ->and(OperationEngineStep::query()->where('operation_id', $engine->id)->exists())->toBeFalse();
});

it('keeps the run fenced and unsettled when the receipt is lost past the step budget', function (): void {
    $process = ($this->process)();
    $operation = ($this->operation)($process, 'process.start');
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $this->travel(121)->seconds();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id, 'step' => 'converge']);

    expect($operation->refresh()->status)->toBe(OperationStatus::Running)
        ->and($operation->lock_key)->toBe('process:'.$process->id)
        ->and(count($this->bus->orders))->toBe(2);
    ($this->receipt)($operation, 'converge', ['status' => 'applied', 'changes' => 1, 'repeat' => true]);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded);
});

it('decides eligibility from the Process and its placement, on the intents admission builds', function (): void {
    $dev = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'dev', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.3', 'public_ssh_host' => '10.44.0.3', 'user' => 'orbit']));
    $dev->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $prod = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'prod', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.4', 'public_ssh_host' => '10.44.0.4', 'user' => 'orbit']));
    $prod->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
    $project = Project::query()->create(['name' => 'tool', 'slug' => 'tool', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/nckrtl/tool.git',
        'default_branch' => 'main', 'root' => '.', 'is_laravel' => false]);
    $instance = fn (Node $node, string $name): Instance => Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => $name,
        'checkout_path' => "/home/orbit/apps/{$name}", 'branch' => 'main', 'vite_port' => 5173, 'status' => 'active',
        'provisioning_step' => 'active', 'first_setup_pending' => false, 'source_is_laravel' => false]);
    $owned = fn (Instance $owner, array $config, string $name = 'worker'): Process => Process::query()->create(['owner_type' => 'instance', 'owner_id' => $owner->id, 'name' => $name,
        'runtime' => 'systemd', 'runtime_config' => $config, 'restart_policy' => 'always', 'desired_state' => 'running', 'status' => 'active']);
    $admitted = function (Process $process, string $verb, ProcessTarget $target): Operation {
        $input = app(ProcessOperationAdmission::class)->inputForTarget($process, $verb, $target);

        return (new Operation)->forceFill(['id' => 900 + $process->id, 'kind' => "process.{$verb}", 'target_type' => 'process', 'target_id' => $process->id,
            'node_id' => $target->node->id, 'input' => $input]);
    };
    $routes = fn (Operation $operation): bool => app(EngineKinds::class)->routes($operation);

    $shop = $instance($dev, 'shop');
    $devTarget = new ProcessTarget($dev, 'orbit', '/home/orbit/apps/shop', 'app-instance-'.$shop->id, $shop, '/home/orbit/apps/shop/.env');
    $worker = $owned($shop, ['command' => ['php', 'artisan', 'queue:work']]);
    $vp = $owned($shop, ['preset' => VpDevPreset::NAME, 'command' => VpDevPreset::command(null)], 'dev');
    $live = $instance($prod, 'live');
    $prodWorker = $owned($live, ['command' => ['php', 'artisan', 'queue:work']]);
    $prodTarget = new ProcessTarget($prod, 'shop', '/home/shop/current', null, $live, '/home/shop/.env', productionReleaseLayout: true);
    $guest = new ProcessTarget($dev, 'www-data', '/srv/workspace', null, $shop, '/srv/workspace/.env',
        container: ['instance_id' => $shop->id, 'project' => 'orbit-instances', 'name' => 'instance-'.$shop->id]);

    expect($routes($admitted($worker, 'stop', $devTarget)))->toBeTrue()
        ->and($routes($admitted($worker, 'start', $devTarget)))->toBeTrue()
        ->and($routes($admitted($vp, 'stop', $devTarget)))->toBeFalse()
        ->and($routes($admitted($prodWorker, 'stop', $prodTarget)))->toBeFalse()
        ->and($routes($admitted($prodWorker, 'start', $prodTarget)))->toBeFalse()
        ->and($routes($admitted($vp, 'start', $guest)))->toBeFalse()
        ->and($routes($admitted($worker, 'start', $guest)))->toBeFalse();

    // Only the renderer's drain condition refuses: a Node's own systemd Horizon unit. A name alone, an Instance's Horizon unit
    // (no long-drain directives) and a Docker Process running Horizon stay eligible.
    $nodeTarget = new ProcessTarget($dev, 'orbit', '/home/orbit');
    $onNode = fn (string $name, array $config, string $runtime = 'systemd'): Process => Process::query()->create(['owner_type' => Node::class,
        'owner_id' => $dev->id, 'name' => $name, 'runtime' => $runtime, 'runtime_config' => $config, 'restart_policy' => 'always',
        'desired_state' => 'running', 'status' => 'active']);
    $horizon = ['command' => ['php', 'artisan', 'horizon']];
    foreach (['start', 'stop'] as $verb) {
        expect($routes($admitted($onNode("horizon-{$verb}", ['command' => ['php', 'artisan', 'queue:work']]), $verb, $nodeTarget)))->toBeTrue()
            ->and($routes($admitted($onNode("schedule-work-{$verb}", ['command' => ['php', 'artisan', 'schedule:work']]), $verb, $nodeTarget)))->toBeTrue()
            ->and($routes($admitted($owned($shop, $horizon, "horizon-{$verb}"), $verb, $devTarget)))->toBeTrue()
            ->and($routes($admitted($onNode("docker-horizon-{$verb}", [...$horizon, 'image' => 'php:8.4'], 'docker'), $verb, $nodeTarget)))->toBeTrue()
            ->and($routes($admitted($onNode("drain-{$verb}", $horizon), $verb, $nodeTarget)))->toBeFalse();
    }
});

it('runs a Process on the engine only on a Node the Gateway places in development, whatever the Node reports', function (string $kind): void {
    // An ingress role belongs to the Node's Cluster.
    $cluster = Cluster::query()->create(['name' => 'edge', 'tld' => 'edge.test', 'state' => 'active']);
    $node = fn (string $name, array $roles, array $settings = []): Node => tap(Node::withoutEvents(fn (): Node => Node::query()->create(['name' => $name, 'status' => 'active',
        'platform' => 'linux', 'wireguard_ip' => '10.44.1.'.Node::query()->count(), 'public_ssh_host' => $name, 'user' => 'orbit', 'settings' => $settings,
        'cluster_id' => in_array(RoleName::Ingress, $roles, true) ? $cluster->id : null])),
        fn (Node $node) => array_map(fn (RoleName $role) => $node->roles()->create(['role' => $role, 'status' => 'active',
            'cluster_id' => $role === RoleName::Ingress ? $cluster->id : null]), $roles));
    $project = Project::query()->create(['name' => 'tool', 'slug' => 'tool', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/nckrtl/tool.git',
        'default_branch' => 'main', 'root' => '.', 'is_laravel' => false]);
    $operation = function (Node $node, ?Instance $owner = null, array $input = [], string $runtime = 'systemd') use ($kind): Operation {
        $process = Process::query()->create(['owner_type' => $owner === null ? Node::class : 'instance', 'owner_id' => $owner->id ?? $node->id,
            'name' => 'worker'.Process::query()->count(), 'runtime' => $runtime,
            'runtime_config' => $runtime === 'docker' ? ['image' => 'redis:7'] : ['command' => ['php', 'artisan', 'queue:work']],
            'restart_policy' => 'always', 'desired_state' => 'running', 'status' => 'active']);

        return Operation::query()->create(['kind' => $kind, 'target_type' => 'process', 'target_id' => $process->id, 'node_id' => $node->id,
            'status' => OperationStatus::Queued, 'input' => ['process_id' => $process->id, 'node_id' => $node->id, 'name' => "orbit-process-{$process->id}-web.service",
                'runtime' => $runtime, 'on_demand' => false, 'vite' => null, ...($runtime === 'docker' ? ['image' => 'redis:7'] : []), ...$input]]);
    };
    $instance = fn (Node $node): Instance => Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'i'.Instance::query()->count(),
        'checkout_path' => '/home/orbit/apps/i'.Instance::query()->count(), 'branch' => 'main', 'vite_port' => 5173, 'status' => 'active',
        'provisioning_step' => 'active', 'first_setup_pending' => false, 'source_is_laravel' => false]);
    $routes = fn (Operation $operation): bool => app(EngineKinds::class)->routes($operation);
    $prod = $node('app-prod', [RoleName::AppProd]);
    $both = $node('both', [RoleName::AppDev, RoleName::AppProd]);
    $plain = $node('database', [RoleName::Database]);
    $placed = $instance($prod);

    // The Node reports every process action throughout: only the Gateway's own roles and placement decide.
    expect($routes($operation($this->node)))->toBeTrue()
        ->and($routes($operation($this->node, $instance($this->node))))->toBeTrue()
        ->and($routes($operation($prod)))->toBeFalse()
        ->and($routes($operation($prod, $placed)))->toBeFalse()
        ->and($routes($operation($this->node, $instance($this->node), ['production_control' => ['instance_id' => 1, 'release' => 'current']])))->toBeFalse()
        ->and($routes($operation($both)))->toBeFalse()
        ->and($routes($operation($both, $instance($both))))->toBeFalse()
        ->and($routes($operation($plain)))->toBeFalse();

    // A CI place places only development proof copies: a Node with `ci-runner` and no app role keeps its own Processes on Swamp,
    // alone or beside a shared role, for a unit and a container, while a proof copy on it still reads as development.
    $ci = ['ci' => ['places' => 2, 'proof_only' => false]];
    foreach ([[RoleName::CiRunner], [RoleName::CiRunner, RoleName::Database], [RoleName::CiRunner, RoleName::Ingress]] as $index => $roles) {
        $runner = $node("ci-{$index}", $roles, $ci);
        expect($runner->placementEnvironment())->toBe('development')
            ->and($routes($operation($runner)))->toBeFalse()
            ->and($routes($operation($runner, runtime: 'docker')))->toBeFalse();
    }

    // A production-placed Instance whose Process names a development Node, an app-prod Node's Process whose intent names the
    // development Node, and a Node the Gateway has no row for stay on Swamp too.
    $live = $operation($this->node, $placed);
    $other = $operation($prod);
    $other->forceFill(['node_id' => $this->node->id, 'input' => [...$other->input, 'node_id' => $this->node->id]]);
    $gone = $operation($this->node);
    $gone->forceFill(['node_id' => 9_999, 'input' => [...$gone->input, 'node_id' => 9_999]]);
    expect($routes($live))->toBeFalse()
        ->and($routes($other))->toBeFalse()
        ->and($routes($gone))->toBeFalse()
        ->and(fn () => app(ProcessControlEngineFlow::class)->steps($gone))->toThrow(EngineUnsupported::class);
})->with(['process.start', 'process.stop', 'process.restart']);

it('records the public failure a base run records for each failed phase', function (string $runtime, string $kind, string $code, string $step, string $detail): void {
    $operation = ($this->operation)(($this->process)(runtime: $runtime), $kind);
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    ($this->receipt)($operation, 'converge', ['status' => 'failed', 'code' => $code]);

    // The primitive's own code stays on the engine step; the public failure names the base action and code.
    expect($operation->refresh()->failed_step)->toBe($step)
        ->and($operation->error_code)->toBe('operation.native_failed')
        ->and($operation->state['native_failure'])->toBe(['failed_step' => $step, 'detail' => $detail, 'stderr_recorded' => false])
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->sole()->error_code)->toBe($code);
})->with([
    'unit input' => ['systemd', 'process.start', 'host.input_invalid', 'Start the Process', 'process.ensure_state process.input_invalid'],
    'unit missing' => ['systemd', 'process.start', 'unit.missing', 'Start the Process', 'process.ensure_state process.unit_missing'],
    'unit start change' => ['systemd', 'process.start', 'unit.apply_failed', 'Start the Process', 'process.ensure_state process.apply_failed'],
    'unit stop change' => ['systemd', 'process.stop', 'unit.apply_failed', 'Stop the Process', 'process.ensure_state process.apply_failed'],
    'unit plain stop' => ['systemd', 'process.stop', 'unit.stop_failed', 'Stop the unit', 'process.ensure_state process.unit_stop_failed'],
    'unit read' => ['systemd', 'process.start', 'unit.read_failed', 'Check the unit', 'process.ensure_state process.read_failed'],
    'unit assert' => ['systemd', 'process.stop', 'unit.state_mismatch', 'Verify the state', 'process.ensure_state process.state_mismatch'],
    'unit expired order' => ['systemd', 'process.start', 'engine.receipt_invalid', 'Start the Process', 'process.ensure_state engine.receipt_invalid'],
    'container input' => ['docker', 'process.start', 'docker.input_invalid', 'Start the container', 'process.ensure_state process.input_invalid'],
    'container missing' => ['docker', 'process.start', 'docker.container_missing', 'Start the container', 'process.ensure_state process.container_missing'],
    'container start change' => ['docker', 'process.start', 'docker.api_failed', 'Start the container', 'process.ensure_state process.apply_failed'],
    'container stop change' => ['docker', 'process.stop', 'docker.api_failed', 'Stop the container', 'process.ensure_state process.apply_failed'],
    'container read' => ['docker', 'process.stop', 'docker.readback_failed', 'Check the container', 'process.ensure_state process.read_failed'],
    'container status assert' => ['docker', 'process.stop', 'docker.readback_mismatch', 'Verify the state', 'process.ensure_state process.state_mismatch'],
    'container image assert' => ['docker', 'process.start', 'docker.image_mismatch', 'Verify the state', 'process.ensure_state process.state_mismatch'],
    'container expired order' => ['docker', 'process.stop', 'engine.receipt_invalid', 'Stop the container', 'process.ensure_state engine.receipt_invalid'],
]);

it('broadcasts the remembered runtime state when stopping a running Process fails', function (): void {
    Event::fake([RecordBroadcast::class]);
    $process = ($this->process)(runtime: 'docker');
    $process->update(['desired_state' => 'running']);
    app(ProcessRuntimeStatusIndex::class)->remember($process, 'running');
    $operation = ($this->operation)($process, 'process.stop');
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    ($this->receipt)($operation, 'converge', ['status' => 'failed', 'code' => 'docker.api_failed']);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed);
    Event::assertDispatched(RecordBroadcast::class, fn (RecordBroadcast $event): bool => $event->type === RecordEventType::ProcessStatus
        && $event->id === $process->id && $event->data['status'] === 'failed' && $event->data['runtime_status'] === 'running');
});

it('fails a start or stop bound to the deleted process.ensure_state with main\'s public failure, sending no order (Engine::retire)', function (string $runtime, string $kind, string $step): void {
    $process = ($this->process)(runtime: $runtime);
    $operation = ($this->operation)($process, $kind);
    app(StartSwampRun::class)->start($operation);
    processBoundBeforeRelease($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    // The bound step fails with the code process.ensure_state gave for its change, before any order, and reads as main's.
    expect($this->bus->orders)->toBe([])
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->sole()->only(['status', 'error_code']))->toBe(['status' => 'failed', 'error_code' => 'process.apply_failed'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->lock_key)->toBeNull()
        ->and($operation->error_code)->toBe('operation.native_failed')->and($operation->failed_step)->toBe($step)
        ->and($operation->state['native_failure'])->toBe(['failed_step' => $step, 'detail' => 'process.ensure_state process.apply_failed', 'stderr_recorded' => false]);

    // A new admission binds only the primitive.
    $next = ($this->operation)($process->refresh(), $kind);
    expect(array_map(fn (StepSpec $spec): string => $spec->action, app(ProcessControlEngineFlow::class)->steps($next)))
        ->toBe([$runtime === 'docker' ? 'docker.container.ensure' : 'systemd.unit.ensure']);
})->with([
    'unit start' => ['systemd', 'process.start', 'Start the Process'],
    'unit stop' => ['systemd', 'process.stop', 'Stop the Process'],
    'container start' => ['docker', 'process.start', 'Start the container'],
    'container stop' => ['docker', 'process.stop', 'Stop the container'],
]);

it('records a cancelled engine run with the result a cancelled Swamp run records', function (): void {
    $operation = ($this->operation)(($this->process)(), 'process.start');
    app(StartSwampRun::class)->start($operation);
    $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->get()->keyBy('name')->all();
    app(ProcessControlEngineFlow::class)->finish($operation->refresh(), new EngineRun($operation->id, $steps, 1_800_000_000_000, 1_800_000_001_000));

    $swamp = ($this->operation)(($this->process)(), 'process.start');
    $swamp->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'run-3']])->save();
    app(ProcessControlProjection::class)->apply($swamp, ['run_id' => 'run-3', 'started_at' => '2026-11-26T13:00:00.000Z', 'finished_at' => '2026-11-26T13:00:01.000Z',
        'status' => 'cancelled', 'error_code' => null, 'result' => [], 'failure' => null]);

    expect($operation->refresh()->status)->toBe(OperationStatus::Cancelled)
        ->and($operation->error_code)->toBeNull()->toBe($swamp->refresh()->error_code)
        ->and($operation->result)->toBe($swamp->result);
});

it('fences one Schedule by its UUID and leaves the owner\'s other Schedules free', function (): void {
    $make = fn (string $name, string $trigger = 'node'): Schedule => Schedule::query()->create(['target_type' => Node::class, 'target_id' => $this->node->id,
        'host_node_id' => $this->node->id, 'name' => $name, 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => $trigger]);
    $enable = fn (Schedule $schedule): Operation => Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'node_schedules',
        'target_id' => $this->node->id, 'node_id' => $this->node->id, 'status' => OperationStatus::Queued, 'input' => ['id' => $schedule->id, 'node_id' => $this->node->id]]);
    [$nightly, $hourly, $cron] = [$make('nightly'), $make('hourly'), $make('cron', 'swamp')];

    // An open run of another Schedule of the owner, here a cron run, does not stop this timer's enable.
    Operation::query()->create(['kind' => 'schedule.run', 'target_type' => 'node_schedules', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'run-4'], 'input' => ['id' => $cron->id, 'node_id' => $this->node->id]]);
    $first = $enable($nightly);
    app(StartSwampRun::class)->start($first);
    expect($first->refresh()->lock_key)->toBe('schedule:'.$nightly->id);

    // While it holds the lock, the same Schedule is fenced and a sibling is not.
    expect(fn () => EngineTargetFence::free('schedule:'.$nightly->id))->toThrow(ResourceOperationException::class);
    EngineTargetFence::free('schedule:'.$hourly->id);
    $sibling = $enable($hourly);
    app(StartSwampRun::class)->start($sibling);
    expect($sibling->refresh()->lock_key)->toBe('schedule:'.$hourly->id);

    // A second engine enable of the fenced Schedule does not bind.
    $again = $enable($nightly);
    expect(fn () => app(StartSwampRun::class)->start($again))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
});

it('refuses a create of a fenced Schedule before its reservation changes the row', function (): void {
    $schedule = Schedule::query()->create(['target_type' => Node::class, 'target_id' => $this->node->id, 'host_node_id' => $this->node->id,
        'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'node']);
    Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'node_schedules', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Running, 'lock_key' => 'schedule:'.$schedule->id, 'input' => ['id' => $schedule->id, 'node_id' => $this->node->id]]);
    $before = $schedule->refresh()->getAttributes();

    expect(fn () => app(CreateScheduleAction::class)->admit(new AddScheduleData(ScheduleTargetType::Node, $this->node->id, 'nightly', '*-*-* 03:00:00', 'true', 60)))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    expect($schedule->refresh()->getAttributes())->toBe($before)
        ->and(Operation::query()->where('kind', 'schedule.create')->exists())->toBeFalse();
});

it('refuses synchronous Process writers while an engine stop is outstanding, and the stop then ends as admitted', function (string $writer): void {
    $process = ($this->process)();
    $operation = ($this->operation)($process, 'process.stop');
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    expect($this->bus->orders)->toHaveCount(1);

    $direct = match ($writer) {
        'removal' => fn () => app(DestroyProcessAction::class)->execute($process),
        'start' => fn () => app(StartProcessAction::class)->execute($process),
    };
    expect($direct)->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    expect(Process::query()->whereKey($process->id)->exists())->toBeTrue()
        ->and($process->refresh()->desired_state->value)->toBe('stopped');

    ($this->receipt)($operation, 'converge', ['status' => 'applied', 'changes' => 1]);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->result)->toBe(['ready' => true, 'state' => 'inactive'])
        ->and($process->refresh()->desired_state->value)->toBe('stopped');
})->with(['removal', 'start']);

/** An engine stop of the Process with its order sent and no receipt yet: the Process is fenced. */
function outstandingEngineStop(object $test, Process $process): Operation
{
    $operation = ($test->operation)($process, 'process.stop');
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    expect($operation->refresh()->lock_key)->toBe('process:'.$process->id);

    return $operation;
}

it('refuses a Node removal that would delete a fenced Process before teardown starts', function (): void {
    $process = ($this->process)();
    outstandingEngineStop($this, $process);
    // The fence alone refuses: without an app role the removal plans no role teardown that would need an agent build first.
    $this->node->roles()->delete();
    $caller = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'operator', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit']));

    expect(fn () => app(AdmitNodeRemovalOperationAction::class)->execute($this->node, $caller, offline: true, force: true))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    expect(Operation::query()->where('kind', 'node.remove')->exists())->toBeFalse()
        ->and($this->node->refresh()->status->value)->toBe('active');
});

it('refuses an analytics role removal that would delete its fenced Plausible Process', function (): void {
    $this->node->roles()->create(['role' => RoleName::Analytics, 'status' => 'active']);
    $plausible = Process::query()->create(['owner_type' => Node::class, 'owner_id' => $this->node->id, 'name' => PlausibleProcess::NAME,
        'runtime' => 'docker', 'runtime_config' => ['image' => 'redis:7'], 'restart_policy' => 'always', 'desired_state' => 'running', 'status' => 'active']);
    outstandingEngineStop($this, $plausible);

    expect(fn () => app(AdmitNodeRoleOperationAction::class)->remove($this->node, RoleName::Analytics, force: true))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    expect(Operation::query()->where('kind', 'node.role_remove')->exists())->toBeFalse();
});

it('refuses a database server removal whose Docker Process is fenced', function (): void {
    $process = ($this->process)(runtime: 'docker');
    outstandingEngineStop($this, $process);
    $server = DatabaseServer::query()->create(['slug' => 'fixture-postgres', 'driver' => 'pgsql', 'node_id' => $this->node->id, 'process_id' => $process->id, 'port' => 5432, 'tag' => '16', 'root_password' => 'fixture-only', 'status' => 'active']);

    expect(fn () => app(DestroyDatabaseServerAction::class)->execute($server))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    expect(Operation::query()->where('kind', 'database_server.destroy')->exists())->toBeFalse()
        ->and(DatabaseServer::query()->whereKey($server->id)->exists())->toBeTrue();
});

it('refuses an Instance removal that would delete its fenced Process, and a Process order never binds beside an open removal', function (): void {
    $project = Project::query()->create(['name' => 'tool', 'slug' => 'tool', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/nckrtl/tool.git',
        'default_branch' => 'main', 'root' => '.', 'is_laravel' => false]);
    $shop = Instance::query()->create(['project_id' => $project->id, 'node_id' => $this->node->id, 'name' => 'shop', 'checkout_path' => '/home/orbit/apps/shop',
        'branch' => 'main', 'vite_port' => 5173, 'status' => 'active', 'provisioning_step' => 'active', 'first_setup_pending' => false, 'source_is_laravel' => false]);
    $worker = Process::query()->create(['owner_type' => 'instance', 'owner_id' => $shop->id, 'name' => 'worker', 'runtime' => 'systemd',
        'runtime_config' => ['command' => ['php', 'artisan', 'queue:work']], 'restart_policy' => 'always', 'desired_state' => 'running', 'status' => 'active']);
    $stop = outstandingEngineStop($this, $worker);

    expect(fn () => app(StartInstanceDestroyAction::class)->execute($shop, force: true))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    expect(Operation::query()->where('kind', 'instance.destroy')->exists())->toBeFalse()
        ->and(Process::query()->whereKey($worker->id)->exists())->toBeTrue();

    // The removal admitted first owns the Process: a new engine stop of it does not bind.
    ($this->receipt)($stop, 'converge', ['status' => 'applied', 'changes' => 1]);
    Operation::query()->create(['kind' => 'instance.destroy', 'target_type' => 'instance', 'target_id' => $shop->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Running, 'lock_key' => 'instance:'.$shop->id, 'input' => ['instance_id' => $shop->id]]);
    $again = ($this->operation)($worker, 'process.stop');
    expect(fn () => app(StartSwampRun::class)->start($again))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
});

it('ends an engine stop and frees its fence when a removal already deleted the Process row', function (): void {
    $process = ($this->process)();
    $operation = outstandingEngineStop($this, $process);
    Process::query()->whereKey($process->id)->delete();

    ($this->receipt)($operation, 'converge', ['status' => 'applied', 'changes' => 1]);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->lock_key)->toBeNull();
});

it('refuses AI-router collector reconvergence before any collector write while its Process is fenced', function (): void {
    $collector = Process::query()->create(['owner_type' => Node::class, 'owner_id' => $this->node->id, 'name' => AiRouterProcess::NAME,
        'runtime' => 'systemd', 'runtime_config' => ['command' => ['/usr/local/bin/orbit-agent', 'ai-router']], 'restart_policy' => 'always',
        'desired_state' => 'running', 'status' => 'active']);
    AiRouterProcessSource::query()->create(['process_id' => $collector->id, 'source_revision' => 'old-revision', 'activation_pending' => false]);
    outstandingEngineStop($this, $collector);

    expect(fn () => app(NativeAiRouterRuntimeLifecycle::class)->converge($this->node, []))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    $source = AiRouterProcessSource::query()->findOrFail($collector->id);
    expect($source->source_revision)->toBe('old-revision')
        ->and($source->activation_pending)->toBeFalse()
        ->and($collector->refresh()->systemd_activation_pending)->toBeFalse();
});

it('restarts a host unit with systemd.unit.read and a parity systemd.unit.restart bound to the read run, and projects what a Swamp restart projects', function (): void {
    $process = ($this->process)();
    $operation = ($this->operation)($process, 'process.restart');
    app(StartSwampRun::class)->start($operation);
    expect(OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->pluck('action', 'name')->all())
        ->toBe(['read' => 'systemd.unit.read', 'restart' => 'systemd.unit.restart'])
        ->and($operation->refresh()->lock_key)->toBe('process:'.$process->id);

    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $name = "orbit-process-{$process->id}-web.service";
    expect($this->bus->orders)->toHaveCount(1)
        ->and($this->bus->payload(0))->toMatchArray(['action' => 'systemd.unit.read', 'target' => "{$this->node->id}:process-{$process->id}",
            'operation' => "{$operation->id}:read", 'input' => ['unit' => $name, 'budget_ms' => 20_000, 'replay' => 'first']]);

    // A lost read receipt: the read goes again under the same step ID, and its `replay: first` order answers the first read, so a
    // run that started after it is never the one pinned.
    $this->travel(16)->seconds();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id, 'step' => 'read']);
    expect($this->bus->orders)->toHaveCount(2)
        ->and($this->bus->payload(1))->toMatchArray(['action' => 'systemd.unit.read', 'operation' => "{$operation->id}:read",
            'input' => $this->bus->payload(0)['input']])
        ->and($this->bus->payload(1)['nonce'])->not->toBe($this->bus->payload(0)['nonce']);
    ($this->receipt)($operation, 'read', ['status' => 'output', 'repeat' => true,
        'stdout' => '{"load_state":"loaded","active_state":"active","unit_file_state":"disabled","invocation_id":"aaa"}']);
    array_splice($this->bus->orders, 0, 1);

    // The base restart's limits: 20 s for each read and the boot policy, 60 s for the restart, 30 settle reads 1 s apart.
    $restart = $this->bus->payload(1);
    expect($restart['action'])->toBe('systemd.unit.restart')
        ->and($restart['operation'])->toBe("{$operation->id}:restart")
        ->and($restart['input'])->toBe(['unit' => $name, 'budget_ms' => 20_000, 'parity' => true, 'enabled' => true, 'expect_invocation' => 'aaa',
            'call_ms' => 60_000, 'polls' => 30, 'poll_ms' => 1_000]);

    // A lost receipt: the same step goes again with the same pinned run under a fresh nonce; the journal answers the first result.
    $this->travel(121)->seconds();
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id, 'step' => 'restart']);
    expect($this->bus->orders)->toHaveCount(3)
        ->and($this->bus->payload(2)['input'])->toBe($restart['input'])
        ->and($this->bus->payload(2)['operation'])->toBe($restart['operation'])
        ->and($this->bus->payload(2)['nonce'])->not->toBe($restart['nonce'])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Running)
        ->and($operation->lock_key)->toBe('process:'.$process->id);
    ($this->receipt)($operation, 'restart', ['status' => 'output', 'stdout' => '{"invocation_id":"bbb","restarted":"now"}', 'repeat' => true]);

    $swamp = ($this->operation)($other = ($this->process)(), 'process.restart');
    $swamp->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'run-4']])->save();
    app(ProcessControlProjection::class)->apply($swamp, ['run_id' => 'run-4', 'started_at' => '2026-11-26T13:00:00.000Z', 'finished_at' => '2026-11-26T13:00:01.000Z',
        'status' => 'succeeded', 'error_code' => null]);
    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe(['ready' => true, 'state' => 'active'])->toBe($swamp->refresh()->result)
        ->and($operation->lock_key)->toBeNull()
        ->and($process->refresh()->desired_state->value)->toBe('running')->toBe($other->refresh()->desired_state->value)
        ->and($process->status)->toBe(LifecycleStatus::Active)->toBe($other->status)
        ->and($this->bus->orders)->toHaveCount(3);
});

it('pins the first read run when the journal replays a lost read, and replays a failed first read as that failure', function (string $runtime, array $first, string|array|null $pinned): void {
    $process = ($this->process)(runtime: $runtime);
    $operation = ($this->operation)($process, 'process.restart');
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $read = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->sole();

    // The read's receipt was lost and run B started since; the journaled `replay: first` read answers the resend with run A.
    ($this->receipt)($operation, 'read', ['status' => 'refused', 'reason' => 'replayed_nonce',
        'first' => ['operation' => "{$operation->id}:read", 'action' => $read->action, 'target' => $read->target, ...$first]]);

    if ($pinned === null) {
        expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
            ->and($operation->state['native_failure'])->toBe(['failed_step' => $runtime === 'docker' ? 'Restart the container' : 'Set boot policy',
                'detail' => 'process.read_instance '.($runtime === 'docker' ? 'process.container_missing' : 'process.unit_missing'), 'stderr_recorded' => false])
            ->and($this->bus->orders)->toHaveCount(1);

        return;
    }
    $input = $this->bus->payload(1)['input'];
    expect($runtime === 'docker' ? $input['expect'] : $input['expect_invocation'])->toBe($pinned);
})->with([
    'unit run A' => ['systemd', ['status' => 'output', 'stdout' => '{"load_state":"loaded","active_state":"active","unit_file_state":"enabled","invocation_id":"aaa"}'], 'aaa'],
    'container run A' => ['docker', ['status' => 'output', 'stdout' => '{"id":"c1","started_at":"T1","status":"running","image":"redis:7"}'], ['id' => 'c1', 'started_at' => 'T1']],
    'unit missing at the first read' => ['systemd', ['status' => 'failed', 'code' => 'unit.missing'], null],
    'container missing at the first read' => ['docker', ['status' => 'failed', 'code' => 'docker.container_missing'], null],
]);

it('restarts a container with docker.container.read and a parity docker.container.restart that expects the read run', function (): void {
    $process = ($this->process)(runtime: 'docker');
    $operation = ($this->operation)($process, 'process.restart');
    app(StartSwampRun::class)->start($operation);
    expect(OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->pluck('action', 'name')->all())
        ->toBe(['read' => 'docker.container.read', 'restart' => 'docker.container.restart']);

    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $name = "orbit-process-{$process->id}-web";
    expect($this->bus->payload(0))->toMatchArray(['action' => 'docker.container.read', 'target' => "{$this->node->id}:process-{$process->id}",
        'input' => ['name' => $name, 'timeout_seconds' => 20, 'replay' => 'first']]);
    ($this->receipt)($operation, 'read', ['status' => 'output', 'stdout' => '{"id":"c1","started_at":"T1","status":"running","image":"redis:7"}']);
    expect($this->bus->payload(1))->toMatchArray(['action' => 'docker.container.restart', 'input' => ['parity' => true, 'name' => $name,
        'image' => 'redis:7', 'expect' => ['id' => 'c1', 'started_at' => 'T1'], 'timeout_seconds' => 20, 'restart_seconds' => 60]]);
    ($this->receipt)($operation, 'restart', ['status' => 'output', 'stdout' => '{"restarted":"now","id":"c1","started_at":"T2"}']);

    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe(['ready' => true, 'state' => 'running']);
});

it('keeps an on-demand unit disabled at boot on a restart, and pins a stopped unit\'s empty run', function (): void {
    $unit = ($this->operation)(($this->process)(), 'process.restart', ['on_demand' => true]);
    $run = new EngineRun($unit->id, ['read' => new OperationEngineStep(['name' => 'read', 'action' => 'systemd.unit.read',
        'output' => '{"load_state":"loaded","active_state":"inactive","unit_file_state":"enabled","invocation_id":""}']),
        'restart' => new OperationEngineStep(['name' => 'restart', 'action' => 'systemd.unit.restart'])], 0, null);

    expect(app(ProcessControlEngineFlow::class)->input($unit, 'restart', $run))->toMatchArray(['enabled' => false, 'expect_invocation' => ''])
        ->and(fn () => app(ProcessControlEngineFlow::class)->input($unit, 'converge', $run))->toThrow(LogicException::class);
});

it('settles a restart step only on the evidence of the action it was bound with', function (string $runtime, string $step, string $action, string $stdout, bool $valid): void {
    $operation = ($this->operation)(($this->process)(runtime: $runtime), 'process.restart');
    app(StartSwampRun::class)->start($operation);
    OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $step)->update(['action' => $action]);

    expect(app(ProcessControlEngineFlow::class)->evidence($operation, $step, $stdout))->toBe($valid);
})->with([
    'unit read' => ['systemd', 'read', 'systemd.unit.read', '{"invocation_id":"aaa","load_state":"loaded","active_state":"active","unit_file_state":"enabled"}', true],
    'unit read of a stopped unit' => ['systemd', 'read', 'systemd.unit.read', '{"invocation_id":"","load_state":"loaded","active_state":"inactive","unit_file_state":"enabled"}', true],
    'unit read without its states' => ['systemd', 'read', 'systemd.unit.read', '{"invocation_id":"aaa"}', false],
    'unit read answering the base read' => ['systemd', 'read', 'systemd.unit.read', '{"instance":"aaa"}', false],
    'unit restart now' => ['systemd', 'restart', 'systemd.unit.restart', '{"restarted":"now","invocation_id":"bbb"}', true],
    'unit restart recovered' => ['systemd', 'restart', 'systemd.unit.restart', '{"restarted":"recovered","invocation_id":"bbb"}', true],
    'unit restart already' => ['systemd', 'restart', 'systemd.unit.restart', '{"restarted":"already","invocation_id":"bbb"}', true],
    'unit restart to no run' => ['systemd', 'restart', 'systemd.unit.restart', '{"restarted":"now","invocation_id":""}', false],
    'unit restart of another shape' => ['systemd', 'restart', 'systemd.unit.restart', '{"state":"restarted","invocation_id":"bbb","active_enter_timestamp_monotonic":1}', false],
    'container read' => ['docker', 'read', 'docker.container.read', '{"id":"c1","started_at":"T1","status":"exited","image":"redis:7"}', true],
    'container read without a run' => ['docker', 'read', 'docker.container.read', '{"id":"","started_at":"T1","status":"exited","image":"redis:7"}', false],
    'container restart now' => ['docker', 'restart', 'docker.container.restart', '{"restarted":"now","id":"c2","started_at":"T2"}', true],
    'container restart without its run' => ['docker', 'restart', 'docker.container.restart', '{"restarted":"now","started_at":"T2"}', false],
    'container restart of an unknown way' => ['docker', 'restart', 'docker.container.restart', '{"restarted":"twice","id":"c2","started_at":"T2"}', false],
    'a deleted read' => ['systemd', 'read', 'process.read_instance', '{"instance":""}', false],
    'a deleted restart' => ['docker', 'restart', 'process.restart', '{"restarted":"already","instance":"c1@T1"}', false],
    'not JSON' => ['systemd', 'restart', 'systemd.unit.restart', 'ok', false],
]);

it('fails a restart whose receipt is not its evidence and keeps the Process failed as Swamp does', function (): void {
    $operation = ($this->operation)(($this->process)(), 'process.restart');
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    ($this->receipt)($operation, 'read', ['status' => 'applied', 'changes' => 0]);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'read')->sole()->error_code)->toBe('engine.receipt_invalid')
        ->and($this->bus->orders)->toHaveCount(1);
});

it('records the public failure a base restart records for each failed phase', function (string $runtime, string $step, string $code, string $swampStep, string $detail): void {
    $operation = ($this->operation)(($this->process)(runtime: $runtime), 'process.restart');
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    if ($step === 'restart') {
        ($this->receipt)($operation, 'read', ['status' => 'output', 'stdout' => $runtime === 'docker'
            ? '{"id":"c1","started_at":"T1","status":"running","image":"redis:7"}'
            : '{"load_state":"loaded","active_state":"active","unit_file_state":"enabled","invocation_id":"aaa"}']);
    }
    ($this->receipt)($operation, $step, ['status' => 'failed', 'code' => $code]);

    // The primitive's own code stays on the engine step; the public failure names the base action and code.
    expect($operation->refresh()->failed_step)->toBe($swampStep)
        ->and($operation->error_code)->toBe('operation.native_failed')
        ->and($operation->state['native_failure'])->toBe(['failed_step' => $swampStep, 'detail' => $detail, 'stderr_recorded' => false])
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $step)->sole()->error_code)->toBe($code)
        ->and($operation->lock_key)->toBeNull();
})->with([
    'unit read input' => ['systemd', 'read', 'host.input_invalid', 'Set boot policy', 'process.read_instance process.input_invalid'],
    'unit read' => ['systemd', 'read', 'unit.read_failed', 'Set boot policy', 'process.read_instance process.read_failed'],
    'unit missing at the read' => ['systemd', 'read', 'unit.missing', 'Set boot policy', 'process.read_instance process.unit_missing'],
    'unit restart input' => ['systemd', 'restart', 'host.input_invalid', 'Restart the Process', 'process.restart process.input_invalid'],
    'unit read before the restart' => ['systemd', 'restart', 'unit.apply_failed', 'Restart the Process', 'process.restart process.apply_failed'],
    'unit missing at the restart' => ['systemd', 'restart', 'unit.missing', 'Restart the Process', 'process.restart process.unit_missing'],
    'unit boot policy' => ['systemd', 'restart', 'unit.boot_failed', 'Set boot policy', 'process.restart process.boot_failed'],
    'interrupted attempt never resolved' => ['systemd', 'restart', 'unit.restart_unresolved', 'Restart the Process', 'process.restart process.restart_unresolved'],
    'unit read-back' => ['systemd', 'restart', 'unit.read_failed', 'Check the unit', 'process.restart process.read_failed'],
    'unit still on the pinned run' => ['systemd', 'restart', 'unit.restart_unverified', 'Verify the state', 'process.restart process.restart_unverified'],
    'unit new run not ready' => ['systemd', 'restart', 'unit.state_mismatch', 'Verify the state', 'process.restart process.state_mismatch'],
    'unit expired order' => ['systemd', 'restart', 'engine.receipt_invalid', 'Restart the Process', 'process.restart engine.receipt_invalid'],
    'container read input' => ['docker', 'read', 'docker.input_invalid', 'Restart the container', 'process.read_instance process.input_invalid'],
    'container missing at the read' => ['docker', 'read', 'docker.container_missing', 'Restart the container', 'process.read_instance process.container_missing'],
    'container missing at the restart' => ['docker', 'restart', 'docker.container_missing', 'Restart the container', 'process.restart process.container_missing'],
    'container note' => ['docker', 'restart', 'docker.record_failed', 'Restart the container', 'process.restart process.apply_failed'],
    'container restart' => ['docker', 'restart', 'docker.api_failed', 'Restart the container', 'process.restart process.apply_failed'],
    'container read-back' => ['docker', 'restart', 'docker.readback_failed', 'Check the container', 'process.restart process.read_failed'],
    'container still on the pinned run' => ['docker', 'restart', 'docker.restart_unverified', 'Verify the state', 'process.restart process.restart_unverified'],
    'container attempt never resolved' => ['docker', 'restart', 'docker.restart_unresolved', 'Restart the container', 'process.restart process.restart_unresolved'],
    'container status assert' => ['docker', 'restart', 'docker.readback_mismatch', 'Verify the state', 'process.restart process.state_mismatch'],
    'container image assert' => ['docker', 'restart', 'docker.image_mismatch', 'Verify the state', 'process.restart process.state_mismatch'],
]);

it('takes the whole Swamp path for a restart the engine does not cover or a Node without the restart actions', function (array $input, ?array $command = null): void {
    $operation = ($this->operation)(($this->process)($command ?? ['php', 'artisan', 'queue:work']), 'process.restart', $input);

    expect(fn () => app(ProcessControlEngineFlow::class)->steps($operation))->toThrow(EngineUnsupported::class)
        ->and(app(EngineKinds::class)->routes($operation))->toBeFalse();
})->with([
    'host Horizon (its stop waits for the drain)' => [[], ['php', 'artisan', 'horizon']],
    'Vite dev Process' => [['variant' => 'vite', 'vite' => ['path' => '/x', 'instance_id' => 3], 'vite_plan' => ['listener' => ['port' => 5173]]]],
    'production release layout' => [['directory' => '/home/orbit/apps/shop/current']],
    'unit in an Instance container' => [['container' => ['instance_id' => 12, 'project' => 'orbit-instances', 'name' => 'instance-12']]],
]);

it('routes a restart only when the kind is on and the Node reports the read, the restart and their inputs', function (string $runtime, array $actions, array $features): void {
    $operation = ($this->operation)(($this->process)(runtime: $runtime), 'process.restart');
    $this->bus->actions = $actions;
    expect(app(EngineKinds::class)->routes($operation))->toBeTrue();

    // An executor without the read's replay or the restart's parity input, or without either action, keeps the whole restart on
    // Swamp: no base path remains.
    foreach ($features as $feature) {
        $all = $this->bus->features;
        $this->bus->features = array_values(array_diff($all, [$feature]));
        expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
        $this->bus->features = $all;
    }
    foreach ($actions as $action) {
        $this->bus->actions = [...array_values(array_diff($actions, [$action])), 'process.read_instance', 'process.restart'];
        expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
    }
    $this->bus->actions = $actions;
    config(['orbit.engine.kinds' => ['process.start', 'process.stop']]);
    expect(app(EngineKinds::class)->routes($operation))->toBeFalse();
})->with([
    'unit' => ['systemd', ['systemd.unit.read', 'systemd.unit.restart'], ['systemd.unit.read_replay', 'systemd.unit.restart_parity']],
    'container' => ['docker', ['docker.container.read', 'docker.container.restart'], ['docker.container.read_replay', 'docker.container.restart_parity']],
]);

it('fences a restarting Process against every other verb until its terminal receipt', function (): void {
    $process = ($this->process)();
    $operation = ($this->operation)($process, 'process.restart');
    app(StartSwampRun::class)->start($operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);

    expect(Engine::receiptBound('process.restart'))->toBeTrue()
        ->and(fn () => app(ProcessOperationAdmission::class)->execute($process, 'stop'))
        ->toThrow(fn (ResourceOperationException $e) => expect($e->errorCode)->toBe('operation.target_busy'));
    ($this->receipt)($operation, 'read', ['status' => 'output',
        'stdout' => '{"load_state":"loaded","active_state":"active","unit_file_state":"enabled","invocation_id":"aaa"}']);
    ($this->receipt)($operation, 'restart', ['status' => 'output', 'stdout' => '{"invocation_id":"bbb","restarted":"now"}']);
    expect($operation->refresh()->lock_key)->toBeNull();
    EngineTargetFence::free('process:'.$process->id);
});

it('fails a restart bound to the deleted read and restart with main\'s public failure for its runtime, sending no order (Engine::retire)', function (string $runtime, string $step, string $code, bool $sent, ?array $receipt): void {
    $process = ($this->process)(runtime: $runtime);
    $operation = ($this->operation)($process, 'process.restart');
    app(StartSwampRun::class)->start($operation);
    processBoundBeforeRelease($operation, $sent ? ['read' => ['status' => 'sent', 'sends' => 1, 'first_sent_ms' => 1,
        'first_order_expires_ms' => now()->addMinutes(10)->getTimestampMs(), 'resend_at_ms' => 2]] : []);
    match (true) {
        $receipt !== null => ($this->receipt)($operation, 'read', $receipt),
        $sent => app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]),
        default => app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]),
    };
    $steps = static fn (): array => OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->get()
        ->mapWithKeys(static fn (OperationEngineStep $row): array => [$row->name => [$row->status, $row->error_code]])->all();

    // Both bound steps fail with a code their action gave: the read's is the one its runtime's read failed with on main, a unit's
    // `systemctl show` or a container's inspect. The run reads as main's failed read.
    expect($this->bus->orders)->toBe([])
        ->and($steps())->toBe(['read' => ['failed', $code], 'restart' => ['failed', 'process.apply_failed']])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)->and($operation->lock_key)->toBeNull()
        ->and($operation->error_code)->toBe('operation.native_failed')
        ->and($operation->state['native_failure'])->toBe(['failed_step' => $step, 'detail' => "process.read_instance {$code}", 'stderr_recorded' => false]);

    // A new admission binds only the primitives.
    $next = ($this->operation)($process->refresh(), 'process.restart');
    expect(array_map(fn (StepSpec $spec): string => $spec->action, app(ProcessControlEngineFlow::class)->steps($next)))
        ->toBe($runtime === 'docker' ? ['docker.container.read', 'docker.container.restart'] : ['systemd.unit.read', 'systemd.unit.restart']);
})->with([
    'unit, pending at start' => ['systemd', 'Set boot policy', 'process.read_failed', false, null],
    'container, pending at start' => ['docker', 'Restart the container', 'process.container_missing', false, null],
    'container, sent read at its deadline' => ['docker', 'Restart the container', 'process.container_missing', true, null],
    'container, sent read whose receipt arrived first' => ['docker', 'Restart the container', 'process.container_missing', true,
        ['status' => 'failed', 'code' => 'process.container_missing']],
]);

it('fails a sent restart order bound before the release, and ignores its late receipt (Engine::retire)', function (): void {
    $process = ($this->process)();
    $operation = ($this->operation)($process, 'process.restart');
    app(StartSwampRun::class)->start($operation);
    processBoundBeforeRelease($operation, [
        'read' => ['status' => 'done', 'output' => '{"instance":"aaa"}', 'sends' => 1, 'first_sent_ms' => 1, 'done_ms' => 2],
        'restart' => ['status' => 'sent', 'sends' => 1, 'first_sent_ms' => 3, 'first_order_expires_ms' => now()->addMinutes(10)->getTimestampMs(), 'resend_at_ms' => 4],
    ]);
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    $restart = static fn (): OperationEngineStep => OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'restart')->firstOrFail();

    expect($restart()->only(['status', 'error_code']))->toBe(['status' => 'failed', 'error_code' => 'process.apply_failed'])
        ->and($this->bus->orders)->toBe([])
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->state['native_failure'])->toBe(['failed_step' => 'Restart the Process', 'detail' => 'process.restart process.apply_failed', 'stderr_recorded' => false]);

    // The old order's receipt still comes: it settles nothing and changes no result.
    ($this->receipt)($operation, 'restart', ['status' => 'output', 'stdout' => '{"restarted":"now","instance":"bbb"}']);
    expect($restart()->status)->toBe('failed')->and($restart()->late)->toBe(1)
        ->and($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->state['native_failure']['detail'])->toBe('process.restart process.apply_failed');
});

/**
 * The step rows main's flows bound before ADR 0271 row 5 deleted the process family's actions, in place of the primitives': a
 * start or stop's one `process.ensure_state` step, a restart's `process.read_instance` read and its `process.restart` after it,
 * and a timer's one `schedule.ensure_timer` step. A row may carry the state it had reached.
 *
 * @param  array<string, array<string, mixed>>  $rows
 */
function processBoundBeforeRelease(Operation $operation, array $rows = []): void
{
    $node = (int) $operation->node_id;
    $process = "{$node}:process-{$operation->target_id}";
    $graph = match ($operation->kind) {
        'process.restart' => [['read', 'process.read_instance', $process, [], 60_000, 15_000], ['restart', 'process.restart', $process, ['read'], 120_000, 15_000]],
        'schedule.enable' => [['timer', 'schedule.ensure_timer', "{$node}:schedule-{$operation->input['id']}", [], 60_000, 10_000]],
        default => [['converge', 'process.ensure_state', $process, [], 120_000, 15_000]],
    };
    OperationEngineStep::query()->where('operation_id', $operation->id)->delete();
    foreach ($graph as [$name, $action, $target, $after, $budget, $resend]) {
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => $node, 'action' => $action, 'target' => $target,
            'after' => $after, 'budget_ms' => $budget, 'resend_ms' => $resend, 'on_failure' => false, 'optional' => false, ...($rows[$name] ?? [])]);
    }
}

it('projects an admitted Rust update outcome once and clears the activation fence', function (): void {
    $process = ($this->process)(['/usr/bin/sleep', '60']);
    $hash = hash('sha256', 'new unit bytes');
    $process->forceFill(['status' => LifecycleStatus::Provisioning, 'desired_state' => 'running',
        'systemd_activation_pending' => true])->save();
    $operation = ($this->operation)($process, 'process.update', ['desired' => 'running', 'content_hash' => $hash]);
    $operation->forceFill(['status' => OperationStatus::Running, 'lock_key' => 'process:'.$process->id,
        'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
            'owner' => 'rust', 'receipt_plan' => ['kind' => 'process.update'],
            'started_ms' => 1_000, 'finished_ms' => 2_000, 'receipt_outcome' => ['status' => 'succeeded'],
        ]],
    ])->save();

    $projection = app(ProcessControlProjection::class);
    $projection->applyReceipt($operation);
    $sequence = $operation->fresh()->sequence;
    $projection->applyReceipt($operation);

    $operation->refresh();
    $process->refresh();
    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe(['ready' => true, 'state' => 'active'])
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->sequence)->toBe($sequence)
        ->and($process->status)->toBe(LifecycleStatus::Active)
        ->and($process->systemd_activation_hash)->toBe($hash)
        ->and($process->systemd_activation_pending)->toBeFalse();
});

it('broadcasts the runtime state reported by a Rust update that did not complete', function (string $status, ?string $state, string $eventState, string $cachedState): void {
    Event::fake([RecordBroadcast::class]);
    $process = ($this->process)(['/usr/bin/sleep', '60']);
    $statuses = app(ProcessRuntimeStatusIndex::class);
    $statuses->remember($process, 'active');
    $operation = ($this->operation)($process, 'process.update', ['desired' => 'running']);
    $reported = $state === null ? [] : ['state' => $state];
    $operation->forceFill(['status' => OperationStatus::Running, 'lock_key' => 'process:'.$process->id,
        'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
            'owner' => 'rust', 'receipt_plan' => ['kind' => 'process.update'],
            'started_ms' => 1_000, 'finished_ms' => 2_000,
            'receipt_outcome' => ['status' => $status, 'failed_step' => 'activate-unit', ...$reported],
        ]],
    ])->save();

    app(ProcessControlProjection::class)->applyReceipt($operation);

    expect($process->refresh()->status)->toBe(LifecycleStatus::Failed)
        ->and($operation->refresh()->result)->toBe(['error_code' => $status === 'failed' ? 'operation.native_failed' : null, ...$reported])
        ->and($statuses->remembered($process))->toBe($cachedState);
    Event::assertDispatched(RecordBroadcast::class, fn (RecordBroadcast $event): bool => $event->type === RecordEventType::ProcessStatus
        && $event->id === $process->id && $event->data['id'] === $process->id
        && $event->data['status'] === 'failed' && $event->data['runtime_status'] === $eventState);
})->with([
    'failed activation' => ['failed', 'failed', 'failed', 'failed'],
    'interrupted after a read' => ['interrupted', 'inactive', 'inactive', 'inactive'],
    'no readback' => ['failed', 'unknown', 'unknown', 'active'],
    'old receipt' => ['failed', null, 'active', 'active'],
]);

it('keeps the Process row when Rust cannot verify removal', function (): void {
    $process = ($this->process)(['/usr/bin/sleep', '60']);
    $process->update(['status' => LifecycleStatus::Removing]);
    $operation = ($this->operation)($process, 'process.destroy');
    $operation->forceFill(['status' => OperationStatus::Running, 'lock_key' => 'process:'.$process->id,
        'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
            'owner' => 'rust', 'receipt_plan' => ['kind' => 'process.destroy'],
            'started_ms' => 1_000, 'finished_ms' => 2_000,
            'receipt_outcome' => ['status' => 'failed', 'failed_step' => 'verify-unloaded-unit'],
        ]],
    ])->save();

    app(ProcessControlProjection::class)->applyReceipt($operation);

    expect($operation->fresh())->status->toBe(OperationStatus::Failed)->error_code->toBe('operation.native_failed')
        ->failed_step->toBe('Check the unit')->lock_key->toBeNull()
        ->and($process->fresh())->status->toBe(LifecycleStatus::Removing)->error_code->toBe('operation.native_failed');
});

it('projects the Rust upgrade verdict and preserves the Process across safe failures', function (
    array $outcome, array $steps, OperationStatus $status, ?string $code, array $result, LifecycleStatus $processStatus,
): void {
    $process = ($this->process)();
    $operation = ($this->operation)($process, 'process.upgrade', [
        'version' => '1.1', 'rust_before' => '1.0', 'rust_prune' => ['0.7', '0.8'], 'sha256' => str_repeat('a', 64),
    ]);
    $operation->forceFill(['status' => OperationStatus::Running, 'lock_key' => 'process:'.$process->id,
        'state' => ['swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
            'owner' => 'rust', 'receipt_plan' => ['kind' => 'process.upgrade'],
            'started_ms' => 1000, 'finished_ms' => 2000, 'receipt_outcome' => $outcome,
        ]],
    ])->save();
    foreach ($steps as $name => $attributes) {
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => $this->node->id,
            'action' => 'file.read', 'target' => (string) $this->node->id, 'after' => [], 'budget_ms' => 1000, 'resend_ms' => 1000,
            ...$attributes,
        ]);
    }

    app(ProcessUpgradeProjection::class)->applyReceipt($operation);

    expect($operation->fresh())->status->toBe($status)->error_code->toBe($code)->result->toBe($result)->lock_key->toBeNull()
        ->and($process->fresh())->status->toBe($processStatus);
})->with([
    'rollback verified' => [['status' => 'failed', 'failed_step' => 'verify-stability'],
        ['switch-current' => ['first_order_expires_ms' => 1500], 'restore-verify-stability' => ['status' => 'done']],
        OperationStatus::Failed, 'process.upgrade_rolled_back',
        ['before' => '1.0', 'after' => '1.0', 'outcome' => 'rolled_back', 'pruned' => [], 'error_code' => 'process.upgrade_rolled_back'], LifecycleStatus::Active],
    'rollback unverified' => [['status' => 'failed', 'failed_step' => 'verify-stability'],
        ['switch-current' => ['first_order_expires_ms' => 1500]], OperationStatus::Failed, 'process.rollback_failed',
        ['error_code' => 'process.rollback_failed'], LifecycleStatus::Failed],
    'invalid layout' => [['status' => 'failed', 'failed_step' => 'pin-current'], [], OperationStatus::Failed,
        'process.artifact_layout_invalid', ['error_code' => 'process.artifact_layout_invalid'], LifecycleStatus::Active],
    'invalid artifact' => [['status' => 'failed', 'failed_step' => 'read-binary'], ['unpack-archive' => ['status' => 'done']], OperationStatus::Failed,
        'process.artifact_invalid', ['error_code' => 'process.artifact_invalid'], LifecycleStatus::Active],
    'cancelled before switch' => [['status' => 'cancelled'], [], OperationStatus::Cancelled, null, [], LifecycleStatus::Active],
    'timeout before switch' => [['status' => 'failed', 'timed_out' => true], [], OperationStatus::Failed,
        'operation.timed_out', ['error_code' => 'operation.timed_out'], LifecycleStatus::Active],
    'partial prune after verification' => [['status' => 'failed', 'failed_step' => 'verify-pruned-1'],
        ['verify-stability' => ['status' => 'done'], 'verify-pruned-0' => ['status' => 'done']], OperationStatus::Succeeded, null,
        ['before' => '1.0', 'after' => '1.1', 'outcome' => 'upgraded', 'pruned' => ['0.7']], LifecycleStatus::Active],
]);

it('preserves the create activation boundaries in the Rust plan', function (): void {
    $unit = 'orbit-process-1-web.service';
    $create = RustProcessLifecycle::create($unit, 1, "[Unit]\nX-Orbit-Process-ID=1\n", running: false, mounts: [], user: 'orbit');
    expect($create['publish-unit']['input']['owner_line'])->toBe('X-Orbit-Process-ID=1')
        ->and($create['publish-unit']['input'])->not->toHaveKey('expect_absent')
        ->and($create['check-account']['input'])->toBe(['user' => 'orbit'])
        ->and($create)->not->toHaveKey('check-mount')
        ->and($create['activate-unit-file']['input']['force'])->toBeTrue()
        ->and($create['final-stop']['input'])->toMatchArray(['state' => 'stopped', 'enabled' => false, 'final_stop' => true])
        ->and($create['verify-unit']['expect'])->toBe(['load_state' => 'loaded', 'active_state' => 'inactive', 'unit_file_state' => 'disabled']);
    $started = RustProcessLifecycle::create($unit, 1, "[Unit]\nX-Orbit-Process-ID=1\n", running: true, mounts: ['/srv/a', '/srv/b'], user: 'deploy');
    expect($started['check-mount']['input']['path'])->toBe('/srv/a')
        ->and($started['check-mount-1']['input']['path'])->toBe('/srv/b')
        ->and($started['apply-unit']['input'])->toMatchArray(['state' => 'running', 'enabled' => true])
        ->and($started)->not->toHaveKey('final-stop')
        ->and($started['second-stability-read']['expect_from'])->toBe(['step' => 'first-stability-read', 'field' => 'n_restarts'])
        ->and($started['verify-unit']['expect'])->toBe(['load_state' => 'loaded', 'active_state' => 'active', 'unit_file_state' => 'enabled']);
    expect(RustProcessLifecycle::create($unit, 1, "x\n", running: true, mounts: [], user: 'orbit')['check-mount']['input']['path'])->toBe('/');

});

it('keeps upgrade commands with custom argv on the stock owner', function (): void {
    config(['orbit.rust_receipt_plans' => ['process.upgrade']]);
    $process = ($this->process)();
    expect(app(RustProcessUpgrade::class)->select($process, [
        'node_id' => $this->node->id, 'asset' => 'tool.tar.gz', 'version_args' => ['version', '--json'],
    ]))->toBeNull();
});
