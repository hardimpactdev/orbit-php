<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Actions\Tasks\StartTaskProvisionAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\AssistanceKind;
use App\Domain\Tasks\TaskAssistance;
use App\Models\Task;

/**
 * Starts the provision of an admitted maintenance group, once per group. A capacity refusal leaves the group pending with its reason, and
 * observe retries it hourly; any other refusal asks for a person (docs/reference/projects.md#maintenance).
 */
final readonly class ProjectMaintenanceProvision
{
    public function start(Task $group): void
    {
        $key = 'maintenance:'.$group->id.':provision';
        try {
            app(OperationIdempotency::class)->under('tasks.provision', $key, hash('sha256', $key), function () use ($group): void {
                $provision = app(StartTaskProvisionAction::class)->execute($group, 'project-maintenance', null);
                $group->update(['maintenance' => [...($group->maintenance ?? []), 'operation_id' => $provision->id, 'admission_pending' => false]]);
            });
        } catch (ResourceOperationException $exception) {
            if (in_array($exception->errorCode, ['tasks.capacity_unavailable', 'tasks.node_full'], true)) {
                $group->update([
                    'maintenance' => [...($group->maintenance ?? []), 'admission_pending' => true],
                    'capacity_wait_reason' => $exception->getMessage(),
                ]);
            } else {
                TaskAssistance::apply($group, AssistanceKind::Failure, reason: 'Maintenance provision admission refused: '.$exception->errorCode);
            }
        }
    }
}
