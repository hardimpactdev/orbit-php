<?php

declare(strict_types=1);

namespace Orbit\Extensions\Vault\Domain;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\DirectOperationResultProjection;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

final readonly class VaultRustResultProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private VaultSetupResultProjection $setup, private DirectOperationResultProjection $result, private VaultOperationSecrets $secrets) {}

    public function input(Operation $operation): array
    {
        return $this->result->input($operation);
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return ($operation->kind === 'vault.setup' ? $this->setup : $this->result)->apply($operation, $data);
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || ! RustReceiptPlan::owns($current)) {
                return;
            }
            $engine = ValidatedData::object($current->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = $outcome['status'] ?? null;
            $result = ValidatedData::object($outcome['result'] ?? []);
            $effects = ValidatedData::object($engine['vault_effects'] ?? []);
            $revision = $this->secrets->protectedRevision($current);
            $settledPhases = $status === 'succeeded' ? ['confirmed'] : ['confirmed', 'not_applied'];
            if (! RustLocalOperation::owns($current) || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
                || $revision === null || $revision !== ($engine['vault_snapshot'] ?? null)
                || isset($engine['vault_workspace_until'])
                || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)
                || array_any($effects, static fn (mixed $effect): bool => ! is_array($effect) || ! in_array($effect['phase'] ?? null, $settledPhases, true))) {
                throw new VaultException('operation.completion_unproven', 'The Vault worker has not settled every admitted effect.', 409);
            }
            if ($status === 'succeeded') {
                $this->assertSucceeded($current, $result, $effects);
            }

            $this->apply($current, [
                ...(new EngineRun($current->id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
                'status' => $status, 'error_code' => $outcome['error_code'] ?? null,
                'result' => $result,
            ]);
        });
    }

    /** @param array<string,mixed> $result
     * @param  array<string,mixed>  $effects
     */
    private function assertSucceeded(Operation $operation, array $result, array $effects): void
    {
        $data = ValidatedData::object($result['data'] ?? []);
        if ($operation->kind === 'vault.setup') {
            $create = ValidatedData::object($effects['probe-create'] ?? []);
            $delete = ValidatedData::object($effects['probe-delete'] ?? []);
            if ($create === [] || $create !== $delete || ! is_string($create['cipher'] ?? null)
                || ($create['organization'] ?? null) !== ($data['organization_id'] ?? null)
                || ($create['collection'] ?? null) !== ($data['collection_id'] ?? null)) {
                throw new VaultException('operation.completion_unproven', 'The Vault setup probe has no confirmed cleanup.', 409);
            }

            return;
        }

        // The Rust worker writes a sync's terminal and ledger itself, checking every row against its confirmed effect
        // (vault_worker.rs `sync`); PHP never settles one.
        throw new VaultException('operation.completion_unproven', 'The Rust worker settles Vault syncs itself.', 409);
    }
}
