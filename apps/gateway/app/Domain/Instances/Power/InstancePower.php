<?php

declare(strict_types=1);

namespace App\Domain\Instances\Power;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineRun;
use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Schedules\ContainerSchedulePower;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\AgentThreadState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskTurn;
use App\Infrastructure\Executor\ExecutorResults;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\AgentThread;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Task;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Facades\DB;
use LogicException;

/**
 * Sleep and wake of a development container (docs/reference/development-containers.md#sleep-and-wake). The sleep freezes the whole
 * container behind the asleep marker, with its memory in swap; the wake resumes it (or starts a stopped one) and removes the marker.
 * Each terminal success records `power_state`, and so does a wake that ends after the container runs and its site serves.
 */
abstract readonly class InstancePower implements DirectOperationProjection, DirectOperationReceiptProjection
{
    abstract protected function kind(): string;

    abstract protected function powerState(): InstanceRuntimePowerState;

    /** Refusals that only this kind makes, inside the Instance lock. */
    abstract protected function refuse(Instance $instance, InstanceRuntime $runtime): void;

    /** @return array<string, string> */
    protected function result(Operation $operation): array
    {
        return ['power_state' => $this->powerState()->value];
    }

    /** @return list<string> The keys of the run's result that the Operation's result keeps, on success and on failure. */
    protected function phaseKeys(): array
    {
        return [];
    }

    /**
     * The run's result keys that the Operation's result keeps, on success and on failure.
     *
     * @param  array<array-key, mixed>  $phase
     * @return array<array-key, mixed>
     */
    protected function kept(array $phase): array
    {
        return array_intersect_key($phase, array_flip($this->phaseKeys()));
    }

    /** Work after a terminal Operation's transaction committed. */
    protected function ended(Operation $operation): void {}

    /** @return array<string, mixed> The kind's own intent beside the container and the marker. */
    protected function intent(Instance $instance): array
    {
        return [];
    }

    /** Whether the ended Operation leaves the container in this kind's power state: a success always does. */
    protected function reached(Operation $operation): bool
    {
        return $operation->status === OperationStatus::Succeeded;
    }

    /** The asleep marker on the Instance's Node; Caddy's site of a container Instance reads it. */
    public static function markerPath(Instance $instance): string
    {
        return RuntimeHibernation::asleepPath(RuntimeHibernation::key($instance->id));
    }

    public function start(Instance $instance, ?string $caller, ?string $requestId): Operation
    {
        return $this->startWhen($instance, $caller, $requestId) ?? throw new LogicException('Power admission requires a receipt.');
    }

    /** @param  (Closure(Instance): bool)|null  $guard  A condition checked under the Instance lock after the preflight. */
    protected function startWhen(Instance $instance, ?string $caller, ?string $requestId, ?Closure $guard = null): ?Operation
    {
        if (($replay = app(OperationIdempotency::class)->replay($this->kind())) !== null) {
            return $replay;
        }
        // The refusals run once without the lock, so the work before the admission runs only for an Instance that may be admitted.
        $instance = Instance::query()->with(['node', 'project'])->findOrFail($instance->id);
        ['runtime' => $runtime, 'open' => $open] = $this->admissible($instance);
        $prepared = $open === null ? $this->beforeAdmission($instance, $runtime) : [];

        return DB::transaction(function () use ($instance, $caller, $requestId, $guard, $prepared): ?Operation {
            if ($this->kind() === InstanceSleep::Kind) {
                // SQLite's lockForUpdate is a no-op. Reserve the writer before rechecking the guard and runtime.
                DB::table('instances')->where('id', 0)->update(['id' => 0]);
                if (($replay = app(OperationIdempotency::class)->replay($this->kind())) !== null) {
                    return $replay;
                }
            }
            $instance = Instance::query()->with(['node', 'project'])->lockForUpdate()->findOrFail($instance->id);
            if ($guard !== null && ! $guard($instance)) {
                return null;
            }
            ['runtime' => $runtime, 'open' => $open] = $this->admissible($instance, join: true);
            if ($open !== null) {
                return $open;
            }

            return $this->admit($instance, $runtime,
                [...$prepared, ...($this->kind() === InstanceSleep::Kind ? [] : ['container' => app(InstanceContainer::class)->intent($instance, $runtime)]),
                    'marker' => self::markerPath($instance), ...$this->intent($instance)],
                $caller, $requestId);
        });
    }

    /** @return array<string, mixed> Facts read outside the writer. Admission checks them against the locked runtime. */
    protected function beforeAdmission(Instance $instance, InstanceRuntime $runtime): array
    {
        return [];
    }

    /**
     * Every refusal of the kind, in order: the Instance's runtime, or an open Operation of this kind that a second caller joins.
     *
     * @return array{runtime: InstanceRuntime, open: ?Operation}
     */
    private function admissible(Instance $instance, bool $join = false): array
    {
        $runtime = $instance->runtime()->first();
        if ($runtime === null) {
            throw new ResourceOperationException('operation.kind_unavailable', 'Sleep and wake require a container Instance.', 409);
        }
        // A default and a nested-fleet Instance sleep and wake as every development container does (docs/reference/development-containers.md#sleep-and-wake).
        if ($instance->placementEnvironment() !== 'development') {
            throw new ResourceOperationException('instance.sleep_unsupported', 'Only a development container sleeps and wakes.', 409);
        }
        if (($open = $this->open($instance, $join)) !== null) {
            return ['runtime' => $runtime, 'open' => $open];
        }
        self::assertIdle($instance);
        $this->refuse($instance, $runtime);

        return ['runtime' => $runtime, 'open' => null];
    }

    /**
     * Records the admitted Operation inside the Instance lock and starts its run after the commit.
     *
     * @param  array<string, mixed>  $input
     */
    protected function admit(Instance $instance, InstanceRuntime $runtime, array $input, ?string $caller, ?string $requestId): Operation
    {
        return app(StartOperationAction::class)->execute($this->kind(), 'instance', $instance->id, $instance->node_id, $input,
            $caller, $requestId, lockKey: OperationStore::lockKey('instance', $instance->id));
    }

    /** @param array<string, mixed> $receipt
     * @return array<string, mixed>
     */
    public function signedResult(Operation $operation, array $receipt): array
    {
        return [...$this->result($operation), ...$this->kept($receipt), 'executor' => $receipt];
    }

    /**
     * The power Operations' shared refusal of other lifecycle work: an Instance that is not active, or a Process of it with an open
     * Operation. A sleep, a wake and the start of a nested-fleet clone (InstanceStart) all call it inside the Instance lock.
     */
    public static function assertIdle(Instance $instance, string $inactive = 'The Instance has unfinished lifecycle work.'): void
    {
        if ($instance->status !== InstanceState::Active) {
            throw new ResourceOperationException('instance.lifecycle_busy', $inactive, 409);
        }
        if (Operation::query()->where('target_type', 'process')->whereIn('target_id', $instance->processes()->select('id'))
            ->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
            throw new ResourceOperationException('instance.lifecycle_busy', 'The Instance has unfinished lifecycle work.', 409);
        }
        if (Operation::query()->where('target_type', 'instance_schedules')->where('target_id', $instance->id)
            ->where('input->container_schedule', true)->whereIn('status', OperationStatus::openValues())->exists()) {
            throw new ResourceOperationException('instance.lifecycle_busy', 'A container Schedule change is still settling.', 409);
        }
    }

    /** An open Operation of this kind that a second caller joins; only a wake is joined. */
    protected function open(Instance $instance, bool $join): ?Operation
    {
        return null;
    }

    /**
     * An active top-level task keeps its Instance awake between turns and while it waits for input. A failed session or
     * stale idle or working report releases that guard once no recent unfinished turn holds a thread.
     */
    public static function hasActiveTask(Instance $instance): bool
    {
        $tasks = self::activeTaskIds($instance);
        if ($tasks === []) {
            return false;
        }
        $since = now()->subSeconds(TaskTurn::TurnSeconds);
        $latest = AgentThread::query()->whereIn('task_group_id', $tasks)->selectRaw('max(id)')->groupBy('task_group_id');
        $threads = AgentThread::query()->whereIn('id', $latest)->get(['task_group_id', 'state', 'observed_at'])->keyBy('task_group_id');

        return array_any($tasks, static function (int $task) use ($threads, $since): bool {
            $thread = $threads->get($task);

            return match ($thread?->state) {
                AgentThreadState::Failed => false,
                AgentThreadState::Idle, AgentThreadState::Working => $thread->observed_at?->lt($since) !== true,
                AgentThreadState::Done, AgentThreadState::AskingForInput, null => true,
            };
        })
            || Operation::query()->where('target_type', OperationKinds::TaskGroupTarget)->whereIn('target_id', $tasks)
                ->whereNotIn('status', OperationStatus::terminalValues())
                ->where(static fn (Builder $query) => $query->where('started_at', '>=', $since)
                    ->orWhere(static fn (Builder $query) => $query->whereNull('started_at')->where('created_at', '>=', $since)))
                ->get(['input'])
                ->contains(static fn (Operation $operation): bool => AgentThread::heldThreadIds($operation->input) !== []);
    }

    /** @return list<int> */
    private static function activeTaskIds(Instance $instance): array
    {
        $ids = [];
        foreach (Task::topLevel()->whereMorphedTo('taskable', $instance)->whereIn('status', TaskGroupStatus::active())->pluck('id') as $id) {
            $ids[] = ValidatedData::integer($id);
        }
        if ($instance->task_workspace_owner_id !== null
            && Task::topLevel()->whereKey($instance->task_workspace_owner_id)->whereIn('status', TaskGroupStatus::active())->exists()) {
            $ids[] = $instance->task_workspace_owner_id;
        }

        return array_values(array_unique($ids));
    }

    public function input(Operation $operation): array
    {
        $instance = Instance::query()->with('node')->findOrFail($operation->target_id);

        return ['intent' => [...$operation->input,
            'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($instance->node)]];
    }

    public function applyReceipt(Operation $operation): void
    {
        if (isset($operation->state['container_schedule_rearm'])) {
            if (($ended = app(ContainerSchedulePower::class)->settleBoot($operation)) !== null) {
                $this->ended($ended);
            }

            return;
        }
        if (($operation->input['container_schedule_power'] ?? false) !== true) {
            return;
        }
        DB::transaction(function () use ($operation): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($operation->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'power-transition')->firstOrFail();
            $status = ValidatedData::string($outcome['status']);
            $powerReached = $step->status === 'done';
            // Once the Node confirms freeze, wake must be able to find this sleep even if cancellation raced the receipt.
            $froze = $powerReached && $operation->kind === InstanceSleep::Kind;
            if ($froze) {
                $status = OperationStatus::Succeeded->value;
            }
            $result = $powerReached && $step->output !== null ? ValidatedData::object(json_decode($step->output, true, flags: JSON_THROW_ON_ERROR)) : [];
            if ($powerReached || $step->error_code === InstanceSleep::IncompleteFreeze) {
                InstanceRuntime::query()->where('instance_id', $operation->target_id)->update(['power_state' => $this->powerState()]);
            }
            $run = new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms']));
            $this->apply($operation, [...$run->times(), 'status' => $status, 'result' => $result, 'error_code' => match (true) {
                $status !== 'failed' => null,
                ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                default => $step->error_code ?? 'schedule.activation_failed',
            }]);
        });
    }

    public function apply(Operation $operation, array $data): Operation
    {
        [$operation, $endedBefore] = DB::transaction(function () use ($operation, $data): array {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $endedBefore = $operation->status->terminal();
            if (isset($operation->state['container_schedule_rearm'])) {
                app(ContainerSchedulePower::class)->assertNativeRun($operation, ValidatedData::string($data['run_id']));

                return [$operation, true];
            }
            app(DirectOperation::class)->assertRun($operation, ValidatedData::string($data['run_id']));
            $phase = is_array($data['result'] ?? null) ? $data['result'] : [];
            $succeeded = ($data['status'] ?? null) === OperationStatus::Succeeded->value;
            $kept = $this->kept($phase);
            $action = ExecutorPowerIntent::action($operation);
            $receipt = null;
            if ($action !== null) {
                // ADR 0266, R1: the durable receipt decides; the run's transport only decides whether to ask again.
                $receipt = $endedBefore ? ExecutorResults::matchingReceipt($operation, $action, $operation->executor_result)
                    : ExecutorFence::record($operation, $action, $phase['executor'] ?? null);
                $runError = $phase['error_code'] ?? $data['error_code'] ?? null;
                $verdict = $this->signedVerdict($receipt, $succeeded, is_string($runError) ? $runError : null, ($phase['wake'] ?? null) === 'started');
                $succeeded = $verdict['succeeded'];
                $data['status'] = $succeeded ? OperationStatus::Succeeded->value
                    : (($data['status'] ?? null) === OperationStatus::Succeeded->value ? OperationStatus::Failed->value : ($data['status'] ?? OperationStatus::Failed->value));
                $phase['error_code'] = $verdict['error_code'];
            }
            $result = $succeeded ? $this->result($operation) : array_intersect_key($phase, ['error_code' => true]);
            if ($receipt !== null) {
                if ($succeeded) {
                    $result = $this->signedResult($operation, $receipt);
                } else {
                    $result['executor'] = $receipt;
                }
            }
            if ($action === 'sleep') {
                $kept = [];
                if (! $succeeded && InstanceSleep::isIncompleteFreeze($receipt)) {
                    $result += ['sleep' => 'incomplete', 'power_state' => InstanceRuntimePowerState::Stopped->value];
                }
            }
            $result = $action === null ? [...$result, ...$kept] : [...$kept, ...$result];
            if ($succeeded && $operation->kind === InstanceWake::Kind
                && app(ContainerSchedulePower::class)->continueBoot($operation, $result)) {
                return [$operation, true];
            }
            $operation = app(DirectOperation::class)->project($operation,
                [...$data, 'error_code' => $succeeded ? null : ($phase['error_code'] ?? $data['error_code'] ?? null)],
                $result);
            if (! $endedBefore && ($this->reached($operation) || ($action === 'sleep' && InstanceSleep::isIncompleteFreeze($receipt)))) {
                InstanceRuntime::query()->where('instance_id', $operation->target_id)->update(['power_state' => $this->powerState()]);
            }

            return [$operation, $endedBefore];
        });
        if (! $endedBefore && in_array($operation->status->value, OperationStatus::terminalValues(), true)) {
            $this->ended($operation);
        }

        return $operation;
    }

    /**
     * R1 with the kind's proof of a signed success: the one verdict of every end of a signed power Operation, in apply() and settle().
     *
     * @param  array<string, mixed>|null  $receipt
     * @return array{succeeded: bool, error_code: ?string}
     */
    private function signedVerdict(?array $receipt, bool $ran, ?string $runError, bool $booted): array
    {
        $verdict = ExecutorFence::verdict($receipt, $ran, $runError, $booted);

        return $verdict['succeeded'] && ! $this->provesSignedSuccess($receipt) ? ['succeeded' => false, 'error_code' => 'executor.result_unproven'] : $verdict;
    }

    /**
     * R1 for an end that apply() did not write (ExecutorFence::settle()): a refused or expired run, or a late receipt. The write keeps
     * its outcome when it already is the receipt's verdict; otherwise it takes that verdict, its result, its power state and its lock.
     *
     * @param  array<string, mixed>  $changes
     * @return array<string, mixed>
     */
    public function settle(Operation $current, array $changes): array
    {
        if (isset($current->state['container_schedule_rearm'])) {
            return $changes;
        }
        $receipt = ExecutorPowerIntent::action($current) === null ? null : $current->executor_result;
        if ($receipt === null) {
            return $changes;
        }
        $result = is_array($changes['result'] ?? null) ? $changes['result'] : ($current->result ?? []);
        $written = ($changes['status'] ?? null) === OperationStatus::Succeeded;
        $code = is_string($changes['error_code'] ?? null) ? $changes['error_code'] : null;
        $verdict = $this->signedVerdict($receipt, $written, $code, ($result['wake'] ?? null) === 'started');
        if ($verdict['succeeded'] === $written && ($written || $verdict['error_code'] === $code)) {
            return $changes;
        }
        if (! $verdict['succeeded']) {
            return [...$changes, 'status' => $written ? OperationStatus::Failed : $changes['status'], 'error_code' => $verdict['error_code'],
                'lock_key' => null, 'result' => [...$result, 'error_code' => $verdict['error_code'], 'executor' => $receipt]];
        }
        InstanceRuntime::query()->where('instance_id', $current->target_id)->update(['power_state' => $this->powerState()]);
        $id = $current->id;
        DB::afterCommit(fn () => $this->ended(Operation::query()->findOrFail($id)));

        return [...$changes, 'status' => OperationStatus::Succeeded, 'error_code' => null, 'lock_key' => null,
            'result' => $this->signedResult($current, $receipt)];
    }

    /** @param array<string, mixed>|null $receipt */
    protected function provesSignedSuccess(?array $receipt): bool
    {
        return true;
    }
}
