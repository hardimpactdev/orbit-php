<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\InstanceMigration\DeferredMigrationScheduleRuns;
use App\Domain\Instances\RustInstanceUnregister;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

final readonly class ScheduleOperationAdmission
{
    public function __construct(private StartOperationAction $operations, private ScheduleTargetResolver $targets, private ScheduleSpecification $specification) {}

    public function execute(Schedule $schedule, string $verb, bool $cascade = false, ?Node $caller = null, ?string $requestId = null, bool $created = false, bool $scopedHostRun = false): Operation
    {
        return DB::transaction(function () use ($schedule, $verb, $cascade, $caller, $requestId, $created, $scopedHostRun): Operation {
            $instance = null;
            if (Instance::isMorphType($schedule->target_type)) {
                $instance = Instance::query()->whereKey($schedule->target_id)->lockForUpdate()->firstOrFail();
            }
            if ($scopedHostRun) {
                $current = Schedule::query()->lockForUpdate()->findOrFail($schedule->id);
                if ($current->target_type !== $schedule->target_type || $current->target_id !== $schedule->target_id
                    || $caller === null || ! ScheduleRunAuthority::allows($current, $caller, $instance)) {
                    throw new ResourceOperationException('node_access.required', 'Node access is required.', 403);
                }
                $schedule = $current;
                if (($existing = app(OperationIdempotency::class)->replay(RustScheduleRun::Kind)) !== null) {
                    return $existing;
                }
                if (Operation::query()->where('kind', RustScheduleRun::Kind)->where('input->id', $schedule->id)
                    ->whereIn('status', OperationStatus::openValues())->exists()) {
                    throw new ResourceOperationException('operation.target_busy', 'A run for this Schedule is already open.', 409);
                }
            } elseif ($instance !== null) {
                $schedule = Schedule::query()->lockForUpdate()->findOrFail($schedule->id);
            }
            if ($instance !== null) {
                if (RustInstanceUnregister::ownsInstance($instance->id)) {
                    throw new ResourceOperationException('operation.target_busy', 'A checkout removal owns this Schedule.', 409);
                }
                if ($schedule->trigger === ScheduleTrigger::Container && ! $cascade && RustContainerSchedule::selected()) {
                    if (($replay = app(OperationIdempotency::class)->replay('schedule.'.$verb)) !== null) {
                        return $replay;
                    }

                    return app(RustContainerSchedule::class)->admit($schedule, $instance, $verb, $caller, $requestId, $created);
                }
                if ($verb === 'run' && ($deferred = app(DeferredMigrationScheduleRuns::class)->admit($schedule, $caller, $requestId)) !== null) {
                    return $deferred;
                }
            }
            if ($verb === 'run') {
                if (RustScheduleCron::owns($schedule)) {
                    RustScheduleCron::writer();
                }
                if (($existing = app(OperationIdempotency::class)->replay(RustScheduleRun::Kind)) !== null) {
                    return $existing;
                }
                $schedule = Schedule::query()->lockForUpdate()->findOrFail($schedule->id);
                if ($schedule->status !== LifecycleStatus::Active) {
                    throw new ResourceOperationException('schedule.state_invalid', 'The Schedule cannot run in its current state.', 409);
                }
            }
            $input = $this->inputFor($schedule, $verb, $cascade, $caller, $created);
            // UUID Schedules share their owner's target lock; Operation target IDs are integers.
            $owner = Instance::isMorphType($schedule->target_type) ? 'instance_schedules' : 'node_schedules';
            // A Schedule an engine run holds stays fenced until its terminal receipt (docs/cli/schedule/engine/enable.mmd); the
            // owner's other Schedules stay free.
            EngineTargetFence::free(EngineTargetFence::scheduleKey($schedule->id));
            $nodeId = ValidatedData::integer($input['node_id']);
            if ($verb === 'run') {
                if (($native = app(RustScheduleRun::class)->admit($schedule, $input, $owner, $requestId)) !== null) {
                    return $native;
                }
                if (RustScheduleCron::owns($schedule)) {
                    throw RustScheduleCron::unavailable();
                }
            }
            $operation = $this->operations->execute('schedule.'.$verb, $owner, $schedule->target_id, $nodeId, $input, 'operator', $requestId);
            if (in_array($verb, ['create', 'destroy'], true)) {
                $schedule->update(['status' => $verb === 'destroy' ? LifecycleStatus::Removing : LifecycleStatus::Provisioning, 'failed_step' => null, 'error_code' => null]);
            }

            return $operation;
        });
    }

    /** @return array<string, mixed> */
    public function inputFor(Schedule $schedule, string $verb, bool $cascade = false, ?Node $caller = null, bool $created = false, bool $clone = false): array
    {
        if ($schedule->trigger === ScheduleTrigger::Container && ! $cascade) {
            throw new ResourceOperationException('schedule.target_unsupported',
                'Container Schedule mutations are not available yet; list, show and logs remain available.', 409);
        }
        $target = match ($verb) {
            'create' => $this->targets->forInstallation($schedule, $clone),
            'destroy' => $this->targets->forRemoval($schedule),
            // A run reads the account on the Node itself (task-command-run); only Node timer units need it here.
            'run' => $this->targets->placementOf($schedule),
            default => $this->targets->forSchedule($schedule),
        };
        $input = ['id' => $schedule->id, 'node_id' => $target->node->id, 'caller_node_id' => $caller?->id, 'created' => $created];
        $input += $this->specification->input($schedule, $target);
        if ($target->container !== null && ! isset($target->container['release']) && in_array($verb, ['create', 'destroy'], true)) {
            // The Node timer only requests a run; its cwd must exist on the Node rather than inside the container.
            $input['working_directory'] = '/';
        }
        $input['command_hash'] = hash('sha256', $schedule->command);
        if ($target->container !== null) {
            if (isset($target->container['release'])) {
                $input['production_control'] = $target->container;
            } else {
                $input['container'] = $target->container;
            }
        }
        $input['command'] = ['$secret' => 'schedule.command', 'id' => $schedule->target_id];
        if ($verb === 'run') {
            $input['run_budget_seconds'] = $schedule->timeout_seconds + ScheduleFires::MarginSeconds;
        }
        if ($verb === 'destroy') {
            $input['cascade'] = $cascade;
        }

        return $input;
    }
}
