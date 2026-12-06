<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Actions\Tasks\CreateTaskGroupAction;
use App\Actions\Tasks\StartTaskProvisionAction;
use App\Actions\Tasks\UpdateTaskGroupAction;
use App\Data\Tasks\CreateTaskGroupData;
use App\Data\Tasks\TaskInputData;
use App\Domain\GitHub\GitHubAccessToken;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubTokenGrant;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\AssistanceKind;
use App\Domain\Tasks\TaskAssistance;
use App\Domain\Tasks\TaskCancelIntent;
use App\Domain\Tasks\TaskExecutionHold;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskStatus;
use App\Infrastructure\GitHub\HttpGitHubApi;
use App\Infrastructure\Swamp\SwampCommandStep;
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
        $copies = [];
        if ($operation->kind === 'project.observe' && ($operation->input['pr_urls'] ?? []) !== []) {
            $copies['github_token'] = app(SwampCommandStep::class)->executionCopy('orbit-control-inputs', 'project-dependency-read-'.$operation->id,
                $this->token($operation, ['contents' => 'read', 'pull_requests' => 'read'])->reveal());
        }

        return ['intent' => $operation->input, 'execution_secrets' => $copies];
    }

    /** @param  array<string, string>  $permissions */
    private function token(Operation $operation, array $permissions): GitHubAccessToken
    {
        $project = ValidatedData::object($operation->input['project']);
        $repository = GitHubRepository::fromOrigin(ValidatedData::string($project['repository']));
        if ($repository === null) {
            throw new ResourceOperationException('project.maintenance_unavailable', 'The admitted repository is unavailable.', 422);
        }
        $credentials = app(GitHubAppStore::class)->credentials();
        if ($credentials === null) {
            throw new ResourceOperationException('operation.github_token_unavailable', 'Repository installation unavailable.', 503);
        }

        return app(HttpGitHubApi::class)->scopedRepositoryToken($credentials, GitHubTokenGrant::from(['repository' => $repository->owner.'/'.$repository->name, 'permissions' => $permissions]));
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $operation = Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail();
            if ($operation->status->terminal() || ProjectRustSettlement::hasCompletedProvider($operation)) {
                return $operation;
            }
            $result = ValidatedData::object($data['result'] ?? []);
            if (in_array($operation->kind, ['project.observe', 'project.routine'], true)) {
                $result = ValidatedData::object($result['maintenance'] ?? []);
            }
            if ($data['status'] === 'succeeded' && ($result['project_id'] ?? null) !== $operation->target_id) {
                throw new ResourceOperationException('operation.result_invalid', 'Project result identity differs from the admitted input.', 422);
            }
            if ($operation->kind === 'project.observe' && $data['status'] === 'succeeded') {
                if (($operation->state[ProjectRustSettlement::Provider] ?? null) === true) {
                    app(DirectOperation::class)->assertRun($operation, ValidatedData::string($data['run_id']));
                    if (app(ProjectRustObservation::class)->handoff($operation, $data, $result)) {
                        return $operation;
                    }
                }
                $this->observe($operation, $result);
            }
            unset($result['findings_refresh']);
            $result = $this->admit($operation, $result, $data['status'] === 'succeeded');

            return app(DirectOperation::class)->project($operation, $data, $result);
        });
    }

    /** @param array<string,mixed> $result */
    private function observe(Operation $operation, array $result): void
    {
        $admitted = ValidatedData::object($operation->input['project']);
        $project = Project::query()->find($operation->target_id);
        if ($project === null || ! $project->maintenance || $project->repositoryUrl() !== ($admitted['repository'] ?? null)
            || $project->default_branch !== ($admitted['default_branch'] ?? null) || $project->task_check !== ($admitted['check'] ?? null)) {
            return;
        }
        $repository = GitHubRepository::fromOrigin(ValidatedData::string($admitted['repository']));
        foreach (Arr::array($result, 'resume_group_ids', []) as $groupId) {
            $group = Task::topLevel()->where('project_id', $operation->target_id)->whereKey(ValidatedData::integer($groupId))->lockForUpdate()->first();
            $captured = collect(Arr::array($operation->input, 'groups', []))->firstWhere('id', $groupId);
            if ($group !== null && is_array($captured) && ($captured['maintenance'] ?? null) === $group->maintenance
                && $group->status === TaskGroupStatus::Todo && $group->taskable_id === null
                && ($group->maintenance['admission_pending'] ?? false) === true && ! $group->assistance_requested
                && ! TaskExecutionHold::active($group)) {
                DB::afterCommit(fn () => $this->startProvision($group));
            }
        }
        foreach (array_map(ValidatedData::object(...), Arr::array($result, 'observations', [])) as $observation) {
            $group = Task::topLevel()->where('project_id', $operation->target_id)->whereKey(ValidatedData::integer($observation['group_id']))->lockForUpdate()->first();
            if ($group === null || $group->watched_pr_url !== ($observation['url'] ?? null)) {
                continue;
            }
            $captured = collect(Arr::array($operation->input, 'groups', []))->firstWhere('id', $group->id);
            if (! is_array($captured) || ($captured['watched_pr_state'] ?? null) !== $group->watched_pr_state) {
                continue;
            }
            $number = $repository?->pullRequestNumber(ValidatedData::string($observation['url']));
            $state = $observation['state'] ?? null;
            if ($number === null || ! in_array($state, ['open', 'closed', 'merged'], true)) {
                throw new ResourceOperationException('operation.result_invalid', 'The PR observation differs from its admitted Project.', 422);
            }
            $group->update(['watched_pr_number' => $number, 'watched_pr_state' => $state]);
            if ($group->maintenance !== null && in_array($state, ['merged', 'closed'], true)
                && $group->pr_url === $group->watched_pr_url && ! TaskExecutionHold::active($group)
                && $group->tasks()->where('status', '!=', TaskStatus::Completed)->doesntExist()
                && ! $group->assistance_requested) {
                $key = 'maintenance-finish:'.$group->id.':'.ValidatedData::integer($group->maintenance['publish_operation_id']);
                try {
                    app(OperationIdempotency::class)->under('tasks.maintenance_finish', $key, hash('sha256', $key), function () use ($group, $state): void {
                        $group->update(['status' => TaskGroupStatus::Settling, 'watched_pr_completion' => $state]);
                        app(TaskCancelIntent::class)->finishMaintenance($group);
                    });
                } catch (ResourceOperationException $exception) {
                    TaskAssistance::apply($group, AssistanceKind::RemovalFailure, reason: 'Maintenance cleanup admission refused: '.$exception->errorCode);
                }
            }
        }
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
                DB::afterCommit(fn () => $this->startProvision($group));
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

    private function startProvision(Task $group): void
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
