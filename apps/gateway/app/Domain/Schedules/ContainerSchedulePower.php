<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineRun;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\Power\ExecutorPowerIntent;
use App\Domain\Instances\Power\InstanceSleep;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Facades\DB;

final readonly class ContainerSchedulePower
{
    public function __construct(private RustReceiptPlan $receipts, private StartOperationAction $operations) {}

    /** @param array<string, mixed> $result */
    public function continueBoot(Operation $operation, array $result): bool
    {
        if ($operation->status !== OperationStatus::Running || RustReceiptPlan::owns($operation)
            || $operation->lock_key !== OperationStore::lockKey('instance', $operation->target_id)) {
            return false;
        }
        $runtime = InstanceRuntime::query()->where('instance_id', $operation->target_id)
            ->where('node_id', $operation->node_id)->first();
        if ($runtime === null) {
            return false;
        }
        $sleep = Operation::query()->where('target_type', 'instance')->where('target_id', $operation->target_id)
            ->where('kind', InstanceSleep::Kind)->where('id', '<', $operation->id)
            ->where(fn ($query) => $query->where('status', OperationStatus::Succeeded)->orWhere('error_code', InstanceSleep::IncompleteFreeze))
            ->latest('id')->first();
        if ($sleep === null || ($sleep->input['container_schedule_power'] ?? false) !== true) {
            return false;
        }
        if (Operation::query()->where('target_type', 'instance')->where('target_id', $operation->target_id)
            ->where(fn ($query) => $query->whereIn('kind', ['instance.wake', 'instance.start'])
                ->orWhere(fn ($deploy) => $deploy->where('kind', 'instance.deploy')->whereNotNull('state->container_schedule_rearm')))
            ->where('id', '>', $sleep->id)
            ->where('status', OperationStatus::Succeeded)->exists()) {
            return false;
        }
        $enabled = Schedule::query()->whereIn('target_type', Instance::morphTypes())->where('target_id', $operation->target_id)
            ->where('host_node_id', $operation->node_id)->where('trigger', ScheduleTrigger::Container)
            ->where('desired_timer_state', DesiredTimerState::Enabled)->orderBy('id')->get();
        if ($enabled->isEmpty()) {
            return false;
        }
        $steps = ['check-running' => [
            'action' => 'incus.instance.read',
            'input' => ['project' => $runtime->incus_project, 'name' => $runtime->container_name, 'timeout_seconds' => 5],
            'expect' => ['state' => 'present', 'status' => 'Running'],
        ]];
        foreach ($enabled as $index => $schedule) {
            $steps['timer-'.$index] = RustContainerSchedule::timerStep(
                $runtime->incus_project, $runtime->container_name, 'orbit-schedule-'.$schedule->id.'.timer', true, true);
        }
        $runtime->update(['power_state' => InstanceRuntimePowerState::Running]);
        $this->receipts->bindContainerRearm($operation, $steps, $result);

        return true;
    }

    public function assertNativeRun(Operation $operation, string $run): void
    {
        if (($operation->state['container_schedule_native_run'] ?? null) !== $run) {
            throw new ResourceOperationException('operation.run_mismatch', 'This status belongs to another Swamp run.', 409);
        }
    }

    public function settleBoot(Operation $operation): ?Operation
    {
        return DB::transaction(function () use ($operation): ?Operation {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal()) {
                return null;
            }
            $state = $current->state ?? [];
            $result = ValidatedData::object($state['container_schedule_rearm']);
            $engine = ValidatedData::object($state['engine']);
            $outcome = ValidatedData::object($engine['receipt_outcome']);
            $run = new EngineRun($current->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms']));
            $status = ValidatedData::string($outcome['status']);

            return app(DirectOperation::class)->project($current, [...$run->times(), 'status' => $status,
                'error_code' => match (true) {
                    $status === 'succeeded' => null,
                    ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                    default => 'schedule.activation_failed',
                }], $result);
        });
    }

    /** @return Collection<int, Schedule> */
    public static function sleepSchedules(Instance $instance, InstanceRuntime $runtime): Collection
    {
        if ($runtime->power_state === InstanceRuntimePowerState::Stopped) {
            return new Collection;
        }

        return Schedule::query()->whereIn('target_type', Instance::morphTypes())->where('target_id', $instance->id)
            ->where('host_node_id', $instance->node_id)->where('trigger', ScheduleTrigger::Container)->orderBy('id')->get();
    }

    /**
     * @param array{project: string, name: string, uuid: string} $guest
     * @param iterable<int, Schedule> $schedules
     * @return array<string,array<string,mixed>>
     */
    public static function sleepSteps(int $id, array $guest, iterable $schedules, bool $route): array
    {
        $steps = [];
        foreach (self::steps('sleep', $id, $guest['project'], $guest['name'], $schedules, $route, false) as $name => $spec) {
            if ($name === 'power-transition') {
                $steps['sleep'] = [...$spec, 'input' => $guest, 'resend_ms' => 90_000,
                    'power_check' => $route ? 'route' : 'no_web'];
                continue;
            }
            if ($name === 'check-running') {
                $spec['guest_uuid'] = $guest['uuid'];
            } else {
                $spec['input'] = [...ValidatedData::object($spec['input']), 'expect_uuid' => $guest['uuid']];
                $spec['resend_ms'] = 35_000;
            }
            $steps[$name] = $spec;
        }

        return $steps;
    }

    /** @param array<string,mixed> $input */
    public function admitWake(Instance $instance, InstanceRuntime $runtime, array $input, ?string $caller, ?string $requestId): ?Operation
    {
        $schedules = Schedule::query()->whereIn('target_type', Instance::morphTypes())->where('target_id', $instance->id)
            ->where('host_node_id', $instance->node_id)->where('trigger', ScheduleTrigger::Container)->orderBy('id')->get();
        if ($schedules->isEmpty()) {
            return null;
        }
        // The signed wake primitive resumes a freeze. Cold boot belongs to the ordinary lifecycle path.
        if ($runtime->power_state !== InstanceRuntimePowerState::Stopped || ExecutorPowerIntent::frozenSleep($instance, $runtime) === null) {
            return null;
        }
        if (! ExecutorPowerIntent::forInstance($instance, $runtime)) {
            throw new ResourceOperationException('schedule.target_unavailable', 'Managed executor power is required to quiesce or re-arm container Schedule timers.', 503);
        }
        if (! $this->receipts->available('schedule.container', $instance->node_id, ['systemd.unit.ensure', 'incus.instance.read'], ['systemd.unit.ensure_at'], owned: true)) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The container Schedule timer worker is unavailable.', 503);
        }
        $steps = self::steps('wake', $instance->id, $runtime->incus_project, $runtime->container_name, $schedules,
            ($input['route'] ?? false) === true, data_get($input, 'container.web_config') !== null);
        $operation = $this->operations->execute('instance.wake', 'instance', $instance->id, $instance->node_id,
            [...$input, ExecutorPowerIntent::Managed => true, 'container_schedule_power' => true], $caller, $requestId,
            lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
        $this->receipts->bind($operation, $steps);

        return $operation;
    }

    /** @param iterable<int, Schedule> $schedules
     * @return array<string,array<string,mixed>>
     */
    public static function steps(string $action, int $id, string $project, string $guest, iterable $schedules, bool $route, bool $web): array
    {
        $power = ['power-transition' => [
            'action' => $action, 'target' => (string) $id, 'input' => $action === 'wake' && $web ? ['web' => ['ready_seconds' => 30]] : ['power_transition' => true],
            'power_check' => $action === 'sleep' && $route ? 'route' : ($action === 'wake' && ! $web ? 'no_web' : 'default'),
        ]];
        $timers = $restore = [];
        foreach ($schedules as $index => $schedule) {
            $enabled = $schedule->desired_timer_state === DesiredTimerState::Enabled;
            $prefix = 'orbit-schedule-'.$schedule->id;
            $timer = 'timer-'.$index;
            if ($action === 'wake') {
                if ($enabled) {
                    $timers[$timer] = [...RustContainerSchedule::timerStep($project, $guest, $prefix.'.timer', true, true),
                        'cleanup_after' => 'power-transition'];
                }

                continue;
            }
            $timers[$timer] = RustContainerSchedule::timerStep($project, $guest, $prefix.'.timer', false, false);
            $timers['manual-'.$index] = RustContainerSchedule::timerStep($project, $guest, $prefix.'-manual.timer', false, false);
            if ($enabled) {
                $restore['restore-'.$index] = [...RustContainerSchedule::timerStep($project, $guest, $prefix.'.timer', true, true),
                    'cleanup_after' => $timer, 'cleanup_published' => true, 'cleanup_only' => true,
                    'require_done' => ['check-running'], 'optional' => true];
            }
        }
        if ($action === 'wake') {
            return $power + $timers;
        }
        if ($restore !== []) {
            $restore = ['check-running' => [
                'action' => 'incus.instance.read',
                'input' => ['project' => $project, 'name' => $guest, 'timeout_seconds' => 5],
                'expect' => ['state' => 'present', 'status' => 'Running'],
                'cleanup_after' => array_key_first($timers), 'cleanup_published' => true,
                'cleanup_only' => true, 'optional' => true,
            ]] + $restore;
        }

        return $timers + $power + $restore;
    }
}
