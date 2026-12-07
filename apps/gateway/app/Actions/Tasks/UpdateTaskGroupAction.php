<?php

declare(strict_types=1);

namespace App\Actions\Tasks;

use App\Data\Tasks\UpdateTaskGroupData;
use App\Domain\Instances\InstanceContainer;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskAgent;
use App\Domain\Tasks\TaskBriefContract;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskGroupGuard;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskInstanceWorkspace;
use App\Domain\Tasks\TaskNodeCapacity;
use App\Domain\Tasks\TaskPrModeChoice;
use App\Domain\Tasks\TaskStatusMoves;
use App\Domain\Tasks\TaskThreadRole;
use App\Models\Activity;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Task;
use Closure;
use Illuminate\Support\Collection;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

final readonly class UpdateTaskGroupAction
{
    public function __construct(
        private RequireTasksExtensionAction $requireExtension,
        private TaskExecutionLock $execution,
    ) {}

    public function execute(Task $group, UpdateTaskGroupData $data, ?Node $actor = null, ?string $requestId = null): Task
    {
        $this->requireExtension->execute();
        if ($data->status === TaskGroupStatus::Todo && $group->status === TaskGroupStatus::Backlog) {
            self::leavesBacklog($data->brief ?? $group->brief, $group->tasks()->get());
        }
        $enteringInMotion = $data->status !== null
            && in_array($data->status, TaskNodeCapacity::InMotionStatuses, true)
            && ! in_array($group->status, TaskNodeCapacity::InMotionStatuses, true);
        $targetNodeId = $enteringInMotion ? TaskNodeCapacity::targetNodeId($group) : null;

        $routedModels = $data->agents === [] ? null : app(RoutedAgentClients::class)->offeredModels();
        $prefetchedRuntime = $data->agents === [] ? null : ($group->taskable instanceof Instance ? $group->taskable->runtime()->with('node')->first() : null);
        $copyCatalog = $prefetchedRuntime instanceof InstanceRuntime ? InstanceContainer::copyCatalog($prefetchedRuntime) : null;

        $run = fn (): Task => DB::transaction(static function () use ($group, $data, $actor, $requestId, $routedModels, $copyCatalog): Task {
            $locked = Task::topLevel()->with(['tasks', 'project', 'taskable'])->lockForUpdate()->findOrFail($group->id);

            if (($data->title !== null || $data->brief !== null) && $locked->status !== TaskGroupStatus::Backlog) {
                throw TaskGroupGuard::notInBacklog();
            }

            if ($data->status !== null && $data->status !== $locked->status) {
                TaskStatusMoves::group($locked, $data->status);

                if (in_array($data->status, TaskNodeCapacity::InMotionStatuses, true)
                    && ! in_array($locked->status, TaskNodeCapacity::InMotionStatuses, true)) {
                    $nodeId = TaskNodeCapacity::targetNodeId($locked);
                    if ($nodeId !== null) {
                        $node = Node::query()->lockForUpdate()->findOrFail($nodeId);
                        TaskNodeCapacity::assertRoom($node, excludingGroupId: $locked->id);
                    }
                }

                if ($data->status === TaskGroupStatus::Todo) {
                    self::leavesBacklog($data->brief ?? $locked->brief, $locked->tasks);
                    // A group that leaves backlog now runs with the handoff gates (docs/reference/tasks.md#handoffs).
                    $locked->handoffs_gated = $locked->handoffs_gated || $locked->status === TaskGroupStatus::Backlog;
                }

                $locked->status = $data->status;
            }

            if ($data->preview !== null) {
                if (in_array($locked->status, TaskGroupStatus::endedStatuses(), true)) {
                    throw new ResourceOperationException('tasks.preview_closed', 'Preview cannot change after a task group has ended.', 409);
                }
                $locked->preview = $data->preview;
            }
            if ($data->prMode !== null && $data->prMode !== $locked->pr_mode) {
                TaskPrModeChoice::refuseLocked($locked);
                $locked->pr_mode = $data->prMode;
            }
            if ($data->mode !== null) {
                $locked->mode = $data->mode;
            }
            $switched = [];
            if ($data->agents !== []) {
                if (in_array($locked->status, TaskGroupStatus::endedStatuses(), true)) {
                    throw new ResourceOperationException('tasks.group_closed', 'This task group has ended.', 409);
                }
                $before = [];
                foreach (TaskThreadRole::cases() as $role) {
                    $before[$role->value] = TaskAgent::resolve($locked, $role);
                }
                $locked->fill(TaskAgent::groupColumns($data->agents));
                TaskAgent::assertGroupHonours($locked, $data->agents);
                TaskAgent::assertGroupOffered($locked, $data->agents, TaskInstanceWorkspace::forGroup($locked)?->runtime, $routedModels, $copyCatalog);
                foreach (TaskThreadRole::cases() as $role) {
                    $columns = array_map(static fn (string $value): string => TaskAgent::groupColumn($role, $value), TaskAgent::Values);
                    if ($locked->isDirty($columns)) {
                        $switched[$role->value] = ['from' => $before[$role->value], 'to' => TaskAgent::resolve($locked, $role)];
                    }
                }
            }
            $locked->title = $data->title ?? $locked->title;
            $locked->brief = $data->brief ?? $locked->brief;
            if ($locked->isDirty()) {
                // The work row of a task with no subtask repeats the task's title and brief (TaskType::Work).
                if ($locked->isDirty(['title', 'brief'])) {
                    $locked->work()->first()?->update(['title' => $locked->title, 'brief' => $locked->brief]);
                }
                $locked->save();
            }
            if ($switched !== []) {
                $when = now();
                foreach ($switched as $role => $change) {
                    Activity::query()->create([
                        'log_name' => 'tasks',
                        'description' => 'agent settings switched',
                        'subject_type' => Task::class,
                        'subject_id' => $locked->id,
                        'properties' => [
                            'task_group_id' => $locked->id,
                            'role' => $role,
                            'who' => $actor instanceof Node ? $actor->name : 'unknown',
                            'from' => TaskAgent::switchSnapshot($change['from']),
                            'to' => TaskAgent::switchSnapshot($change['to']),
                            'when' => $when->toIso8601String(),
                        ],
                        'caller_node_id' => $actor?->id,
                        'caller_ip' => $actor?->wireguard_ip,
                        'request_id' => $requestId !== null && $requestId !== '' ? $requestId : (string) Str::uuid(),
                        'command' => 'task:update',
                        'status' => 'completed',
                    ]);
                }
            }

            return $locked;
        });

        // The row lock makes a status move and a scheduler claim exclusive: whichever commits second sees the other's status.
        $updated = $this->execution->synchronized($group->id, static fn (): Task => $targetNodeId !== null
            ? TaskNodeCapacity::lock($targetNodeId, static fn (): Task => $run())
            : $run(), wait: false);

        return $updated->fresh(['project', 'tasks', 'taskable']) ?? $updated;
    }

    /**
     * Applies UPDATE to the work of a task with no subtask. A task in backlog with no subtask and no work opens its work here, in
     * one transaction with UPDATE, so a refused update leaves the task as it was (docs/reference/tasks.md#a-task-with-no-subtask).
     *
     * @param  Closure(Task): Task  $update
     */
    public function work(Task $group, Closure $update): Task
    {
        $this->requireExtension->execute();
        // An existing work takes its update as a subtask does, with its repository reads outside any transaction.
        $existing = $group->work()->first();
        if ($existing instanceof Task) {
            return $update($existing);
        }

        return DB::transaction(static function () use ($group, $update): Task {
            $locked = Task::topLevel()->whereKey($group->id)->lockForUpdate()->firstOrFail();
            $work = $locked->work()->first();
            if ($work instanceof Task) {
                return $update($work);
            }
            if ($locked->status !== TaskGroupStatus::Backlog) {
                throw TaskGroupGuard::notInBacklog();
            }
            if (Task::query()->where('parent_id', $locked->id)->exists()) {
                throw TaskGroupGuard::deliverablesLocked();
            }

            return $update(CreateTaskGroupAction::openWork($locked, []));
        });
    }

    /**
     * The rule of a task that leaves backlog, read from its brief and rows: its work, or its subtasks (TaskGroupGuard::leavesBacklog).
     *
     * @param  Collection<int, Task>  $rows
     */
    public static function leavesBacklog(string $brief, Collection $rows): void
    {
        [$ownDeliverables, $subtasks] = TaskBriefContract::fromRows($rows);
        TaskGroupGuard::leavesBacklog($brief, $ownDeliverables, $subtasks);
    }
}
