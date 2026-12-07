<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Schedules\DesiredTimerState;
use App\Domain\Schedules\ScheduleEnableEngineFlow;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Schedule;
use App\Support\ValidatedData;
use DateTimeImmutable;

final readonly class RustHostControl
{
    private const string SchedulePlan = 'schedule.first-timer-enable';

    public static function owns(Operation $operation): bool
    {
        return self::admittedPlan($operation) !== null;
    }

    public static function admittedPlan(Operation $operation): ?string
    {
        $plan = self::plan($operation->kind);

        return RustEngineWorker::owns($operation) && (ValidatedData::object($operation->state['engine'] ?? null)['plan'] ?? null) === $plan ? $plan : null;
    }

    /** Binds the Rust plan and its steps inside the Operation admission transaction. */
    public static function bindAtAdmission(Operation $operation): bool
    {
        if (! config()->boolean('orbit.rust_host_control') || ($plan = self::plan($operation->kind)) === null
            || isset($operation->input['production_control']) || isset($operation->input['container'])) {
            return false;
        }
        if (! self::schedule($operation) || ! app(RustEngineWorker::class)->supportsLocalPlan($plan)
            || ! app(EngineKinds::class)->routes($operation)) {
            return false;
        }

        $operation->state = [...($operation->state ?? []), 'engine' => ['owner' => 'rust', 'plan' => $plan]];
        app(Engine::class)->start($operation, static function () use ($operation): void {
            EngineTargetFence::alone($operation);
            app(OperationStore::class)->change($operation, [
                'lock_key' => Engine::fenceKey($operation),
                'state' => [...($operation->state ?? []), 'swamp_run_id' => EngineRun::runIdOf($operation->id)],
            ]);
        });

        return true;
    }

    private static function plan(string $kind): ?string
    {
        // Process controls run as receipt plans (RustProcessLifecycle::control); only the first timer enable remains here.
        return $kind === ScheduleEnableEngineFlow::Kind ? self::SchedulePlan : null;
    }

    private static function schedule(Operation $operation): bool
    {
        $id = $operation->input['id'] ?? null;
        $calendar = $operation->input['calendar'] ?? null;
        if (! is_string($id) || ! is_string($calendar)
            || preg_match('/\A[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} UTC\z/D', $calendar) !== 1) {
            return false;
        }
        $fire = DateTimeImmutable::createFromFormat('!Y-m-d H:i:s T', $calendar);
        $schedule = Schedule::query()->find($id);
        if ($fire === false || $fire->format('Y-m-d H:i:s T') !== $calendar || $fire->getTimestamp() <= time() + 128
            || $schedule?->trigger !== ScheduleTrigger::Node || $schedule->status !== LifecycleStatus::Active
            || $schedule->calendar !== $calendar || $schedule->desired_timer_state !== DesiredTimerState::Disabled
            || $schedule->last_run_at !== null || ! Instance::isMorphType($schedule->target_type)) {
            return false;
        }
        $instance = Instance::query()->find($schedule->target_id);

        return $instance?->status === InstanceState::Active && $instance->provisioning_step === 'active'
            && $instance->node_id === $operation->node_id && $schedule->host_node_id === $operation->node_id
            && $instance->placedOnAppDev() && ! $instance->runtime()->exists()
            && ! Operation::query()->whereKeyNot($operation->id)->whereIn('kind', [ScheduleEnableEngineFlow::Kind, 'schedule.run'])
                ->where('input->id', $id)->whereIn('status', [...OperationStatus::openValues(), OperationStatus::Succeeded->value])->exists();
    }
}
