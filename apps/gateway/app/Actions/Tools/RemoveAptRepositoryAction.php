<?php

declare(strict_types=1);

namespace App\Actions\Tools;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\AptRepositoryOutcomes;
use App\Domain\Tools\AptRepositoryStatus;
use App\Domain\Tools\RustAptRepositoryAdmission;
use App\Domain\Tools\ToolConvergeIntent;
use App\Domain\Tools\ToolManagerName;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\AptRepository;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/**
 * Removes an apt repository's source, keyring and preferences from its Node, and then its record. Refused while any Tool references it:
 * removing a Tool never removes its repository (docs/reference/tools.md#apt-repositories).
 */
final readonly class RemoveAptRepositoryAction
{
    public function __construct(private StartOperationAction $start, private StartToolOperationAction $tools, private ToolConvergeIntent $intent,
        private SwampSshExecutionInput $ssh, private OperationIdempotency $idempotency) {}

    public function execute(int $repositoryId, string $requestId): Operation
    {
        if (($existing = $this->idempotency->replay('tool.apt_repository_remove')) !== null) {
            return $existing;
        }

        $preflight = $this->validateAdmission($repositoryId, lock: false);
        $preflightRevision = $this->revision($preflight['record'], $preflight['node']);
        $plan = null;
        $planError = null;
        try {
            $plan = app(RustAptRepositoryAdmission::class)->plan($preflight['node'], $preflight['record']->definition, true);
        } catch (ResourceOperationException $error) {
            $planError = $error;
        }

        return DB::transaction(function () use ($repositoryId, $requestId, $preflightRevision, $plan, $planError): Operation {
            if (($existing = $this->idempotency->replay('tool.apt_repository_remove')) !== null) {
                return $existing;
            }
            ['record' => $record, 'node' => $node] = $this->validateAdmission($repositoryId, lock: true);
            if ($this->revision($record, $node) !== $preflightRevision) {
                throw new ResourceOperationException('tool.repository_conflict', 'The apt repository changed during removal admission.', 409);
            }
            if ($planError !== null) {
                throw $planError;
            }
            $previous = ['status' => $record->status->value, 'error_code' => $record->error_code, 'operation_id' => $record->operation_id];
            $record->update(['status' => AptRepositoryStatus::Removing, 'error_code' => null]);
            $intent = ['node_id' => $node->id, 'user' => $node->user, 'tools' => [], 'repositories' => [], 'tools_seconds' => 500,
                'removed_repositories' => [$record->name], 'ssh' => $this->ssh->forNode($node)];

            $operation = $this->start->execute('tool.apt_repository_remove', 'node_tools', $node->id, $node->id,
                ['manager' => ToolManagerName::Apt->value, 'repository_id' => $record->id, 'name' => $record->name, 'previous' => $previous, 'intent' => $intent],
                'operator', $requestId, lockKey: ToolManagerName::Apt->scope()->operationLockKey($node->id), start: $plan === null);
            AptRepositoryOutcomes::claim([$record->id], $operation->id);

            if ($plan !== null) {
                app(RustReceiptPlan::class)->bind($operation, $plan);
            }

            return $operation;
        });
    }

    /** @return array{record: AptRepository, node: Node} */
    private function validateAdmission(int $repositoryId, bool $lock): array
    {
        $recordQuery = AptRepository::query();
        if ($lock) {
            $recordQuery->lockForUpdate();
        }
        $record = $recordQuery->findOrFail($repositoryId);
        $nodeQuery = Node::query();
        if ($lock) {
            $nodeQuery->lockForUpdate();
        }
        $node = $nodeQuery->findOrFail($record->node_id);
        $this->tools->manager($node, ToolManagerName::Apt->value);
        if ($record->tools()->exists()) {
            throw new ResourceOperationException('tool.repository_in_use', 'Tools reference this apt repository: remove them first.', 409);
        }
        $this->intent->assertIdle($node->id, [ToolManagerName::Apt->scope()->value]);

        return ['record' => $record, 'node' => $node];
    }

    /** @return array<string, mixed> */
    private function revision(AptRepository $record, Node $node): array
    {
        return [
            'id' => $record->id,
            'node_id' => $record->node_id,
            'name' => $record->name,
            'definition' => $record->definition,
            'status' => $record->status->value,
            'error_code' => $record->error_code,
            'operation_id' => $record->operation_id,
            'updated_at' => $record->getRawOriginal('updated_at'),
            'platform' => $node->platform,
        ];
    }
}
