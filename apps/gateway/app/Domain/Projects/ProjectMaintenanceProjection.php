<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Actions\Tasks\CreateTaskGroupAction;
use App\Actions\Tasks\UpdateTaskGroupAction;
use App\Data\Tasks\CreateTaskGroupData;
use App\Data\Tasks\TaskInputData;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\AssistanceKind;
use App\Domain\Tasks\TaskAssistance;
use App\Domain\Tasks\TaskGroupStatus;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;

/** Supplies execution copies and records native requests through normal Gateway admission. */
final readonly class ProjectMaintenanceProjection implements DirectOperationProjection
{
    /** The reason that opens the assistance request of a maintenance task refused in backlog. */
    private const string BacklogRefusal = 'Maintenance task refused in backlog: ';

    public function input(Operation $operation): array
    {
        return ['intent' => $operation->input, 'execution_secrets' => []];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $operation = Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail();
            if ($operation->status->terminal() || ProjectRustSettlement::hasCompletedProvider($operation)) {
                return $operation;
            }
            $result = ValidatedData::object(ValidatedData::object($data['result'] ?? [])['maintenance'] ?? []);
            if ($data['status'] === 'succeeded' && ($result['project_id'] ?? null) !== $operation->target_id) {
                throw new ResourceOperationException('operation.result_invalid', 'Project result identity differs from the admitted input.', 422);
            }
            $result = $this->admit($operation, $result, $data['status'] === 'succeeded');

            return app(DirectOperation::class)->project($operation, $data, $result);
        });
    }

    /**
     * @param  array<string,mixed>  $result
     * @return array<string,mixed>
     */
    private function admit(Operation $operation, array $result, bool $succeeded): array
    {
        if (! $succeeded) {
            return $result;
        }
        $project = Project::query()->whereKey($operation->target_id)->lockForUpdate()->firstOrFail();
        $admittedProject = ValidatedData::object($operation->input['project']);
        if (! $project->maintenance || $project->repositoryUrl() !== $admittedProject['repository'] || $project->default_branch !== $admittedProject['default_branch']
            || $project->task_check !== $admittedProject['check']) {
            return [...$result, 'admitted_group_ids' => [], 'admission_blocked' => 'project_settings_changed'];
        }
        $admitted = [];
        foreach (array_map(ValidatedData::object(...), Arr::array($result, 'requests', [])) as $request) {
            if (($request['action'] ?? null) !== 'create_group' || ($request['project_id'] ?? null) !== $operation->target_id) {
                throw new ResourceOperationException('operation.result_invalid', 'Unknown Project maintenance admission.', 422);
            }
            $input = ValidatedData::object($request['input']);
            $brief = ValidatedData::string($input['brief']);
            $scheduleMarker = is_string($request['key'] ?? null) && $request['key'] !== ''
                ? 'Swamp schedule: '.$request['key']
                : null;
            $existing = Task::topLevel()->where('project_id', $operation->target_id)
                ->where('orchestration', 'external')->orderBy('id')->get()
                ->filter(static fn (Task $candidate): bool => self::matchesScheduleBrief($candidate->brief, $brief, $scheduleMarker))
                ->values();
            if ($existing->count() > 1) {
                throw new ResourceOperationException('project.maintenance_ambiguous', 'This schedule has more than one matching group.', 409);
            }
            $group = $existing->first();
            $blockers = Task::topLevel()->where('project_id', $operation->target_id);
            if ($group !== null) {
                $blockers->whereKeyNot($group->id);
            }
            $blocked = $blockers->with('tasks')->get()->contains(static fn (Task $prior): bool => ! self::released($prior));
            if ($blocked) {
                return [...$result, 'admitted_group_ids' => $admitted, 'admission_blocked' => 'project_has_unfinished_work'];
            }
            $group ??= app(CreateTaskGroupAction::class)->execute(new CreateTaskGroupData(
                projectId: $operation->target_id, title: ValidatedData::string($input['title']), brief: ValidatedData::string($input['brief']),
                status: TaskGroupStatus::Backlog,
                tasks: array_values(array_map(TaskInputData::from(...), Arr::array($input, 'tasks', []))),
                // A maintenance task has no subtask: Swamp sends its own deliverables (docs/reference/tasks.md#a-task-with-no-subtask).
                deliverables: array_key_exists('deliverables', $input) ? array_values(Arr::array($input, 'deliverables')) : null,
            ));
            if ($group->maintenance === null && $group->status === TaskGroupStatus::Backlog && $group->taskable_id === null) {
                $maintenance = ValidatedData::object($request['maintenance']);
                if (! in_array($maintenance['mode'] ?? null, ['routine', 'package'], true)
                    || (ValidatedData::object($maintenance['project'] ?? [])['projectId'] ?? null) !== $project->id) {
                    throw new ResourceOperationException('operation.result_invalid', 'The maintenance intent must name its admitted Project.', 422);
                }
                // The task leaves backlog by the rule every task meets, whether this run created it or reuses it. A refused task stays
                // in backlog, is not admitted, and asks for a person with the refusal's instruction (docs/reference/projects.md#maintenance).
                try {
                    UpdateTaskGroupAction::leavesBacklog($group->brief, $group->tasks()->get());
                } catch (ResourceOperationException $exception) {
                    // A later refusal replaces an earlier one with its current instruction; any other request stays.
                    TaskAssistance::apply($group, AssistanceKind::Failure, reason: self::BacklogRefusal.$exception->errorCode.'. '.$exception->getMessage(),
                        replaceFailure: self::backlogRefused($group));

                    continue;
                }
                // A later run admits the task once a person fixed its shape: only that refusal clears, any other request stays.
                if (self::backlogRefused($group)) {
                    TaskAssistance::apply($group);
                }
                $group->update(['maintenance' => [...$maintenance, 'stage' => 'provision'], 'status' => TaskGroupStatus::Todo]);
                DB::afterCommit(fn () => app(ProjectMaintenanceProvision::class)->start($group));
            }
            $admitted[] = $group->id;
            $operation->forceFill(['state' => [...($operation->state ?? []), 'maintenance_group_id' => $group->id]])->save();
        }

        return [...$result, 'admitted_group_ids' => $admitted];
    }

    /** Whether the task's request is the refusal of a maintenance task in backlog, the one request a maintenance run may replace or clear. */
    private static function backlogRefused(Task $group): bool
    {
        return $group->assistance_requested && $group->assistance_kind === AssistanceKind::Failure
            && str_starts_with((string) $group->assistance_reason, self::BacklogRefusal);
    }

    /** Matches an admitted maintenance group by exact brief or its stable Swamp schedule line across brief upgrades. */
    private static function matchesScheduleBrief(string $candidateBrief, string $requestedBrief, ?string $scheduleMarker): bool
    {
        if ($candidateBrief === $requestedBrief) {
            return true;
        }
        if ($scheduleMarker === null) {
            return false;
        }
        $lines = preg_split('/\r?\n/', $candidateBrief);

        return is_array($lines) && in_array($scheduleMarker, $lines, true);
    }

    /** Ended work releases maintenance capacity only after its PR and assistance settle. */
    private static function released(Task $group): bool
    {
        $settled = static fn (Task $task): bool => ! $task->assistance_requested && ! $task->assistance_kind
            && ! $task->assistance_reason && ! $task->assistance_question;

        return in_array($group->status, [TaskGroupStatus::Completed, TaskGroupStatus::Cancelled], true)
            && $group->taskable_id === null && $settled($group)
            && ($group->status === TaskGroupStatus::Cancelled || ((! $group->pr_url && ! $group->watched_pr_url) || $group->watched_pr_state === 'merged'))
            && $group->tasks->every(static fn (Task $task): bool => in_array($task->status->value, ['completed', 'failed', 'cancelled'], true) && $settled($task));
    }
}
