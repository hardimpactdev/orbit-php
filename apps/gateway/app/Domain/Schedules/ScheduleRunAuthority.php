<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\Shared\LifecycleStatus;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Schedule;

/** The active WireGuard peer of a retained host timer may submit that Schedule's Run. */
final class ScheduleRunAuthority
{
    public static function allows(Schedule $schedule, Node $peer, ?Instance $instance): bool
    {
        if ($schedule->trigger !== ScheduleTrigger::Node
            || $schedule->status !== LifecycleStatus::Active
            || $schedule->desired_timer_state !== DesiredTimerState::Enabled
            || $schedule->host_node_id !== $peer->id) {
            return false;
        }

        if ($schedule->target_type === Node::class) {
            return $schedule->target_id === $peer->id;
        }

        if (! Instance::isMorphType($schedule->target_type)
            || $instance === null
            || $instance->id !== $schedule->target_id
            || $instance->node_id !== $peer->id
            || $instance->production_release_started_at !== null
            || isset($instance->production_release['live'])) {
            return false;
        }

        // A running migration reserves the runtime before cutover. The fire still belongs to the checkout.
        return ! $instance->runtime()->exists()
            || (InstanceMigration::running($instance) && InstanceMigration::pending($instance));
    }
}
