<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\InstanceMigration\MigrateSchedules;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;

final readonly class RustContainerSchedule
{
    private const string Kind = 'schedule.container';

    /** Container `schedule.run` only installs and triggers the manual timer inside the guest. */
    private const int RunBudgetSeconds = 300;

    private const array Actions = ['incus.instance.read', 'file.ensure', 'systemd.unit.ensure'];

    public function __construct(private RustReceiptPlan $receipts, private StartOperationAction $operations, private MigrateSchedules $commands) {}

    public static function selected(): bool
    {
        return in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true);
    }

    public function admit(Schedule $schedule, Instance $instance, string $verb, ?Node $caller, ?string $requestId, bool $created): Operation
    {
        InstanceMigration::assertSettled($instance);
        $runtime = $instance->runtime()->first();
        if (! $instance->placedOnAppDev() || $runtime === null || $schedule->host_node_id !== $instance->node_id) {
            throw new ResourceOperationException('schedule.target_unsupported', 'This Schedule does not have a development container placement.', 409);
        }
        if ($runtime->power_state !== InstanceRuntimePowerState::Running) {
            throw new ResourceOperationException('schedule.target_inactive', 'Start the development container before changing or running its Schedule.', 409);
        }
        if ($instance->status !== InstanceState::Active || $instance->provisioning_step !== 'active') {
            throw new ResourceOperationException('schedule.target_unavailable', 'The development container placement is unavailable.', 409);
        }
        EngineTargetFence::free(OperationStore::lockKey('instance', $instance->id));
        EngineTargetFence::free(EngineTargetFence::scheduleKey($schedule->id));
        if ($verb !== 'create' && $verb !== 'destroy' && $schedule->status !== LifecycleStatus::Active) {
            throw new ResourceOperationException('schedule.state_invalid', 'The Schedule is not active.', 409);
        }
        if (! $this->receipts->available(self::Kind, $instance->node_id, self::Actions, ['systemd.unit.ensure_at'])) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The container Schedule worker is unavailable.', 503);
        }
        $command = $verb === 'create'
            ? $this->commands->compileContainerCommand($schedule, $instance, InstanceContainer::application($instance))
            : null;
        $steps = self::steps($schedule, $instance, $runtime->incus_project, $runtime->container_name, $verb, $command);
        $operation = $this->operations->execute('schedule.'.$verb, 'instance_schedules', $instance->id, $instance->node_id,
            ['id' => $schedule->id, 'node_id' => $instance->node_id, 'caller_node_id' => $caller?->id, 'created' => $created,
                'container_schedule' => true, 'command_hash' => hash('sha256', $schedule->command),
                ...($verb === 'run' ? ['run_budget_seconds' => self::RunBudgetSeconds] : [])],
            'operator', $requestId, lockKey: EngineTargetFence::scheduleKey($schedule->id), start: false);
        if ($operation->wasRecentlyCreated) {
            if ($verb === 'destroy') {
                $schedule->update(['status' => LifecycleStatus::Removing, 'failed_step' => null, 'error_code' => null]);
            }
            $this->receipts->bind($operation, $steps);
        }

        return $operation;
    }

    /** @return array<string,array<string,mixed>> */
    public static function steps(Schedule $schedule, Instance $instance, string $project, string $container, string $verb, ?string $command): array
    {
        $units = ContainerScheduleUnits::render($schedule, $instance);
        $at = ['instance' => ['project' => $project, 'name' => $container]];
        $unit = static fn (string $name, bool $enabled, bool $running): array => self::timerStep($project, $container, $name, $enabled, $running);
        $put = static fn (string $path, string $bytes, string $mode = '0644', int $group = 0): array => ['action' => 'file.ensure', 'input' => [
            'at' => $at, 'path' => $path, 'state' => 'file', 'content' => ['blob' => ['base64' => base64_encode($bytes)]],
            'owner' => ['uid' => 0, 'gid' => $group, 'mode' => $mode],
        ]];
        $remove = static fn (string $path): array => ['action' => 'file.ensure', 'input' => ['at' => $at, 'path' => $path, 'state' => 'absent']];
        $system = '/etc/systemd/system/';
        $ready = ['check-container' => ['action' => 'incus.instance.read',
            'input' => ['project' => $project, 'name' => $container, 'timeout_seconds' => 5],
            'expect' => ['state' => 'present', 'status' => 'Running']]];
        $enabled = $schedule->desired_timer_state === DesiredTimerState::Enabled;

        return $ready + match ($verb) {
            'create' => [
                'script-directory' => ['action' => 'file.ensure', 'input' => ['at' => $at, 'path' => dirname($units['script']),
                    'state' => 'directory', 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0755']]],
                'install-script' => $put($units['script'], ($command ?? throw new \LogicException('The Schedule command was not compiled.'))."\n", '0640', 33),
                'install-service' => $put($system.$units['service'], $units['service_bytes']),
                'install-timer' => $put($system.$units['timer'], $units['timer_bytes']),
                'apply-timer' => $unit($units['timer'], $enabled, $enabled),
            ],
            'enable', 'disable' => ['apply-timer' => $unit($units['timer'], $verb === 'enable', $verb === 'enable')],
            'run' => [
                'install-manual-timer' => $put($system.$units['trigger'], $units['trigger_bytes']),
                'reset-manual-timer' => $unit($units['trigger'], false, false),
                'trigger-service' => $unit($units['trigger'], false, true),
            ],
            'destroy' => [
                'stop-timer' => $unit($units['timer'], false, false),
                'remove-timer' => $remove($system.$units['timer']),
                'stop-manual-timer' => $unit($units['trigger'], false, false),
                'remove-manual-timer' => $remove($system.$units['trigger']),
                'remove-service' => $remove($system.$units['service']),
                'remove-script' => $remove($units['script']),
            ],
            default => throw new \LogicException('Unknown container Schedule operation.'),
        };
    }

    /** @return array{action: string, input: array<string,mixed>} */
    public static function timerStep(string $project, string $container, string $unit, bool $enabled, bool $running): array
    {
        return ['action' => 'systemd.unit.ensure', 'input' => [
            'at' => ['instance' => ['project' => $project, 'name' => $container]], 'unit' => $unit,
            'enabled' => $enabled, 'state' => $running ? 'running' : 'stopped',
            'strict' => true, 'budget_ms' => 5000, ...(! $running ? ['reset_failed' => true] : []),
        ]];
    }
}
