<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Actions\Tasks\StartTaskProvisionAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\AssistanceKind;
use App\Domain\Tasks\TaskAssistance;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Task;
use Illuminate\Support\Facades\DB;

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
            $operation = app(OperationIdempotency::class)->under('tasks.provision', $key, hash('sha256', $key),
                fn () => app(StartTaskProvisionAction::class)->execute($group, 'project-maintenance', null));
        } catch (ResourceOperationException $exception) {
            DB::transaction(function () use ($group, $exception): void {
                $current = Task::topLevel()->lockForUpdate()->findOrFail($group->id);
                $maintenance = self::withoutResume($current);
                if (in_array($exception->errorCode, ['tasks.capacity_unavailable', 'tasks.node_full'], true)) {
                    $current->update([
                        'maintenance' => [...$maintenance, 'admission_pending' => true],
                        'capacity_wait_reason' => $exception->getMessage(),
                    ]);
                } else {
                    self::clearResume($current);
                    TaskAssistance::apply($current, AssistanceKind::Failure, reason: 'Maintenance provision admission refused: '.$exception->errorCode);
                }
            });

            return;
        }
        DB::transaction(function () use ($group, $operation): void {
            $current = Task::topLevel()->lockForUpdate()->findOrFail($group->id);
            $current->update([
                'maintenance' => [...self::withoutResume($current), 'operation_id' => $operation->id, 'admission_pending' => false],
                'capacity_wait_reason' => null,
            ]);
        });
    }

    public static function clearResume(Task $group): void
    {
        if (! isset($group->maintenance['observe_resume_id'])) {
            return;
        }

        $maintenance = self::withoutResume($group);
        // The copy can commit before the sweep writes its outcome. Recover that outcome from the copy this group owns.
        if ($group->taskable_id !== null && $group->taskable_type === (new Instance)->getMorphClass()) {
            $key = 'maintenance:'.$group->id.':provision';
            $id = Operation::query()->where('kind', 'instance.create')->where('target_type', 'instance')
                ->where('target_id', $group->taskable_id)->where('idempotency_key', $key)
                ->where('idempotency_fingerprint', hash('sha256', $key))->value('id');
            if ($id !== null) {
                $group->update(['maintenance' => [...$maintenance, 'operation_id' => $id, 'admission_pending' => false],
                    'capacity_wait_reason' => null]);

                return;
            }
        }
        $group->update(['maintenance' => $maintenance]);
    }

    /** @return array<string, mixed> */
    private static function withoutResume(Task $group): array
    {
        $maintenance = $group->maintenance ?? [];
        unset($maintenance['observe_resume_id']);

        return $maintenance;
    }
}
