<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Projects\ProjectMaintenanceProvision;
use App\Domain\Tasks\TaskExecutionHold;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskWorkspaceWaiting;
use App\Models\Task;
use Illuminate\Console\Command;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Facades\DB;

/**
 * One tick of the maintenance provision sweep, which the Gateway scheduler runs every minute. The Rust inspection admits a maintenance
 * group with `admission_pending` and starts nothing; this tick starts its provision. A group that waits for capacity keeps its hourly
 * retry through an observe handoff (docs/reference/projects.md#maintenance). It prints the started group ids, and nothing
 * when no group is pending.
 */
final class ProjectMaintenanceAdmitPendingCommand extends Command
{
    #[\Override]
    protected $signature = 'project:maintenance:admit-pending';

    #[\Override]
    protected $description = 'Start the provision of admitted maintenance groups that wait for it.';

    public function handle(TaskExtensionState $extension, ProjectMaintenanceProvision $provision, TaskExecutionLock $execution): int
    {
        if (! $extension->enabled()) {
            return self::SUCCESS;
        }
        $started = [];
        foreach ($this->pending() as $candidate) {
            try {
                $attempted = $execution->synchronized($candidate->id, function () use ($candidate, $provision): bool {
                    $group = DB::transaction(function () use ($candidate): ?Task {
                        $group = Task::topLevel()->whereKey($candidate->id)->lockForUpdate()->first();
                        if ($group === null || self::due($group)) {
                            return $group;
                        }
                        ProjectMaintenanceProvision::clearResume($group);

                        return null;
                    });
                    if ($group === null) {
                        return false;
                    }
                    $provision->start($group);

                    return true;
                }, wait: false);
                if ($attempted) {
                    $started[] = $candidate->id;
                }
            } catch (TaskWorkspaceWaiting) {
                continue;
            }
        }
        if ($started !== []) {
            $this->line(json_encode(['started_group_ids' => $started], JSON_THROW_ON_ERROR));
        }

        return self::SUCCESS;
    }

    /** @return Collection<int, Task> */
    private function pending(): Collection
    {
        return Task::topLevel()->whereNotNull('maintenance')
            ->where(function (Builder $query): void {
                $query->whereNotNull('maintenance->observe_resume_id')
                    ->orWhere(fn (Builder $ordinary) => $ordinary->where('status', TaskGroupStatus::Todo)->whereNull('taskable_id')
                        ->where('assistance_requested', false)->whereNull('capacity_wait_reason')->where('maintenance->admission_pending', true));
            })
            ->orderBy('id')->get(['id']);
    }

    private static function due(Task $group): bool
    {
        return $group->status === TaskGroupStatus::Todo && $group->taskable_id === null && ! $group->assistance_requested
            && ($group->capacity_wait_reason === null || isset($group->maintenance['observe_resume_id']))
            && self::pendingFlag($group) && ! TaskExecutionHold::active($group);
    }

    private static function pendingFlag(Task $group): bool
    {
        return ($group->maintenance['admission_pending'] ?? null) === true;
    }
}
