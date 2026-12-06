<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Forges\ForgeUrls;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskRustMaintenance;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Captures Gateway state. Native workflows own scanning and schedule selection. */
final readonly class ProjectMaintenanceIntent
{
    public function __construct(private StartOperationAction $start, private OperationIdempotency $idempotency) {}

    /** `open` asks an inspection to admit its update group (refused until slice B); the Schedule never asks. */
    public function start(Project $project, string $mode, ?string $requestId = null, bool $open = false, bool $manual = false): Operation
    {
        if (! in_array($mode, ['detect', 'routine', 'observe'], true)) {
            throw new ResourceOperationException('project.maintenance_invalid', 'Unknown Project maintenance request.', 422);
        }
        $kind = 'project.'.$mode;
        if (($existing = $this->idempotency->replay($kind)) !== null) {
            return $existing;
        }

        return DB::transaction(function () use ($project, $kind, $requestId, $open, $manual): Operation {
            $project = Project::query()->lockForUpdate()->findOrFail($project->id);
            if (ProjectMaintenanceRequirements::missing($project) !== []) {
                throw new ResourceOperationException('project.maintenance_unavailable', 'Project maintenance requires its GitHub App repository and configured check.', 422);
            }
            if (! $project->maintenance) {
                throw new ResourceOperationException('project.maintenance_disabled', 'Dependency maintenance is off for this Project; turn it on with project:maintenance:enable.', 409);
            }
            $groups = $kind === 'project.detect' ? collect() : Task::topLevel()->where('project_id', $project->id)->orderBy('id')->get([
                'id', 'project_id', 'status', 'orchestration', 'brief', 'pr_url', 'watched_pr_url', 'watched_pr_state', 'taskable_id', 'maintenance',
            ]);
            $urls = [];
            if ($kind === 'project.observe') {
                $repository = GitHubRepository::fromOrigin($project->repositoryUrl());
                foreach ($groups as $group) {
                    if (in_array($group->status->value, ['completed', 'cancelled', 'failed'], true)) {
                        continue;
                    }
                    foreach (array_filter([$group->pr_url, $group->watched_pr_url]) as $url) {
                        if ($repository?->pullRequestNumber($url) === null) {
                            throw new ResourceOperationException('project.pr_identity_mismatch', 'A watched pull request must belong to this Project.', 422);
                        }
                        $urls[] = $url;
                    }
                }
                $urls = array_values(array_unique($urls));
                if (count($urls) > 128) {
                    throw new ResourceOperationException('project.maintenance_too_large', 'Observe at most 128 watched pull requests in one Project.', 422);
                }
            }

            $input = [
                'project' => ['id' => $project->id, 'repository' => $project->repositoryUrl(),
                    'default_branch' => $project->default_branch, 'check' => $project->task_check],
                // An inspection reads no group; the Gateway checks open work from its own records when it admits one.
                ...($kind === 'project.detect' ? ['open' => $open] : ['groups' => $groups->toArray()]),
                ...($kind === 'project.observe' ? ['pr_urls' => $urls] : []), 'admitted_at' => now()->toIso8601ZuluString(),
            ];
            if ($kind === 'project.detect') {
                return $this->detect($project->id, $input, $requestId, $open);
            }
            $node = SwampNode::id();
            if ($kind === ProjectRustRoutine::Kind && $manual && $requestId !== null && $this->idempotency->key !== null) {
                $routine = app(ProjectRustRoutine::class)->admit($project->id, $node, $input, $requestId);
                if ($routine !== null) {
                    return $routine;
                }
            }

            $rustProvider = $kind === 'project.observe' && $groups->every(TaskRustMaintenance::selected(...))
                && ProjectRustSettlement::enabled($kind);
            $operation = $this->start->execute($kind, 'project', $project->id, $node, $input, 'project-maintenance', $requestId, start: ! $rustProvider);
            if ($rustProvider) {
                app(ProjectRustSettlement::class)->startProvider($operation);
            }

            return $operation;
        });
    }

    /**
     * An inspection runs in the Gateway's Rust plan, never on Swamp. `open` waits for slice B and is refused with nothing recorded;
     * so is a Gateway that cannot run the plan (docs/reference/projects.md#maintenance).
     *
     * @param  array<string, mixed>  $input
     */
    private function detect(int $projectId, array $input, ?string $requestId, bool $open): Operation
    {
        if ($open) {
            throw new ResourceOperationException('project.open_unavailable', 'An inspection cannot open maintenance groups yet; inspect without open.', 409);
        }
        try {
            $enabled = ProjectRustSettlement::enabled('project.detect');
            ForgeUrls::origins();
        } catch (ResourceOperationException|RuntimeException) {
            $enabled = false;
        }
        $node = app(NodeAccessAuthorizer::class)->activeGatewayId();
        if (! $enabled || $node === null) {
            throw new ResourceOperationException('project.executor_unavailable', 'No Gateway engine worker can run this inspection now.', 409);
        }
        $operation = $this->start->execute('project.detect', 'project', $projectId, $node, $input, 'project-maintenance', $requestId, start: false);
        if ($operation->wasRecentlyCreated) {
            app(ProjectRustSettlement::class)->bind($operation);
        }

        return $operation;
    }
}
