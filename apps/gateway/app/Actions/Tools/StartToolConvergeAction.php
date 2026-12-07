<?php

declare(strict_types=1);

namespace App\Actions\Tools;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\AdmittedToolPackage;
use App\Domain\Tools\AptRepositoryOutcomes;
use App\Domain\Tools\ReservesRolePackages;
use App\Domain\Tools\RustAptToolAdmission;
use App\Domain\Tools\ToolConvergeIntent;
use App\Domain\Tools\ToolDefinitionResolver;
use App\Domain\Tools\ToolManagerName;
use App\Domain\Tools\ToolManagerRegistry;
use App\Domain\Tools\ToolNodeEligibility;
use App\Domain\Tools\ToolOperation;
use App\Domain\Tools\ToolPackageProtection;
use App\Domain\Tools\ToolPolicy;
use App\Domain\Tools\ToolStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\AptRepository;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Tool;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Facades\DB;

final readonly class StartToolConvergeAction
{
    public function __construct(private ToolConvergeIntent $intent, private ToolNodeEligibility $eligibility,
        private SwampSshExecutionInput $ssh, private StartOperationAction $start, private OperationIdempotency $idempotency,
        private StartToolOperationAction $tools) {}

    /** @param list<int>|null $toolIds */
    public function execute(Node $node, string $requestId, ?array $toolIds = null): Operation
    {
        if (($existing = $this->idempotency->replay('tool.converge')) !== null) {
            return $existing;
        }

        $preflight = $this->preflightConverge($node, $toolIds);

        return DB::transaction(function () use ($node, $requestId, $toolIds, $preflight): Operation {
            if (($existing = $this->idempotency->replay('tool.converge')) !== null) {
                return $existing;
            }
            $node = Node::query()->lockForUpdate()->findOrFail($node->id);
            if ($node->status !== LifecycleStatus::Active || ! $this->eligibility->allows($node)) {
                throw new ResourceOperationException('tool.node_unmanaged', 'Tool convergence requires an active, SSH-managed Node.', 409);
            }
            // A selection names shared-phase Tools and release Tools; the shared phase validates its own part, and every ID must be one or the other.
            $releaseIds = $this->releaseTools($node, $toolIds)->modelKeys();
            $tools = $this->intent->capture($node, ids: $toolIds === null ? null : array_values(array_diff($toolIds, $releaseIds)));
            if ($preflight !== null && $preflight['read'] && ($releaseIds !== [] || $tools === [])) {
                throw new ResourceOperationException('tool.state_invalid', 'A selected Tool changed during convergence admission.', 409);
            }
            if ($tools === []) {
                $releases = $this->idempotency->suspended(fn (): array => $this->releases($node, $toolIds));

                return $this->start->record('tool.converge', 'node_tools', $node->id, $node->id, ['tools' => []],
                    ['changed' => 0, 'tools' => [], 'outcome' => $releases === [] ? 'unchanged' : 'applied', 'release_operations' => $releases, 'cleanup_complete' => true], 'operator', $requestId);
            }
            // The repositories the Tools reference are published first, as their own add.
            $repositories = $this->intent->repositories($tools);
            $held = ToolConvergeIntent::scopes([...$tools, ...($repositories === [] ? [] : [['manager' => 'apt']])]);
            $this->intent->assertIdle($node->id, $held);
            $steps = null;
            if ($preflight !== null) {
                $needsRead = $releaseIds === [] && $repositories === [] && RustAptToolAdmission::canConverge($tools);
                if ($preflight['read'] !== $needsRead) {
                    throw new ResourceOperationException('tool.state_invalid', 'A selected Tool changed during convergence admission.', 409);
                }
                if ($needsRead) {
                    $locked = Tool::query()->where('node_id', $node->id)->whereKey($toolIds)
                        ->with(['manager', 'aptRepository'])->orderBy('id')->lockForUpdate()->get();
                    if ($this->convergeRevision($node, $locked, $tools) !== $preflight['revision']) {
                        throw new ResourceOperationException('tool.state_invalid', 'A selected Tool changed during convergence admission.', 409);
                    }
                    $steps = $preflight['steps'];
                }
            }
            // Release Tools go to their own phase only once the request is valid; the receipt names the runs it started.
            $releases = $this->idempotency->suspended(fn (): array => $this->releases($node, $toolIds));
            $scopes = implode('+', $held);
            $seconds = ToolConvergeIntent::phaseSeconds(count($tools));
            $intent = ['node_id' => $node->id, 'user' => $node->user, 'tools' => $tools, 'repositories' => $repositories, 'tools_seconds' => $seconds, 'ssh' => $this->ssh->forNode($node)];

            $operation = $this->start->execute('tool.converge', 'node_tools', $node->id, $node->id, ['intent' => $intent, 'run_budget_seconds' => $seconds + 200, 'release_operations' => $releases],
                'operator', $requestId, lockKey: "node_tools:{$node->id}:converge:{$scopes}", start: $steps === null);
            if ($steps !== null) {
                app(RustReceiptPlan::class)->bind($operation, $steps);
            }
            if ($operation->wasRecentlyCreated) {
                ToolConvergeIntent::admitDesired($tools);
                AptRepositoryOutcomes::claim(array_column($repositories, 'id'), $operation->id);
            }

            return $operation;
        });
    }

    /**
     * Runs the read-only preflight and NATS reads for a selected-Tool convergence outside the database writer.
     *
     * @param  list<int>|null  $toolIds
     * @return array{revision: array<string, mixed>, read: bool, steps: array<string, array<string, mixed>>|null}|null
     */
    private function preflightConverge(Node $node, ?array $toolIds): ?array
    {
        if ($toolIds === null) {
            return null;
        }
        $preflightNode = Node::query()->findOrFail($node->id);
        if ($preflightNode->status !== LifecycleStatus::Active || ! $this->eligibility->allows($preflightNode)) {
            throw new ResourceOperationException('tool.node_unmanaged', 'Tool convergence requires an active, SSH-managed Node.', 409);
        }
        $releaseIds = $this->releaseTools($preflightNode, $toolIds)->modelKeys();
        if ($releaseIds !== [] || $preflightNode->platform !== 'linux') {
            return ['revision' => [], 'read' => false, 'steps' => null];
        }
        $selected = Tool::query()->where('node_id', $preflightNode->id)->whereKey($toolIds)
            ->with(['manager', 'aptRepository'])->orderBy('id')->get();
        if ($selected->isEmpty() || $selected->count() !== count($toolIds)) {
            return ['revision' => [], 'read' => false, 'steps' => null];
        }
        $manager = app(ToolManagerRegistry::class)->find(ToolManagerName::Apt->value);
        if ($manager === null || ! $manager->supportsNode($preflightNode)) {
            return ['revision' => [], 'read' => false, 'steps' => null];
        }
        $policy = app(ToolPolicy::class)->active();
        $definitions = app(ToolDefinitionResolver::class);
        $protected = app(ToolPackageProtection::class)->forNode($preflightNode, ToolManagerName::Apt);
        $plans = [];
        foreach ($selected as $tool) {
            if ($tool->withdrawn()
                || $tool->manager->name !== ToolManagerName::Apt->value
                || $tool->manager->status !== LifecycleStatus::Active
                || $tool->status !== ToolStatus::Installed
                || ! $tool->owned
                || in_array($tool->package, $protected, true)
                || ($manager instanceof ReservesRolePackages && $manager->roleOwns($tool->package))) {
                return ['revision' => [], 'read' => false, 'steps' => null];
            }
            $definition = $definitions->resolve('update', $manager, $tool->package, $tool, null, null, null, $policy);
            if ($definition->repository !== null || ! is_string($definition->version)) {
                return ['revision' => [], 'read' => false, 'steps' => null];
            }
            $plans[] = new AdmittedToolPackage($preflightNode, ToolManagerName::Apt, $tool->package, $definition, $tool, $tool->manager, $protected, null)->toArray();
        }
        $this->intent->assertIdle($preflightNode->id, [ToolManagerName::Apt->scope()->value]);
        $revision = $this->convergeRevision($preflightNode, $selected, $plans);
        $steps = app(RustAptToolAdmission::class)->converge($preflightNode->id, $plans);

        return ['revision' => $revision, 'read' => true, 'steps' => $steps];
    }

    /**
     * @param  Collection<int, Tool>  $selected
     * @param  list<array<string, mixed>>  $plans
     * @return array<string, mixed>
     */
    private function convergeRevision(Node $node, Collection $selected, array $plans): array
    {
        $tools = [];
        foreach ($selected as $tool) {
            $tools[] = [
                'id' => $tool->id,
                'tool_manager_id' => $tool->tool_manager_id,
                'package' => $tool->package,
                'apt_repository_id' => $tool->apt_repository_id,
                'version_constraint' => $tool->version_constraint,
                'desired_version' => $tool->desired_version,
                'status' => $tool->status->value,
                'installed_version' => $tool->installed_version,
                'failed_operation' => $tool->failed_operation?->value,
                'error_code' => $tool->error_code,
                'owned' => $tool->owned,
                'receipts' => $tool->receipts,
                'updated_at' => $tool->getRawOriginal('updated_at'),
                'manager' => [
                    'id' => $tool->manager->id,
                    'name' => $tool->manager->name,
                    'status' => $tool->manager->status->value,
                    'receipt' => $tool->manager->receipt,
                    'updated_at' => $tool->manager->getRawOriginal('updated_at'),
                ],
            ];
        }
        $planned = array_map(static fn (array $plan): array => [
            'id' => $plan['id'] ?? null,
            'package' => $plan['package'] ?? null,
            'desired_version' => $plan['desired_version'] ?? null,
            'version_constraint' => $plan['version_constraint'] ?? null,
            'repository' => $plan['repository'] ?? null,
        ], $plans);
        $repositories = AptRepository::query()->where('node_id', $node->id)->orderBy('id')->get()
            ->map(static fn (AptRepository $repository): array => [
                'id' => $repository->id,
                'name' => $repository->name,
                'status' => $repository->status->value,
                'operation_id' => $repository->operation_id,
                'updated_at' => $repository->getRawOriginal('updated_at'),
            ])->all();

        return [
            'node' => ['id' => $node->id, 'platform' => $node->platform, 'architecture' => $node->architecture],
            'tools' => $tools,
            'planned' => $planned,
            'repositories' => $repositories,
        ];
    }

    /**
     * A release Tool converges through its own phase, not the shared one (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#release-tool-manager):
     * one that failed its install or update runs it again, and one that links another version than it desires is updated. One
     * release run holds the Node's release lock at a time, so a busy one waits for the next converge.
     *
     * @param  list<int>|null  $toolIds
     * @return list<int> the release runs it started
     */
    private function releases(Node $node, ?array $toolIds): array
    {
        $started = [];
        foreach ($this->releaseTools($node, $toolIds) as $tool) {
            $verb = match (true) {
                $tool->status === ToolStatus::Failed && in_array($tool->failed_operation, [ToolOperation::Install, ToolOperation::Update], true) => $tool->failed_operation->value,
                $tool->status === ToolStatus::Installed && $tool->installed_version !== $tool->desired_version => 'update',
                default => null,
            };
            if ($verb === null) {
                continue;
            }
            try {
                $started[] = $this->tools->execute($verb, $node->id, ToolManagerName::Release->value, $tool->package, null, $tool)->id;
            } catch (ResourceOperationException $busy) {
                if ($busy->errorCode !== 'operation.target_busy') {
                    throw $busy;
                }
            }
        }

        return $started;
    }

    /**
     * @param  list<int>|null  $toolIds
     * @return Collection<int, Tool>
     */
    private function releaseTools(Node $node, ?array $toolIds): Collection
    {
        return Tool::query()->where('node_id', $node->id)->whereRelation('manager', 'name', ToolManagerName::Release->value)
            ->when($toolIds !== null, static fn ($query) => $query->whereKey($toolIds))->orderBy('id')->get()->reject(static fn (Tool $tool): bool => $tool->withdrawn())->values();
    }
}
