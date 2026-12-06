<?php

declare(strict_types=1);

namespace App\Actions\Nodes;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Nodes\NodeRemovalInput;
use App\Domain\Nodes\NodeRemovalPlan;
use App\Domain\Nodes\NodeRemovalPolicy;
use App\Domain\Nodes\NodeSideResidue;
use App\Domain\Nodes\PeerConfigurationFence;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\RustNodeRemovalPlan;
use App\Domain\Nodes\RustNodeSettingsAdmission;
use App\Domain\Nodes\RustNodeSshPlan;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Admission records intent and binds the Rust engine's ordered plan (RustNodeRemovalPlan); the engine owns every effect. */
final readonly class AdmitNodeRemovalOperationAction
{
    public const string Plan = 'node.remove.r1';

    public function __construct(private StartOperationAction $operations, private NodeRemovalPolicy $policy, private NodeRemovalPlan $plan) {}

    public function execute(Node $node, Node $caller, bool $offline = false, bool $force = false, bool $deleted = false, ?string $requestId = null): Operation
    {
        if (($existing = app(OperationIdempotency::class)->replay('node.remove')) !== null) {
            return $existing;
        }
        if ($deleted) {
            throw new ResourceOperationException('node.removal_owner_required', 'Remove a deleted Node inside its owning native workflow.', 422);
        }
        $this->consent($node, $offline, $force);
        $this->policy->protected($node, $caller);
        $this->policy->resources($node, $offline);

        return DB::transaction(function () use ($node, $caller, $offline, $force, $requestId): Operation {
            $node = Node::query()->lockForUpdate()->findOrFail($node->id);
            if ($node->status === LifecycleStatus::Removing) {
                throw new ResourceOperationException('node.removal_busy', 'This Node already has an admitted removal.', 409);
            }
            if (RustNodeSettingsAdmission::held($node->id)) {
                throw new ResourceOperationException('operation.target_busy', 'Another Operation owns this target.', 409);
            }
            RustNodeSshPlan::assertAccountFree($node, RustNodeSshPlan::Access);
            $this->consent($node, $offline, $force);
            $this->policy->protected($node, $caller);
            $this->policy->resources($node, $offline);
            // Its records step deletes every Process the Node owns (NodeRemovalRecords::remove).
            EngineTargetFence::processesFree(Process::query()->where('owner_type', Node::class)->where('owner_id', $node->id)->pluck('id')->all());
            $this->reachable($node, $offline);
            $snapshot = $this->plan->build($node, $offline);
            $execution = app(NodeRemovalInput::class)->capture($snapshot);
            $intent = $execution['intent'];
            $nodes = $execution['peer_configuration_nodes'];
            $hubId = RouteExecutionProof::objects($intent['hub'])[0]['hub_id'] ?? null;
            if (is_int($hubId)) {
                $nodes = array_values(array_unique([...$nodes, $hubId]));
            }
            $planner = app(RustNodeRemovalPlan::class);
            $plan = $planner->plan($node, $intent, $offline);
            $intent = self::residue($node, $intent, $offline, $plan['unaddressable']);
            $intent['peer_dns_pending'] = $plan['peer_dns_pending'];

            return app(PeerConfigurationFence::class)->hold($nodes, function () use ($node, $caller, $offline, $force, $snapshot, $execution, $intent, $requestId, $nodes, $plan): Operation {
                $operation = $this->operations->execute('node.remove', 'node', $node->id, $node->id,
                    ['offline' => $offline, 'force' => $force, ...($offline ? ['caller_node_id' => $caller->id] : []), '_node_removal' => $snapshot,
                        'intent' => $intent, 'execution_secrets' => [],
                        'participant_node_ids' => $execution['participant_node_ids'], 'peer_configuration_nodes' => $nodes],
                    'operator', $requestId, lockKey: OperationStore::lockKey('node', $node->id), start: false);
                if ($operation->wasRecentlyCreated) {
                    $publishers = array_values(array_filter($plan['participants'], static fn (int $id): bool => $id !== $node->id));
                    if (! app(RoutePublicationHolds::class)->holdRun($operation, $publishers)) {
                        throw new ResourceOperationException('route.publication_held', 'A Route write holds a Node this removal publishes on. Remove the Node again once it ends.', 409);
                    }
                    app(RustReceiptPlan::class)->bindAcrossNodes($operation, $plan['steps'], $plan['participants']);
                }

                return $operation;
            }, kind: 'node.remove');
        });
    }

    /**
     * The engine and, online, the departing Node's executor, before anything is recorded. Orbit reaches the departing Node
     * only over the bus: an online removal of a Node that does not answer is refused, and `--offline --force` removes it.
     */
    private function reachable(Node $node, bool $offline): void
    {
        if (! app(RustEngineWorker::class)->supportsLocalPlan(self::Plan)) {
            throw new ResourceOperationException('node.executor_unavailable', 'The Gateway engine cannot remove this Node.', 409);
        }
        if ($offline) {
            return;
        }
        // A macOS Node runs no executor yet, so it cannot revoke its keys: only an offline removal removes it.
        if ($node->platform !== 'linux') {
            throw new ResourceOperationException('node.executor_unavailable',
                'This Node runs no executor that can remove Orbit from it. Remove it with --offline --force.', 409);
        }
        if (! app(RustNodeRemovalPlan::class)->reachable($node)) {
            throw new ResourceOperationException('node.unreachable',
                'The Node does not answer over the bus. Remove it with --offline --force; its retained artifacts are listed in the result.', 409);
        }
    }

    /**
     * The intent's residue: rules no order can address stay on the Node, and an offline removal lists only the departing
     * artifacts that no earlier run of this removal removed.
     *
     * @param  array<string,mixed>  $intent
     * @param  list<string>  $unaddressable
     * @return array<string,mixed>
     */
    private static function residue(Node $node, array $intent, bool $offline, array $unaddressable): array
    {
        $preserved = [...ValidatedData::stringList($intent['preserved_on_node']),
            'The Orbit executor (orbit-executor.service and its binary); the bus refuses it once the Node record is deleted'];
        foreach ($unaddressable as $comment) {
            $preserved[] = "The firewall rule {$comment}, in a shape Orbit cannot address";
        }
        $intent['preserved_on_node'] = $preserved;
        if ($offline) {
            $residue = app(NodeSideResidue::class);
            $roles = [];
            foreach (RouteExecutionProof::objects($intent['roles']) as $role) {
                $roles['role-'.ValidatedData::integer($role['assignment_id']).'-'] = RoleName::from(ValidatedData::string($role['role']));
            }
            $finished = RustNodeRemovalPlan::finishedEarlier($node, [...array_keys($roles), 'footprint', 'revoke-key-']);
            $removed = [];
            if (in_array('revoke-key-', $finished, true)) {
                $removed[] = 'Orbit management SSH keys';
            }
            if (in_array('footprint', $finished, true)) {
                array_push($removed, NodeSideResidue::AGENT, NodeSideResidue::EXPORTER);
            }
            foreach ($roles as $prefix => $role) {
                if (in_array($prefix, $finished, true)) {
                    array_push($removed, ...$residue->forRole($role));
                }
            }
            $intent['retained_on_node'] = array_values(array_diff(ValidatedData::stringList($intent['retained_on_node']), $removed));
        }

        return $intent;
    }

    private function consent(Node $node, bool $offline, bool $force): void
    {
        if (($offline || $node->roles()->exists()) && ! $force) {
            throw new ResourceOperationException('node.confirmation_required', 'Offline or role-shedding removal requires explicit force confirmation.', 422);
        }
    }
}
