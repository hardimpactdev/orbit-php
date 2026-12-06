<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Actions\Operations\StartOperationAction;
use App\Data\Schedules\ScheduleData;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\Instances\RustInstanceUnregister;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampScheduleWorkflows;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

/**
 * One Schedule is one Swamp workflow, schedule-<id>, with its own cron trigger and its intent fixed inside (ADR 0244).
 * Create, enable and destroy touch no Node, so each is answered at once as a succeeded task (R1).
 */
final readonly class NativeSchedules
{
    public const string Vault = 'orbit-control-inputs';

    public function __construct(private SwampScheduleWorkflows $workflows, private ScheduleTargetResolver $targets,
        private StartOperationAction $operations, private RecordEventBroadcaster $broadcaster) {}

    public static function workflowName(Schedule $schedule): string
    {
        return 'schedule-'.$schedule->id;
    }

    public function create(#[SensitiveParameter] Schedule $schedule, bool $created, ?Node $caller, ?string $requestId): Operation
    {
        $input = $this->input($schedule, $caller, ['created' => $created]);
        try {
            $this->publish($schedule, $schedule->desired_timer_state);
        } catch (ResourceOperationException $exception) {
            $schedule->update(['status' => LifecycleStatus::Failed, 'failed_step' => 'publish', 'error_code' => $exception->errorCode]);

            throw $exception;
        }

        return $this->record($schedule, 'create', $input, $requestId, [
            'status' => LifecycleStatus::Active, 'failed_step' => null, 'error_code' => null,
        ], $created ? RecordEventType::ScheduleCreated : RecordEventType::ScheduleUpdated);
    }

    public function enable(Schedule $schedule, ?Node $caller, ?string $requestId): Operation
    {
        self::assertRemovalDoesNotOwn($schedule);
        if (RustScheduleCron::owns($schedule)) {
            return app(RustNativeSchedules::class)->setTrigger($schedule, DesiredTimerState::Enabled, $caller, $requestId);
        }
        $input = $this->input($schedule, $caller);
        if ($schedule->swamp_workflow_id === null) {
            // A copy from a Project definition starts with no workflow; enable writes it first.
            $this->publish($schedule, DesiredTimerState::Enabled);
        } else {
            $this->targets->placementOf($schedule);
            $this->applyTrigger($schedule, DesiredTimerState::Enabled);
        }

        return $this->record($schedule, 'enable', $input, $requestId, ['desired_timer_state' => DesiredTimerState::Enabled], RecordEventType::ScheduleUpdated);
    }

    /** Removes the trigger; the workflow stays, and a fire that already started finishes. */
    public function disable(Schedule $schedule, ?Node $caller, ?string $requestId): Operation
    {
        self::assertRemovalDoesNotOwn($schedule);
        if ($schedule->trigger === ScheduleTrigger::Container) {
            return app(ScheduleOperationAdmission::class)->execute($schedule, 'disable', caller: $caller, requestId: $requestId);
        }
        if (RustScheduleCron::owns($schedule)) {
            return app(RustNativeSchedules::class)->setTrigger($schedule, DesiredTimerState::Disabled, $caller, $requestId);
        }
        if ($schedule->trigger !== ScheduleTrigger::Swamp || $schedule->status !== LifecycleStatus::Active) {
            throw new ResourceOperationException(ScheduleErrorCode::StateInvalid->value, 'Only an active native Schedule can be disabled.', 409);
        }
        $this->targets->placementOf($schedule);
        $input = $this->input($schedule, $caller);
        $this->applyTrigger($schedule, DesiredTimerState::Disabled);

        return $this->record($schedule, 'disable', $input, $requestId, ['desired_timer_state' => DesiredTimerState::Disabled], RecordEventType::ScheduleUpdated);
    }

    public function destroy(Schedule $schedule, ?Node $caller, ?string $requestId): Operation
    {
        self::assertRemovalDoesNotOwn($schedule);
        if (RustScheduleCron::owns($schedule)) {
            return app(RustNativeSchedules::class)->destroy($schedule, $caller, $requestId);
        }
        if (Instance::isMorphType($schedule->target_type) && ($instance = Instance::query()->find($schedule->target_id)) !== null) {
            InstanceMigration::assertSettled($instance);
        }
        $input = ['id' => $schedule->id, 'node_id' => $schedule->host_node_id, 'caller_node_id' => $caller?->id, 'cascade' => false];
        $this->remove($schedule);

        return DB::transaction(function () use ($schedule, $input, $requestId): Operation {
            $operation = $this->operations->record('schedule.destroy', self::owner($schedule), $schedule->target_id, $schedule->host_node_id,
                $input, ['ready' => true], 'operator', $requestId);
            $schedule->delete();
            $this->broadcaster->broadcast(RecordEventType::ScheduleDeleted, $schedule->id, ['id' => $schedule->id, 'name' => $schedule->name]);

            return $operation;
        });
    }

    private static function assertRemovalDoesNotOwn(Schedule $schedule): void
    {
        if (Instance::isMorphType($schedule->target_type) && RustInstanceUnregister::ownsInstance($schedule->target_id)) {
            throw new ResourceOperationException('operation.target_busy', 'A checkout removal owns this Schedule.', 409);
        }
    }

    /** Removes the trigger, then the workflow; a fire that already started finishes and is still recorded. */
    public function remove(Schedule $schedule): void
    {
        if (RustScheduleCron::owns($schedule)) {
            throw RustScheduleCron::unavailable();
        }
        $schedule->update(['status' => LifecycleStatus::Removing, 'failed_step' => null, 'error_code' => null]);
        try {
            $this->workflows->removeTrigger(self::workflowName($schedule));
            if ($schedule->swamp_workflow_id !== null) {
                $this->workflows->delete(self::workflowName($schedule));
            }
            // A fire that already started read the command when it began.
            $this->workflows->deleteSecret(self::Vault, self::commandKey($schedule));
        } catch (ResourceOperationException $exception) {
            $schedule->update(['failed_step' => 'remove', 'error_code' => $exception->errorCode]);

            throw $exception;
        }
    }

    /** Public intent of a native change; the command is a secret reference, never its bytes.
     * @param  array<string,mixed>  $extra
     * @return array<string,mixed>
     */
    private function input(Schedule $schedule, ?Node $caller, array $extra = []): array
    {
        return ['id' => $schedule->id, 'node_id' => $schedule->host_node_id, 'caller_node_id' => $caller?->id, ...$extra,
            'calendar' => $schedule->calendar, 'timeout_seconds' => $schedule->timeout_seconds, 'desired' => $schedule->desired_timer_state->value,
            'command_hash' => hash('sha256', $schedule->command), 'command' => ['$secret' => 'schedule.command', 'id' => $schedule->target_id]];
    }

    /** Removes the triggers of an Instance's native Schedules while it moves, so no fire runs against either Node. */
    public function pauseForInstance(int $instanceId): void
    {
        foreach ($this->published($instanceId) as $schedule) {
            $this->workflows->removeTrigger(self::workflowName($schedule));
        }
    }

    /**
     * After a move ends, rewrites each published Schedule for its recorded placement and restores its desired trigger:
     * Node 15 after a cutover, Node 12 again after a failed move.
     */
    public function republishForInstance(int $instanceId): void
    {
        foreach ($this->published($instanceId) as $schedule) {
            $this->publish($schedule, $schedule->desired_timer_state);
        }
    }

    /** @return list<Schedule> */
    private function published(int $instanceId): array
    {
        return array_values(Schedule::query()->whereIn('target_type', Instance::morphTypes())->where('target_id', $instanceId)
            ->where('trigger', ScheduleTrigger::Swamp)->whereNotNull('swamp_workflow_id')->orderBy('id')->get()->all());
    }

    /** Stops the native Schedules of Instances that are being removed; their records go with the Instance.
     * @param  list<int>  $instanceIds
     */
    public function removeForInstances(array $instanceIds): void
    {
        foreach (Schedule::query()->whereIn('target_type', Instance::morphTypes())->whereIn('target_id', $instanceIds)
            ->where('trigger', ScheduleTrigger::Swamp)->orderBy('id')->get() as $schedule) {
            $this->remove($schedule);
        }
    }

    public static function owner(Schedule $schedule): string
    {
        return Instance::isMorphType($schedule->target_type) ? 'instance_schedules' : 'node_schedules';
    }

    public static function commandKey(Schedule $schedule): string
    {
        return 'schedule-command-'.$schedule->id;
    }

    /** Writes the command copy and the Schedule's own workflow, then sets or removes its trigger. */
    private function publish(#[SensitiveParameter] Schedule $schedule, DesiredTimerState $desired): void
    {
        $target = $this->targets->placementOf($schedule);
        app(SwampCommandStep::class)->executionCopy(self::Vault, self::commandKey($schedule), $schedule->command);
        $workflowId = $this->workflows->write($schedule->swamp_workflow_id, self::workflowName($schedule),
            fn (string $id): string => $this->content($schedule, $target, $id));
        $schedule->update(['swamp_workflow_id' => $workflowId]);
        $this->applyTrigger($schedule, $desired);
    }

    private function applyTrigger(Schedule $schedule, DesiredTimerState $desired): void
    {
        $desired === DesiredTimerState::Enabled
            ? $this->workflows->setTrigger(self::workflowName($schedule), $schedule->calendar)
            : $this->workflows->removeTrigger(self::workflowName($schedule));
    }

    /** @param array<string,mixed> $input
     * @param  array<string,mixed>  $changes
     */
    private function record(Schedule $schedule, string $verb, array $input, ?string $requestId, array $changes, RecordEventType $event): Operation
    {
        return DB::transaction(function () use ($schedule, $verb, $input, $requestId, $changes, $event): Operation {
            $operation = $this->operations->record('schedule.'.$verb, self::owner($schedule), $schedule->target_id, $schedule->host_node_id,
                $input, ['ready' => true], 'operator', $requestId);
            $schedule->update($changes);
            $this->broadcaster->broadcast($event, $schedule->id, ScheduleData::fromModel($schedule)->toArray());

            return $operation;
        });
    }

    /** JSON is YAML; serve validates the whole workflow before it saves it. */
    private function content(#[SensitiveParameter] Schedule $schedule, ScheduleTarget $target, string $workflowId): string
    {
        $intent = ['schedule' => ['id' => $schedule->id, 'command_hash' => hash('sha256', $schedule->command), 'user' => $target->user,
            'working_directory' => $target->workingDirectory ?? '', 'shell' => $target->shell ?? '', 'login_shell' => $target->loginShell, 'timeout_seconds' => $schedule->timeout_seconds],
            'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($target->node),
            ...($target->container === null ? [] : (isset($target->container['release'], $target->container['instance_id'])
                ? ['production_control' => ['instance_id' => $target->container['instance_id'], 'release' => 'current']]
                : ['container' => $target->container]))];

        return json_encode([
            'id' => $workflowId,
            'name' => self::workflowName($schedule),
            'description' => 'Orbit Schedule '.$schedule->name.'; fires run task-command-run with this fixed intent.',
            // The Gateway's run reader records each root run as a task from these tags, also after the Schedule is gone.
            'tags' => ['orbit_schedule_id' => $schedule->id, 'orbit_node_id' => (string) $target->node->id,
                'orbit_target_type' => self::owner($schedule), 'orbit_target_id' => (string) $schedule->target_id],
            'vaults' => [self::Vault],
            // A fire cut by a serve restart stays interrupted; serve never continues it on its own (swamp/docs/swamp-shape.md).
            'autoContinue' => false,
            'queueTimeout' => 300,
            'jobs' => [['name' => 'fire', 'labels' => ['role' => 'swamp'], 'steps' => [[
                'name' => 'Run the Schedule', 'labels' => ['role' => 'swamp'],
                'task' => ['type' => 'workflow', 'workflowIdOrName' => 'task-command-run', 'inputs' => [
                    'node_id' => $target->node->id, 'kind' => 'schedule.run', 'fire_run_id' => '${{ run.id }}', 'intent' => $intent,
                    'execution_secrets' => ['command' => ['vault' => self::Vault, 'key' => self::commandKey($schedule)]],
                ]],
            ]]]],
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
    }
}
